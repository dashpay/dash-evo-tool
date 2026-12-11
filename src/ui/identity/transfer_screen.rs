use crate::app::AppAction;
use crate::backend_task::identity::IdentityTask;
use crate::backend_task::{BackendTask, BackendTaskSuccessResult, FeeResult};
use crate::context::AppContext;
use crate::model::amount::Amount;
use crate::model::fee_estimation::{format_credits_as_dash, max_spendable_credits};
use crate::model::identity_key_usability::{KeyRequirements, SigningScope};
use crate::model::qualified_identity::{QualifiedIdentity, SigningKeyStatus};
use crate::model::user_role::UserRole;
use crate::model::wallet::Wallet;
use crate::ui::components::amount_input::AmountInput;
use crate::ui::components::component_trait::{Component, ComponentResponse};
use crate::ui::components::confirmation_dialog::{ConfirmationDialog, ConfirmationStatus};
use crate::ui::components::identity_selector::IdentitySelector;
use crate::ui::components::left_panel::add_left_panel;
use crate::ui::components::styled::island_central_panel;
use crate::ui::components::styled::styled_text_edit_singleline;
use crate::ui::components::top_panel::add_top_panel;
use crate::ui::components::{BannerHandle, MessageBanner, OptionBannerExt, ResultBannerExt};
use crate::ui::identity::keys::key_info_screen::KeyInfoScreen;
use crate::ui::identity::keys::keys_screen::KeysScreen;
use crate::ui::{MessageType, Screen, ScreenLike};
use dash_sdk::dashcore_rpc::dashcore::Address;
use dash_sdk::dashcore_rpc::dashcore::address::NetworkUnchecked;
use dash_sdk::dpp::address_funds::PlatformAddress;
use dash_sdk::dpp::fee::Credits;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::identity::{Purpose, SecurityLevel};
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::platform::{Identifier, IdentityPublicKey};
use eframe::egui::{self, Frame, Margin, Ui};
use egui::{Color32, RichText};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use super::keys::add_key_screen::AddKeyScreen;
use super::{follow_signing_key_wallet, get_selected_wallet};
use crate::ui::components::wallet_unlock_popup::{
    WalletUnlockPopup, WalletUnlockResult, show_wallet_lock_gate,
};
use crate::ui::helpers::{TransactionType, add_key_chooser};
use crate::ui::theme::{ComponentStyles, DashColors, ResponseExt};

/// Transfer destination type
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransferDestinationType {
    #[default]
    Identity,
    PlatformAddress,
}

fn key_info_when_available<T>(has_keys: bool, key: Option<T>) -> Option<T> {
    has_keys.then_some(key).flatten()
}

#[derive(PartialEq)]
pub enum TransferCreditsStatus {
    NotStarted,
    WaitingForResult,
    Error,
    Complete,
}

pub struct TransferScreen {
    pub identity: QualifiedIdentity,
    selected_key: Option<IdentityPublicKey>,
    known_identities: Vec<QualifiedIdentity>,
    receiver_identity_id: String,
    amount: Option<Amount>,
    amount_input: Option<AmountInput>,
    transfer_credits_status: TransferCreditsStatus,
    max_amount: u64,
    pub app_context: Arc<AppContext>,
    confirmation_popup: bool,
    confirmation_dialog: Option<ConfirmationDialog>,
    selected_wallet: Option<Arc<RwLock<Wallet>>>,
    wallet_unlock_popup: WalletUnlockPopup,
    wallet_open_attempted: bool,
    // Platform address transfer fields
    destination_type: TransferDestinationType,
    platform_address_input: String,
    show_advanced_options: bool,
    // Fee result from completed operation
    completed_fee_result: Option<FeeResult>,
    refresh_banner: Option<BannerHandle>,
}

impl TransferScreen {
    pub fn new(identity: QualifiedIdentity, app_context: &Arc<AppContext>) -> Self {
        let known_identities = app_context
            .load_local_qualified_identities()
            .or_show_error(app_context.egui_ctx())
            .unwrap_or_default();

        let max_amount = identity.identity.balance();
        let identity_clone = identity.clone();
        let selected_key = identity_clone.transfer_signing_key();
        let selected_wallet = selected_key
            .map_or(Ok(None), |key| {
                get_selected_wallet(&identity, None, Some(key))
            })
            .unwrap_or_else(|e| {
                MessageBanner::set_global(app_context.egui_ctx(), &e, MessageType::Error)
                    .disable_auto_dismiss();
                None
            });
        Self {
            identity,
            selected_key: selected_key.cloned(),
            known_identities,
            receiver_identity_id: String::new(),
            amount: Some(Amount::new_dash(0.0)),
            amount_input: None,
            transfer_credits_status: TransferCreditsStatus::NotStarted,
            max_amount,
            app_context: app_context.clone(),
            confirmation_popup: false,
            confirmation_dialog: None,
            selected_wallet,
            wallet_unlock_popup: WalletUnlockPopup::new(),
            wallet_open_attempted: false,
            destination_type: TransferDestinationType::Identity,
            platform_address_input: String::new(),
            show_advanced_options: false,
            completed_fee_result: None,
            refresh_banner: None,
        }
    }

    pub(crate) fn invalidate_address_input(&mut self) {
        self.platform_address_input.clear();
    }

    fn render_key_selection(&mut self, ui: &mut Ui) -> AppAction {
        let action = add_key_chooser(
            ui,
            &self.app_context,
            &self.identity,
            &mut self.selected_key,
            TransactionType::Transfer,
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
        // Show available balance
        let balance_in_dash = self.max_amount as f64 / 100_000_000_000.0;
        ui.label(format!("Available balance: {balance_in_dash:.8} DASH"));
        ui.add_space(5.0);

        let fee_estimator = self.app_context.fee_estimator();
        let estimated_fee = match self.destination_type {
            TransferDestinationType::Identity => fee_estimator.estimate_credit_transfer(),
            TransferDestinationType::PlatformAddress => {
                fee_estimator.estimate_credit_transfer_to_addresses(1)
            }
        };
        let max_amount_credits = max_spendable_credits(self.max_amount, estimated_fee);

        let amount_input = self.amount_input.get_or_insert_with(|| {
            AmountInput::new(Amount::new_dash(0.0))
                .with_label("Amount:")
                .with_max_button(true)
                .with_max_amount(Some(max_amount_credits))
        });

        // Check if input should be disabled when operation is in progress
        let enabled = match self.transfer_credits_status {
            TransferCreditsStatus::WaitingForResult | TransferCreditsStatus::Complete => false,
            TransferCreditsStatus::NotStarted | TransferCreditsStatus::Error => {
                amount_input.set_max_amount(Some(max_amount_credits));
                true
            }
        };

        let response = ui.add_enabled_ui(enabled, |ui| amount_input.show(ui)).inner;

        response.inner.update(&mut self.amount);
        // errors are handled inside AmountInput
    }

    fn render_to_identity_input(&mut self, ui: &mut Ui) {
        ui.add(
            IdentitySelector::new(
                "transfer_recipient_selector",
                &mut self.receiver_identity_id,
                &self.known_identities,
            )
            .with_context(&self.app_context)
            .width(300.0)
            .label("Receiver Identity ID:")
            .exclude(&[self.identity.identity.id()]),
        );
    }

    fn render_destination_type_selector(&mut self, ui: &mut Ui) {
        let dark_mode = ui.style().visuals.dark_mode;

        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.add_space(5.0);
                ui.label("Transfer to:");
            });
            ui.add_space(10.0);

            // Identity button
            let identity_selected = self.destination_type == TransferDestinationType::Identity;
            let identity_response = if identity_selected {
                ComponentStyles::add_primary_button(ui, "Identity")
            } else {
                ComponentStyles::add_secondary_button(ui, "Identity", dark_mode)
            };
            if identity_response.clicked() {
                self.destination_type = TransferDestinationType::Identity;
            }

            ui.add_space(5.0);

            // Platform Address button
            let platform_selected =
                self.destination_type == TransferDestinationType::PlatformAddress;
            let platform_response = if platform_selected {
                ComponentStyles::add_primary_button(ui, "Platform Address")
            } else {
                ComponentStyles::add_secondary_button(ui, "Platform Address", dark_mode)
            };
            if platform_response.clicked() {
                self.destination_type = TransferDestinationType::PlatformAddress;
            }
        });
    }

    fn render_platform_address_input(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let label = ui.label("Platform Address:");
            ui.add_space(5.0);
            ui.add(
                styled_text_edit_singleline(&mut self.platform_address_input)
                    .hint_text(
                        if self.app_context.network
                            == dash_sdk::dashcore_rpc::dashcore::Network::Mainnet
                        {
                            "Enter Platform address (dash1...)"
                        } else {
                            "Enter Platform address (tdash1...)"
                        },
                    )
                    .desired_width(400.0),
            )
            .labelled_by(label.id);
        });
    }

    /// Validate and parse the Platform address
    fn validate_platform_address(&self) -> Result<PlatformAddress, String> {
        if self.platform_address_input.is_empty() {
            return Err("Platform address is required".to_string());
        }

        let input = self.platform_address_input.trim();

        // Try to parse as Bech32m Platform address first (dash1.../tdash1... per DIP-18)
        if crate::ui::helpers::is_platform_address_string(input) {
            let addr = PlatformAddress::from_bech32m_string(input)
                .map_err(|error| format!("Invalid Bech32m address: {error}"))?;
            return Ok(addr);
        }

        // Fall back to base58 parsing for backwards compatibility
        let unchecked_addr: Address<NetworkUnchecked> = input
            .parse()
            .map_err(|error| format!("Invalid address format: {error}"))?;

        // Platform addresses use the same version byte (0x5a / prefix 'd') for
        // testnet, devnet, and regtest per DIP-18. We use assume_checked() here
        // because require_network() would fail on regtest (address parses as testnet).
        let address = unchecked_addr.assume_checked();

        PlatformAddress::try_from(address)
            .map_err(|error| format!("Invalid Platform address: {error}"))
    }

    /// Handle the confirmation action for Platform address transfer
    fn confirmation_ok_platform_address(&mut self) -> AppAction {
        self.confirmation_popup = false;
        self.confirmation_dialog = None;

        // Validate Platform address
        let platform_address = match self.validate_platform_address() {
            Ok(addr) => addr,
            Err(details) => {
                self.transfer_credits_status = TransferCreditsStatus::Error;
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "The Platform address is not valid. Check the address and try again.",
                    MessageType::Error,
                )
                .with_details(details);
                return AppAction::None;
            }
        };

        // Validate selected key
        let selected_key = match self.selected_key.as_ref() {
            Some(key) => key,
            None => {
                self.set_error_state("No selected key".to_string());
                return AppAction::None;
            }
        };

        // Get the amount
        let credits = self.amount.as_ref().map(|v| v.value()).unwrap_or_default() as u128;
        if credits == 0 {
            self.transfer_credits_status = TransferCreditsStatus::Error;
            MessageBanner::set_global(
                self.app_context.egui_ctx(),
                "Amount must be greater than 0",
                MessageType::Error,
            );
            return AppAction::None;
        }

        // Validate amount against estimated fees
        let estimated_fee = self
            .app_context
            .fee_estimator()
            .estimate_credit_transfer_to_addresses(1);
        let max_transferable =
            (self.identity.identity.balance() as u128).saturating_sub(estimated_fee as u128);
        if credits > max_transferable {
            self.set_error_state(format!(
                "Amount plus estimated fee exceeds available balance (max transferable: {max_amount})",
                max_amount = format_credits_as_dash(max_transferable as u64)
            ));
            return AppAction::None;
        }

        // Set waiting state
        self.transfer_credits_status = TransferCreditsStatus::WaitingForResult;
        let handle = MessageBanner::set_global(
            self.app_context.egui_ctx(),
            "Transferring credits...",
            MessageType::Info,
        );
        handle.with_elapsed();
        self.refresh_banner = Some(handle);

        // Build outputs
        let mut outputs: BTreeMap<PlatformAddress, Credits> = BTreeMap::new();
        outputs.insert(platform_address, credits as Credits);

        AppAction::BackendTask(BackendTask::IdentityTask(
            IdentityTask::TransferToAddresses {
                identity: self.identity.clone(),
                outputs,
                key_id: Some(selected_key.id()),
            },
        ))
    }

    /// Handle the confirmation action when user clicks OK
    fn confirmation_ok(&mut self) -> AppAction {
        self.confirmation_popup = false;
        self.confirmation_dialog = None; // Reset the dialog for next use

        // Validate identifier
        let identifier = match self.validate_receiver_identifier() {
            Ok(id) => id,
            Err(error) => {
                self.set_error_state(error);
                return AppAction::None;
            }
        };

        // Validate selected key
        let selected_key = match self.selected_key.as_ref() {
            Some(key) => key,
            None => {
                self.set_error_state("No selected key".to_string());
                return AppAction::None;
            }
        };

        // Use the amount directly since it's already an Amount struct
        let credits = self.amount.as_ref().map(|v| v.value()).unwrap_or_default() as u128;
        if credits == 0 {
            self.transfer_credits_status = TransferCreditsStatus::Error;
            MessageBanner::set_global(
                self.app_context.egui_ctx(),
                "Amount must be greater than 0",
                MessageType::Error,
            );
            self.confirmation_popup = false;
            return AppAction::None;
        }

        // Validate amount against estimated fees
        let estimated_fee = self.app_context.fee_estimator().estimate_credit_transfer();
        let max_transferable =
            (self.identity.identity.balance() as u128).saturating_sub(estimated_fee as u128);
        if credits > max_transferable {
            self.set_error_state(format!(
                "Amount plus estimated fee exceeds available balance (max transferable: {max_amount})",
                max_amount = format_credits_as_dash(max_transferable as u64)
            ));
            self.confirmation_popup = false;
            return AppAction::None;
        }

        // Set waiting state and create backend task
        self.transfer_credits_status = TransferCreditsStatus::WaitingForResult;
        let handle = MessageBanner::set_global(
            self.app_context.egui_ctx(),
            "Transferring credits...",
            MessageType::Info,
        );
        handle.with_elapsed();
        self.refresh_banner = Some(handle);

        AppAction::BackendTask(BackendTask::IdentityTask(IdentityTask::Transfer(
            self.identity.clone(),
            identifier,
            credits as Credits,
            Some(selected_key.id()),
        )))
    }

    /// Handle the cancel action when user clicks Cancel or closes dialog
    fn confirmation_cancel(&mut self) -> AppAction {
        self.confirmation_popup = false;
        self.confirmation_dialog = None; // Reset the dialog for next use
        AppAction::None
    }

    /// Validate the receiver identity identifier
    fn validate_receiver_identifier(&self) -> Result<Identifier, String> {
        if self.receiver_identity_id.is_empty() {
            return Err("Invalid identifier".to_string());
        }

        Identifier::from_string_try_encodings(
            &self.receiver_identity_id,
            &[Encoding::Base58, Encoding::Hex],
        )
        .map_err(|_| "Invalid identifier".to_string())
    }

    /// Set error state with the given message
    fn set_error_state(&mut self, error: String) {
        self.transfer_credits_status = TransferCreditsStatus::Error;
        MessageBanner::set_global(self.app_context.egui_ctx(), &error, MessageType::Error);
    }

    fn show_confirmation_popup(&mut self, ui: &mut Ui) -> AppAction {
        // Prepare values before borrowing
        let Some(amount) = &self.amount else {
            self.set_error_state("Incorrect or empty amount".to_string());
            return AppAction::None;
        };

        let receiver_id = self.receiver_identity_id.clone();

        let msg = format!("Are you sure you want to transfer {amount} to {receiver_id}?");

        // Lazy initialization of the confirmation dialog
        let confirmation_dialog = self.confirmation_dialog.get_or_insert_with(|| {
            ConfirmationDialog::new("Confirm Transfer", msg)
                .confirm_text(Some("Confirm"))
                .cancel_text(Some("Cancel"))
        });

        let response = confirmation_dialog.show(ui);

        // Handle the response using the Component pattern
        match response.inner.dialog_response {
            Some(ConfirmationStatus::Confirmed) => self.confirmation_ok(),
            Some(ConfirmationStatus::Canceled) => self.confirmation_cancel(),
            None => AppAction::None,
        }
    }

    fn show_platform_address_confirmation_popup(&mut self, ui: &mut Ui) -> AppAction {
        // Prepare values before borrowing
        let Some(amount) = &self.amount else {
            self.set_error_state("Incorrect or empty amount".to_string());
            return AppAction::None;
        };

        let platform_address = self.platform_address_input.clone();

        let msg = format!(
            "Are you sure you want to transfer {amount} to Platform address {platform_address}?"
        );

        // Lazy initialization of the confirmation dialog
        let confirmation_dialog = self.confirmation_dialog.get_or_insert_with(|| {
            ConfirmationDialog::new("Confirm Transfer to Platform Address", msg)
                .confirm_text(Some("Confirm"))
                .cancel_text(Some("Cancel"))
        });

        let response = confirmation_dialog.show(ui);

        // Handle the response using the Component pattern
        match response.inner.dialog_response {
            Some(ConfirmationStatus::Confirmed) => self.confirmation_ok_platform_address(),
            Some(ConfirmationStatus::Canceled) => self.confirmation_cancel(),
            None => AppAction::None,
        }
    }

    pub fn show_success(&self, ui: &mut Ui) -> AppAction {
        crate::ui::helpers::show_success_screen_with_info(
            ui,
            "Transfer Successful!".to_string(),
            vec![(
                "Back to Identities".to_string(),
                AppAction::PopScreenAndRefresh,
            )],
            None,
        )
    }
}

impl ScreenLike for TransferScreen {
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
            self.transfer_credits_status = TransferCreditsStatus::Error;
        }
    }

    fn display_task_result(&mut self, backend_task_success_result: BackendTaskSuccessResult) {
        if let BackendTaskSuccessResult::TransferredCredits(fee_result) =
            backend_task_success_result
        {
            self.refresh_banner.take_and_clear();
            self.completed_fee_result = Some(fee_result);
            self.transfer_credits_status = TransferCreditsStatus::Complete;
        }
    }

    fn refresh(&mut self) {
        // Refresh the identity because there might be new keys
        let identities = self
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
            });
        if let Some(refreshed) = identities
            .iter()
            .find(|identity| identity.identity.id() == self.identity.identity.id())
        {
            self.identity = refreshed.clone();
            self.max_amount = self.identity.identity.balance();
        }
        self.known_identities = identities;
        let key_changed = super::reselect_unusable_key(
            &self.identity,
            &mut self.selected_key,
            self.identity.transfer_signing_key(),
        );
        let wallet_changed = super::sync_signing_wallet(
            Some(&self.identity),
            self.selected_key.as_ref(),
            &mut self.selected_wallet,
            &mut self.wallet_open_attempted,
        );
        if key_changed || wallet_changed {
            self.confirmation_popup = false;
            self.confirmation_dialog = None;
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
                ("Transfer", AppAction::None),
            ],
            vec![],
        );

        action |= add_left_panel(
            ui,
            &self.app_context,
            crate::ui::RootScreenType::RootScreenIdentityHub,
        );

        action |= island_central_panel(ui, |ui| {
            // A tall form scrolls so the Transfer action stays reachable.
            egui::ScrollArea::vertical().show(ui, |ui| {
                let mut inner_action = AppAction::None;

                // Show the success screen if the transfer was successful
                if self.transfer_credits_status == TransferCreditsStatus::Complete {
                    inner_action |= self.show_success(ui);
                    return inner_action;
                }

                // Outside developer mode the form opens exactly when the key its
                // constructor pre-selects can sign, as the backend's own choice.
                let key_status = if self.app_context.user_role().at_least(UserRole::Developer) {
                    if self.identity.identity.public_keys().is_empty() {
                        SigningKeyStatus::NoneHeld
                    } else {
                        SigningKeyStatus::Usable
                    }
                } else {
                    self.identity.transfer_key_status()
                };
                let has_keys = key_status == SigningKeyStatus::Usable;

                let key_for_info = key_info_when_available(
                    has_keys,
                    self.identity.matching_key_now(KeyRequirements::new(
                        Purpose::TRANSFER,
                        &SecurityLevel::full_range(),
                        SigningScope::NonBatch,
                    )),
                );

                if !has_keys {
                    let message = if key_status == SigningKeyStatus::HeldButUnusable {
                        "No transfer key on this device can sign a transfer from this identity. \
                         Its transfer keys are disabled, expired, or not available on this device. \
                         Add a new key, or load the wallet that holds one, then try again."
                            .to_string()
                    } else {
                        format!(
                            "You do not have any transfer keys loaded for this \
                             {identity_type} identity.",
                            identity_type = self.identity.identity_type
                        )
                    };
                    ui.colored_label(egui::Color32::DARK_RED, message);
                    ui.add_space(10.0);

                    ui.horizontal(|ui| {
                        if ui.button("Add key").clicked() {
                            inner_action |= AppAction::AddScreen(Screen::AddKeyScreen(
                                AddKeyScreen::new(self.identity.clone(), &self.app_context),
                            ));
                        }
                        // Entering a key by hand is not the only remedy: a key this
                        // identity left behind in the previous version's data can be
                        // brought across from the keys list. The gate above is
                        // untouched — it still correctly says this identity cannot
                        // send; the branch just stops being a dead end.
                        if ui
                            .button("Manage keys")
                            .clickable_tooltip("See every key of this identity and what it is for.")
                            .clicked()
                        {
                            inner_action |= AppAction::AddScreen(Screen::KeysScreen(KeysScreen::new(
                                self.identity.clone(),
                                &self.app_context,
                            )));
                        }
                    });
                } else {
                    if let Some(key) = key_for_info {
                        if ui.button("Manage Transfer Key").clicked() {
                            inner_action |=
                                AppAction::AddScreen(Screen::KeyInfoScreen(KeyInfoScreen::new(
                                    self.identity.clone(),
                                    key.clone(),
                                    None,
                                    &self.app_context,
                                )));
                        }
                        ui.add_space(5.0);
                    }

                    // Heading with checkbox on the same line
                    ui.horizontal(|ui| {
                        ui.heading("Transfer Funds");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.checkbox(&mut self.show_advanced_options, "Show Advanced Options");
                        });
                    });
                    ui.add_space(10.0);

                    // Input the amount to transfer
                    ui.heading("1. Input the amount to transfer");
                    ui.add_space(5.0);

                    // Show identity info
                    let identity_id_string =
                        self.identity.identity.id().to_string(Encoding::Base58);
                    let name = self.app_context.identity_display_label(&self.identity);
                    let identity_label = format!("From: {name} ({identity_id_string})");
                    ui.label(identity_label);
                    ui.add_space(5.0);

                    self.render_amount_input(ui);

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(10.0);

                    // Destination type selector
                    ui.heading("2. Select transfer destination type");
                    ui.add_space(5.0);
                    self.render_destination_type_selector(ui);

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(10.0);

                    // Input the destination based on type
                    match self.destination_type {
                        TransferDestinationType::Identity => {
                            ui.heading("3. ID of the identity to transfer to");
                            ui.add_space(5.0);
                            self.render_to_identity_input(ui);
                        }
                        TransferDestinationType::PlatformAddress => {
                            ui.heading("3. Platform address to transfer to");
                            ui.add_space(5.0);
                            self.render_platform_address_input(ui);
                        }
                    }

                    // Select the key to sign with (only in advanced mode)
                    if self.show_advanced_options {
                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(10.0);

                        ui.heading("4. Select the key to sign the transaction with");
                        ui.add_space(10.0);
                        inner_action |= self.render_key_selection(ui);
                    }
                    if show_wallet_lock_gate(
                        ui,
                        &self.app_context,
                        self.selected_wallet.as_ref(),
                        &mut self.wallet_open_attempted,
                        &mut self.wallet_unlock_popup,
                    ) {
                        return inner_action;
                    }

                    ui.add_space(10.0);

                    // Fee estimation
                    let fee_estimator = self.app_context.fee_estimator();
                    let estimated_fee = match self.destination_type {
                        TransferDestinationType::Identity => {
                            fee_estimator.estimate_credit_transfer()
                        }
                        TransferDestinationType::PlatformAddress => {
                            // Platform address transfer has output cost
                            fee_estimator.estimate_credit_transfer_to_addresses(1)
                        }
                    };

                    // Display estimated fee
                    let dark_mode = ui.style().visuals.dark_mode;
                    Frame::group(ui.style())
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

                    // Transfer button - check readiness based on destination type
                    let has_enough_balance = self.identity.identity.balance() > estimated_fee;

                    let ready = self.amount.is_some()
                        && self.selected_key.is_some()
                        && has_enough_balance
                        && !matches!(
                            self.transfer_credits_status,
                            TransferCreditsStatus::WaitingForResult,
                        )
                        && match self.destination_type {
                            TransferDestinationType::Identity => {
                                !self.receiver_identity_id.is_empty()
                            }
                            TransferDestinationType::PlatformAddress => {
                                !self.platform_address_input.is_empty()
                            }
                        };
                    let mut new_style = (**ui.style()).clone();
                    new_style.spacing.button_padding = egui::vec2(10.0, 5.0);
                    ui.set_style(new_style);
                    let button = egui::Button::new(RichText::new("Transfer").color(Color32::WHITE))
                        .fill(DashColors::DASH_BLUE)
                        .frame(true)
                        .corner_radius(3.0);

                    let hover_text = if !has_enough_balance {
                        format!(
                            "Insufficient balance for transfer fee (need at least {fee})",
                            fee = format_credits_as_dash(estimated_fee)
                        )
                    } else if ready {
                        "Transfer credits to another identity or Platform address".to_string()
                    } else {
                        "Please ensure all fields are filled correctly".to_string()
                    };

                    if ui
                        .add_enabled(ready, button)
                        .clickable_tooltip(&hover_text)
                        .disabled_tooltip(&hover_text)
                        .clicked()
                    {
                        self.confirmation_popup = true;
                    }

                    if self.confirmation_popup {
                        inner_action |= match self.destination_type {
                            TransferDestinationType::Identity => self.show_confirmation_popup(ui),
                            TransferDestinationType::PlatformAddress => {
                                self.show_platform_address_confirmation_popup(ui)
                            }
                        };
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
    use crate::ui::helpers::format_key_label;
    use egui_kittest::kittest::Queryable;

    /// An unbound, unlimited CRITICAL `TRANSFER` key `id`.
    fn transfer_key(id: u32) -> IdentityPublicKey {
        let IdentityPublicKey::V0(mut key) = auth_key(id, SecurityLevel::CRITICAL) else {
            panic!("auth_key builds a version 0 key");
        };
        key.purpose = Purpose::TRANSFER;
        key.into()
    }

    /// Regression: picking a transfer key by hand left the signing wallet as
    /// it was, so the unlock prompt did not follow the chosen key.
    #[test]
    fn picking_a_transfer_key_by_hand_follows_its_wallet() {
        let dir = tempfile::tempdir().expect("tempdir");
        let context = test_app_context(dir.path());
        let (first, second) = (transfer_key(1), transfer_key(2));
        let mut identity = identity_holding(&[first.clone(), second.clone()]);
        let wallet = crate::model::wallet::test_support::open_wallet_on(
            crate::test_support::keys::labelled_seed("manual_transfer_key_wallet", 0),
        );
        let seed_hash = wallet.seed_hash();
        crate::context::test_support::hold_as_wallet_reference(&mut identity, 2, seed_hash);
        identity
            .associated_wallets
            .insert(seed_hash, Arc::new(RwLock::new(wallet)));
        let mut screen = TransferScreen::new(identity, &context);
        assert_eq!(screen.selected_key.as_ref().map(|key| key.id()), Some(1));
        assert!(screen.selected_wallet.is_none());
        screen.show_advanced_options = true;

        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1280.0, 1600.0))
            .build_ui_state(
                |ui, screen: &mut TransferScreen| {
                    screen.ui(ui);
                },
                screen,
            );
        harness.run();
        harness.get_by_value(&format_key_label(&first)).click();
        harness.run();
        harness.get_by_label(&format_key_label(&second)).click();
        harness.run();

        let screen = harness.state();
        assert_eq!(screen.selected_key.as_ref().map(|key| key.id()), Some(2));
        let wallet = screen
            .selected_wallet
            .as_ref()
            .expect("the chosen key's wallet");
        assert_eq!(wallet.read().expect("wallet").seed_hash(), seed_hash);
    }

    /// Regression: after a transfer key was added, a refresh reloaded the
    /// identity but kept no key selected, so Transfer stayed disabled.
    #[test]
    fn a_refresh_picks_the_transfer_key_that_became_usable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let context = test_app_context(dir.path());
        let mut screen = TransferScreen::new(
            identity_holding(&[auth_key(1, SecurityLevel::CRITICAL)]),
            &context,
        );
        assert!(screen.selected_key.is_none());
        screen.confirmation_dialog = Some(ConfirmationDialog::new("Transfer", "Transfer 1?"));
        let seed_hash = crate::ui::tokens::tests::store_identity_with_wallet_key(
            &context,
            identity_holding(&[auth_key(1, SecurityLevel::CRITICAL), transfer_key(2)]),
            2,
        );

        screen.refresh();
        assert_eq!(screen.selected_key.as_ref().map(|key| key.id()), Some(2));
        let wallet = screen.selected_wallet.as_ref().expect("the key's wallet");
        assert_eq!(wallet.read().expect("wallet").seed_hash(), seed_hash);
        assert!(screen.confirmation_dialog.is_none());
    }

    /// Regression: the lock notice returned before the key chooser, so with
    /// the default key's wallet locked the user could not pick a key held in
    /// another wallet without first unlocking the unrelated one.
    #[test]
    fn a_locked_default_wallet_leaves_the_key_choice_open() {
        use crate::context::test_support::{
            identity_across_two_wallets_of, lock_with_password, test_app_context,
        };
        use crate::ui::ScreenLike;
        use dash_sdk::dpp::identity::{Purpose, SecurityLevel};
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;

        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(dir.path());
        let (identity, wallet_a, _wallet_b) =
            identity_across_two_wallets_of(Purpose::TRANSFER, SecurityLevel::CRITICAL);
        lock_with_password(&wallet_a);
        let mut screen = super::TransferScreen::new(identity, &ctx);

        let mut harness = Harness::builder()
            .with_size(egui::vec2(1280.0, 1400.0))
            .build_ui(|ui| {
                screen.ui(ui);
            });
        harness.run_steps(3);
        assert!(
            harness
                .query_by_label_contains("Wallet is locked")
                .is_some()
        );
        harness.get_by_label("Show Advanced Options").click();
        harness.run_steps(3);
        assert!(
            harness
                .query_by_label_contains("Select the key to sign")
                .is_some()
        );
    }

    #[test]
    fn key_info_is_offered_only_when_a_key_exists() {
        assert_eq!(key_info_when_available(true, Some("key")), Some("key"));
        assert_eq!(key_info_when_available(false, Some("key")), None);
        assert_eq!(key_info_when_available::<&str>(true, None), None);
    }
}
