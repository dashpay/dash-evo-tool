use crate::app::AppAction;
use crate::backend_task::BackendTask;
use crate::backend_task::CacheUpdate;
use crate::backend_task::FeeResult;
use crate::backend_task::contract::ContractTask;
use crate::backend_task::error::TaskError;
use crate::context::AppContext;
use crate::model::fee_estimation::format_credits_as_dash;
use crate::model::identity_key_usability::KeyRequirements;
use crate::model::qualified_identity::QualifiedIdentity;
use crate::model::wallet::Wallet;
use crate::ui::components::identity_selector::IdentitySelector;
use crate::ui::components::left_panel::add_left_panel;
use crate::ui::components::styled::island_central_panel;
use crate::ui::components::top_panel::add_top_panel;
use crate::ui::components::wallet_unlock_popup::{
    WalletUnlockPopup, WalletUnlockResult, try_open_wallet_no_password, wallet_needs_unlock,
};
use crate::ui::components::{BannerHandle, MessageBanner, OptionBannerExt, ResultBannerExt};
use crate::ui::helpers::{TransactionType, add_key_chooser};
use crate::ui::identity::wallet_for_signing_key;
use crate::ui::theme::{ComponentStyles, DashColors};
use crate::ui::{BackendTaskSuccessResult, MessageType, ScreenLike};
use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Setters;
use dash_sdk::dpp::data_contract::conversion::json::DataContractJsonConversionMethodsV0;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::{Purpose, SecurityLevel};
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::platform::{DataContract, IdentityPublicKey};
use eframe::egui::{self, Color32, Frame, Margin, TextEdit};
use egui::{RichText, ScrollArea, Ui};
use std::sync::{Arc, RwLock};

#[derive(PartialEq)]
enum BroadcastStatus {
    Idle,
    ParsingError(String),
    ValidContract(Box<DataContract>),
    Broadcasting,
    ProofError,
    BroadcastError(String),
    /// The registration was refused before it ran, an earlier contract was
    /// registered instead, or the network has not confirmed it; the message
    /// says what to do, and nothing is offered to send until it is dismissed.
    NotRegistered(String),
    /// The registration was refused before it ran; the contract can be sent
    /// again.
    Refused(String, Box<DataContract>),
    Done,
}

pub struct RegisterDataContractScreen {
    pub app_context: Arc<AppContext>,
    contract_json_input: String,
    contract_alias_input: String,
    broadcast_status: BroadcastStatus,

    pub qualified_identities: Vec<QualifiedIdentity>,
    pub selected_qualified_identity: Option<QualifiedIdentity>,
    selected_identity_string: String,
    pub selected_key: Option<IdentityPublicKey>,
    show_advanced_options: bool,

    pub selected_wallet: Option<Arc<RwLock<Wallet>>>,
    wallet_open_attempted: bool,
    wallet_unlock_popup: WalletUnlockPopup,
    completed_fee_result: Option<FeeResult>,
    refresh_banner: Option<BannerHandle>,
}

impl RegisterDataContractScreen {
    pub fn new(app_context: &Arc<AppContext>) -> Self {
        let qualified_identities: Vec<QualifiedIdentity> =
            app_context.load_local_user_identities().unwrap_or_default();

        // Seed from the app-scoped selected identity (W2 SYNC); fall back to first.
        let selected_qualified_identity = app_context
            .selected_identity_id()
            .and_then(|id| {
                qualified_identities
                    .iter()
                    .find(|qi| qi.identity.id() == id)
                    .cloned()
            })
            .or_else(|| qualified_identities.first().cloned());

        // Auto-select a suitable key for contract registration
        let selected_key = selected_qualified_identity.as_ref().and_then(|identity| {
            identity
                .signing_key_now(KeyRequirements::new(
                    Purpose::AUTHENTICATION,
                    &[SecurityLevel::HIGH, SecurityLevel::CRITICAL],
                    app_context.contract_signing_scope(),
                ))
                .cloned()
        });

        let selected_wallet = selected_qualified_identity
            .as_ref()
            .and_then(|identity| wallet_for_signing_key(identity, selected_key.as_ref()));

        let selected_identity_string = selected_qualified_identity
            .as_ref()
            .map(|qi| qi.identity.id().to_string(Encoding::Base58))
            .unwrap_or_default();

        Self {
            app_context: app_context.clone(),
            contract_json_input: String::new(),
            contract_alias_input: String::new(),
            broadcast_status: BroadcastStatus::Idle,

            qualified_identities,
            selected_qualified_identity,
            selected_identity_string,
            selected_key,
            show_advanced_options: false,

            selected_wallet,
            wallet_open_attempted: false,
            wallet_unlock_popup: WalletUnlockPopup::new(),
            completed_fee_result: None,
            refresh_banner: None,
        }
    }

    fn parse_contract(&mut self) {
        // Clear any previous parse/broadcast states
        self.broadcast_status = BroadcastStatus::Idle;

        if self.contract_json_input.trim().is_empty() {
            // No input yet
            return;
        }

        // Try to parse the user’s JSON -> serde_json::Value
        let json_result: Result<serde_json::Value, serde_json::Error> =
            serde_json::from_str(&self.contract_json_input);

        match json_result {
            Ok(json_val) => {
                let platform_version = self.app_context.platform_version();
                match DataContract::from_json(json_val, true, platform_version) {
                    Ok(mut contract) => {
                        // ------------------------------------------
                        // 1) Overwrite the contract’s ownerId
                        // ------------------------------------------
                        if let Some(qualified_identity) = &self.selected_qualified_identity {
                            let new_owner_id = qualified_identity.identity.id();
                            contract.set_owner_id(new_owner_id);
                        }

                        // Mark it as a valid contract in our screen state
                        self.broadcast_status = BroadcastStatus::ValidContract(Box::new(contract));
                    }
                    Err(e) => {
                        self.broadcast_status =
                            BroadcastStatus::ParsingError(format!("DataContract parse error: {e}"));
                    }
                }
            }
            Err(e) => {
                self.broadcast_status = BroadcastStatus::ParsingError(format!("Invalid JSON: {e}"));
            }
        }
    }

    fn ui_input_field(&mut self, ui: &mut egui::Ui, label_id: egui::Id) {
        let dark_mode = ui.style().visuals.dark_mode;
        let response = ui
            .add(
                TextEdit::multiline(&mut self.contract_json_input)
                    .desired_rows(12)
                    .desired_width(ui.available_width())
                    .text_color(DashColors::text_primary(dark_mode))
                    .background_color(DashColors::input_background(dark_mode))
                    .code_editor(),
            )
            .labelled_by(label_id);
        if response.changed() {
            self.parse_contract();
        }
    }

    /// The contract the Register button would send now, if any.
    #[cfg(test)]
    fn registrable_contract(&self) -> Option<&DataContract> {
        match &self.broadcast_status {
            BroadcastStatus::ValidContract(contract) | BroadcastStatus::Refused(_, contract) => {
                Some(contract)
            }
            _ => None,
        }
    }

    /// The text of the error bubble for the current status, if any.
    fn error_bubble_text(&self) -> Option<String> {
        match &self.broadcast_status {
            BroadcastStatus::ParsingError(err) => Some(format!("Parsing error: {err}")),
            BroadcastStatus::BroadcastError(msg) => Some(format!("Broadcast error: {msg}")),
            BroadcastStatus::NotRegistered(msg) | BroadcastStatus::Refused(msg, _) => {
                Some(msg.clone())
            }
            _ => None,
        }
    }

    /// Dismisses the error bubble. A refusal leaves its contract ready to
    /// send again; a registration to check leaves the form as its fields
    /// parse now; any other error leaves the form idle.
    fn dismiss_error(&mut self) {
        match std::mem::replace(&mut self.broadcast_status, BroadcastStatus::Idle) {
            BroadcastStatus::Refused(_, contract) => {
                self.broadcast_status = BroadcastStatus::ValidContract(contract);
            }
            BroadcastStatus::NotRegistered(_) => self.parse_contract(),
            _ => {}
        }
    }

    /// Renders an error message at the top of the screen with a styled bubble
    fn render_error_bubble(&mut self, ui: &mut egui::Ui) {
        if let Some(msg) = self.error_bubble_text() {
            let dark_mode = ui.style().visuals.dark_mode;
            let error_color = DashColors::error_color(dark_mode);
            Frame::new()
                .fill(error_color.gamma_multiply(0.1))
                .inner_margin(Margin::symmetric(10, 8))
                .corner_radius(5.0)
                .stroke(egui::Stroke::new(1.0, error_color))
                .show(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.add(egui::Label::new(RichText::new(&msg).color(error_color)).wrap());
                        ui.add_space(8.0);
                        if ui.small_button("Dismiss").clicked() {
                            self.dismiss_error();
                        }
                    });
                });
            ui.add_space(10.0);
        }
    }

    fn ui_parsed_contract(&mut self, ui: &mut egui::Ui) -> AppAction {
        let mut app_action = AppAction::None;

        ui.add_space(5.0);

        match &self.broadcast_status {
            BroadcastStatus::Idle => {
                ui.label("No contract parsed yet or empty input.");
            }
            BroadcastStatus::ParsingError(_)
            | BroadcastStatus::BroadcastError(_)
            | BroadcastStatus::NotRegistered(_) => {
                // Errors are now shown at the top via render_error_bubble
            }
            BroadcastStatus::ValidContract(contract) | BroadcastStatus::Refused(_, contract) => {
                // Display estimated fee using SDK's registration_cost method
                // This accounts for document types, indexes, tokens, and keywords
                let platform_version = self.app_context.platform_version();
                let registration_fee = contract.registration_cost(platform_version).unwrap_or(0);
                // Add storage and processing fees for the contract data
                let contract_size = self.contract_json_input.len();
                let storage_fee = self
                    .app_context
                    .fee_estimator()
                    .estimate_storage_based_fee(contract_size, 20); // ~20 seeks for tree operations
                let estimated_fee = registration_fee.saturating_add(storage_fee);
                ui.add_space(10.0);
                let dark_mode = ui.style().visuals.dark_mode;
                Frame::new()
                    .fill(DashColors::surface(dark_mode))
                    .inner_margin(Margin::symmetric(10, 8))
                    .corner_radius(5.0)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Estimated Fee:")
                                    .color(DashColors::text_secondary(dark_mode)),
                            );
                            ui.label(
                                RichText::new(format_credits_as_dash(estimated_fee))
                                    .color(DashColors::text_primary(dark_mode))
                                    .strong(),
                            );
                        });
                    });
                ui.add_space(10.0);

                // Register button
                let mut new_style = (**ui.style()).clone();
                new_style.spacing.button_padding = egui::vec2(10.0, 5.0);
                ui.set_style(new_style);
                let can_sign = self.selected_qualified_identity.is_some()
                    && self.selected_key.is_some()
                    && self
                        .selected_wallet
                        .as_ref()
                        .is_none_or(|wallet| !wallet_needs_unlock(wallet));
                if ComponentStyles::add_primary_button_enabled(ui, can_sign, "Register Contract")
                    .clicked()
                {
                    // Recheck the selection before dispatching the paid operation.
                    if let (Some(qualified_identity), Some(key)) = (
                        self.selected_qualified_identity.clone(),
                        self.selected_key.clone(),
                    ) {
                        app_action = AppAction::BackendTask(BackendTask::ContractTask(Box::new(
                            ContractTask::RegisterDataContract(
                                (**contract).clone(),
                                self.contract_alias_input.clone(),
                                qualified_identity,
                                key,
                            ),
                        )));
                    } else {
                        MessageBanner::set_global(
                            self.app_context.egui_ctx(),
                            "Select an identity and key before registering the contract.",
                            MessageType::Error,
                        );
                    }
                }
            }
            BroadcastStatus::Broadcasting => {
                ui.spinner();
            }
            BroadcastStatus::ProofError => {
                ui.spinner();
            }
            BroadcastStatus::Done => {
                ui.colored_label(
                    Color32::DARK_GREEN,
                    "Data Contract registered successfully!",
                );
            }
        }

        if let AppAction::BackendTask(BackendTask::ContractTask(contract_task)) = &app_action
            && let ContractTask::RegisterDataContract(_, _, _, _) = **contract_task
        {
            self.broadcast_status = BroadcastStatus::Broadcasting;
            self.refresh_banner.take_and_clear();
            let handle =
                MessageBanner::set_global(ui.ctx(), "Broadcasting contract...", MessageType::Info);
            handle.with_elapsed();
            self.refresh_banner = Some(handle);
        }

        app_action
    }

    pub fn show_success(&mut self, ui: &mut Ui) -> AppAction {
        let action = crate::ui::helpers::show_success_screen_with_info(
            ui,
            "Data Contract Registered Successfully!".to_string(),
            vec![
                (
                    "Back to Contracts screen".to_string(),
                    AppAction::GoToMainScreen,
                ),
                (
                    "Register another contract".to_string(),
                    AppAction::Custom("register_another".to_string()),
                ),
            ],
            None,
        );

        // Handle the custom action to reset the form
        if let AppAction::Custom(ref s) = action
            && s == "register_another"
        {
            self.contract_json_input = String::new();
            self.contract_alias_input = String::new();
            self.broadcast_status = BroadcastStatus::Idle;
            self.completed_fee_result = None;
            return AppAction::None;
        }

        action
    }
}

impl ScreenLike for RegisterDataContractScreen {
    fn cached_data_changed(&mut self, update: CacheUpdate) {
        if super::signing_identities_changed(&self.app_context, update) {
            self.refresh();
        }
    }

    fn refresh(&mut self) {
        let Some((identities, selected)) =
            super::reload_signing_identities(&self.app_context, &mut self.selected_identity_string)
        else {
            return;
        };
        self.qualified_identities = identities;
        self.selected_qualified_identity = selected;

        if let Some(identity) = &self.selected_qualified_identity
            && let BroadcastStatus::ValidContract(contract) = &mut self.broadcast_status
        {
            contract.set_owner_id(identity.identity.id());
        }
        crate::ui::helpers::refresh_contract_signing_key(
            &self.app_context,
            self.selected_qualified_identity.as_ref(),
            &mut self.selected_key,
            &[SecurityLevel::HIGH, SecurityLevel::CRITICAL],
        );
        if crate::ui::identity::sync_signing_wallet(
            self.selected_qualified_identity.as_ref(),
            self.selected_key.as_ref(),
            &mut self.selected_wallet,
            &mut self.wallet_open_attempted,
        ) {
            self.wallet_unlock_popup.close();
        }
    }

    fn display_message(&mut self, message: &str, message_type: MessageType) {
        if matches!(message_type, MessageType::Error | MessageType::Warning) {
            self.refresh_banner.take_and_clear();
        }
        if message_type == MessageType::Error {
            self.broadcast_status = BroadcastStatus::BroadcastError(message.to_string());
        }
    }

    fn display_task_error(&mut self, error: &TaskError) -> bool {
        let offered_again = match error {
            TaskError::ContractRegistrationUnconfirmed { .. }
            | TaskError::ContractRegistrationModifiedSince { .. }
            | TaskError::ContractRegistrationNonceUsedWithoutContract { .. }
            | TaskError::ContractRegistrationReplacedByEarlier { .. } => false,
            TaskError::ContractRegistrationInProgress
            | TaskError::RegistrationNonceRefused { .. }
            | TaskError::ContractRegistrationPreempted { .. } => true,
            _ => return false,
        };
        self.refresh_banner.take_and_clear();
        // Only a refused registration is offered again, as the fields show it
        // now; one that may have run, or whose earlier contract was registered
        // instead, keeps its guidance until it is dismissed or the form edited.
        if offered_again {
            self.parse_contract();
        }
        self.broadcast_status =
            match std::mem::replace(&mut self.broadcast_status, BroadcastStatus::Idle) {
                BroadcastStatus::ValidContract(contract) if offered_again => {
                    BroadcastStatus::Refused(error.to_string(), contract)
                }
                _ => BroadcastStatus::NotRegistered(error.to_string()),
            };
        true
    }

    fn display_task_result(&mut self, result: BackendTaskSuccessResult) {
        match result {
            BackendTaskSuccessResult::FetchedNonce => {
                self.broadcast_status = BroadcastStatus::Broadcasting;
            }
            BackendTaskSuccessResult::RegisteredContract { fee_result, .. } => {
                self.refresh_banner.take_and_clear();
                self.completed_fee_result = Some(fee_result);
                self.broadcast_status = BroadcastStatus::Done;
            }
            BackendTaskSuccessResult::ProofErrorLogged => {
                self.broadcast_status = BroadcastStatus::ProofError;
            }
            BackendTaskSuccessResult::ContractSavedAfterProofError => {
                self.refresh_banner.take_and_clear();
                self.broadcast_status = BroadcastStatus::Done;
            }
            _ => {}
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> AppAction {
        if crate::ui::helpers::refresh_contract_signing_key(
            &self.app_context,
            self.selected_qualified_identity.as_ref(),
            &mut self.selected_key,
            &[SecurityLevel::HIGH, SecurityLevel::CRITICAL],
        ) {
            self.selected_wallet = self
                .selected_qualified_identity
                .as_ref()
                .and_then(|identity| wallet_for_signing_key(identity, self.selected_key.as_ref()));
            self.wallet_open_attempted = false;
        }
        let ctx = ui.ctx().clone();
        let ctx = &ctx;
        let mut action = add_top_panel(
            ui,
            &self.app_context,
            vec![
                ("Contracts", AppAction::GoToMainScreen),
                ("Register Data Contract", AppAction::None),
            ],
            vec![],
        );

        action |= add_left_panel(
            ui,
            &self.app_context,
            crate::ui::RootScreenType::RootScreenDocumentQuery,
        );

        action |= island_central_panel(ui, |ui| {
            if self.broadcast_status == BroadcastStatus::Done {
                return self.show_success(ui);
            }

            ScrollArea::vertical().show(ui, |ui| {
                let mut key_action = AppAction::None;
                ui.horizontal(|ui| {
                    ui.heading("Register Data Contract");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.checkbox(&mut self.show_advanced_options, "Advanced Options");
                    });
                });
                ui.add_space(10.0);

                // Show error message at the top if there's an error
                self.render_error_bubble(ui);

                // If no identities loaded, give message
                if self.qualified_identities.is_empty() {
                    ui.colored_label(
                        egui::Color32::DARK_RED,
                        "No identities loaded. Please load an identity first.",
                    );
                }

                // Select the identity to register the contract for
                ui.heading("1. Select Identity");
                ui.add_space(5.0);

                // Identity selector
                let response = ui.add(
                    IdentitySelector::new(
                        "register_contract_identity_selector",
                        &mut self.selected_identity_string,
                        &self.qualified_identities,
                    )
                    .selected_identity(&mut self.selected_qualified_identity)
                    .unwrap()
                    .width(300.0)
                    .label("Identity:")
                    .other_option(false)
                    .syncing_global(self.app_context.clone()),
                );

                // Handle identity change - auto-select key and update wallet
                if response.changed() {
                    if let Some(identity) = &self.selected_qualified_identity {
                        // Auto-select a suitable key for contract registration
                        self.selected_key = identity
                            .signing_key_now(KeyRequirements::new(
                                Purpose::AUTHENTICATION,
                                &[SecurityLevel::HIGH, SecurityLevel::CRITICAL],
                                self.app_context.contract_signing_scope(),
                            ))
                            .cloned();

                        self.selected_wallet =
                            wallet_for_signing_key(identity, self.selected_key.as_ref());
                        self.wallet_open_attempted = false;

                        // Re-parse contract with new owner ID
                        self.parse_contract();
                    } else {
                        self.selected_key = None;
                        self.selected_wallet = None;
                        self.wallet_open_attempted = false;
                    }
                }

                // Key selector (only shown in advanced mode)
                if self.show_advanced_options {
                    ui.add_space(10.0);
                    if let Some(identity) = &self.selected_qualified_identity {
                        key_action = add_key_chooser(
                            ui,
                            &self.app_context,
                            identity,
                            &mut self.selected_key,
                            TransactionType::RegisterContract,
                            self.app_context.contract_signing_scope(),
                        );
                    }
                }

                crate::ui::identity::sync_signing_wallet(
                    self.selected_qualified_identity.as_ref(),
                    self.selected_key.as_ref(),
                    &mut self.selected_wallet,
                    &mut self.wallet_open_attempted,
                );
                ui.add_space(5.0);
                if let Some(identity) = &self.selected_qualified_identity {
                    ui.label(format!(
                        "Identity balance: {:.6}",
                        identity.identity.balance() as f64 * 1e-11
                    ));
                }

                if self.selected_key.is_none() && self.selected_qualified_identity.is_some() {
                    let dark_mode = ui.style().visuals.dark_mode;
                    ui.label(
                        RichText::new(crate::ui::helpers::contract_signing_key_notice(
                            &self.app_context,
                            self.selected_qualified_identity.as_ref(),
&[SecurityLevel::HIGH, SecurityLevel::CRITICAL],
                        ))
                        .color(DashColors::warning_color(dark_mode)),
                    );
                }

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(10.0);

                // Render wallet unlock if needed
                if let Some(wallet) = &self.selected_wallet {
                    if !self.wallet_open_attempted {
                        let _ = try_open_wallet_no_password(&self.app_context, wallet)
                            .or_show_error(ui.ctx());
                        self.wallet_open_attempted = true;
                    }
                    if wallet_needs_unlock(wallet) {
                        ui.add_space(10.0);
                        ui.colored_label(
                            egui::Color32::from_rgb(200, 150, 50),
                            "Wallet is locked. Please unlock to continue.",
                        );
                        ui.add_space(8.0);
                        if ui.button("Unlock Wallet").clicked() {
                            self.wallet_unlock_popup.open();
                        }
                    }
                }

                // Input for the alias
                let alias_heading = ui.heading("2. Contract alias for DET (optional)");
                ui.add_space(5.0);
                ui.text_edit_singleline(&mut self.contract_alias_input)
                    .labelled_by(alias_heading.id);

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(10.0);

                // Input for the contract
                let json_heading = ui.heading("3. Paste the contract JSON below");
                ui.add_space(5.0);

                ui.label(
                    "Paste a data contract JSON compatible with the current Dash Platform protocol.",
                );
                ui.add_space(5.0);

                self.ui_input_field(ui, json_heading.id);

                // Parse the contract and show the result
                key_action |= self.ui_parsed_contract(ui);
                key_action
            }).inner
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
    use crate::context::test_support::{auth_key, identity_holding};
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
    use egui_kittest::kittest::Queryable;

    /// A registration the network has not confirmed is shown by the screen
    /// in its own words, not as a broadcast error, and needs no extra
    /// banner; other errors keep the generic handling.
    #[test]
    fn an_unconfirmed_registration_is_not_shown_as_a_broadcast_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let app_context = crate::context::test_support::test_app_context(tmp.path());
        let mut screen = RegisterDataContractScreen::new(&app_context);
        screen.broadcast_status = BroadcastStatus::Broadcasting;

        assert!(!screen.display_task_error(&TaskError::TaskManagerShuttingDown));
        assert!(screen.broadcast_status == BroadcastStatus::Broadcasting);

        let error = TaskError::ContractRegistrationUnconfirmed {
            contract_id: dash_sdk::platform::Identifier::from([0x42; 32]),
            source_error: Box::new(dash_sdk::Error::Generic("wait failed".to_string())),
        };
        assert!(screen.display_task_error(&error));
        assert_eq!(screen.error_bubble_text(), Some(error.to_string()));
    }

    /// A registration refused before it could run, or whose place another
    /// registration took, is shown in its own words, not as a broadcast error.
    #[test]
    fn a_refused_registration_is_not_shown_as_a_broadcast_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let app_context = crate::context::test_support::test_app_context(tmp.path());
        let mut screen = RegisterDataContractScreen::new(&app_context);

        for error in [
            TaskError::ContractRegistrationInProgress,
            TaskError::RegistrationNonceRefused {
                source_error: Box::new(dash_sdk::Error::Generic("refused".to_string())),
            },
            TaskError::ContractRegistrationPreempted {
                contract_id: dash_sdk::platform::Identifier::from([0x42; 32]),
                source_error: Box::new(dash_sdk::Error::Generic("taken".to_string())),
            },
        ] {
            screen.broadcast_status = BroadcastStatus::Broadcasting;
            assert!(screen.display_task_error(&error), "{error:?}");
            assert_eq!(screen.error_bubble_text(), Some(error.to_string()));
        }
    }

    /// The JSON text of `contract`, as a user would paste it.
    fn contract_json(app_context: &AppContext, contract: &DataContract) -> String {
        use dash_sdk::dpp::data_contract::serialized_version::DataContractInSerializationFormat;
        use dash_sdk::dpp::version::TryFromPlatformVersioned;

        let format = DataContractInSerializationFormat::try_from_platform_versioned(
            contract,
            app_context.platform_version(),
        )
        .expect("contract in its serialization format");
        serde_json::to_string(&format).expect("contract to JSON")
    }

    /// After a definite refusal the contract the fields show can be sent
    /// again with an explicit click, next to the refusal, even when the JSON
    /// was edited while the refused one was being sent; an unconfirmed
    /// registration, or one found changed since its creation, shows only its
    /// guidance to check the contract ID until that is dismissed.
    #[test]
    fn a_refused_registration_can_be_registered_again() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let app_context = crate::context::test_support::test_app_context(tmp.path());
        let mut screen = RegisterDataContractScreen::new(&app_context);
        let contract_id = dash_sdk::platform::Identifier::from([0x42; 32]);
        let source = || Box::new(dash_sdk::Error::Generic("refused".to_string()));
        let sent = contract_json(&app_context, &app_context.dashpay_contract());
        let edited = contract_json(&app_context, &app_context.dpns_contract());

        for error in [
            TaskError::RegistrationNonceRefused {
                source_error: source(),
            },
            TaskError::ContractRegistrationInProgress,
            TaskError::ContractRegistrationPreempted {
                contract_id,
                source_error: source(),
            },
        ] {
            screen.contract_json_input = sent.clone();
            screen.parse_contract();
            assert!(
                screen.registrable_contract().is_some(),
                "the sent JSON parses"
            );
            screen.broadcast_status = BroadcastStatus::Broadcasting;
            screen.contract_json_input = edited.clone();

            assert!(screen.display_task_error(&error), "{error:?}");
            assert_eq!(screen.error_bubble_text(), Some(error.to_string()));
            let retry = screen
                .registrable_contract()
                .unwrap_or_else(|| panic!("{error:?}: the contract is offered again"));
            assert!(
                dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters::has_document_type_for_name(retry, "domain"),
                "{error:?}: the retry sends the edited contract"
            );
        }

        // An edit that does not parse is not offered again, and its parse
        // error shows once the refusal is dismissed.
        screen.contract_json_input = sent.clone();
        screen.parse_contract();
        screen.broadcast_status = BroadcastStatus::Broadcasting;
        screen.contract_json_input = "{ not json".to_string();
        let refused = TaskError::RegistrationNonceRefused {
            source_error: source(),
        };
        assert!(screen.display_task_error(&refused));
        assert_eq!(screen.error_bubble_text(), Some(refused.to_string()));
        assert!(screen.registrable_contract().is_none());
        screen.dismiss_error();
        assert!(
            matches!(screen.broadcast_status, BroadcastStatus::ParsingError(_)),
            "{:?}",
            screen.error_bubble_text()
        );

        screen.contract_json_input = sent;
        for to_check in [
            TaskError::ContractRegistrationUnconfirmed {
                contract_id,
                source_error: source(),
            },
            TaskError::ContractRegistrationModifiedSince {
                contract_id,
                source_error: source(),
            },
            TaskError::ContractRegistrationNonceUsedWithoutContract {
                contract_id,
                identity_id: contract_id,
                network: dash_sdk::dpp::dashcore::Network::Testnet,
                source_error: source(),
            },
        ] {
            screen.broadcast_status = BroadcastStatus::Broadcasting;
            assert!(screen.display_task_error(&to_check), "{to_check:?}");
            assert_eq!(screen.error_bubble_text(), Some(to_check.to_string()));
            assert!(screen.registrable_contract().is_none(), "{to_check:?}");
        }
    }

    /// Dismissing the guidance for a registration to check leaves the
    /// contract the fields hold ready to send, not a claim that nothing was
    /// parsed.
    #[test]
    fn dismissing_a_registration_to_check_keeps_the_contract_ready() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let app_context = crate::context::test_support::test_app_context(tmp.path());
        let mut screen = RegisterDataContractScreen::new(&app_context);
        let contract_id = dash_sdk::platform::Identifier::from([0x42; 32]);
        let source = || Box::new(dash_sdk::Error::Generic("unread".to_string()));
        screen.contract_json_input = contract_json(&app_context, &app_context.dashpay_contract());

        for to_check in [
            TaskError::ContractRegistrationUnconfirmed {
                contract_id,
                source_error: source(),
            },
            TaskError::ContractRegistrationModifiedSince {
                contract_id,
                source_error: source(),
            },
        ] {
            screen.parse_contract();
            screen.broadcast_status = BroadcastStatus::Broadcasting;
            assert!(screen.display_task_error(&to_check), "{to_check:?}");
            screen.dismiss_error();
            assert!(screen.error_bubble_text().is_none(), "{to_check:?}");
            assert!(
                matches!(screen.broadcast_status, BroadcastStatus::ValidContract(_)),
                "{to_check:?}: the parsed contract is shown again"
            );
        }
    }

    /// An earlier registration completed instead of this one offers no
    /// Register button next to its guidance, so a user who only edited the
    /// form does not pay for a second contract with one click; dismissing
    /// the guidance, or editing the form, offers it again.
    #[test]
    fn an_earlier_registration_found_instead_offers_register_only_after_dismiss() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let app_context = crate::context::test_support::test_app_context(tmp.path());
        let mut screen = RegisterDataContractScreen::new(&app_context);
        let replaced = TaskError::ContractRegistrationReplacedByEarlier {
            contract_id: dash_sdk::platform::Identifier::from([0x42; 32]),
            unsaved: None,
        };
        screen.contract_json_input = contract_json(&app_context, &app_context.dashpay_contract());

        screen.parse_contract();
        screen.broadcast_status = BroadcastStatus::Broadcasting;
        assert!(screen.display_task_error(&replaced));
        assert_eq!(screen.error_bubble_text(), Some(replaced.to_string()));
        assert!(
            screen.registrable_contract().is_none(),
            "no Register button"
        );
        screen.dismiss_error();
        assert!(screen.error_bubble_text().is_none());
        assert!(
            screen.registrable_contract().is_some(),
            "offered after dismissing"
        );

        screen.broadcast_status = BroadcastStatus::Broadcasting;
        assert!(screen.display_task_error(&replaced));
        assert!(
            screen.registrable_contract().is_none(),
            "no Register button"
        );
        screen.parse_contract();
        assert!(
            screen.registrable_contract().is_some(),
            "offered after an edit"
        );
    }

    #[test]
    fn interop_manual_contract_key_change_updates_the_unlock_wallet() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let first = Arc::new(RwLock::new(
            crate::model::wallet::test_support::open_wallet(),
        ));
        let second = Arc::new(RwLock::new(
            crate::model::wallet::test_support::open_wallet(),
        ));
        let mut identity = identity_holding(&[
            auth_key(1, SecurityLevel::CRITICAL),
            auth_key(2, SecurityLevel::CRITICAL),
        ]);
        for (id, wallet) in [(1, &first), (2, &second)] {
            let hash = wallet.read().unwrap().seed_hash();
            crate::context::test_support::hold_as_wallet_reference(&mut identity, id, hash);
            identity.associated_wallets.insert(hash, wallet.clone());
        }
        let mut screen = RegisterDataContractScreen::new(&ctx);
        screen.qualified_identities = vec![identity.clone()];
        screen.selected_key = identity.identity.public_keys().get(&2).cloned();
        screen.selected_qualified_identity = Some(identity);
        screen.selected_wallet = Some(first);
        screen.wallet_open_attempted = true;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1280.0, 900.0))
            .build_ui_state(
                |ui, screen: &mut RegisterDataContractScreen| {
                    screen.ui(ui);
                },
                screen,
            );
        harness.run();
        assert!(
            harness
                .state()
                .selected_wallet
                .as_ref()
                .is_some_and(|wallet| Arc::ptr_eq(wallet, &second))
        );
    }

    /// Regression: the chooser's "Add New Key to Identity" button returned an
    /// action this screen dropped, so the button did nothing.
    #[test]
    fn add_new_key_opens_the_add_key_screen() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let identity = identity_holding(&[auth_key(1, SecurityLevel::MEDIUM)]);
        let mut screen = RegisterDataContractScreen::new(&ctx);
        screen.qualified_identities = vec![identity.clone()];
        screen.selected_qualified_identity = Some(identity);
        screen.selected_key = None;
        screen.show_advanced_options = true;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1280.0, 900.0))
            .build_ui_state(
                |ui, (screen, opened): &mut (RegisterDataContractScreen, bool)| {
                    if matches!(
                        screen.ui(ui),
                        AppAction::AddScreen(crate::ui::Screen::AddKeyScreen(_))
                    ) {
                        *opened = true;
                    }
                },
                (screen, false),
            );
        harness.run();
        harness.get_by_label("Add New Key to Identity").click();
        harness.run();
        assert!(harness.state().1);
    }

    async fn assert_register_contract_recovers_signer_and_keeps_draft(
        reload: impl FnOnce(&mut RegisterDataContractScreen),
    ) {
        use crate::context::test_support::wired_test_app_context;
        use dash_sdk::platform::Identifier;

        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = wired_test_app_context(dir.path()).await;
        let master = auth_key(1, SecurityLevel::MASTER);
        let identity = identity_holding(std::slice::from_ref(&master));
        ctx.insert_local_qualified_identity(&identity, &None)
            .expect("store identity");

        let draft = serde_json::json!({
            "$formatVersion": "1",
            "id": Identifier::from([7; 32]).to_string(Encoding::Base58),
            "ownerId": identity.identity.id().to_string(Encoding::Base58),
            "version": 1,
            "documentSchemas": { "note": {
                "type": "object",
                "properties": { "text": { "type": "string", "maxLength": 20, "position": 0 } },
                "additionalProperties": false
            } }
        })
        .to_string();
        let mut screen = RegisterDataContractScreen::new(&ctx);
        screen.contract_json_input = draft.clone();
        screen.contract_alias_input = "Draft alias".to_string();
        screen.show_advanced_options = true;
        screen.parse_contract();
        if let BroadcastStatus::ParsingError(error) = &screen.broadcast_status {
            panic!("Invalid test contract: {error}");
        }

        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1280.0, 1100.0))
            .build_ui_state(
                |ui, (screen, submitted): &mut (RegisterDataContractScreen, Option<u32>)| {
                    if let AppAction::BackendTask(BackendTask::ContractTask(task)) = screen.ui(ui)
                        && let ContractTask::RegisterDataContract(_, _, _, key) = *task
                    {
                        *submitted = Some(key.id());
                    }
                },
                (screen, None),
            );
        harness.run();
        harness.get_by_label("Register Contract").click();
        harness.run();
        assert_eq!(harness.state().1, None);

        let signing_key = auth_key(2, SecurityLevel::HIGH);
        ctx.insert_local_qualified_identity(&identity_holding(&[master, signing_key]), &None)
            .expect("store identity with its new signing key");
        reload(&mut harness.state_mut().0);
        harness.run();
        let screen = &harness.state().0;
        assert_eq!(screen.contract_json_input, draft);
        assert_eq!(screen.contract_alias_input, "Draft alias");
        assert!(screen.show_advanced_options);
        harness.get_by_label("Register Contract").click();
        harness.step(); // Broadcasting keeps the spinner repainting.
        assert_eq!(harness.state().1, Some(2), "Register must use the new key");
    }

    #[tokio::test]
    async fn register_contract_recovers_signer_and_keeps_draft_on_return() {
        assert_register_contract_recovers_signer_and_keeps_draft(ScreenLike::refresh).await;
    }

    #[tokio::test]
    async fn register_contract_recovers_signer_and_keeps_draft_on_cache_update() {
        use crate::backend_task::CacheDomain;

        assert_register_contract_recovers_signer_and_keeps_draft(|screen| {
            screen.cached_data_changed(CacheUpdate {
                network: screen.app_context.network(),
                domain: CacheDomain::Identities,
            });
        })
        .await;
    }

    #[tokio::test]
    async fn interop_protocol14_contract_create_selects_limited_key() {
        use crate::context::test_support::{
            auth_key, identity_holding, prove_protocol_version, wired_test_app_context,
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = wired_test_app_context(dir.path()).await;
        prove_protocol_version(&ctx, 14);
        for (budget, expiry) in [(Some(1_000), None), (None, Some(u64::MAX))] {
            let key = auth_key(1, SecurityLevel::CRITICAL).with_limits(budget, expiry);
            let identity = identity_holding(&[key]);
            ctx.insert_local_qualified_identity(&identity, &None)
                .expect("store identity");
            let screen = RegisterDataContractScreen::new(&ctx);
            assert_eq!(screen.selected_key.as_ref().map(|key| key.id()), Some(1));
        }
    }

    #[tokio::test]
    async fn pv15_contract_create_auto_selection_rejects_any_limits() {
        use crate::context::test_support::{auth_key, identity_holding, wired_test_app_context};
        for (budget, expiry) in [
            (Some(0), None),
            (Some(1_000), None),
            (None, Some(u64::MAX)),
            (Some(1_000), Some(u64::MAX)),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let ctx = wired_test_app_context(dir.path()).await;
            crate::context::test_support::prove_protocol_version(&ctx, 15);
            let limited = auth_key(1, SecurityLevel::CRITICAL).with_limits(budget, expiry);
            let identity = identity_holding(std::slice::from_ref(&limited));
            ctx.insert_local_qualified_identity(&identity, &None)
                .expect("seed identity");
            let screen = RegisterDataContractScreen::new(&ctx);
            assert!(screen.selected_qualified_identity.is_some());
            assert!(
                screen.selected_key.is_none(),
                "budget={budget:?}, expiry={expiry:?}"
            );

            let unlimited = auth_key(2, SecurityLevel::CRITICAL);
            let identity = identity_holding(&[limited, unlimited]);
            ctx.insert_local_qualified_identity(&identity, &None)
                .expect("replace identity");
            assert_eq!(
                RegisterDataContractScreen::new(&ctx)
                    .selected_key
                    .map(|key| key.id()),
                Some(2)
            );
        }
    }

    /// Regression: an identity holding only a key that cannot sign (here an
    /// expired one) passed the screen's gate, and the form stopped with no
    /// word once the key choice found nothing.
    #[test]
    fn an_identity_without_a_usable_key_is_told_so() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let identity =
            identity_holding(&[auth_key(1, SecurityLevel::CRITICAL).with_limits(None, Some(1))]);
        let mut screen = RegisterDataContractScreen::new(&ctx);
        screen.qualified_identities = vec![identity.clone()];
        screen.selected_qualified_identity = Some(identity);
        screen.selected_key = None;

        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1280.0, 900.0))
            .build_ui_state(
                |ui, screen: &mut RegisterDataContractScreen| {
                    screen.ui(ui);
                },
                screen,
            );
        harness.run();
        assert!(
            harness
                .query_by_label(super::super::document_action_screen::NO_SIGNING_KEY_NOTICE)
                .is_some()
        );
    }
    /// Read inputs remain visible when every held key is unusable for signing.
    #[test]
    fn interop_contract_form_keeps_read_inputs_without_a_signing_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let identity =
            identity_holding(&[auth_key(1, SecurityLevel::CRITICAL).with_limits(None, Some(1))]);
        let mut screen = RegisterDataContractScreen::new(&ctx);
        screen.qualified_identities = vec![identity.clone()];
        screen.selected_qualified_identity = Some(identity);
        screen.selected_key = None;

        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1280.0, 900.0))
            .build_ui_state(
                |ui, screen: &mut RegisterDataContractScreen| {
                    screen.ui(ui);
                },
                screen,
            );
        harness.run();
        assert!(
            harness
                .query_by_label("3. Paste the contract JSON below")
                .is_some()
        );
    }
}

#[cfg(test)]
mod wallet_unlock_tests {
    use super::*;
    use crate::context::test_support::{identity_across_two_wallets, test_app_context};
    use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
    use egui_kittest::{Harness, kittest::Queryable};

    /// Regression: the wallet to unlock was fixed when the identity was
    /// chosen, so a key picked under Advanced from another wallet still
    /// prompted for the first wallet.
    #[test]
    fn a_key_chosen_from_another_wallet_brings_its_wallet_to_unlock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(dir.path());
        let (identity, wallet_a, wallet_b) = identity_across_two_wallets();
        assert_ne!(
            wallet_a.read().unwrap().seed_hash(),
            wallet_b.read().unwrap().seed_hash()
        );
        let mut screen = RegisterDataContractScreen::new(&ctx);
        let label_a = crate::ui::helpers::format_key_label(&identity.identity.public_keys()[&1]);
        let label_b = crate::ui::helpers::format_key_label(&identity.identity.public_keys()[&2]);
        for (wallet, alias) in [(&wallet_a, "Wallet A"), (&wallet_b, "Wallet B")] {
            wallet.write().unwrap().initial_alias = Some(alias.to_string());
            crate::context::test_support::lock_with_password(wallet);
            let hash = wallet.read().unwrap().seed_hash();
            ctx.wallet_context()
                .insert_test_wallet(hash, wallet.clone());
        }
        screen.selected_key = Some(identity.identity.public_keys()[&1].clone());
        screen.qualified_identities = vec![identity.clone()];
        screen.selected_qualified_identity = Some(identity);
        screen.selected_wallet = Some(wallet_a);
        screen.show_advanced_options = true;

        let mut harness = Harness::builder()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_ui(|ui| {
                screen.ui(ui);
            });
        harness.run_steps(2);
        harness.get_by_value(&label_a).click();
        harness.run_steps(2);
        harness.get_by_label(&label_b).click();
        harness.run_steps(2);
        harness.get_by_label("Unlock Wallet").click();
        harness.run_steps(2);
        harness.get_by_label("Enter password to unlock \"Wallet B\":");
        drop(harness);

        assert!(
            screen
                .selected_wallet
                .as_ref()
                .is_some_and(|wallet| Arc::ptr_eq(wallet, &wallet_b))
        );
    }
}
