use crate::app::AppAction;
use crate::backend_task::identity::IdentityTask;
use crate::backend_task::{BackendTask, BackendTaskSuccessResult, FeeResult};
use crate::context::AppContext;
use crate::model::amount::Amount;
use crate::model::fee_estimation::{format_credits_as_dash, max_spendable_credits};
use crate::model::identity_key_usability::{KeyRequirements, SigningScope};
use crate::model::qualified_identity::{IdentityType, QualifiedIdentity, SigningKeyStatus};
use crate::model::user_role::UserRole;
use crate::model::wallet::Wallet;
use crate::ui::components::amount_input::AmountInput;
use crate::ui::components::confirmation_dialog::{ConfirmationDialog, ConfirmationStatus};
use crate::ui::components::left_panel::add_left_panel;
use crate::ui::components::styled::island_central_panel;
use crate::ui::components::styled::styled_text_edit_singleline;
use crate::ui::components::top_panel::add_top_panel;
use crate::ui::components::wallet_unlock_popup::{
    WalletUnlockPopup, WalletUnlockResult, show_wallet_lock_gate,
};
use crate::ui::components::{BannerHandle, MessageBanner, OptionBannerExt, ResultBannerExt};
use crate::ui::components::{Component, ComponentResponse};
use crate::ui::helpers::{TransactionType, add_key_chooser};
use crate::ui::theme::{ComponentStyles, DashColors, ResponseExt};
use crate::ui::{MessageType, Screen, ScreenLike};
use dash_sdk::dashcore_rpc::dashcore::{Address, Network};
use dash_sdk::dpp::fee::Credits;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::identity::{Purpose, SecurityLevel};
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::platform::IdentityPublicKey;
use eframe::egui::{self, Frame, Margin, Ui};
use egui::{Color32, RichText};
use std::str::FromStr;
use std::sync::{Arc, RwLock};

use super::keys::add_key_screen::AddKeyScreen;
use super::keys::key_info_screen::KeyInfoScreen;
use super::{follow_signing_key_wallet, get_selected_wallet};

#[derive(PartialEq)]
pub enum WithdrawFromIdentityStatus {
    NotStarted,
    WaitingForResult,
    Error,
    Complete,
}

pub struct WithdrawalScreen {
    pub identity: QualifiedIdentity,
    selected_key: Option<IdentityPublicKey>,
    withdrawal_address: String,
    withdrawal_address_error: Option<String>,
    withdrawal_amount: Option<Amount>,
    withdrawal_amount_input: Option<AmountInput>,
    max_amount: u64,
    pub app_context: Arc<AppContext>,
    confirmation_dialog: Option<ConfirmationDialog>,
    confirmed_withdrawal: Option<IdentityTask>,
    withdraw_from_identity_status: WithdrawFromIdentityStatus,
    selected_wallet: Option<Arc<RwLock<Wallet>>>,
    wallet_unlock_popup: WalletUnlockPopup,
    wallet_open_attempted: bool,
    show_advanced_options: bool,
    // Fee result from completed operation
    completed_fee_result: Option<FeeResult>,
    refresh_banner: Option<BannerHandle>,
}

impl WithdrawalScreen {
    pub fn new(identity: QualifiedIdentity, app_context: &Arc<AppContext>) -> Self {
        let max_amount = identity.identity.balance();
        // Pre-select the key the backend signs with when none is chosen: one
        // this device can sign with and Platform accepts (TRANSFER preferred,
        // OWNER fallback). `can_attempt_withdrawal` gates on the same choice
        // for every role, so a `None` here means the gate itself should have
        // kept this screen from being reachable in the first place.
        let selected_key: Option<IdentityPublicKey> = identity.withdrawal_signing_key().cloned();
        // With no key there is nothing to resolve a wallet from; skip the call so
        // get_selected_wallet's "no key provided" Err path stays unreachable here.
        let selected_wallet = match selected_key.as_ref() {
            Some(key) => get_selected_wallet(&identity, None, Some(key))
                .or_show_error(app_context.egui_ctx())
                .unwrap_or(None),
            None => None,
        };
        Self {
            identity,
            selected_key,
            withdrawal_address: String::new(),
            withdrawal_address_error: None,
            withdrawal_amount: None,
            withdrawal_amount_input: None,
            max_amount,
            app_context: app_context.clone(),
            confirmation_dialog: None,
            confirmed_withdrawal: None,
            withdraw_from_identity_status: WithdrawFromIdentityStatus::NotStarted,
            selected_wallet,
            wallet_unlock_popup: WalletUnlockPopup::new(),
            wallet_open_attempted: false,
            show_advanced_options: false,
            completed_fee_result: None,
            refresh_banner: None,
        }
    }

    fn render_key_selection(&mut self, ui: &mut Ui) -> AppAction {
        let action = add_key_chooser(
            ui,
            &self.app_context,
            &self.identity,
            &mut self.selected_key,
            TransactionType::Withdraw,
            SigningScope::NonBatch,
        );
        follow_signing_key_wallet(
            &self.identity,
            self.selected_key.as_ref(),
            &mut self.selected_wallet,
            &mut self.wallet_open_attempted,
        );
        action
    }

    fn render_amount_input(&mut self, ui: &mut Ui) {
        let estimated_fee = self
            .app_context
            .fee_estimator()
            .estimate_credit_withdrawal();
        let max_amount_credits = max_spendable_credits(self.max_amount, estimated_fee);

        // Lazy initialization with basic configuration
        let amount_input = self.withdrawal_amount_input.get_or_insert_with(|| {
            AmountInput::new(Amount::new_dash(0.0))
                .with_label("Amount:")
                .with_max_button(true)
        });

        // Check if input should be disabled when operation is in progress
        let enabled = match self.withdraw_from_identity_status {
            WithdrawFromIdentityStatus::WaitingForResult | WithdrawFromIdentityStatus::Complete => {
                false
            }
            WithdrawFromIdentityStatus::NotStarted | WithdrawFromIdentityStatus::Error => {
                amount_input.set_max_amount(Some(max_amount_credits));
                true
            }
        };

        let response = ui.add_enabled_ui(enabled, |ui| amount_input.show(ui)).inner;

        response.inner.update(&mut self.withdrawal_amount);
        // errors are handled inside AmountInput
    }

    /// Whether the selected signing key is an `OWNER` key, which fixes the
    /// destination to the registered payout address at every role — Platform
    /// rejects any other output script (see `resolve_withdrawal_output`).
    fn owner_key_selected(&self) -> bool {
        self.selected_key
            .as_ref()
            .is_some_and(|key| key.purpose() == Purpose::OWNER)
    }

    fn render_address_input(&mut self, ui: &mut Ui) {
        if self.owner_key_selected() {
            // Drop anything typed under a previously selected key — the submitted
            // task must never carry a destination the owner key cannot pay. Runs
            // before the Withdraw button each frame, so a key switch reconciles
            // before a click on it is handled.
            self.withdrawal_address.clear();
            self.withdrawal_address_error = None;

            match self
                .identity
                .masternode_payout_address(self.app_context.network)
            {
                Some(payout_address) => {
                    ui.label(format!("Masternode payout address: {payout_address}"));
                    ui.label(
                        RichText::new(
                            "Withdrawals signed with the owner key always go to this address.",
                        )
                        .italics()
                        .color(Color32::GRAY),
                    );
                }
                None => {
                    ui.label("No masternode payout address");
                }
            }
            return;
        }

        ui.horizontal(|ui| {
            let address_label = ui.label("Address:");

            let hint = if self.app_context.network == Network::Mainnet {
                "Enter Core address (X.../7...)"
            } else {
                "Enter Core address (y.../8...)"
            };
            let response = ui
                .add(styled_text_edit_singleline(&mut self.withdrawal_address).hint_text(hint))
                .labelled_by(address_label.id);

            // Validate address when it changes
            if response.changed() {
                if self.withdrawal_address.is_empty() {
                    self.withdrawal_address_error = None;
                } else {
                    let trimmed = self.withdrawal_address.trim();
                    if crate::ui::helpers::is_platform_address_string(trimmed) {
                        self.withdrawal_address_error = Some(
                            "Platform addresses not supported for withdrawal. Use a Core address."
                                .to_string(),
                        );
                    } else {
                        match Address::from_str(trimmed) {
                            Ok(_) => {
                                self.withdrawal_address_error = None;
                            }
                            Err(_) => {
                                self.withdrawal_address_error =
                                    Some("Invalid Core address".to_string());
                            }
                        }
                    }
                }
            }

            // Show error next to input
            if let Some(error) = &self.withdrawal_address_error {
                ui.colored_label(DashColors::error_color(ui.visuals().dark_mode), error);
            }
        });
    }

    fn show_confirmation_popup(&mut self, ui: &mut Ui) -> AppAction {
        if self.confirmation_dialog.is_none() {
            let Some(amount) = self.withdrawal_amount.as_ref() else {
                return AppAction::None;
            };
            let address = if self.withdrawal_address.is_empty() {
                None
            } else {
                match Address::from_str(&self.withdrawal_address) {
                    Ok(address) => Some(address.assume_checked()),
                    Err(_) => {
                        // Error is already shown next to the input field
                        self.withdrawal_address_error = Some("Invalid address".to_string());
                        self.confirmation_dialog = None;
                        return AppAction::None;
                    }
                }
            };

            let message_address = if address.is_some() {
                self.withdrawal_address.clone()
            } else if let Some(payout_address) = self
                .identity
                .masternode_payout_address(self.app_context.network)
            {
                format!("masternode payout address {payout_address}")
            } else if !self.app_context.user_role().at_least(UserRole::Power) {
                self.withdraw_from_identity_status = WithdrawFromIdentityStatus::Error;
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "No masternode payout address",
                    MessageType::Error,
                );
                self.confirmation_dialog = None;
                return AppAction::None;
            } else {
                "to default address".to_string()
            };

            let Some(selected_key) = self.selected_key.as_ref() else {
                self.withdraw_from_identity_status = WithdrawFromIdentityStatus::Error;
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "No selected key",
                    MessageType::Error,
                );
                self.confirmation_dialog = None;
                return AppAction::None;
            };

            self.confirmed_withdrawal = Some(IdentityTask::WithdrawFromIdentity(
                self.identity.clone(),
                address,
                amount.value() as Credits,
                Some(selected_key.id()),
            ));
            self.confirmation_dialog = Some(
                ConfirmationDialog::new(
                    "Confirm Withdrawal".to_string(),
                    format!(
                        "Are you sure you want to withdraw {amount} to {address}",
                        amount = amount,
                        address = message_address
                    ),
                )
                .blocks_input(true)
                .danger_mode(true), // Withdrawal is a destructive operation
            );
        }
        let Some(dialog) = self.confirmation_dialog.as_mut() else {
            return AppAction::None;
        };
        match dialog.show(ui).inner.dialog_response {
            Some(ConfirmationStatus::Confirmed) => {
                self.confirmation_dialog = None;
                self.withdraw_from_identity_status = WithdrawFromIdentityStatus::WaitingForResult;
                let handle = MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "Withdrawing from identity...",
                    MessageType::Info,
                );
                handle.with_elapsed();
                self.refresh_banner = Some(handle);

                self.confirmed_withdrawal
                    .take()
                    .map_or(AppAction::None, |task| {
                        AppAction::BackendTask(BackendTask::IdentityTask(task))
                    })
            }
            Some(ConfirmationStatus::Canceled) => {
                self.confirmation_dialog = None;
                self.confirmed_withdrawal = None;
                AppAction::None
            }
            None => AppAction::None,
        }
    }

    pub fn show_success(&self, ui: &mut Ui) -> AppAction {
        crate::ui::helpers::show_success_screen_with_info(
            ui,
            "Withdrawal Successful!\n\nNote: It may take a few minutes for funds to appear on the Core chain.".to_string(),
            vec![(
                "Back to Identities".to_string(),
                AppAction::PopScreenAndRefresh,
            )],
            None,
        )
    }
}

impl ScreenLike for WithdrawalScreen {
    fn cached_data_changed(&mut self, update: crate::backend_task::CacheUpdate) {
        use crate::backend_task::CacheDomain;
        if update.network == self.app_context.network
            && matches!(update.domain, CacheDomain::Identities | CacheDomain::All)
        {
            self.refresh();
        }
    }
    fn display_message(&mut self, _message: &str, message_type: MessageType) {
        // Banner display is handled globally by AppState; this is only for side-effects.
        if matches!(message_type, MessageType::Error | MessageType::Warning) {
            self.refresh_banner.take_and_clear();
            self.withdraw_from_identity_status = WithdrawFromIdentityStatus::Error;
        }
    }

    fn display_task_result(&mut self, backend_task_success_result: BackendTaskSuccessResult) {
        if let BackendTaskSuccessResult::WithdrewFromIdentity(fee_result) =
            backend_task_success_result
        {
            self.refresh_banner.take_and_clear();
            self.completed_fee_result = Some(fee_result);
            self.withdraw_from_identity_status = WithdrawFromIdentityStatus::Complete;
        }
    }

    fn refresh(&mut self) {
        // Refresh the identity because there might be new keys
        if let Some(refreshed) = self
            .app_context
            .load_local_qualified_identities()
            .unwrap_or_else(|error| {
                let handle = MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "Saved identities could not be loaded. Refresh the screen and try again.",
                    MessageType::Error,
                );
                handle.with_details(error);
                handle.disable_auto_dismiss();
                vec![]
            })
            .into_iter()
            .find(|identity| identity.identity.id() == self.identity.identity.id())
        {
            self.identity = refreshed;
            self.max_amount = self.identity.identity.balance();
        }
        let key_changed = super::reselect_unusable_key(
            &self.identity,
            &mut self.selected_key,
            self.identity.withdrawal_signing_key(),
        );
        let wallet_changed = super::sync_signing_wallet(
            Some(&self.identity),
            self.selected_key.as_ref(),
            &mut self.selected_wallet,
            &mut self.wallet_open_attempted,
        );
        if key_changed || wallet_changed {
            self.confirmation_dialog = None;
            self.confirmed_withdrawal = None;
        }
    }

    /// Renders the UI components for the withdrawal screen
    fn ui(&mut self, ui: &mut egui::Ui) -> AppAction {
        let ctx = ui.ctx().clone();
        let ctx = &ctx;
        let mut action = add_top_panel(
            ui,
            &self.app_context,
            vec![
                ("Identities", AppAction::OpenIdentityPicker),
                ("Withdraw", AppAction::None),
            ],
            vec![],
        );

        action |= add_left_panel(
            ui,
            &self.app_context,
            crate::ui::RootScreenType::RootScreenIdentityHub,
        );

        action |= island_central_panel(ui, |ui| {
            // A tall form scrolls so the Withdraw action stays reachable.
            egui::ScrollArea::vertical().show(ui, |ui| {
                let mut inner_action = AppAction::None;

                // Show the success screen if the withdrawal was successful
                if self.withdraw_from_identity_status == WithdrawFromIdentityStatus::Complete {
                    inner_action |= self.show_success(ui);
                    return inner_action;
                }

                // Heading with checkbox on the same line
                ui.horizontal(|ui| {
                    ui.heading("Withdraw Funds");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.checkbox(&mut self.show_advanced_options, "Show Advanced Options");
                    });
                });
                ui.add_space(10.0);

                // The same choice `can_attempt_withdrawal` gates the entry points on.
                let key_status = self.identity.withdrawal_key_status();
                if key_status != SigningKeyStatus::Usable {
                    let message = if key_status == SigningKeyStatus::HeldButUnusable {
                        "No key on this device can approve a withdrawal from this identity. Its \
                         keys are disabled, expired, or not available on this device. Load or \
                         import a key that can send funds from this identity, or load the wallet \
                         that holds one, then try again."
                    } else {
                        "This identity has no loaded key that can approve a withdrawal. Load or \
                         import a key that can send funds from this identity, or use a different \
                         identity."
                    };
                    ui.colored_label(egui::Color32::DARK_RED, message);
                    ui.add_space(10.0);

                    if self.identity.identity_type != IdentityType::User {
                        ui.label(
                            "An evonode can withdraw with the payout address private key or \
                             the owner key.",
                        );
                        ui.label(
                            "If the owner key is used you can only withdraw to the Dash Core \
                             payout address (where you get your Core rewards).",
                        );
                        ui.add_space(10.0);
                    }

                    let owner_key = self.identity.matching_key_now(KeyRequirements::new(
                        Purpose::OWNER,
                        &SecurityLevel::full_range(),
                        SigningScope::NonBatch,
                    ));
                    let transfer_key = self.identity.matching_key_now(KeyRequirements::new(
                        Purpose::TRANSFER,
                        &SecurityLevel::full_range(),
                        SigningScope::NonBatch,
                    ));

                    if let Some(owner_key) = owner_key {
                        if ui.button("Check Owner Key").clicked() {
                            inner_action |=
                                AppAction::AddScreen(Screen::KeyInfoScreen(KeyInfoScreen::new(
                                    self.identity.clone(),
                                    owner_key.clone(),
                                    None,
                                    &self.app_context,
                                )));
                        }
                        ui.add_space(5.0);
                    }

                    if let Some(transfer_key) = transfer_key {
                        let key_type_name = match self.identity.identity_type {
                            IdentityType::User => "Transfer",
                            IdentityType::Masternode => "Payout",
                            IdentityType::Evonode => "Payout",
                        };
                        if ui
                            .button(format!("Check {key_type_name} Address Key"))
                            .clicked()
                        {
                            inner_action |=
                                AppAction::AddScreen(Screen::KeyInfoScreen(KeyInfoScreen::new(
                                    self.identity.clone(),
                                    transfer_key.clone(),
                                    None,
                                    &self.app_context,
                                )));
                        }
                        ui.add_space(5.0);
                    }

                    if ui.button("Add key").clicked() {
                        inner_action |= AppAction::AddScreen(Screen::AddKeyScreen(AddKeyScreen::new(
                            self.identity.clone(),
                            &self.app_context,
                        )));
                    }
                } else {
                    if self.selected_key.is_none() {
                        return inner_action;
                    }

                    // Input the amount to withdraw
                    ui.heading("1. Amount to withdraw (Dash)");
                    ui.add_space(5.0);

                    // Show identity info
                    let identity_id_string =
                        self.identity.identity.id().to_string(Encoding::Base58);
                    let name = self.app_context.identity_display_label(&self.identity);
                    let identity_label = format!("From: {name} ({identity_id_string})");
                    ui.label(identity_label);

                    // Display available balance
                    let balance_dash = self.max_amount as f64 / 100_000_000_000.0;
                    ui.horizontal(|ui| {
                        ui.label("Available Balance:");
                        ui.label(RichText::new(format!("{balance_dash:.4} Dash")));
                    });
                    ui.add_space(5.0);

                    self.render_amount_input(ui);

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(10.0);

                    // Input the address to withdraw to
                    ui.heading("2. Dash address to withdraw to");
                    ui.add_space(5.0);
                    self.render_address_input(ui);

                    // Only show key selection in advanced mode
                    if self.show_advanced_options {
                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(10.0);

                        ui.heading("3. Select the key to sign with");
                        inner_action |= self.render_key_selection(ui);
                    }
                    if show_wallet_lock_gate(
                        ui,
                        &self.app_context,
                        self.selected_wallet.as_ref(),
                        &mut self.wallet_open_attempted,
                        &mut self.wallet_unlock_popup,
                    ) {
                        self.confirmation_dialog = None;
                        self.confirmed_withdrawal = None;
                        return inner_action;
                    }

                    ui.add_space(10.0);

                    // Fee estimation display
                    let fee_estimator = self.app_context.fee_estimator();
                    let estimated_fee = fee_estimator.estimate_credit_withdrawal();

                    let dark_mode = ui.style().visuals.dark_mode;
                    Frame::new()
                        .fill(DashColors::surface(dark_mode))
                        .inner_margin(Margin::symmetric(10, 8))
                        .corner_radius(5.0)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Estimated fee:")
                                        .color(DashColors::text_secondary(dark_mode))
                                        .size(14.0),
                                );
                                ui.label(
                                    RichText::new(format_credits_as_dash(estimated_fee))
                                        .color(DashColors::text_primary(dark_mode))
                                        .size(14.0),
                                );
                            });
                        });

                    ui.add_space(10.0);

                    // Withdraw button
                    let has_valid_amount = self.withdrawal_amount.is_some();
                    let has_address_error = self.withdrawal_address_error.is_some();
                    let has_enough_balance = self.max_amount > estimated_fee;
                    let ready = has_valid_amount && !has_address_error && has_enough_balance;

                    let hover_text = if !has_valid_amount {
                        "Please enter a valid amount to withdraw".to_string()
                    } else if has_address_error {
                        "Please enter a valid withdrawal address".to_string()
                    } else if !has_enough_balance {
                        format!(
                            "Insufficient balance for withdrawal fee (need at least {fee})",
                            fee = format_credits_as_dash(estimated_fee)
                        )
                    } else {
                        String::new()
                    };

                    if ComponentStyles::add_primary_button_enabled(ui, ready, "Withdraw")
                        .disabled_tooltip(&hover_text)
                        .clicked()
                        && self.confirmation_dialog.is_none()
                    {
                        // Create dialog directly in show_confirmation_popup with correct message
                        inner_action |= self.show_confirmation_popup(ui);
                    }

                    if self.confirmation_dialog.is_some() {
                        inner_action |= self.show_confirmation_popup(ui);
                    }

                    // Status display is handled by the global MessageBanner
                }

                inner_action
            })
            .inner
        });

        // Show wallet unlock popup if open
        if self.wallet_unlock_popup.is_open()
            && let Some(wallet) = &self.selected_wallet
        {
            let result = self
                .wallet_unlock_popup
                .show(ctx, wallet, &self.app_context);
            if result == WalletUnlockResult::Unlocked {
                // Wallet unlocked successfully
            }
        }

        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::test_support::{auth_key, identity_holding, test_app_context};

    #[test]
    fn locked_signing_wallet_discards_withdrawal_confirmation() {
        use crate::context::test_support::{identity_across_two_wallets_of, lock_with_password};
        let dir = tempfile::tempdir().unwrap();
        let context = test_app_context(dir.path());
        let (identity, _, wallet_b) =
            identity_across_two_wallets_of(Purpose::TRANSFER, SecurityLevel::CRITICAL);
        let mut screen = WithdrawalScreen::new(identity, &context);
        screen.confirmation_dialog = Some(ConfirmationDialog::new("Withdraw", "Withdraw 1?"));
        screen.selected_key = Some(screen.identity.identity.public_keys()[&2].clone());
        screen.selected_wallet = Some(wallet_b.clone());
        lock_with_password(&wallet_b);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_ui(|ui| {
                screen.ui(ui);
            });
        harness.run_steps(2);
        drop(harness);
        assert!(screen.confirmation_dialog.is_none());
    }

    #[test]
    fn withdrawal_confirmation_blocks_background_and_submits_displayed_amount() {
        use crate::context::test_support::identity_across_two_wallets_of;
        use egui_kittest::{Harness, kittest::Queryable};
        let dir = tempfile::tempdir().unwrap();
        let context = test_app_context(dir.path());
        let (identity, _, _) =
            identity_across_two_wallets_of(Purpose::TRANSFER, SecurityLevel::CRITICAL);
        let mut screen = WithdrawalScreen::new(identity, &context);
        screen.withdrawal_address = Address::p2pkh(
            &crate::test_support::keys::private_key(Network::Testnet).public_key(),
            Network::Testnet,
        )
        .to_string();
        let expected_address = screen.withdrawal_address.clone();
        screen.withdrawal_amount = Some(Amount::new(12345, 11));
        let mut harness = Harness::builder().build_ui_state(
            |ui, (screen, action): &mut (WithdrawalScreen, AppAction)| {
                let next = screen.show_confirmation_popup(ui);
                if !matches!(next, AppAction::None) {
                    *action = next;
                }
            },
            (screen, AppAction::None),
        );
        harness.run_steps(2);
        assert!(
            harness
                .state()
                .0
                .confirmation_dialog
                .as_ref()
                .unwrap()
                .is_input_blocking(),
            "withdrawal confirmation must block changes to the signing key behind it",
        );
        harness.state_mut().0.withdrawal_amount = Some(Amount::new(54321, 11));
        harness.state_mut().0.withdrawal_address.clear();
        harness.get_by_label("Confirm").click();
        harness.run_steps(2);
        let AppAction::BackendTask(BackendTask::IdentityTask(IdentityTask::WithdrawFromIdentity(
            _,
            address,
            credits,
            _,
        ))) = &harness.state().1
        else {
            panic!("withdrawal task");
        };
        assert_eq!(*credits, 12345);
        assert_eq!(address.as_ref().unwrap().to_string(), expected_address);
    }

    /// Regression: after a withdrawal key was added, a refresh reloaded the
    /// identity but kept no key selected, so the form stayed blank.
    #[test]
    fn a_refresh_picks_the_withdrawal_key_that_became_usable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let context = test_app_context(dir.path());
        let mut screen = WithdrawalScreen::new(
            identity_holding(&[auth_key(1, SecurityLevel::CRITICAL)]),
            &context,
        );
        assert!(screen.selected_key.is_none());
        screen.confirmation_dialog = Some(ConfirmationDialog::new("Withdraw", "Withdraw 1?"));
        let IdentityPublicKey::V0(mut transfer_key) = auth_key(2, SecurityLevel::CRITICAL) else {
            panic!("auth_key builds a version 0 key");
        };
        transfer_key.purpose = Purpose::TRANSFER;
        let seed_hash = crate::ui::tokens::tests::store_identity_with_wallet_key(
            &context,
            identity_holding(&[auth_key(1, SecurityLevel::CRITICAL), transfer_key.into()]),
            2,
        );

        screen.refresh();
        assert_eq!(screen.selected_key.as_ref().map(|key| key.id()), Some(2));
        let wallet = screen.selected_wallet.as_ref().expect("the key's wallet");
        assert_eq!(wallet.read().expect("wallet").seed_hash(), seed_hash);
        assert!(screen.confirmation_dialog.is_none());
    }
}
