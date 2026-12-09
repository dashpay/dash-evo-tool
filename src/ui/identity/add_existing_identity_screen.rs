use crate::app::AppAction;
use crate::backend_task::error::TaskError;
use crate::backend_task::identity::{IdentityInputToLoad, IdentityTask};
use crate::backend_task::{BackendTask, BackendTaskContext, BackendTaskSuccessResult};
use crate::context::AppContext;
use crate::context::feature_gate::FeatureGate;
use crate::model::address::AddressKind;
use crate::model::identity_discovery::{DiscoveryReadiness, validate_search_index};
use crate::model::qualified_identity::IdentityType;
use crate::model::wallet::balance_summary::WalletChoice;
use crate::model::wallet::{Wallet, WalletSeedHash};
use crate::ui::components::component_trait::{Component, ComponentResponse};
use crate::ui::components::info_popup::InfoPopup;
use crate::ui::components::left_panel::add_left_panel;
use crate::ui::components::password_input::PasswordInput;
use crate::ui::components::styled::island_central_panel;
use crate::ui::components::styled::styled_text_edit_singleline;
use crate::ui::components::top_panel::add_top_panel;
use crate::ui::components::wallet_selector::WalletSelector;
use crate::ui::components::wallet_unlock_popup::{
    WalletUnlockPopup, WalletUnlockResult, try_open_wallet_no_password, wallet_needs_unlock,
};
use crate::ui::components::{BannerHandle, MessageBanner, OptionBannerExt};
use crate::ui::state::PendingRequest;
use crate::ui::theme::{ComponentStyles, DashColors};
use crate::ui::{MessageType, ScreenLike};
use crate::wallet_backend::poison::RwLockRecover;
use dash_sdk::dpp::balances::credits::Credits;
use dash_sdk::dpp::dashcore::Network;
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::platform::Identifier;
use egui::{Color32, RichText, Ui};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadIdentityMode {
    IdentityId,
    Wallet,
    DpnsName,
}

impl LoadIdentityMode {
    /// Alex-facing tab label per design-spec §B.11, kept short enough for a
    /// narrow tab chip. See [`Self::description`] for the fuller caption.
    fn tab_label(self) -> &'static str {
        match self {
            LoadIdentityMode::IdentityId => "Identity ID & private key",
            LoadIdentityMode::Wallet => "From my wallet",
            LoadIdentityMode::DpnsName => "My username",
        }
    }

    /// Full jargon-free sentence shown as a caption under the tab row,
    /// expanding on the selected tab's intent (design-spec §B.11).
    fn description(self) -> &'static str {
        match self {
            LoadIdentityMode::IdentityId => {
                "Enter the identity ID and the private key for an identity that already exists on Dash Platform."
            }
            LoadIdentityMode::Wallet => {
                "Look through this wallet for identities you've already registered from it."
            }
            LoadIdentityMode::DpnsName => {
                "Enter a DPNS username to find its identity, then provide the private key."
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WalletIdentitySearchMode {
    SpecificIndex,
    UpToIndex,
}

#[derive(PartialEq)]
pub enum AddIdentityStatus {
    NotStarted,
    WaitingForResult,
    NoWalletMatches {
        wallet_seed_hash: WalletSeedHash,
        max_index: u32,
    },
    NoIdentityAtIndex {
        wallet_seed_hash: WalletSeedHash,
        identity_index: u32,
    },
    Error,
    Complete,
}

pub struct AddExistingIdentityScreen {
    identity_id_input: String,
    pub identity_type: IdentityType,
    voting_private_key_input: PasswordInput,
    owner_private_key_input: PasswordInput,
    payout_address_private_key_input: PasswordInput,
    keys_input: Vec<PasswordInput>,
    add_identity_status: AddIdentityStatus,
    search_request: PendingRequest,
    selected_wallet: Option<Arc<RwLock<Wallet>>>,
    /// Picker of the wallet to search for identities.
    wallet_selector: Option<WalletSelector>,
    /// Picker of the wallet to derive keys from, with an all-wallets row.
    key_wallet_selector: Option<WalletSelector>,
    /// Each wallet's summed identity balance on `identity_credits_network`,
    /// read when the screen opens and again when the network changes. `None`
    /// when it could not be read: the pickers then leave the kind out.
    identity_credits: Option<BTreeMap<WalletSeedHash, Credits>>,
    identity_credits_network: Network,
    identity_associated_with_wallet: bool,
    wallet_unlock_popup: WalletUnlockPopup,
    wallet_open_attempted: bool,
    pub identity_index_input: String,
    pub app_context: Arc<AppContext>,
    show_pop_up_info: Option<String>,
    blocked_node: Option<(Identifier, IdentityType)>,
    mode: LoadIdentityMode,
    wallet_search_mode: WalletIdentitySearchMode,
    success_message: Option<String>,
    dpns_name_input: String,
    /// Whether to show advanced options
    show_advanced_options: bool,
    refresh_banner: Option<BannerHandle>,
}

impl Drop for AddExistingIdentityScreen {
    fn drop(&mut self) {
        self.refresh_banner.take_and_clear();
    }
}

impl AddExistingIdentityScreen {
    fn selected_wallet_seed_hash(&self) -> Option<WalletSeedHash> {
        self.selected_wallet
            .as_ref()
            .map(|wallet| wallet.read_recover().seed_hash())
    }

    fn reset_search(&mut self) {
        self.search_request.clear();
        self.refresh_banner.take_and_clear();
        self.add_identity_status = AddIdentityStatus::NotStarted;
        self.success_message = None;
    }

    /// Enter the waiting state a search or load enters when it is sent, with
    /// the progress banner its reports update.
    fn begin_search(&mut self, task: IdentityTask) -> AppAction {
        self.add_identity_status = AddIdentityStatus::WaitingForResult;
        self.success_message = None;
        self.refresh_banner.take_and_clear();
        self.refresh_banner = Some(MessageBanner::start_progress(
            self.app_context.egui_ctx(),
            "Loading identity...",
        ));
        self.search_request
            .dispatch_on(BackendTask::IdentityTask(task), self.app_context.network())
    }

    /// Start a search as the form does, leaving the task unexecuted.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn begin_search_for_test(&mut self, task: IdentityTask) -> BackendTaskContext {
        let AppAction::BackendTaskWithContext { context, .. } = self.begin_search(task) else {
            unreachable!("starting a search dispatches its identity task")
        };
        context
    }

    /// Test seam: whether the form still waits for its search or load.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn is_searching_for_test(&self) -> bool {
        matches!(
            self.add_identity_status,
            AddIdentityStatus::WaitingForResult
        )
    }

    /// Test seam: the text of the form's progress banner, while it has one.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn search_banner_text_for_test(&self) -> Option<String> {
        self.refresh_banner.as_ref().and_then(BannerHandle::text)
    }

    pub fn new(app_context: &Arc<AppContext>) -> Self {
        let selected_wallet = app_context.wallet_context().first_hd();
        Self {
            identity_id_input: String::new(),
            identity_type: IdentityType::User,
            voting_private_key_input: PasswordInput::new()
                .with_hint_text("Private key (WIF or hex)")
                .with_monospace(),
            owner_private_key_input: PasswordInput::new()
                .with_hint_text("Private key (WIF or hex)")
                .with_monospace(),
            payout_address_private_key_input: PasswordInput::new()
                .with_hint_text("Private key (WIF or hex)")
                .with_monospace(),
            keys_input: vec![],
            add_identity_status: AddIdentityStatus::NotStarted,
            search_request: PendingRequest::default(),
            selected_wallet,
            wallet_selector: None,
            key_wallet_selector: None,
            identity_credits: Self::read_identity_credits(app_context),
            identity_credits_network: app_context.network(),
            identity_associated_with_wallet: true,
            wallet_unlock_popup: WalletUnlockPopup::new(),
            wallet_open_attempted: false,
            identity_index_input: String::new(),
            app_context: app_context.clone(),
            show_pop_up_info: None,
            blocked_node: None,
            mode: LoadIdentityMode::IdentityId,
            wallet_search_mode: WalletIdentitySearchMode::SpecificIndex,
            success_message: None,
            dpns_name_input: String::new(),
            show_advanced_options: false,
            refresh_banner: None,
        }
    }

    /// Each wallet's summed identity balance, or `None` with a banner telling
    /// the user the wallet totals leave identity balances out.
    fn read_identity_credits(
        app_context: &AppContext,
    ) -> Option<BTreeMap<WalletSeedHash, Credits>> {
        match app_context.identity_credits_by_wallet() {
            Ok(credits) => Some(credits),
            Err(error) => {
                MessageBanner::set_global_with_error(app_context.egui_ctx(), error);
                None
            }
        }
    }

    /// Show the wallet picker and apply the user's pick; reports whether the
    /// wallet in use changed. `all_wallets` adds a row standing for every
    /// unlocked wallet.
    fn show_wallet_selector(&mut self, ui: &mut Ui, all_wallets: bool) -> bool {
        if self.identity_credits_network != self.app_context.network() {
            // The same wallet holds different identities on another network.
            self.identity_credits_network = self.app_context.network();
            self.identity_credits = Self::read_identity_credits(&self.app_context);
            self.wallet_selector = None;
            self.key_wallet_selector = None;
        }
        let slot = if all_wallets {
            &mut self.key_wallet_selector
        } else {
            &mut self.wallet_selector
        };
        let selector = slot.get_or_insert_with(|| {
            let mut selector = if all_wallets {
                WalletSelector::new("key_wallet_selector")
                    .with_all_wallets_option("All unlocked wallets")
            } else {
                WalletSelector::new("select_existing_wallet")
                    .with_label("Select which wallet to search for identities:")
            };
            match &self.identity_credits {
                Some(credits) => selector.set_identity_credits(credits.clone()),
                // Unreadable is not zero: count only the kinds that are known.
                None => selector.set_balance_kinds(&[
                    AddressKind::Core,
                    AddressKind::Platform,
                    AddressKind::Shielded,
                ]),
            }
            selector
        });
        selector.set_entries(self.app_context.wallet_selector_entries(false));
        selector.set_selected(
            self.selected_wallet
                .as_deref()
                .map(WalletChoice::of_hd_wallet),
        );
        let response = selector.show(ui).inner;
        if !response.has_changed() {
            return false;
        }
        self.selected_wallet = match response.changed_value() {
            Some(WalletChoice::Hd(seed_hash)) => {
                self.app_context.wallet_context().hd_wallet(seed_hash)
            }
            _ => None,
        };
        true
    }

    fn render_by_identity(&mut self, ui: &mut Ui) -> AppAction {
        let mut action = AppAction::None;

        let wallets = self.app_context.wallet_context().wallets();
        let has_wallets = !wallets.is_empty();
        let mut should_return_early = false;

        // In simple mode, always try to derive from wallets
        if !self.show_advanced_options {
            self.identity_associated_with_wallet = true;
            self.identity_type = IdentityType::User;
        }

        // Advanced: Wallet derivation checkbox and selection
        if self.show_advanced_options {
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    let checkbox_response = ui.checkbox(
                        &mut self.identity_associated_with_wallet,
                        "Try to automatically derive private keys from loaded wallet",
                    );
                    let response = crate::ui::helpers::info_icon_button(
                        ui,
                        "When enabled, Dash Evo Tool scans the selected unlocked wallet (or all unlocked wallets) right now to find matching keys.",
                    );
                    if response.clicked() {
                        self.show_pop_up_info = Some(
                            "When enabled, Dash Evo Tool scans the selected unlocked wallet (or all unlocked wallets) right now to find matching keys."
                                .to_string(),
                        );
                    }

                    if checkbox_response.changed() && !self.identity_associated_with_wallet {
                        self.selected_wallet = None;
                    }
                });

                if self.identity_associated_with_wallet {
                    if has_wallets {
                        if self.show_wallet_selector(ui, true) {
                            self.wallet_open_attempted = false;
                        }

                        ui.add_space(10.0);
                        if let Some(selected_wallet) = &self.selected_wallet {
                            let wallet_still_loaded = wallets
                                .values()
                                .any(|wallet| Arc::ptr_eq(wallet, selected_wallet));

                            if wallet_still_loaded {
                                // Try to open wallet without password if it doesn't use one
                                if !self.wallet_open_attempted {
                                    if let Err(e) = try_open_wallet_no_password(&self.app_context, selected_wallet) {
                                        MessageBanner::set_global(ui.ctx(), &e, MessageType::Error)
                                            .disable_auto_dismiss();
                                    }
                                    self.wallet_open_attempted = true;
                                }

                                if wallet_needs_unlock(selected_wallet) {
                                    ui.colored_label(
                                        Color32::from_rgb(200, 150, 50),
                                        "Wallet is locked.",
                                    );
                                    if ui.button("Unlock Wallet").clicked() {
                                        self.wallet_unlock_popup.open();
                                    }
                                    should_return_early = true;
                                }
                            } else {
                                self.selected_wallet = None;
                                self.wallet_open_attempted = false;
                                ui.colored_label(
                                    Color32::RED,
                                    "Selected wallet is no longer loaded. We'll search unlocked wallets instead.",
                                );
                            }
                        }
                    } else {
                        ui.colored_label(
                            Color32::GRAY,
                            "No wallets are currently loaded. Import one to scan for keys.",
                        );
                    }
                }
            });
            ui.add_space(10.0);
        }

        if should_return_early {
            return action;
        }

        // Main form
        egui::Grid::new("add_existing_identity_grid")
            .num_columns(2)
            .spacing([10.0, 10.0])
            .striped(false)
            .show(ui, |ui| {
                // Identity ID input - always shown
                let id_label = ui.horizontal(|ui| {
                    let label = ui.label("Identity ID:");
                    if self.show_advanced_options {
                        let response = crate::ui::helpers::info_icon_button(
                            ui,
                            "Enter the Identity ID in Hex or Base58 format. Load masternodes and evonodes in Masternodes → Nodes instead.",
                        );
                        if response.clicked() {
                            self.show_pop_up_info = Some(
                                "Enter the Identity ID in Hex or Base58 format. Load masternodes and evonodes in Masternodes → Nodes instead."
                                    .to_string(),
                            );
                        }
                    }
                    label
                })
                .inner;
                ui.add(styled_text_edit_singleline(&mut self.identity_id_input))
                    .labelled_by(id_label.id);
                ui.end_row();

                // Advanced: Identity Type selector
                if self.show_advanced_options {
                    // This generic screen loads User identities only. Masternode
                    // and Evonode identities have a dedicated flow on the
                    // Masternodes tab (`ui/masternodes/load_form.rs`), so the old
                    // Masternode/Evonode options are removed here to avoid a
                    // second, competing entry point (§10.2 / TC-FR4-22, FR-6).
                    let type_label = ui.label("Identity Type:");
                    ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                        egui::ComboBox::from_id_salt("identity_type_selector")
                            .selected_text(format!("{:?}", self.identity_type))
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.identity_type,
                                    IdentityType::User,
                                    "User",
                                );
                            })
                            .response
                            .labelled_by(type_label.id);
                    });
                    ui.end_row();
                }

                // Advanced: Masternode/Evonode key inputs
                if self.show_advanced_options {
                    match self.identity_type {
                        IdentityType::Masternode | IdentityType::Evonode => {
                            ui.label("Voting Private Key:");
                            self.voting_private_key_input.show(ui);
                            ui.end_row();

                            ui.label("Owner Private Key:");
                            self.owner_private_key_input.show(ui);
                            ui.end_row();

                            ui.label("Payout Address Private Key:");
                            self.payout_address_private_key_input.show(ui);
                            ui.end_row();
                        }
                        IdentityType::User => {
                            // Manual key inputs for User type
                            let mut keys_to_remove = vec![];

                            for (i, key_input) in self.keys_input.iter_mut().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.label(format!("Private Key {} (Hex or WIF):", i + 1));

                                    let response = crate::ui::helpers::info_icon_button(
                                        ui,
                                        "You don't need to add all or even any private keys here. Private keys can be added later. However, without private keys, you won't be able to sign any transactions.",
                                    );

                                    if response.clicked() {
                                        self.show_pop_up_info = Some(
                                            "You don't need to add all or even any private keys here. Private keys can be added later. However, without private keys, you won't be able to sign any transactions."
                                                .to_string(),
                                        );
                                    }
                                });

                                key_input.show(ui);

                                if ui.button("-").clicked() {
                                    keys_to_remove.push(i);
                                }

                                ui.end_row();
                            }

                            for i in keys_to_remove.iter().rev() {
                                self.keys_input.remove(*i);
                            }
                        }
                    }
                }
            });

        // Advanced: Add key manually button
        if self.show_advanced_options && self.identity_type == IdentityType::User {
            ui.add_space(10.0);
            if ui.button("+ Add key manually").clicked() {
                self.keys_input.push(
                    PasswordInput::new()
                        .with_hint_text("Private key (WIF or hex)")
                        .with_monospace(),
                );
            }
        }

        ui.add_space(15.0);

        // Validate identity ID
        let identity_id_trimmed = self.identity_id_input.trim().to_string();
        let is_valid_id = !identity_id_trimmed.is_empty()
            && Identifier::from_string_try_encodings(
                &identity_id_trimmed,
                &[Encoding::Base58, Encoding::Hex],
            )
            .is_ok();

        // Load Identity button - styled like Create Identity
        let mut new_style = (**ui.style()).clone();
        new_style.spacing.button_padding = egui::vec2(10.0, 5.0);
        ui.set_style(new_style);

        let button = egui::Button::new(RichText::new("Load Identity").color(Color32::WHITE))
            .fill(if is_valid_id {
                DashColors::DASH_BLUE
            } else {
                ComponentStyles::button_disabled_fill(ui.style().visuals.dark_mode)
            })
            .frame(true)
            .corner_radius(3.0);

        if ui.add_enabled(is_valid_id, button).clicked() {
            action = self.load_identity_clicked();
        }

        // Show helpful message based on input state
        if identity_id_trimmed.is_empty() {
            ui.add_space(5.0);
            ui.label(RichText::new("Enter an Identity ID to continue.").color(Color32::GRAY));
        } else if !is_valid_id {
            ui.add_space(5.0);
            ui.label(
                RichText::new(
                    "Invalid Identity ID format. Must be valid Base58 or Hex (64 characters).",
                )
                .color(DashColors::VALIDATION_WARNING),
            );
        }

        action
    }

    fn render_by_wallet(&mut self, ui: &mut egui::Ui, wallets_len: usize) -> AppAction {
        let mut action = AppAction::None;

        if wallets_len == 0 {
            ui.colored_label(
                Color32::GRAY,
                "No wallets available. Import a wallet to search by derivation path.",
            );
            return action;
        }

        // In simple mode, default to searching all indices up to 5
        if !self.show_advanced_options {
            self.wallet_search_mode = WalletIdentitySearchMode::UpToIndex;
            if self.identity_index_input.is_empty() {
                self.identity_index_input = "5".to_string();
            }
        }

        // Wallet selection
        if wallets_len > 1 {
            if self.show_wallet_selector(ui, false) {
                self.wallet_open_attempted = false;
                self.reset_search();
            }
            ui.add_space(10.0);
        }

        if self.selected_wallet.is_none() {
            ui.label("Select a wallet to search for linked identities.");
            return action;
        };

        let readiness_error = match self.app_context.wallet_identity_discovery_readiness() {
            DiscoveryReadiness::Ready => None,
            DiscoveryReadiness::Syncing => Some(TaskError::WalletIdentityDiscoveryNotReady),
            DiscoveryReadiness::SyncStopped => Some(TaskError::WalletIdentityDiscoverySyncStopped),
        };
        if let Some(error) = readiness_error {
            self.wallet_unlock_popup.close();
            ui.colored_label(DashColors::WARNING, error.to_string());
            return action;
        }

        let wallet = self
            .selected_wallet
            .as_ref()
            .expect("invariant: selected_wallet checked Some above");

        // Try to open wallet without password if it doesn't use one
        if !self.wallet_open_attempted {
            if let Err(e) = try_open_wallet_no_password(&self.app_context, wallet) {
                MessageBanner::set_global(self.app_context.egui_ctx(), &e, MessageType::Error)
                    .disable_auto_dismiss();
            }
            self.wallet_open_attempted = true;
        }

        if wallet_needs_unlock(wallet) {
            ui.add_space(10.0);
            ui.colored_label(
                Color32::from_rgb(200, 150, 50),
                "Wallet is locked. Please unlock to continue.",
            );
            ui.add_space(8.0);
            if ui.button("Unlock Wallet").clicked() {
                self.wallet_unlock_popup.open();
            }
            return action;
        }

        // Advanced: Search type selector
        if self.show_advanced_options {
            let mut wallet_mode_changed = false;
            ui.horizontal(|ui| {
                ui.label("Search type:");
                wallet_mode_changed |= ui
                    .selectable_value(
                        &mut self.wallet_search_mode,
                        WalletIdentitySearchMode::SpecificIndex,
                        "Specific index",
                    )
                    .changed();
                wallet_mode_changed |= ui
                    .selectable_value(
                        &mut self.wallet_search_mode,
                        WalletIdentitySearchMode::UpToIndex,
                        "All up to index",
                    )
                    .changed();
            });
            if wallet_mode_changed {
                self.reset_search();
            }
            ui.add_space(6.0);

            let identity_index_label = match self.wallet_search_mode {
                WalletIdentitySearchMode::SpecificIndex => "Identity index:",
                WalletIdentitySearchMode::UpToIndex => "Search depth to start from:",
            };

            ui.horizontal(|ui| {
                let label = ui.label(identity_index_label);
                ui.add(styled_text_edit_singleline(&mut self.identity_index_input))
                    .labelled_by(label.id);
            });

            match self.wallet_search_mode {
                WalletIdentitySearchMode::SpecificIndex => {
                    ui.label("This is the derivation index used when the identity was created.");
                }
                WalletIdentitySearchMode::UpToIndex => {
                    ui.label(
                        "Searches from index 0 with a rolling five-index lookahead, going deeper each time an identity is found. The number sets the minimum depth to search.",
                    );
                }
            }
        } else {
            // Simple mode: just show explanation and use default
            ui.label("This will search your wallet for any identities created with it.");
            ui.add_space(5.0);
        }

        ui.add_space(10.0);

        let button_label = match self.wallet_search_mode {
            WalletIdentitySearchMode::SpecificIndex => "Search For Identity",
            WalletIdentitySearchMode::UpToIndex => "Search Wallet for Identities",
        };

        // Styled button consistent with other modes
        let mut new_style = (**ui.style()).clone();
        new_style.spacing.button_padding = egui::vec2(10.0, 5.0);
        ui.set_style(new_style);

        let button = egui::Button::new(RichText::new(button_label).color(Color32::WHITE))
            .fill(DashColors::DASH_BLUE)
            .frame(true)
            .corner_radius(3.0);

        if ui.add(button).clicked() {
            // Parse and bound-check the identity index (model validator is the
            // single source of truth for the sane range).
            match self
                .identity_index_input
                .trim()
                .parse::<u32>()
                .ok()
                .map(validate_search_index)
            {
                Some(Ok(identity_index)) => {
                    let wallet_ref = self
                        .selected_wallet
                        .as_ref()
                        .expect("invariant: selected_wallet checked Some above")
                        .clone()
                        .into();
                    action = self.begin_search(match self.wallet_search_mode {
                        WalletIdentitySearchMode::SpecificIndex => {
                            IdentityTask::SearchIdentityFromWallet(wallet_ref, identity_index)
                        }
                        WalletIdentitySearchMode::UpToIndex => {
                            IdentityTask::SearchIdentitiesUpToIndex(wallet_ref, identity_index)
                        }
                    });
                }
                Some(Err(error)) => {
                    self.reset_search();
                    MessageBanner::set_global(
                        self.app_context.egui_ctx(),
                        error.to_string(),
                        MessageType::Error,
                    );
                }
                None => {
                    self.reset_search();
                    MessageBanner::set_global(
                        self.app_context.egui_ctx(),
                        "Enter a whole number for the identity index, then try again.",
                        MessageType::Error,
                    );
                }
            }
        }
        action
    }

    fn render_by_dpns_name(&mut self, ui: &mut Ui) -> AppAction {
        let mut action = AppAction::None;

        ui.label("Look up an identity by its registered DPNS username.");
        ui.add_space(15.0);

        let has_wallets = self.app_context.wallet_context().has_hd_wallets();

        // In simple mode, always try to derive from wallets
        if !self.show_advanced_options {
            self.identity_associated_with_wallet = true;
        }

        // Advanced: Wallet derivation options
        if self.show_advanced_options {
            ui.horizontal(|ui| {
                ui.checkbox(
                    &mut self.identity_associated_with_wallet,
                    "Try to automatically derive private keys from loaded wallet",
                );
                let response = crate::ui::helpers::info_icon_button(
                    ui,
                    "When enabled, Dash Evo Tool scans the selected unlocked wallet (or all unlocked wallets) to find matching keys.",
                );
                if response.clicked() {
                    self.show_pop_up_info = Some(
                        "When enabled, Dash Evo Tool scans the selected unlocked wallet (or all unlocked wallets) to find matching keys."
                            .to_string(),
                    );
                }
            });

            if self.identity_associated_with_wallet && has_wallets {
                self.show_wallet_selector(ui, true);
            }
            ui.add_space(10.0);
        }

        egui::Grid::new("dpns_search_grid")
            .num_columns(2)
            .spacing([10.0, 10.0])
            .show(ui, |ui| {
                let username_label = ui.label("Username:");
                ui.horizontal(|ui| {
                    ui.add(styled_text_edit_singleline(&mut self.dpns_name_input))
                        .labelled_by(username_label.id);
                    ui.label(".dash");
                });
                ui.end_row();
            });

        ui.add_space(5.0);
        ui.label(
            RichText::new("Example: Enter \"alice\" to look up \"alice.dash\"")
                .color(Color32::GRAY),
        );
        ui.add_space(15.0);

        // Search button - styled consistently
        let mut new_style = (**ui.style()).clone();
        new_style.spacing.button_padding = egui::vec2(10.0, 5.0);
        ui.set_style(new_style);

        let name_trimmed = self.dpns_name_input.trim().to_owned();
        let is_valid = !name_trimmed.is_empty() && name_trimmed.len() >= 3;

        let button = egui::Button::new(RichText::new("Search by Username").color(Color32::WHITE))
            .fill(if is_valid {
                DashColors::DASH_BLUE
            } else {
                ComponentStyles::button_disabled_fill(ui.style().visuals.dark_mode)
            })
            .frame(true)
            .corner_radius(3.0);

        if ui.add_enabled(is_valid, button).clicked() {
            // Get the selected wallet seed hash for key derivation
            let selected_wallet_seed_hash = if self.identity_associated_with_wallet {
                self.selected_wallet
                    .as_ref()
                    .map(|wallet| wallet.read_recover().seed_hash())
            } else {
                None
            };

            action = self.begin_search(IdentityTask::SearchIdentityByDpnsName(
                name_trimmed.clone(),
                selected_wallet_seed_hash,
            ));
        }

        if !is_valid && !name_trimmed.is_empty() {
            ui.add_space(5.0);
            ui.label(RichText::new("Username must be at least 3 characters.").color(Color32::GRAY));
        }

        action
    }

    fn load_identity_clicked(&mut self) -> AppAction {
        let selected_wallet_seed_hash = if self.identity_associated_with_wallet {
            self.selected_wallet
                .as_ref()
                .map(|wallet| wallet.read_recover().seed_hash())
        } else {
            None
        };

        let identity_input = IdentityInputToLoad {
            identity_id_input: self.identity_id_input.trim().to_string(),
            identity_type: self.identity_type,
            alias_input: String::new(),
            voting_private_key_input: self.voting_private_key_input.take_secret(),
            owner_private_key_input: self.owner_private_key_input.take_secret(),
            payout_address_private_key_input: self.payout_address_private_key_input.take_secret(),
            keys_input: self
                .keys_input
                .iter_mut()
                .map(|k| k.take_secret())
                .collect(),
            derive_keys_from_wallets: self.identity_associated_with_wallet,
            selected_wallet_seed_hash,
            // Legacy load screen has no password field; the optional load-time
            // encryption (FR-8) is exposed on the new Masternodes load form (B4).
            encryption_password: None,
            // Legacy User re-load: preserve the historical overwrite/upsert
            // behaviour (re-loading to add keys is a supported User workflow).
            load_mode: crate::backend_task::identity::IdentityLoadMode::Overwrite,
            // This screen gates on nothing: the load opens a record of its own
            // rather than adopting one another caller is waiting on.
            load_token: None,
        };

        self.begin_search(IdentityTask::LoadIdentity(identity_input))
    }

    pub fn show_success(&mut self, ui: &mut Ui) -> AppAction {
        let success_text = self
            .success_message
            .clone()
            .unwrap_or_else(|| "Successfully loaded identity.".to_string());

        let action = crate::ui::helpers::show_success_screen(
            ui,
            success_text,
            vec![
                (
                    "Load Another".to_string(),
                    AppAction::Custom("load_another".to_string()),
                ),
                (
                    "Back to Identities Screen".to_string(),
                    AppAction::PopScreenAndRefresh,
                ),
            ],
        );

        // Handle the custom action to reset the form
        if let AppAction::Custom(ref s) = action
            && s == "load_another"
        {
            self.identity_id_input.clear();
            self.voting_private_key_input.clear();
            self.owner_private_key_input.clear();
            self.payout_address_private_key_input.clear();
            self.keys_input = vec![
                PasswordInput::new()
                    .with_hint_text("Private key (WIF or hex)")
                    .with_monospace(),
                PasswordInput::new()
                    .with_hint_text("Private key (WIF or hex)")
                    .with_monospace(),
                PasswordInput::new()
                    .with_hint_text("Private key (WIF or hex)")
                    .with_monospace(),
            ];
            self.identity_index_input.clear();
            self.dpns_name_input.clear();
            self.show_pop_up_info = None;
            self.reset_search();
            return AppAction::None;
        }

        action
    }
}

impl ScreenLike for AddExistingIdentityScreen {
    fn should_suppress_backend_task_error(
        &self,
        context: &BackendTaskContext,
        _error: &TaskError,
    ) -> bool {
        let request = context.interim_request().unwrap_or(context);
        request.dispatch_id().is_some()
            && matches!(request.operation(), BackendTaskContext::IdentityLoad)
            && !self.search_request.owns(request)
    }

    fn display_task_error(&mut self, error: &crate::backend_task::error::TaskError) -> bool {
        if let crate::backend_task::error::TaskError::WalletSearchSkippedNodes { source, .. } =
            error
        {
            let handled = self.display_task_error(source);
            self.success_message = Some(error.to_string());
            return handled;
        }
        if let crate::backend_task::error::TaskError::NodeRequiresMasternodeImport {
            identity_id,
            node_type,
        } = error
        {
            self.refresh_banner.take_and_clear();
            self.add_identity_status = AddIdentityStatus::Error;
            self.blocked_node = Some((*identity_id, *node_type));
            return true;
        }
        false
    }

    fn display_backend_task_error(&mut self, context: &BackendTaskContext, error: &TaskError) {
        if self.search_request.settle(context).is_none() {
            return;
        }
        self.refresh_banner.take_and_clear();
        self.add_identity_status = match error {
            TaskError::NoWalletIdentitiesFound {
                wallet_seed_hash,
                max_index,
            } => AddIdentityStatus::NoWalletMatches {
                wallet_seed_hash: *wallet_seed_hash,
                max_index: *max_index,
            },
            TaskError::WalletIdentityNotFound {
                wallet_seed_hash,
                identity_index,
                ..
            } => AddIdentityStatus::NoIdentityAtIndex {
                wallet_seed_hash: *wallet_seed_hash,
                identity_index: *identity_index,
            },
            _ => AddIdentityStatus::Error,
        };
    }

    fn display_backend_task_result(
        &mut self,
        context: &BackendTaskContext,
        result: BackendTaskSuccessResult,
    ) {
        if let Some(request) = context.interim_request() {
            if self.search_request.owns(request)
                && let BackendTaskSuccessResult::Progress { message, .. } = result
                && let Some(handle) = &self.refresh_banner
            {
                handle.set_message(&message);
            }
            return;
        }
        if self.search_request.settle(context).is_none() {
            return;
        }
        self.refresh_banner.take_and_clear();
        match result {
            BackendTaskSuccessResult::LoadedIdentity { .. } => {
                self.success_message = Some("Successfully loaded identity.".to_string());
                self.add_identity_status = AddIdentityStatus::Complete;
            }
            BackendTaskSuccessResult::IdentitiesLoaded { count } => {
                self.success_message = Some(if count == 1 {
                    "Successfully loaded 1 identity from your wallet.".to_string()
                } else {
                    format!("Successfully loaded {count} identities from your wallet.")
                });
                self.add_identity_status = AddIdentityStatus::Complete;
            }
            _ => {}
        }
    }

    fn pop_on_success(&mut self) {
        self.add_identity_status = AddIdentityStatus::Complete;
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> AppAction {
        let ctx = ui.ctx().clone();
        let ctx = &ctx;
        let mut action = add_top_panel(
            ui,
            &self.app_context,
            vec![
                ("Identities", AppAction::OpenIdentityPicker),
                ("Load Identity", AppAction::None),
            ],
            vec![],
        );

        action |= add_left_panel(
            ui,
            &self.app_context,
            crate::ui::RootScreenType::RootScreenIdentityHub,
        );

        action |= island_central_panel(ui, |ui| {
            let mut inner_action = AppAction::None;

            // Error display is handled by the global MessageBanner

            egui::ScrollArea::vertical()
                .auto_shrink([false; 2])
                .show(ui, |ui| {
                    // Show success screen without the header/description/checkbox
                    if self.add_identity_status == AddIdentityStatus::Complete {
                        inner_action |= self.show_success(ui);
                        return;
                    }

                    // Heading with checkbox on the same line
                    ui.horizontal(|ui| {
                        ui.heading("Load Existing Identity");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .checkbox(&mut self.show_advanced_options, "Show Advanced Options")
                                .changed()
                                && !self.show_advanced_options
                                && self.mode == LoadIdentityMode::Wallet
                                && self.wallet_search_mode
                                    == WalletIdentitySearchMode::SpecificIndex
                            {
                                self.reset_search();
                            }
                        });
                    });
                    ui.add_space(5.0);
                    ui.label("Load an identity that already exists on Dash Platform.");
                    ui.add_space(crate::ui::theme::Spacing::SM);
                    ui.label("To withdraw credits from a masternode or evonode, load it in Masternodes → Nodes with its payout or owner key.");
                    if !FeatureGate::Masternodes.is_available(&self.app_context) {
                        ui.label("To show Masternodes, select Expert view in Settings.");
                    }
                    ui.add_space(15.0);

                    if let Some((identity_id, node_type)) = self.blocked_node {
                        if let Some(summary) = &self.success_message {
                            ui.label(summary);
                        }
                        ui.label("This identity belongs to a masternode or evonode. Load it in Masternodes → Nodes with its payout or owner key.");
                        if FeatureGate::Masternodes.is_available(&self.app_context) {
                            if crate::ui::components::styled::StyledButton::new("Open Masternodes").show(ui).clicked() {
                                inner_action = AppAction::OpenMasternodeImport { identity_id, node_type };
                            }
                        } else {
                            ui.label("In Settings, select Expert view, then open Masternodes → Nodes to load this node.");
                        }
                        return;
                    }

                    let mut mode_changed = false;
                    ui.horizontal(|ui| {
                        for mode in [
                            LoadIdentityMode::IdentityId,
                            LoadIdentityMode::Wallet,
                            LoadIdentityMode::DpnsName,
                        ] {
                            mode_changed |= ui
                                .selectable_value(&mut self.mode, mode, mode.tab_label())
                                .changed();
                        }
                    });
                    ui.add_space(6.0);
                    let dark_mode = ui.style().visuals.dark_mode;
                    ui.label(
                        RichText::new(self.mode.description())
                            .small()
                            .color(DashColors::text_secondary(dark_mode)),
                    );
                    ui.add_space(15.0);

                    if mode_changed {
                        self.reset_search();
                    }

                    match self.mode {
                        LoadIdentityMode::IdentityId => {
                            inner_action |= self.render_by_identity(ui);
                        }
                        LoadIdentityMode::Wallet => {
                            if let AddIdentityStatus::NoWalletMatches {
                                wallet_seed_hash,
                                max_index,
                            } = self.add_identity_status
                                && self.selected_wallet_seed_hash() == Some(wallet_seed_hash)
                            {
                                // Simple mode has no range control to point at.
                                ui.label(if self.show_advanced_options {
                                    TaskError::NoWalletIdentitiesFound {
                                        wallet_seed_hash,
                                        max_index,
                                    }
                                    .to_string()
                                } else {
                                    format!("No identities were found up to wallet index {max_index}. To search higher indexes, turn on Show Advanced Options.")
                                });
                            }
                            if let AddIdentityStatus::NoIdentityAtIndex {
                                wallet_seed_hash,
                                identity_index,
                            } = self.add_identity_status
                                && self.selected_wallet_seed_hash() == Some(wallet_seed_hash)
                            {
                                let wallet = crate::model::wallet::meta::wallet_label(
                                    &self
                                        .app_context
                                        .wallet_context()
                                        .hd_alias(&wallet_seed_hash)
                                        .unwrap_or_default(),
                                    &wallet_seed_hash,
                                );
                                ui.label(format!(
                                    "No identity was found at index {identity_index} of wallet \"{wallet}\". Check the index, or choose \"All up to index\" to search a range."
                                ));
                            }
                            let wallets_len = self.app_context.wallet_context().hd_count();
                            inner_action |= self.render_by_wallet(ui, wallets_len);
                        }
                        LoadIdentityMode::DpnsName => {
                            inner_action |= self.render_by_dpns_name(ui);
                        }
                    }

                    // Status display is handled by the global MessageBanner
                });

            inner_action
        });

        // Show the popup window if `show_popup` is true
        if let Some(show_pop_up_info_text) = self.show_pop_up_info.clone() {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    let mut popup = InfoPopup::new(
                        egui::Id::unique("load_identity_info_popup"),
                        "Load Identity Information",
                        &show_pop_up_info_text,
                    );
                    if popup.show(ui).inner {
                        self.show_pop_up_info = None;
                    }
                });
        }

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
mod wallet_search_readiness_tests {
    use super::*;
    use crate::backend_task::TaskResult;
    use crate::context::test_support::test_app_context;
    use crate::model::secret::Secret;
    use crate::model::spv_status::SpvStatus;
    use crate::test_support::harness_builder_with_app_fonts;
    use crate::utils::egui_mpsc::SenderAsync;
    use egui_kittest::kittest::Queryable;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn registration_feedback_abandoned_wallet_search_retires_its_progress() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app_context(dir.path());
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(256);
        app.ensure_wallet_backend(SenderAsync::new(tx, app.egui_ctx().clone()))
            .await
            .unwrap();
        app.wallet_backend()
            .unwrap()
            .mark_quorum_keys_ready_for_test();
        let wallet = Arc::new(RwLock::new(
            crate::model::wallet::test_support::open_wallet(),
        ));
        let hash = wallet.read_recover().seed_hash();
        app.wallet_context().insert_test_wallet(hash, wallet);
        let mut screen = AddExistingIdentityScreen::new(&app);
        screen.show_advanced_options = true;
        screen.mode = LoadIdentityMode::Wallet;
        screen.wallet_search_mode = WalletIdentitySearchMode::UpToIndex;
        screen.identity_index_input = "5".into();
        let mut harness = harness_builder_with_app_fonts()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_ui_state(
                |ui, screen: &mut AddExistingIdentityScreen| {
                    screen.ui(ui);
                },
                screen,
            );
        harness.run_steps(2);
        for (start, switch) in [
            ("Search Wallet for Identities", "Specific index"),
            ("Search For Identity", "My username"),
        ] {
            harness.get_by_label(start).click();
            harness.run_steps(2);
            let progress = harness.state().refresh_banner.clone().unwrap();
            let request = harness.state().search_request.context().unwrap().clone();
            harness.get_by_label(switch).click();
            harness.run_steps(2);
            assert!(
                !progress.is_live(),
                "old progress survived switching to {switch}"
            );
            harness.state_mut().display_backend_task_result(
                &BackendTaskContext::Interim {
                    network: app.network(),
                    request: Box::new(request.clone()),
                },
                BackendTaskSuccessResult::Progress {
                    message: "Old progress".into(),
                    current: 1,
                    total: 3,
                },
            );
            harness.state_mut().display_backend_task_error(
                &request,
                &TaskError::NoWalletIdentitiesFound {
                    wallet_seed_hash: hash,
                    max_index: 5,
                },
            );
            assert!(harness.state().refresh_banner.is_none());
        }
        harness.get_by_label("From my wallet").click();
        harness.run_steps(2);
        harness.state_mut().identity_index_input = "invalid".into();
        harness.get_by_label("Search For Identity").click();
        harness.run_steps(2);
        assert!(harness.state().refresh_banner.is_none());
        app.wallet_backend().unwrap().shutdown().await;
    }

    #[test]
    fn creator_review_feedback_closing_a_search_retires_only_its_progress() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app_context(dir.path());
        let mut first = AddExistingIdentityScreen::new(&app);
        let mut second = AddExistingIdentityScreen::new(&app);
        first.begin_search(IdentityTask::SearchIdentityByDpnsName("first".into(), None));
        second.begin_search(IdentityTask::SearchIdentityByDpnsName(
            "second".into(),
            None,
        ));
        let first_progress = first.refresh_banner.clone().unwrap();
        let second_progress = second.refresh_banner.clone().unwrap();
        drop(first);
        assert!(!first_progress.is_live());
        assert!(second_progress.is_live());
        drop(second);
        assert!(!second_progress.is_live());
    }

    #[test]
    fn creator_review_feedback_empty_search_belongs_to_the_searched_wallet() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app_context(dir.path());
        let mut screen = AddExistingIdentityScreen::new(&app);
        let wallet = || {
            Arc::new(RwLock::new(
                crate::model::wallet::test_support::open_wallet_on(
                    crate::test_support::keys::seed(),
                ),
            ))
        };
        screen.selected_wallet = Some(wallet());
        screen.mode = LoadIdentityMode::Wallet;
        let request = screen.begin_search_for_test(IdentityTask::SearchIdentitiesUpToIndex(
            screen.selected_wallet.clone().unwrap().into(),
            5,
        ));
        let error = TaskError::NoWalletIdentitiesFound {
            wallet_seed_hash: screen.selected_wallet_seed_hash().unwrap(),
            max_index: 5,
        };
        screen.selected_wallet = Some(wallet());
        screen.display_backend_task_error(&request, &error);
        let mut harness = harness_builder_with_app_fonts()
            .with_size(egui::vec2(1000.0, 800.0))
            .build_ui_state(
                |ui, screen: &mut AddExistingIdentityScreen| {
                    screen.ui(ui);
                },
                screen,
            );
        harness.run_steps(2);
        assert!(harness.query_by_label(&error.to_string()).is_none());
    }

    #[test]
    fn creator_feedback_wallet_search_with_no_matches_stays_on_its_form() {
        use crate::ui::task_feedback::{self, Feedback, ResultDelivery};
        let dir = tempfile::tempdir().unwrap();
        let app = test_app_context(dir.path());
        let mut screen = AddExistingIdentityScreen::new(&app);
        screen.selected_wallet = Some(Arc::new(RwLock::new(
            crate::model::wallet::test_support::open_wallet(),
        )));
        screen.mode = LoadIdentityMode::Wallet;
        let request = screen.begin_search_for_test(IdentityTask::SearchIdentitiesUpToIndex(
            screen.selected_wallet.clone().unwrap().into(),
            5,
        ));
        let error = TaskError::NoWalletIdentitiesFound {
            wallet_seed_hash: screen.selected_wallet_seed_hash().unwrap(),
            max_index: 5,
        };
        let feedback = Feedback {
            ctx: app.egui_ctx(),
            active_network: app.network,
            contexts: &Default::default(),
            delivery: ResultDelivery {
                sender_in_view: false,
                sender_gone: false,
            },
        };
        assert!(task_feedback::on_error(&feedback, &request, &error));
        screen.display_backend_task_error(&request, &error);
        assert!(screen.refresh_banner.is_none());
        let mut harness = harness_builder_with_app_fonts()
            .with_size(egui::vec2(1000.0, 800.0))
            .build_ui_state(
                |ui, screen: &mut AddExistingIdentityScreen| {
                    screen.ui(ui);
                },
                screen,
            );
        harness.run_steps(2);
        // Simple mode has no range control, so the hint names the way to one.
        let simple = "No identities were found up to wallet index 5. To search higher indexes, turn on Show Advanced Options.";
        assert!(harness.query_by_label(simple).is_some());
        assert!(harness.query_by_label(&error.to_string()).is_none());
        harness.get_by_label("My username").click();
        harness.run_steps(2);
        // Changing the search mode discards previous search results.
        assert!(harness.query_by_label(simple).is_none());
    }

    /// Fails a specific-index search of the selected wallet as AppState does.
    /// Returns whether the failure was quiet, and the form after it.
    fn failed_index_search(
        app: &Arc<AppContext>,
        error: impl FnOnce(WalletSeedHash) -> TaskError,
    ) -> (bool, AddExistingIdentityScreen) {
        use crate::ui::task_feedback::{self, Feedback, ResultDelivery};
        let mut screen = AddExistingIdentityScreen::new(app);
        screen.selected_wallet = Some(Arc::new(RwLock::new(
            crate::model::wallet::test_support::open_wallet(),
        )));
        screen.mode = LoadIdentityMode::Wallet;
        let request = screen.begin_search_for_test(IdentityTask::SearchIdentityFromWallet(
            screen.selected_wallet.clone().unwrap().into(),
            7,
        ));
        let error = error(screen.selected_wallet_seed_hash().unwrap());
        let feedback = Feedback {
            ctx: app.egui_ctx(),
            active_network: app.network,
            contexts: &Default::default(),
            delivery: ResultDelivery {
                sender_in_view: false,
                sender_gone: false,
            },
        };
        let quiet = task_feedback::on_error(&feedback, &request, &error);
        screen.display_backend_task_error(&request, &error);
        (quiet, screen)
    }

    #[test]
    fn an_empty_index_search_is_reported_on_its_form() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app_context(dir.path());
        let (quiet, screen) =
            failed_index_search(&app, |wallet_seed_hash| TaskError::WalletIdentityNotFound {
                identity_index: 7,
                auth_key_count: 12,
                wallet_seed_hash,
            });
        assert!(quiet, "an empty search raised a global error");
        assert!(screen.add_identity_status != AddIdentityStatus::Error);
        let wallet = crate::model::wallet::meta::wallet_label(
            "",
            &screen.selected_wallet_seed_hash().unwrap(),
        );
        let mut harness = harness_builder_with_app_fonts()
            .with_size(egui::vec2(1000.0, 800.0))
            .build_ui_state(
                |ui, screen: &mut AddExistingIdentityScreen| {
                    screen.ui(ui);
                },
                screen,
            );
        harness.run_steps(2);
        let shown = harness
            .query_by_label_contains("index 7")
            .expect("the form reports the empty index");
        assert!(format!("{shown:?}").contains(&wallet), "{shown:?}");
    }

    #[test]
    fn a_failed_index_search_stays_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app_context(dir.path());
        let (quiet, screen) = failed_index_search(&app, |_| {
            TaskError::from(dash_sdk::Error::Generic("connection lost".into()))
        });
        assert!(!quiet);
        assert!(screen.add_identity_status == AddIdentityStatus::Error);
    }

    async fn locked_wallet_waits_for_readiness(status: SpvStatus, guidance: &str) {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = test_app_context(dir.path());
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(256);
        ctx.ensure_wallet_backend(SenderAsync::new(tx, ctx.egui_ctx().clone()))
            .await
            .expect("offline backend");
        ctx.connection_status().set_spv_status(status);
        let seed = crate::test_support::keys::seed();
        let password = Secret::new(hex::encode(crate::test_support::keys::seed()));
        let mut wallet = Wallet::new_from_seed(
            seed,
            Network::Testnet,
            Some("Main".to_string()),
            Some(&password),
        )
        .expect("protected wallet");
        wallet.wallet_seed.close();
        let wallet = Arc::new(RwLock::new(wallet));
        ctx.wallet_context()
            .insert_test_wallet(wallet.read_recover().seed_hash(), wallet.clone());
        let screen = AddExistingIdentityScreen::new(&ctx);
        let mut harness = harness_builder_with_app_fonts()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_ui_state(
                |ui, screen: &mut AddExistingIdentityScreen| {
                    assert!(matches!(screen.ui(ui), AppAction::None));
                },
                screen,
            );
        harness.run_steps(2);
        harness.get_by_label("From my wallet").click();
        harness.run_steps(3);

        assert!(
            harness.query_by_label_contains(guidance).is_some(),
            "the wallet form must explain readiness before asking for a password"
        );
        assert!(harness.query_by_label("Unlock Wallet").is_none());
        assert!(
            harness
                .query_by_label("Search Wallet for Identities")
                .is_none()
        );
        assert!(wallet_needs_unlock(&wallet));

        ctx.wallet_backend()
            .expect("backend wired")
            .mark_quorum_keys_ready_for_test();
        harness.run_steps(3);
        assert!(harness.query_by_label_contains(guidance).is_none());
        harness.get_by_label("Unlock Wallet").click();
        harness.run_steps(3);
        assert!(harness.state().wallet_unlock_popup.is_open());
        harness.get_by_label("Unlock");
        assert!(wallet_needs_unlock(&wallet));

        // Disconnect re-arms the backend's quorum-key gate, not just SPV status.
        ctx.wallet_backend()
            .expect("backend wired")
            .stop_in_place()
            .await;
        ctx.connection_status().set_spv_status(status);
        assert_ne!(
            ctx.wallet_identity_discovery_readiness(),
            DiscoveryReadiness::Ready
        );
        harness.run_steps(3);
        assert!(
            !harness.state().wallet_unlock_popup.is_open(),
            "losing search readiness must close the open password prompt"
        );
        assert!(harness.query_by_label_contains(guidance).is_some());
        assert!(harness.query_by_label("Unlock").is_none());
        assert!(harness.query_by_label("Unlock Wallet").is_none());
        drop(harness);
        assert!(wallet_needs_unlock(&wallet));
        ctx.wallet_backend()
            .expect("backend wired")
            .shutdown()
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disconnected_wallet_form_gates_unlock_and_closes_popup_on_readiness_loss() {
        locked_wallet_waits_for_readiness(
            SpvStatus::Stopped,
            "Make sure you are connected to the wallet's network",
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn syncing_wallet_form_gates_unlock_and_closes_popup_on_readiness_loss() {
        locked_wallet_waits_for_readiness(
            SpvStatus::Syncing,
            "Connect to the wallet's network if needed",
        )
        .await;
    }
}

#[cfg(test)]
mod load_identity_mode_tests {
    use super::LoadIdentityMode;

    const ALL_MODES: [LoadIdentityMode; 3] = [
        LoadIdentityMode::IdentityId,
        LoadIdentityMode::Wallet,
        LoadIdentityMode::DpnsName,
    ];

    /// Exhaustive over the enum so a new mode forces a copy decision here
    /// instead of an unlabeled tab.
    #[test]
    fn tab_label_and_description_are_jargon_free_for_every_mode() {
        for mode in ALL_MODES {
            let label = mode.tab_label();
            let description = mode.description();
            assert!(!label.is_empty());
            assert!(
                description.ends_with('.'),
                "description should be a complete sentence: {description}"
            );
            for jargon in ["asset lock", "derivation path", "BIP", "SDK"] {
                assert!(
                    !description.to_lowercase().contains(&jargon.to_lowercase()),
                    "description must not leak jargon ({jargon}): {description}"
                );
            }
        }
    }
}

#[cfg(test)]
mod wallet_picker_tests {
    use super::*;
    use crate::context::test_support::{bare_user_identity, test_app_context};
    use crate::test_support::harness_builder_with_app_fonts;
    use crate::ui::components::message_banner::global_banner_texts;
    use crate::wallet_backend::DetKv;
    use crate::wallet_backend::kv_test_support::{FailingKv, InMemoryKv};
    use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
    use egui_kittest::kittest::Queryable;

    const BALANCES_UNREADABLE: &str = "Could not read the balances of your identities, so the wallet totals here do not include them. Reopen this screen to try again.";

    /// A context holding one wallet named "Main".
    fn context_with_main_wallet(dir: &std::path::Path) -> (Arc<AppContext>, WalletSeedHash) {
        let seed_71 = crate::test_support::keys::seed();
        let ctx = test_app_context(dir);
        let wallet =
            Wallet::new_from_seed(seed_71, Network::Testnet, Some("Main".to_string()), None)
                .expect("wallet");
        let seed_hash = wallet.seed_hash();
        ctx.wallet_context()
            .insert_test_wallet(seed_hash, Arc::new(RwLock::new(wallet)));
        (ctx, seed_hash)
    }

    /// Render the screen and return what hovering the wallet picker shows.
    fn picker_breakdown(screen: &mut AddExistingIdentityScreen, closed_text: &str) -> Vec<String> {
        let mut harness = harness_builder_with_app_fonts()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_ui(|ui| {
                screen.ui(ui);
            });
        harness.run_steps(2);
        harness.get_by_value(closed_text).hover();
        // Step past the tooltip delay.
        harness.run_steps(30);
        ["Core", "Platform", "Shielded", "Identities"]
            .into_iter()
            .filter(|kind| {
                harness
                    .query_all_by_label_contains(&format!("{kind}: "))
                    .next()
                    .is_some()
            })
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn identity_balances_count_towards_the_wallets_total() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (ctx, seed_hash) = context_with_main_wallet(dir.path());
        ctx.set_det_kv_override_for_test(DetKv::from_store(Arc::new(InMemoryKv::default())));
        let mut identity = bare_user_identity(Identifier::from([9; 32]), Network::Testnet);
        // 0.5 DASH in credits.
        identity.identity.set_balance(50_000_000_000);
        ctx.insert_local_qualified_identity(&identity, &Some((seed_hash, 0)))
            .expect("store identity");

        let mut screen = AddExistingIdentityScreen::new(&ctx);
        screen.show_advanced_options = true;

        assert_eq!(
            picker_breakdown(&mut screen, "HD: Main — 0.5000 DASH"),
            ["Core", "Platform", "Shielded", "Identities"]
        );
        assert!(!global_banner_texts(ctx.egui_ctx()).contains(&BALANCES_UNREADABLE.to_string()));
    }

    /// Identity balances that cannot be read are announced and left out, so
    /// the picker never presents an understated total as the full picture.
    #[test]
    fn unreadable_identity_balances_are_announced_and_left_out_of_the_picker() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (ctx, _seed_hash) = context_with_main_wallet(dir.path());
        let store = Arc::new(FailingKv::default());
        ctx.set_det_kv_override_for_test(DetKv::from_store(store.clone()));
        store.fail_all_reads(true);

        let mut screen = AddExistingIdentityScreen::new(&ctx);
        screen.show_advanced_options = true;
        store.fail_all_reads(false);

        assert!(
            global_banner_texts(ctx.egui_ctx()).contains(&BALANCES_UNREADABLE.to_string()),
            "the user must be told the totals leave identity balances out"
        );
        // The screen stays usable: the picker still lists the wallet.
        assert_eq!(
            picker_breakdown(&mut screen, "HD: Main — 0.0000 DASH"),
            ["Core", "Platform", "Shielded"],
            "an unreadable kind must not be shown as a zero balance"
        );
    }
}

#[cfg(test)]
mod node_import_handoff_tests {
    use super::*;
    use crate::backend_task::error::TaskError;
    use crate::context::test_support::test_app_context;
    use crate::model::user_role::UserRole;
    use egui_kittest::{Harness, kittest::Queryable};

    #[test]
    fn node_import_rolling_summary_reuses_blocked_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_app_context(dir.path());
        let id = Identifier::from([42; 32]);
        for stored in [0, 2] {
            let mut screen = AddExistingIdentityScreen::new(&ctx);
            let error = TaskError::WalletSearchSkippedNodes {
                stored,
                skipped: 3,
                source: Box::new(TaskError::NodeRequiresMasternodeImport {
                    identity_id: id,
                    node_type: IdentityType::Evonode,
                }),
            };
            assert!(screen.display_task_error(&error));
            assert_eq!(screen.blocked_node, Some((id, IdentityType::Evonode)));
            assert_eq!(screen.success_message, Some(error.to_string()));
            assert!(matches!(
                screen.add_identity_status,
                AddIdentityStatus::Error
            ));
        }
    }

    #[test]
    fn node_import_block_respects_role_and_hands_off_public_fields() {
        for role in [UserRole::Everyday, UserRole::Power] {
            let dir = tempfile::tempdir().unwrap();
            let ctx = test_app_context(dir.path());
            ctx.set_user_role(role);
            let id = Identifier::from([42; 32]);
            let mut screen = AddExistingIdentityScreen::new(&ctx);
            assert!(
                screen.display_task_error(&TaskError::NodeRequiresMasternodeImport {
                    identity_id: id,
                    node_type: IdentityType::Evonode,
                })
            );
            let mut handoff = None;
            let mut harness = Harness::builder()
                .with_context_setup(|ctx| {
                    ctx.set_fonts(crate::bundled::fonts().expect("bundled fonts load"));
                })
                .with_size(egui::vec2(1200.0, 900.0))
                .build_ui(|ui| {
                    if let AppAction::OpenMasternodeImport {
                        identity_id,
                        node_type,
                    } = screen.ui(ui)
                    {
                        handoff = Some((identity_id, node_type));
                    }
                });
            harness.run_steps(2);
            assert!(
                harness
                    .query_by_label("Identity ID & private key")
                    .is_none()
            );
            if role == UserRole::Power {
                harness.get_by_label("Open Masternodes").click();
                harness.run_steps(2);
            } else {
                assert!(harness.query_by_label("Open Masternodes").is_none());
                harness.get_by_label("In Settings, select Expert view, then open Masternodes → Nodes to load this node.");
            }
            drop(harness);
            assert_eq!(
                handoff,
                (role == UserRole::Power).then_some((id, IdentityType::Evonode))
            );
        }
    }
}
