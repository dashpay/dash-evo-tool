use crate::app::AppAction;
use crate::backend_task::error::TaskError;
use crate::backend_task::identity::IdentityTask;
use crate::backend_task::{BackendTask, BackendTaskContext, BackendTaskSuccessResult, FeeResult};
use crate::context::AppContext;
use crate::model::amount::Amount;
use crate::model::fee_estimation::format_credits_as_dash;
use crate::model::identity_key_limits::parse_contract_bounds;
use crate::model::identity_key_limits::{
    KeyLimitsError, contract_bounds_allowed, key_with_limits, limits_allowed, new_key_limits,
    parse_key_validity_days,
};
use crate::model::identity_key_usability::now_ms;
use crate::model::key_input::decode_hex_secret;
use crate::model::qualified_identity::QualifiedIdentity;
use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
use crate::model::wallet::Wallet;
use crate::ui::components::amount_input::AmountInput;
use crate::ui::components::component_trait::{Component, ComponentResponse};
use crate::ui::components::left_panel::add_left_panel;
use crate::ui::components::password_input::PasswordInput;
use crate::ui::components::styled::styled_text_edit_singleline;
use crate::ui::components::styled::{StyledButton, island_central_panel};
use crate::ui::components::top_panel::add_top_panel;
use crate::ui::components::wallet_unlock_popup::{
    WalletUnlockPopup, WalletUnlockResult, try_open_wallet_no_password, wallet_needs_unlock,
};
use crate::ui::components::{BannerHandle, MessageBanner, OptionBannerExt, ResultBannerExt};
use crate::ui::identity::get_selected_wallet;
use crate::ui::state::PendingRequest;
use crate::ui::state::derived_key_chooser::{ChooserStatus, DerivedKeyChooser};
use crate::ui::theme::{DashColors, ResponseExt};
use crate::ui::{MessageType, ScreenLike};
use bip39::rand::{SeedableRng, rngs::StdRng};
use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
use dash_sdk::dpp::fee::Credits;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::hash::IdentityPublicKeyHashMethodsV0;
use dash_sdk::dpp::identity::identity_public_key::v0::IdentityPublicKeyV0;
use dash_sdk::dpp::identity::{KeyType, Purpose, SecurityLevel};
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
#[cfg(test)]
use dash_sdk::dpp::prelude::Identifier;
use eframe::egui::{self, Frame, Margin};
use egui::{Color32, RichText, Ui};
use std::sync::{Arc, RwLock};
use zeroize::Zeroizing;

#[derive(PartialEq)]
pub enum AddKeyStatus {
    NotStarted,
    WaitingForResult,
    Error,
    /// The key was added on the network but could not be saved on this
    /// device; the screen keeps its private key on hand to copy.
    KeyOnNetworkNotSaved,
    /// A wallet-derived key was added on the network but could not be saved
    /// on this device. There is no private key to copy: the wallet derives it
    /// again.
    DerivedKeyOnNetworkNotSaved,
    Complete,
}

impl AddKeyStatus {
    /// The add reached the network but nothing was saved on this device.
    fn is_on_network_not_saved(&self) -> bool {
        matches!(
            self,
            Self::KeyOnNetworkNotSaved | Self::DerivedKeyOnNetworkNotSaved
        )
    }
}

/// The screen state for `error` when it means the new key is already on the
/// network but was not saved on this device, or `None` for any other error.
/// For a user-entered key the private key in the form may be the only copy
/// there is; a wallet-derived key has none to keep.
fn on_network_not_saved_status(error: &TaskError) -> Option<AddKeyStatus> {
    match error {
        TaskError::IdentityKeyAddedButNotSaved { .. }
        | TaskError::IdentityKeyAddedButNotSavedWhileProtected
        | TaskError::IdentityKeyAddedButSlotOccupied
        | TaskError::IdentityKeyAddedButIdentityUnloaded => {
            Some(AddKeyStatus::KeyOnNetworkNotSaved)
        }
        TaskError::DerivedIdentityKeyAddedButNotSaved { .. }
        | TaskError::DerivedIdentityKeyAddedButIdentityUnloaded => {
            Some(AddKeyStatus::DerivedKeyOnNetworkNotSaved)
        }
        _ => None,
    }
}

/// The read-only field holding the key the last add submitted.
fn submitted_private_key_field() -> PasswordInput {
    PasswordInput::new()
        .with_char_limit(64)
        .with_monospace()
        .with_read_only()
}

pub struct AddKeyScreen {
    pub identity: QualifiedIdentity,
    pub app_context: Arc<AppContext>,
    private_key_input: PasswordInput,
    /// The private key as submitted with the last add, read-only. The rescue
    /// view shows and copies this rather than the editable form field, so an
    /// edit after the submit cannot change the key the user is told to keep.
    submitted_private_key: PasswordInput,
    /// "Create from wallet" state: availability, slot load and selection.
    derivation: DerivedKeyChooser,
    /// The next error routed to `display_message` belongs to the chooser's own
    /// warm task (already handled in `display_backend_task_error`), not to a
    /// key submission. `AppState` calls `display_message` right after
    /// `display_backend_task_error` for an unhandled error, and this screen
    /// never handles or suppresses one, so the flag is always consumed.
    warm_error_pending: bool,
    /// The error being routed belongs to this screen's own key add, as told
    /// by `display_backend_task_error` (always called first). Other tasks'
    /// errors — e.g. a scheduled-vote sweep — can arrive mid-add and must not
    /// end it or drop the submitted key.
    add_error_pending: bool,
    /// The dispatch of this screen's in-flight add. Only outcomes carrying it
    /// settle the add: an add of the same identity left running by a closed
    /// Add Key screen reaches this screen too, since results go to the
    /// visible screen.
    add_dispatch: PendingRequest,
    /// The slot chooser was rendered this frame. A slot load (which may open
    /// the wallet's secret prompt) is dispatched only then — never while the
    /// wallet-locked notice or the success page hides the chooser.
    derivation_visible: bool,
    key_type: KeyType,
    purpose: Purpose,
    security_level: SecurityLevel,
    add_key_status: AddKeyStatus,
    selected_wallet: Option<Arc<RwLock<Wallet>>>,
    wallet_unlock_popup: WalletUnlockPopup,
    wallet_open_attempted: bool,
    contract_id_input: String,
    document_type_input: String,
    enable_contract_bounds: bool,
    // Fee result from completed operation
    completed_fee_result: Option<FeeResult>,
    refresh_banner: Option<BannerHandle>,
    /// Give the key a spending limit (protocol version 14 key limits).
    enable_budget: bool,
    budget_input: Option<AmountInput>,
    budget: Option<Amount>,
    /// Give the key an expiry, this many days from now.
    enable_expiry: bool,
    validity_days_input: String,
    /// Why the number of days is not valid, shown under the field.
    validity_days_error: Option<String>,
}

impl AddKeyScreen {
    pub fn new(identity: QualifiedIdentity, app_context: &Arc<AppContext>) -> Self {
        let identity_clone = identity.clone();
        let selected_key = identity_clone.identity_update_signing_key();
        let selected_wallet = selected_key
            .map_or(Ok(None), |key| {
                get_selected_wallet(&identity, None, Some(key))
            })
            .or_show_error(app_context.egui_ctx())
            .unwrap_or(None);
        let derivation = DerivedKeyChooser::new(app_context, &identity, KeyType::ECDSA_SECP256K1);

        Self {
            identity,
            app_context: app_context.clone(),
            derivation,
            warm_error_pending: false,
            add_error_pending: false,
            derivation_visible: false,
            private_key_input: PasswordInput::new()
                .with_hint_text("Private key (hex)")
                .with_char_limit(64)
                .with_monospace(),
            submitted_private_key: submitted_private_key_field(),
            add_dispatch: PendingRequest::default(),
            key_type: KeyType::ECDSA_SECP256K1,
            purpose: Purpose::AUTHENTICATION,
            security_level: SecurityLevel::HIGH,
            add_key_status: AddKeyStatus::NotStarted,
            selected_wallet,
            wallet_unlock_popup: WalletUnlockPopup::new(),
            wallet_open_attempted: false,
            contract_id_input: String::new(),
            document_type_input: String::new(),
            enable_contract_bounds: false,
            completed_fee_result: None,
            refresh_banner: None,
            enable_budget: false,
            budget_input: None,
            budget: None,
            enable_expiry: false,
            validity_days_input: String::new(),
            validity_days_error: None,
        }
    }

    /// Create a new AddKeyScreen pre-configured for adding a DashPay ENCRYPTION key.
    /// This is required for sending contact requests.
    pub fn new_for_dashpay_encryption(
        identity: QualifiedIdentity,
        app_context: &Arc<AppContext>,
    ) -> Self {
        let identity_clone = identity.clone();
        let selected_key = identity_clone.identity_update_signing_key();
        let selected_wallet = selected_key
            .map_or(Ok(None), |key| {
                get_selected_wallet(&identity, None, Some(key))
            })
            .or_show_error(app_context.egui_ctx())
            .unwrap_or(None);
        let derivation = DerivedKeyChooser::new(app_context, &identity, KeyType::ECDSA_SECP256K1);

        let dashpay_contract_id = app_context
            .dashpay_contract()
            .id()
            .to_string(Encoding::Base58);

        Self {
            identity,
            app_context: app_context.clone(),
            derivation,
            warm_error_pending: false,
            add_error_pending: false,
            derivation_visible: false,
            private_key_input: PasswordInput::new()
                .with_hint_text("Private key (hex)")
                .with_char_limit(64)
                .with_monospace(),
            submitted_private_key: submitted_private_key_field(),
            add_dispatch: PendingRequest::default(),
            key_type: KeyType::ECDSA_SECP256K1,
            purpose: Purpose::ENCRYPTION,
            security_level: SecurityLevel::MEDIUM,
            add_key_status: AddKeyStatus::NotStarted,
            selected_wallet,
            wallet_unlock_popup: WalletUnlockPopup::new(),
            wallet_open_attempted: false,
            contract_id_input: dashpay_contract_id,
            document_type_input: String::new(),
            enable_contract_bounds: true,
            completed_fee_result: None,
            refresh_banner: None,
            enable_budget: false,
            budget_input: None,
            budget: None,
            enable_expiry: false,
            validity_days_input: String::new(),
            validity_days_error: None,
        }
    }

    /// Create a new AddKeyScreen pre-configured for adding a DashPay DECRYPTION key.
    /// This is required for receiving contact requests.
    pub fn new_for_dashpay_decryption(
        identity: QualifiedIdentity,
        app_context: &Arc<AppContext>,
    ) -> Self {
        let identity_clone = identity.clone();
        let selected_key = identity_clone.identity_update_signing_key();
        let selected_wallet = selected_key
            .map_or(Ok(None), |key| {
                get_selected_wallet(&identity, None, Some(key))
            })
            .or_show_error(app_context.egui_ctx())
            .unwrap_or(None);
        let derivation = DerivedKeyChooser::new(app_context, &identity, KeyType::ECDSA_SECP256K1);

        let dashpay_contract_id = app_context
            .dashpay_contract()
            .id()
            .to_string(Encoding::Base58);

        Self {
            identity,
            app_context: app_context.clone(),
            derivation,
            warm_error_pending: false,
            add_error_pending: false,
            derivation_visible: false,
            private_key_input: PasswordInput::new()
                .with_hint_text("Private key (hex)")
                .with_char_limit(64)
                .with_monospace(),
            submitted_private_key: submitted_private_key_field(),
            add_dispatch: PendingRequest::default(),
            key_type: KeyType::ECDSA_SECP256K1,
            purpose: Purpose::DECRYPTION,
            security_level: SecurityLevel::MEDIUM,
            add_key_status: AddKeyStatus::NotStarted,
            selected_wallet,
            wallet_unlock_popup: WalletUnlockPopup::new(),
            wallet_open_attempted: false,
            contract_id_input: dashpay_contract_id,
            document_type_input: String::new(),
            enable_contract_bounds: true,
            completed_fee_result: None,
            refresh_banner: None,
            enable_budget: false,
            budget_input: None,
            budget: None,
            enable_expiry: false,
            validity_days_input: String::new(),
            validity_days_error: None,
        }
    }

    fn validate_and_add_key(&mut self) -> AppAction {
        let mut app_action = AppAction::None;
        let contract_bounds = match parse_contract_bounds(
            self.enable_contract_bounds,
            &self.contract_id_input,
            &self.document_type_input,
        ) {
            Ok(bounds) => bounds,
            Err(error) => {
                self.add_key_status = AddKeyStatus::Error;
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    error.to_string(),
                    MessageType::Error,
                );
                return app_action;
            }
        };

        // A mistyped number of days is a note under its field, not an error
        // for the whole screen.
        if self.limits_offered()
            && self.enable_expiry
            && let Err(error) = parse_key_validity_days(&self.validity_days_input)
        {
            self.validity_days_error = Some(error.to_string());
            return app_action;
        }

        let limits = match self.requested_limits() {
            Ok(limits) => limits,
            Err(error) => {
                self.add_key_status = AddKeyStatus::Error;
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    error.to_string(),
                    MessageType::Error,
                );
                return app_action;
            }
        };

        if self.derivation.derived() {
            let Some(index) = self.derivation.submit() else {
                return app_action;
            };
            // A literal: the key setters cannot bind a key to a contract.
            let new_key = IdentityPublicKeyV0 {
                id: 0,
                key_type: self.key_type,
                purpose: self.purpose,
                security_level: self.security_level,
                data: Vec::new().into(),
                read_only: false,
                disabled_at: None,
                contract_bounds,
            };
            return self.dispatch_add(BackendTask::IdentityTask(
                IdentityTask::AddDerivedKeyToIdentity {
                    identity: self.identity.clone(),
                    key: QualifiedIdentityPublicKey::from(key_with_limits(
                        new_key.into(),
                        limits.0,
                        limits.1,
                    )),
                    index,
                    expected_key_id: self.derivation.expected_key_id(),
                },
            ));
        }
        // Convert the input string to bytes (hex decoding). Every copy of the
        // key is held in `Zeroizing`, so it is wiped when it is dropped.
        match decode_hex_secret(self.private_key_input.text()) {
            Ok(private_key_bytes_vec) if private_key_bytes_vec.len() == 32 => {
                let mut private_key_bytes = Zeroizing::new([0u8; 32]);
                private_key_bytes.copy_from_slice(&private_key_bytes_vec);
                let public_key_data_result = self.key_type.public_key_data_from_private_key_data(
                    &private_key_bytes,
                    self.app_context.network,
                );
                if let Err(error) = public_key_data_result {
                    self.add_key_status = AddKeyStatus::Error;
                    MessageBanner::set_global(
                        self.app_context.egui_ctx(),
                        "The private key could not be verified. Check the key and try again.",
                        MessageType::Error,
                    )
                    .with_details(error);
                } else {
                    // A literal: the key setters cannot bind a key to a contract.
                    let new_key = IdentityPublicKeyV0 {
                        id: self.identity.identity.get_public_key_max_id() + 1,
                        key_type: self.key_type,
                        purpose: self.purpose,
                        security_level: self.security_level,
                        data: public_key_data_result
                            .expect("invariant: Err handled in the preceding branch")
                            .into(),
                        read_only: false,
                        disabled_at: None,
                        contract_bounds,
                    };

                    // Validate the private key against the public key
                    let validation_result = new_key
                        .validate_private_key_bytes(&private_key_bytes, self.app_context.network);
                    if let Err(error) = validation_result {
                        self.add_key_status = AddKeyStatus::Error;
                        MessageBanner::set_global(
                            self.app_context.egui_ctx(),
                            "The private key could not be verified. Check the key and try again.",
                            MessageType::Error,
                        )
                        .with_details(error);
                    } else if validation_result
                        .expect("invariant: Err handled in the preceding branch")
                    {
                        let new_qualified_key = QualifiedIdentityPublicKey::from(key_with_limits(
                            new_key.into(),
                            limits.0,
                            limits.1,
                        ));
                        self.submitted_private_key
                            .set_text(hex::encode(private_key_bytes.as_slice()));
                        app_action = self.dispatch_add(BackendTask::IdentityTask(
                            IdentityTask::AddKeyToIdentity(
                                self.identity.clone(),
                                new_qualified_key,
                                *private_key_bytes,
                            ),
                        ));
                    } else {
                        self.add_key_status = AddKeyStatus::Error;
                        MessageBanner::set_global(
                            self.app_context.egui_ctx(),
                            "Private key does not match the public key.",
                            MessageType::Error,
                        );
                    }
                }
            }
            Ok(_) => {
                self.add_key_status = AddKeyStatus::Error;
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "Private key not 32 bytes",
                    MessageType::Error,
                );
            }
            Err(_) => {
                self.add_key_status = AddKeyStatus::Error;
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "Invalid hex string for private key.",
                    MessageType::Error,
                );
            }
        }
        app_action
    }

    fn limits_offered(&self) -> bool {
        limits_allowed(self.purpose, self.security_level)
    }

    fn requested_limits(&self) -> Result<(Option<Credits>, Option<u64>), KeyLimitsError> {
        if !self.limits_offered() {
            return Ok((None, None));
        }
        let total_budget = if self.enable_budget {
            Some(self.budget.as_ref().map(Amount::value).unwrap_or(0))
        } else {
            None
        };
        let validity_days = if self.enable_expiry {
            Some(parse_key_validity_days(&self.validity_days_input)?)
        } else {
            None
        };
        new_key_limits(
            self.purpose,
            self.security_level,
            total_budget,
            validity_days,
            now_ms(),
        )
    }

    fn render_limits_rows(&mut self, ui: &mut Ui) {
        if !self.limits_offered() {
            return;
        }

        let budget_label = ui.label("Spending Limit (DASH):");
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.enable_budget, "").accessible_name("Enable spending limit").on_hover_text(
                "This budget covers credits charged to the identity. The final processing fee can exceed the remaining budget. It does not limit token values. Once used up, the key can no longer sign.",
            );
            if self.enable_budget {
                let input = self.budget_input.get_or_insert_with(|| {
                    AmountInput::new(Amount::new_dash(0.0)).with_hint_text("0.1")
                });
                let response = input.show(ui);
                response.inner.response.clone().labelled_by(budget_label.id);
                response.inner.update(&mut self.budget);
            }
        });
        ui.end_row();

        let expiry_label = ui.label("Expires After (days):");
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.enable_expiry, "")
                .accessible_name("Enable expiry")
                .on_hover_text("After this many days the key can no longer sign.");
            if self.enable_expiry {
                let response = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.validity_days_input)
                            .hint_text("30")
                            .desired_width(80.0),
                    )
                    .labelled_by(expiry_label.id);
                if response.changed() {
                    self.validity_days_error = None;
                }
                if response.lost_focus() {
                    self.validity_days_error = parse_key_validity_days(&self.validity_days_input)
                        .err()
                        .map(|error| error.to_string());
                }
            }
        });
        ui.end_row();
        if let Some(error) = &self.validity_days_error
            && self.enable_expiry
        {
            ui.label("");
            ui.colored_label(DashColors::VALIDATION_WARNING, error);
            ui.end_row();
        }
    }

    fn show_key_source(&mut self, ui: &mut Ui) {
        ui.label("Key source:");
        let possible = self.derivation.is_possible();
        ui.vertical(|ui| {
            let response = ui
                .add_enabled(
                    possible,
                    egui::Checkbox::new(self.derivation.derived_mut(), "Create from wallet"),
                )
                .clickable_tooltip(
                    "A key created from your wallet can be restored later with your wallet's recovery phrase.",
                )
                .disabled_tooltip(
                    "A single matching wallet could not be identified on this device. Enter a private key instead.",
                );
            if response.changed() {
                self.private_key_input.clear();
            }
            if !possible {
                ui.label(
                    "A single matching wallet could not be identified on this device. Enter a private key instead.",
                );
            }
        });
        ui.end_row();
        if self.derivation.derived() {
            self.show_derivation_index(ui);
        } else {
            ui.label("Private Key:");
            ui.horizontal(|ui| {
                self.private_key_input.show(ui);
                if ui.button("Generate Random").clicked() {
                    self.generate_random_private_key();
                }
            });
            ui.end_row();
        }
    }

    fn show_derivation_index(&mut self, ui: &mut Ui) {
        self.derivation_visible = true;
        let slot_label = ui.label("Wallet key slot:");
        ui.vertical(|ui| {
            match self.derivation.status() {
                // Unreachable while "Create from wallet" is on; kept for totality.
                ChooserStatus::NoWallet => {
                    ui.label(
                        "A single matching wallet could not be identified on this device. Enter a private key instead.",
                    );
                }
                ChooserStatus::UnsupportedKeyType => {
                    ui.label(
                        "This key type cannot be created from a wallet. Choose ECDSA_SECP256K1 or ECDSA_HASH160 as the key type, or turn off Create from wallet to enter a private key.",
                    );
                }
                ChooserStatus::WalletUnavailable => {
                    ui.label("The wallet is unavailable. Reopen the wallet and try again.");
                }
                ChooserStatus::RefreshingIdentity => {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().color(DashColors::info_color(ui.visuals().dark_mode)));
                        ui.label("Updating this identity from the network…");
                    });
                }
                ChooserStatus::Loading => {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().color(DashColors::info_color(ui.visuals().dark_mode)));
                        ui.label("Loading wallet key slots…");
                    });
                }
                ChooserStatus::LoadFailed => {
                    ui.horizontal(|ui| {
                        ui.label("The wallet key slots could not be loaded.");
                        if StyledButton::new("Retry").show(ui).clicked() {
                            self.derivation.retry();
                        }
                    });
                }
                ChooserStatus::NoFreeSlot => {
                    ui.label(
                        "All wallet key slots available to this identity are in use. Turn off Create from wallet to enter a private key instead.",
                    );
                }
                ChooserStatus::Ready => self.show_slot_list(ui, slot_label.id),
            }
            if self.derivation.identity_protected() {
                ui.label(
                    "This key will be protected by your wallet, not by this identity's password.",
                );
            }
        });
        ui.end_row();
    }

    fn show_slot_list(&mut self, ui: &mut Ui, label_id: egui::Id) {
        let limit = self.derivation.limit();
        let selected = self.derivation.selected_index();
        egui::ComboBox::from_id_salt("derived_key_index")
            .selected_text(selected.map_or_else(String::new, |index| format!("Slot {index}")))
            .show_ui(ui, |ui| {
                for index in 0..limit {
                    let used = self.derivation.is_occupied(index);
                    let label = if used {
                        format!("Slot {index} (in use)")
                    } else {
                        format!("Slot {index}")
                    };
                    let response = ui.add_enabled_ui(!used, |ui| {
                        ui.selectable_value(self.derivation.index_mut(), Some(index), label)
                    });
                    response
                        .inner
                        .disabled_tooltip("This slot is already used by a key on this identity.");
                }
            })
            .response
            .labelled_by(label_id);
        if let Some(suggested) = self.derivation.suggested_index() {
            ui.label(format!(
                "Other wallet apps restore this key most reliably from slot {suggested}. Choose slot {suggested} unless you need a different one."
            ));
        }
    }

    /// Dispatches `task` as this screen's add, bound to a fresh dispatch
    /// context that alone settles it.
    fn dispatch_add(&mut self, task: BackendTask) -> AppAction {
        self.add_dispatch.dispatch(task)
    }

    /// Whether `context` is this screen's in-flight add; takes it, so each
    /// dispatch settles the add once.
    fn take_own_add(&mut self, context: &BackendTaskContext) -> bool {
        self.add_dispatch.settle(context).is_some()
    }

    /// Why the Add Key button is disabled, or `None` when it is enabled.
    fn add_blocked_reason(&self) -> Option<&'static str> {
        if self.add_key_status == AddKeyStatus::WaitingForResult {
            return Some("The key is being added. Wait for it to finish.");
        }
        if let Err(invalid) = parse_contract_bounds(
            self.enable_contract_bounds,
            &self.contract_id_input,
            &self.document_type_input,
        ) {
            return Some(invalid.reason());
        }
        if !self.derivation.derived() {
            return None;
        }
        match self.derivation.status() {
            ChooserStatus::Ready => None,
            ChooserStatus::NoWallet => Some(
                "A single matching wallet could not be identified on this device. Enter a private key instead.",
            ),
            ChooserStatus::UnsupportedKeyType => Some(
                "Choose a key type that can be created from a wallet, or turn off Create from wallet.",
            ),
            ChooserStatus::WalletUnavailable => {
                Some("The wallet is unavailable. Reopen the wallet and try again.")
            }
            ChooserStatus::RefreshingIdentity => {
                Some("Wait for this identity to finish updating from the network.")
            }
            ChooserStatus::Loading => Some("Wait for the wallet key slots to load."),
            ChooserStatus::LoadFailed => {
                Some("The wallet key slots could not be loaded. Select Retry to try again.")
            }
            ChooserStatus::NoFreeSlot => Some(
                "All wallet key slots available to this identity are in use. Turn off Create from wallet to enter a private key instead.",
            ),
        }
    }

    /// Reload the identity from local storage and recompute the chooser.
    fn reload_identity(&mut self) {
        self.load_identity();
        self.derivation.reload(&self.app_context, &self.identity);
    }

    /// Reload the identity from local storage; keeps the current copy when it
    /// is not stored here.
    fn load_identity(&mut self) {
        match self
            .app_context
            .get_local_qualified_identity(&self.identity.identity.id())
        {
            Ok(Some(identity)) => self.identity = identity,
            Ok(None) => {}
            Err(error) => {
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "This identity could not be reloaded from this device. Go back and open it again.",
                    MessageType::Error,
                )
                .with_details(error);
            }
        }
    }

    fn generate_random_private_key(&mut self) {
        // Create a new random number generator
        let mut rng = StdRng::from_entropy();

        // Generate a random private key based on the selected key type
        if let Ok((_, private_key_bytes)) = self
            .key_type
            .random_public_and_private_key_data(&mut rng, self.app_context.platform_version())
        {
            self.private_key_input
                .set_text(hex::encode(private_key_bytes));
        } else {
            self.add_key_status = AddKeyStatus::Error;
            MessageBanner::set_global(
                self.app_context.egui_ctx(),
                "Failed to generate a random private key.",
                MessageType::Error,
            );
        }
    }

    /// The key is on the network but not saved here: keep its private key
    /// available so the user can copy it before leaving the screen.
    fn show_key_not_saved(&mut self, ui: &mut Ui) -> AppAction {
        let mut action = AppAction::None;
        let dark_mode = ui.style().visuals.dark_mode;
        ui.heading("Save your new private key");
        ui.add_space(10.0);
        Frame::new()
            .fill(DashColors::surface(dark_mode))
            .inner_margin(Margin::symmetric(10, 8))
            .corner_radius(5.0)
            .show(ui, |ui| {
                ui.label(
                    RichText::new(
                        "The new key is already on your identity on the network, but it is not saved on this device. Copy its private key now and keep it somewhere safe. It will be gone when you leave this screen.",
                    )
                    .color(DashColors::warning_color(dark_mode)),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Other apps on this device can read the clipboard. After you paste the key somewhere safe, copy something else so the key does not stay on the clipboard.",
                    )
                    .color(DashColors::text_secondary(dark_mode)),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label("Private Key:");
                    self.submitted_private_key.show(ui);
                });
                ui.add_space(8.0);
                if ui.button("Copy private key").clicked() {
                    ui.ctx()
                        .copy_text(self.submitted_private_key.text().to_owned());
                    MessageBanner::set_global(
                        ui.ctx(),
                        "The private key was copied to the clipboard. Paste it somewhere safe now, then copy something else so the key does not stay on the clipboard.",
                        MessageType::Info,
                    );
                }
            });
        ui.add_space(20.0);
        if ui.button("Back").clicked() {
            action = AppAction::PopScreenAndRefresh;
        }
        action
    }

    /// A wallet-derived key is on the network but not saved here. Nothing is
    /// at risk — the wallet derives the key again — so there is no private
    /// key to show or copy.
    fn show_derived_key_not_saved(&mut self, ui: &mut Ui) -> AppAction {
        let mut action = AppAction::None;
        let dark_mode = ui.style().visuals.dark_mode;
        ui.heading("Your new key is not saved on this device");
        ui.add_space(10.0);
        Frame::new()
            .fill(DashColors::surface(dark_mode))
            .inner_margin(Margin::symmetric(10, 8))
            .corner_radius(5.0)
            .show(ui, |ui| {
                ui.label(
                    RichText::new(
                        "The new key is already on your identity on the network, but it is not saved on this device. It was created from your wallet, so it is not lost and there is nothing to copy. To save it here, load this identity from your wallet again.",
                    )
                    .color(DashColors::warning_color(dark_mode)),
                );
            });
        ui.add_space(20.0);
        if ui.button("Back").clicked() {
            action = AppAction::PopScreenAndRefresh;
        }
        action
    }

    pub fn show_success(&mut self, ui: &mut Ui) -> AppAction {
        let action = crate::ui::helpers::show_success_screen_with_info(
            ui,
            "Key Added Successfully!".to_string(),
            vec![
                ("Back".to_string(), AppAction::PopScreenAndRefresh),
                (
                    "Add another key".to_string(),
                    AppAction::Custom("add_another".to_string()),
                ),
            ],
            None,
        );

        // Handle the custom action to reset the form and refresh identity
        if let AppAction::Custom(ref s) = action
            && s == "add_another"
        {
            self.private_key_input.clear();
            self.submitted_private_key.clear();
            // Hold the slot list until the refreshed identity arrives, so the
            // slot just used is never offered again.
            self.derivation.await_identity_refresh();
            self.contract_id_input = String::new();
            self.document_type_input = String::new();
            self.enable_contract_bounds = false;
            self.add_key_status = AddKeyStatus::NotStarted;
            self.completed_fee_result = None;
            return AppAction::BackendTask(BackendTask::IdentityTask(
                IdentityTask::RefreshIdentity(self.identity.clone()),
            ));
        }

        action
    }
}

impl ScreenLike for AddKeyScreen {
    fn cached_data_changed(&mut self, update: crate::backend_task::CacheUpdate) {
        use crate::backend_task::CacheDomain;
        if update.network == self.app_context.network
            && matches!(update.domain, CacheDomain::Identities | CacheDomain::All)
        {
            self.reload_identity();
        }
    }
    fn refresh(&mut self) {
        // Keeps an in-flight slot load and a still-valid selection: refresh
        // nudges arrive from unrelated tasks too.
        self.reload_identity();
    }

    fn display_message(&mut self, _message: &str, message_type: MessageType) {
        // Error/success display is handled by the global MessageBanner.
        if matches!(message_type, MessageType::Error | MessageType::Warning) {
            if std::mem::take(&mut self.warm_error_pending)
                || !std::mem::take(&mut self.add_error_pending)
            {
                return;
            }
            self.refresh_banner.take_and_clear();
            // Keep the "save your private key" state that
            // `display_task_error` set for this same error.
            if !self.add_key_status.is_on_network_not_saved() {
                self.submitted_private_key.clear();
                self.add_key_status = AddKeyStatus::Error;
            }
        }
    }

    fn display_backend_task_error(&mut self, context: &BackendTaskContext, error: &TaskError) {
        self.add_error_pending = self.take_own_add(context);
        // Every slot-load failure is consumed here, even another wallet's: it
        // is never a failed submission, so the follow-up `display_message`
        // must not mark the form failed.
        if context.identity_auth_pubkey_warm().is_some() {
            self.derivation.warm_failed(context);
            self.warm_error_pending = true;
            return;
        }
        if context.refreshed_identity() == Some(self.identity.identity.id()) {
            self.derivation
                .identity_refresh_finished(&self.app_context, &self.identity);
            return;
        }
        if !self.add_error_pending {
            return;
        }
        match error {
            TaskError::DerivedKeyIndexUnavailable => self.derivation.slot_rejected(),
            TaskError::DerivedKeyIdChanged => self.derivation.key_id_changed(),
            TaskError::DerivedKeySeedMismatch => self.derivation.key_unconfirmed(),
            _ => {}
        }
    }

    fn display_task_error(&mut self, error: &TaskError) -> bool {
        if self.add_error_pending
            && let Some(status) = on_network_not_saved_status(error)
        {
            self.refresh_banner.take_and_clear();
            self.add_key_status = status;
        }
        // The global banner still reports the error.
        false
    }

    fn display_backend_task_result(
        &mut self,
        context: &BackendTaskContext,
        result: BackendTaskSuccessResult,
    ) {
        if matches!(
            result,
            BackendTaskSuccessResult::IdentityAuthPubkeysWarmed { .. }
        ) {
            self.derivation
                .warm_finished(&self.app_context, &self.identity, context);
            return;
        }
        // Only this screen's own add may complete it: a foreign or stale
        // success would clear the key kept for rescue should this add fail.
        if matches!(result, BackendTaskSuccessResult::AddedKeyToIdentity(_))
            && !self.take_own_add(context)
        {
            return;
        }
        self.display_task_result(result);
    }

    fn display_task_result(&mut self, backend_task_success_result: BackendTaskSuccessResult) {
        match backend_task_success_result {
            BackendTaskSuccessResult::AddedKeyToIdentity(fee_result) => {
                self.refresh_banner.take_and_clear();
                self.completed_fee_result = Some(fee_result);
                self.submitted_private_key.clear();
                self.add_key_status = AddKeyStatus::Complete;
            }
            BackendTaskSuccessResult::RefreshedIdentity(identity)
                if identity.identity.id() == self.identity.identity.id() =>
            {
                self.load_identity();
                self.derivation
                    .identity_refresh_finished(&self.app_context, &self.identity);
            }
            _ => {}
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> AppAction {
        self.derivation_visible = false;
        let ctx = ui.ctx().clone();
        let ctx = &ctx;
        let mut action = add_top_panel(
            ui,
            &self.app_context,
            vec![
                ("Identities", AppAction::OpenIdentityPicker),
                ("Add Key", AppAction::None),
            ],
            vec![],
        );

        action |= add_left_panel(
            ui,
            &self.app_context,
            crate::ui::RootScreenType::RootScreenIdentityHub,
        );

        action |= island_central_panel(ui, |ui| {
            // A tall form scrolls so the Add Key action stays reachable.
            egui::ScrollArea::vertical()
                .show(ui, |ui| {
                    let mut inner_action = AppAction::None;

                    // Show the success screen if the key was added successfully
                    if self.add_key_status == AddKeyStatus::Complete {
                        inner_action |= self.show_success(ui);
                        return inner_action;
                    }
                    if self.add_key_status == AddKeyStatus::KeyOnNetworkNotSaved {
                        inner_action |= self.show_key_not_saved(ui);
                        return inner_action;
                    }
                    if self.add_key_status == AddKeyStatus::DerivedKeyOnNetworkNotSaved {
                        inner_action |= self.show_derived_key_not_saved(ui);
                        return inner_action;
                    }

                    ui.heading("Add New Key");
                    ui.add_space(10.0);

                    if self.selected_wallet.is_some()
                        && let Some(wallet) = &self.selected_wallet
                    {
                        if !self.wallet_open_attempted {
                            if let Err(e) = try_open_wallet_no_password(&self.app_context, wallet) {
                                MessageBanner::set_global(ui.ctx(), &e, MessageType::Error)
                                    .disable_auto_dismiss();
                            }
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
                            return inner_action;
                        }
                    }

                    let bound_authentication_supported = true;
                    egui::Grid::new("add_key_grid")
                        .num_columns(2)
                        .spacing([10.0, 10.0])
                        .striped(false)
                        .show(ui, |ui| {
                            // Purpose
                            ui.label("Purpose:");
                            let prev_purpose = self.purpose;
                            egui::ComboBox::from_id_salt("purpose_selector")
                                .selected_text(format!("{purpose:?}", purpose = self.purpose))
                                .show_ui(ui, |ui| {
                                    if self.enable_contract_bounds {
                                        // A bound key is an ENCRYPTION or DECRYPTION key, or,
                                        // where the network admits it, an AUTHENTICATION key.
                                        if bound_authentication_supported {
                                            ui.selectable_value(
                                                &mut self.purpose,
                                                Purpose::AUTHENTICATION,
                                                "AUTHENTICATION",
                                            );
                                        }
                                        ui.selectable_value(
                                            &mut self.purpose,
                                            Purpose::ENCRYPTION,
                                            "ENCRYPTION",
                                        );
                                        ui.selectable_value(
                                            &mut self.purpose,
                                            Purpose::DECRYPTION,
                                            "DECRYPTION",
                                        );
                                    } else {
                                        // When contract bounds are disabled, show all purpose options
                                        ui.selectable_value(
                                            &mut self.purpose,
                                            Purpose::AUTHENTICATION,
                                            "AUTHENTICATION",
                                        );
                                        ui.selectable_value(
                                            &mut self.purpose,
                                            Purpose::TRANSFER,
                                            "TRANSFER",
                                        );
                                        ui.selectable_value(
                                            &mut self.purpose,
                                            Purpose::ENCRYPTION,
                                            "ENCRYPTION",
                                        );
                                        ui.selectable_value(
                                            &mut self.purpose,
                                            Purpose::DECRYPTION,
                                            "DECRYPTION",
                                        );
                                    }
                                });

                            // Auto-set security level when purpose changes
                            if self.purpose != prev_purpose {
                                match self.purpose {
                                    Purpose::ENCRYPTION | Purpose::DECRYPTION => {
                                        self.security_level = SecurityLevel::MEDIUM;
                                    }
                                    Purpose::TRANSFER => {
                                        self.security_level = SecurityLevel::CRITICAL;
                                    }
                                    // AUTHENTICATION allows multiple levels, keep current if valid
                                    // otherwise default to CRITICAL
                                    Purpose::AUTHENTICATION
                                        if self.security_level != SecurityLevel::CRITICAL
                                            && self.security_level != SecurityLevel::HIGH
                                            && self.security_level != SecurityLevel::MEDIUM =>
                                    {
                                        self.security_level = SecurityLevel::CRITICAL;
                                    }
                                    _ => {}
                                }
                            }
                            ui.end_row();

                            // Security Level
                            ui.label("Security Level:");
                            // Only AUTHENTICATION has multiple security level options
                            let has_multiple_security_levels =
                                self.purpose == Purpose::AUTHENTICATION;
                            let inner_response =
                                ui.add_enabled_ui(has_multiple_security_levels, |ui| {
                                    egui::ComboBox::from_id_salt("security_level_selector")
                                        .selected_text(format!(
                                            "{security_level:?}",
                                            security_level = self.security_level
                                        ))
                                        .show_ui(ui, |ui| {
                                            if self.enable_contract_bounds
                                                && self.purpose != Purpose::AUTHENTICATION
                                            {
                                                // A bound ENCRYPTION or DECRYPTION key is MEDIUM
                                                ui.selectable_value(
                                                    &mut self.security_level,
                                                    SecurityLevel::MEDIUM,
                                                    "MEDIUM",
                                                );
                                            } else if self.purpose == Purpose::AUTHENTICATION {
                                                ui.selectable_value(
                                                    &mut self.security_level,
                                                    SecurityLevel::CRITICAL,
                                                    "CRITICAL",
                                                );
                                                ui.selectable_value(
                                                    &mut self.security_level,
                                                    SecurityLevel::HIGH,
                                                    "HIGH",
                                                );
                                                ui.selectable_value(
                                                    &mut self.security_level,
                                                    SecurityLevel::MEDIUM,
                                                    "MEDIUM",
                                                );
                                            } else if self.purpose == Purpose::ENCRYPTION
                                                || self.purpose == Purpose::DECRYPTION
                                            {
                                                // ENCRYPTION and DECRYPTION only allow MEDIUM
                                                ui.selectable_value(
                                                    &mut self.security_level,
                                                    SecurityLevel::MEDIUM,
                                                    "MEDIUM",
                                                );
                                            } else {
                                                // TRANSFER only allows CRITICAL
                                                ui.selectable_value(
                                                    &mut self.security_level,
                                                    SecurityLevel::CRITICAL,
                                                    "CRITICAL",
                                                );
                                            }
                                        })
                                });
                            if !has_multiple_security_levels {
                                // Use interact with hover sense to detect hover on disabled widget
                                let hover_response = ui.interact(
                                    inner_response.response.rect,
                                    egui::Id::unique("security_level_tooltip"),
                                    egui::Sense::hover(),
                                );
                                hover_response.info_tooltip(format!(
                            "{purpose:?} purpose requires {security_level:?} security level",
                            purpose = self.purpose,
                            security_level = self.security_level
                        ));
                            }
                            ui.end_row();

                            // Key Type
                            ui.label("Key Type:");
                            let prev_key_type = self.key_type;
                            egui::ComboBox::from_id_salt("key_type_selector")
                                .selected_text(format!("{key_type:?}", key_type = self.key_type))
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.key_type,
                                        KeyType::ECDSA_SECP256K1,
                                        "ECDSA_SECP256K1",
                                    );
                                    ui.selectable_value(
                                        &mut self.key_type,
                                        KeyType::BLS12_381,
                                        "BLS12_381",
                                    );
                                    ui.selectable_value(
                                        &mut self.key_type,
                                        KeyType::ECDSA_HASH160,
                                        "ECDSA_HASH160",
                                    );
                                    ui.selectable_value(
                                        &mut self.key_type,
                                        KeyType::EDDSA_25519_HASH160,
                                        "EDDSA_25519_HASH160",
                                    );
                                    // ui.selectable_value(
                                    //     &mut self.key_type,
                                    //     KeyType::BIP13_SCRIPT_HASH,
                                    //     "BIP13_SCRIPT_HASH",
                                    // );
                                });
                            if self.key_type != prev_key_type {
                                self.derivation.set_key_type(self.key_type);
                            }
                            ui.end_row();

                            self.render_limits_rows(ui);
                            self.show_key_source(ui);

                            // Contract Bounds Toggle
                            ui.label("Enable Contract Bounds:");
                            let prev_contract_bounds = self.enable_contract_bounds;
                            ui.checkbox(&mut self.enable_contract_bounds, "");

                            // If contract bounds was just enabled, keep the key only if it
                            // may be bound; otherwise switch to a bound ENCRYPTION key.
                            if self.enable_contract_bounds
                                && !prev_contract_bounds
                                && !contract_bounds_allowed(
                                    self.purpose,
                                    self.security_level,
                                    bound_authentication_supported,
                                )
                            {
                                self.purpose = Purpose::ENCRYPTION;
                                self.security_level = SecurityLevel::MEDIUM;
                            }
                            ui.end_row();

                            // Contract ID Input (only shown if contract bounds are enabled)
                            if self.enable_contract_bounds {
                                ui.label("Contract ID:");
                                ui.horizontal(|ui| {
                                    ui.add(styled_text_edit_singleline(
                                        &mut self.contract_id_input,
                                    ));
                                    ui.label(
                                        RichText::new("(required)").size(10.0).color(Color32::GRAY),
                                    );
                                });
                                ui.end_row();

                                // Document Type Input
                                ui.label("Document Type Name:");
                                ui.horizontal(|ui| {
                                    ui.add(styled_text_edit_singleline(
                                        &mut self.document_type_input,
                                    ));
                                    ui.label(
                                        RichText::new("(optional)").size(10.0).color(Color32::GRAY),
                                    );
                                });
                                ui.end_row();
                            }
                        });
                    ui.add_space(20.0);

                    // Fee estimation display
                    let fee_estimator = self.app_context.fee_estimator();
                    let estimated_fee = fee_estimator.estimate_identity_update();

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

                    // Add Key button
                    let mut new_style = (**ui.style()).clone();
                    new_style.spacing.button_padding = egui::vec2(10.0, 5.0);
                    ui.set_style(new_style);
                    let button = egui::Button::new(RichText::new("Add Key").color(Color32::WHITE))
                        .fill(DashColors::DASH_BLUE)
                        .frame(true)
                        .corner_radius(3.0);
                    let blocked_reason = self.add_blocked_reason();
                    let add_response = ui.add_enabled(blocked_reason.is_none(), button);
                    let add_response = match blocked_reason {
                        Some(reason) => add_response.disabled_tooltip(reason),
                        None => add_response,
                    };
                    if add_response.clicked() {
                        let validation_action = self.validate_and_add_key();
                        if matches!(&validation_action, AppAction::BackendTaskWithContext { .. }) {
                            self.add_key_status = AddKeyStatus::WaitingForResult;
                            let handle = MessageBanner::set_global(
                                ui.ctx(),
                                "Adding key...",
                                MessageType::Info,
                            );
                            handle.with_elapsed();
                            self.refresh_banner = Some(handle);
                        }
                        inner_action |= validation_action;
                    }
                    // Status display is handled by the global MessageBanner

                    inner_action
                })
                .inner
        });

        // Chooser follow-ups go out only on an otherwise idle frame:
        // `AppAction` keeps a single task, and a dropped warm or refresh would
        // leave the chooser waiting forever.
        if matches!(action, AppAction::None) {
            if self.derivation.take_identity_refresh() {
                action = AppAction::BackendTask(BackendTask::IdentityTask(
                    IdentityTask::RefreshIdentity(self.identity.clone()),
                ));
            } else if self.derivation_visible
                && let Some((task, context)) = self.derivation.take_warm_task()
            {
                action = AppAction::BackendTaskWithContext { task, context };
            }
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
mod derived_key_tests {
    use super::*;
    use crate::backend_task::wallet::WalletTask;
    use crate::context::test_staging::{StagedIdentity, stage_identity_with_vaulted_keys};
    use crate::model::derived_identity_key::test_support::fixture;
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };

    /// A staged context plus the derivation fixture's identity; the public-key
    /// cache is warm when `warm` is set.
    async fn staged_screen_parts(warm: bool) -> (StagedIdentity, QualifiedIdentity) {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let (identity, cache, seed_hash, _) = fixture();
        if warm {
            staged
                .ctx
                .wallet_backend()
                .unwrap()
                .auth_pubkey_cache()
                .put(staged.ctx.network, &seed_hash, &cache)
                .unwrap();
        }
        (staged, identity)
    }

    /// Starts an add on `screen` as a submission does, returning the context
    /// its outcome arrives with.
    fn pending_add(screen: &mut AddKeyScreen) -> BackendTaskContext {
        let key =
            QualifiedIdentityPublicKey::from(screen.identity.identity.public_keys()[&0].clone());
        let task = BackendTask::IdentityTask(IdentityTask::AddKeyToIdentity(
            screen.identity.clone(),
            key,
            crate::test_support::keys::secret_bytes(),
        ));
        let AppAction::BackendTaskWithContext { context, .. } = screen.dispatch_add(task) else {
            unreachable!("an add is always dispatched with its context");
        };
        screen.add_key_status = AddKeyStatus::WaitingForResult;
        context
    }

    fn source_harness(screen: AddKeyScreen) -> Harness<'static, AddKeyScreen> {
        Harness::builder().with_max_steps(30).build_ui_state(
            |ui, screen: &mut AddKeyScreen| {
                egui::Grid::new("source").show(ui, |ui| {
                    screen.show_key_source(ui);
                });
            },
            screen,
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_key_checkbox_defaults_on_and_switches_private_input() {
        let (staged, identity) = staged_screen_parts(true).await;
        let screen = AddKeyScreen::new(identity, &staged.ctx);
        assert!(screen.derivation.derived());
        let mut harness = source_harness(screen);
        harness.run();
        assert_eq!(harness.state().derivation.selected_index(), Some(1));
        assert!(harness.query_by_label("Private Key:").is_none());
        harness.get_by_label("Create from wallet").click();
        harness.run();
        assert!(!harness.state().derivation.derived());
        assert!(harness.query_by_label("Private Key:").is_some());
        assert!(harness.query_by_label("Wallet key slot:").is_none());
        harness
            .state_mut()
            .private_key_input
            .set_text("sensitive input".to_string());
        harness.get_by_label("Create from wallet").click();
        harness.run();
        assert!(harness.state().private_key_input.text().is_empty());
        assert_eq!(harness.state().derivation.selected_index(), Some(1));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_key_occupied_index_cannot_be_selected_and_submit_carries_only_index() {
        let (staged, identity) = staged_screen_parts(true).await;
        let screen = AddKeyScreen::new(identity, &staged.ctx);
        let mut harness = source_harness(screen);
        harness.run();
        harness.get_by_role(egui::accesskit::Role::ComboBox).click();
        harness.run();
        assert!(
            harness
                .get_by_label("Slot 0 (in use)")
                .accesskit_node()
                .is_disabled()
        );
        harness.get_by_label("Slot 0 (in use)").click();
        harness.run();
        assert_eq!(harness.state().derivation.selected_index(), Some(1));
        if harness.query_by_label("Slot 2").is_none() {
            harness.get_by_role(egui::accesskit::Role::ComboBox).click();
            harness.run();
        }
        harness.get_by_label("Slot 2").click();
        harness.run();
        assert_eq!(harness.state().derivation.selected_index(), Some(2));
        let AppAction::BackendTaskWithContext {
            task:
                BackendTask::IdentityTask(IdentityTask::AddDerivedKeyToIdentity {
                    key,
                    index,
                    expected_key_id,
                    ..
                }),
            ..
        } = harness.state_mut().validate_and_add_key()
        else {
            panic!("derived submission must use the derived backend task");
        };
        assert_eq!(index, 2);
        // SEC-103: the key id the slot was chosen against travels with the
        // add, even when the user picked a slot off it.
        assert_eq!(expected_key_id, 1);
        assert!(key.identity_public_key.data().is_empty());
        assert!(key.in_wallet_at_derivation_path.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn enabled_contract_bounds_refuse_empty_id_before_dispatch() {
        let (staged, identity) = staged_screen_parts(true).await;
        for derived in [false, true] {
            for input in ["", " ", "invalid"] {
                let mut screen = AddKeyScreen::new(identity.clone(), &staged.ctx);
                *screen.derivation.derived_mut() = derived;
                screen.enable_contract_bounds = true;
                screen.contract_id_input = input.to_owned();
                assert!(screen.add_blocked_reason().is_some());
                assert!(matches!(screen.validate_and_add_key(), AppAction::None));
                assert!(screen.add_key_status == AddKeyStatus::Error);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invalid_document_type_blocks_add_with_its_own_reason() {
        use crate::model::identity_key_limits::{InvalidBoundDocumentType, InvalidContractBounds};
        let (staged, identity) = staged_screen_parts(true).await;
        let mut screen = AddKeyScreen::new(identity, &staged.ctx);
        screen.enable_contract_bounds = true;
        screen.contract_id_input = Identifier::from([0x42; 32]).to_string(Encoding::Base58);
        screen.document_type_input = "bad name".to_owned();
        let expected = InvalidBoundDocumentType.to_string();
        assert_eq!(screen.add_blocked_reason(), Some(expected.as_str()));
        screen.contract_id_input = "invalid".to_owned();
        let expected = InvalidContractBounds::ContractId.to_string();
        assert_eq!(screen.add_blocked_reason(), Some(expected.as_str()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn enabled_contract_bounds_preserved_in_both_dispatch_paths() {
        use dash_sdk::dpp::identity::identity_public_key::contract_bounds::ContractBounds;
        let (staged, identity) = staged_screen_parts(true).await;
        let id = Identifier::from([0x42; 32]);
        for derived in [false, true] {
            let mut screen = AddKeyScreen::new(identity.clone(), &staged.ctx);
            *screen.derivation.derived_mut() = derived;
            screen.enable_contract_bounds = true;
            screen.contract_id_input = id.to_string(Encoding::Base58);
            screen
                .private_key_input
                .set_text(hex::encode(crate::test_support::keys::secret_bytes()));
            assert!(screen.add_blocked_reason().is_none());
            let AppAction::BackendTaskWithContext {
                task: BackendTask::IdentityTask(task),
                ..
            } = screen.validate_and_add_key()
            else {
                panic!("valid bounds must dispatch");
            };
            let key = match task {
                IdentityTask::AddDerivedKeyToIdentity { key, .. } => key,
                IdentityTask::AddKeyToIdentity(_, key, _) => key,
                _ => panic!("unexpected task"),
            };
            assert_eq!(
                key.identity_public_key.contract_bounds(),
                Some(&ContractBounds::SingleContract { id })
            );
        }
    }

    /// CALL-001: an identity with no wallet path opens on manual entry, and the
    /// screen says why a wallet key is not offered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_key_defaults_to_manual_entry_without_a_wallet_path() {
        let (staged, mut identity) = staged_screen_parts(true).await;
        identity.private_keys = Default::default();
        let screen = AddKeyScreen::new(identity, &staged.ctx);
        assert!(!screen.derivation.derived());
        assert_eq!(screen.add_blocked_reason(), None);
        let mut harness = source_harness(screen);
        harness.run();
        assert!(harness.query_by_label("Private Key:").is_some());
        assert!(
            harness
                .get_by_label("Create from wallet")
                .accesskit_node()
                .is_disabled()
        );
        assert!(
            harness
                .query_by_label(
                    "A single matching wallet could not be identified on this device. Enter a private key instead."
                )
                .is_some()
        );
    }

    /// SEC-002: the default slot is the one matching the new key's id, even
    /// when a lower slot is free.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_key_default_slot_matches_the_new_key_id() {
        let (staged, mut identity) = staged_screen_parts(true).await;
        // A manually entered key takes id 2; the new key will get id 3.
        identity
            .identity
            .add_public_key(crate::context::test_support::identity_public_key(
                2,
                Purpose::AUTHENTICATION,
                SecurityLevel::HIGH,
                KeyType::ECDSA_SECP256K1,
                dash_sdk::dpp::secp256k1::PublicKey::from_slice(&[
                    0x02, 0x79, 0xBE, 0x66, 0x7E, 0xF9, 0xDC, 0xBB, 0xAC, 0x55, 0xA0, 0x62, 0x95,
                    0xCE, 0x87, 0x0B, 0x07, 0x02, 0x9B, 0xFC, 0xDB, 0x2D, 0xCE, 0x28, 0xD9, 0x59,
                    0xF2, 0x81, 0x5B, 0x16, 0xF8, 0x17, 0x98,
                ])
                .unwrap()
                .serialize()
                .to_vec(),
            ));
        let screen = AddKeyScreen::new(identity, &staged.ctx);
        assert_eq!(screen.derivation.selected_index(), Some(3));
        assert_eq!(screen.derivation.suggested_index(), None);
    }

    /// RUST-007 / QA-003: the slot load is tracked apart from the submission,
    /// dispatched once, never re-dispatched by a refresh, and Retry appears
    /// only after it actually failed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_key_slot_load_fails_and_retries_independently_of_submission() {
        let (staged, identity) = staged_screen_parts(false).await;
        let mut screen = AddKeyScreen::new(identity, &staged.ctx);
        assert_eq!(screen.derivation.status(), ChooserStatus::Loading);
        assert_eq!(
            screen.add_blocked_reason(),
            Some("Wait for the wallet key slots to load.")
        );
        let (_, context) = screen
            .derivation
            .take_warm_task()
            .expect("a cold cache dispatches one warm task");
        assert!(screen.derivation.take_warm_task().is_none());
        screen.refresh();
        assert!(
            screen.derivation.take_warm_task().is_none(),
            "a refresh must not dispatch a duplicate warm task"
        );

        screen.display_backend_task_error(&context, &TaskError::WalletLocked);
        screen.display_message("The wallet is locked.", MessageType::Error);
        assert_eq!(screen.derivation.status(), ChooserStatus::LoadFailed);
        assert!(
            screen.add_key_status == AddKeyStatus::NotStarted,
            "a failed slot load is not a failed submission"
        );

        // A submission error is still recorded as one.
        let own_add = pending_add(&mut screen);
        screen.display_backend_task_error(&own_add, &TaskError::WalletLocked);
        screen.display_message("The wallet is locked.", MessageType::Error);
        assert!(screen.add_key_status == AddKeyStatus::Error);

        let mut harness = source_harness(screen);
        harness.run();
        harness.get_by_label("Retry").click();
        // The spinner that follows repaints forever; step instead of `run`.
        harness.run_steps(2);
        assert!(harness.state_mut().derivation.take_warm_task().is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_key_ignores_another_wallet_warm_before_its_own_completion() {
        let (staged, identity) = staged_screen_parts(false).await;
        let mut screen = AddKeyScreen::new(identity, &staged.ctx);
        let (_, own_context) = screen.derivation.take_warm_task().unwrap();
        let (seed_hash, identity_index) = own_context.identity_auth_pubkey_warm().unwrap();
        let mut other_seed_hash = seed_hash;
        other_seed_hash[0] ^= 1;
        let other_context = BackendTaskContext::IdentityAuthPubkeyWarm {
            seed_hash: other_seed_hash,
            identity_index,
        };
        screen.display_backend_task_result(
            &other_context,
            BackendTaskSuccessResult::IdentityAuthPubkeysWarmed { identity_index },
        );
        assert_eq!(screen.derivation.status(), ChooserStatus::Loading);
        assert!(screen.derivation.take_warm_task().is_none());

        let (_, cache, _, _) = fixture();
        staged
            .ctx
            .wallet_backend()
            .unwrap()
            .auth_pubkey_cache()
            .put(staged.ctx.network, &seed_hash, &cache)
            .unwrap();
        screen.display_backend_task_result(
            &own_context,
            BackendTaskSuccessResult::IdentityAuthPubkeysWarmed { identity_index },
        );
        assert_eq!(screen.derivation.status(), ChooserStatus::Ready);
        assert!(screen.derivation.selected_index().is_some());
        assert!(screen.add_blocked_reason().is_none());
    }

    /// A slot load left running by a closed Add Key screen targets the same
    /// wallet slots, but its failure is not this screen's load: only the
    /// screen's own dispatch settles its chooser.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_key_ignores_a_stale_same_wallet_warm_failure() {
        let (staged, identity) = staged_screen_parts(false).await;
        let mut closed = AddKeyScreen::new(identity.clone(), &staged.ctx);
        let (_, stale_context) = closed.derivation.take_warm_task().unwrap();
        drop(closed);

        let mut screen = AddKeyScreen::new(identity, &staged.ctx);
        let (_, own_context) = screen.derivation.take_warm_task().unwrap();
        let (seed_hash, identity_index) = own_context.identity_auth_pubkey_warm().unwrap();

        screen.display_backend_task_error(&stale_context, &TaskError::WalletLocked);
        screen.display_message("The wallet is locked.", MessageType::Error);
        assert_eq!(screen.derivation.status(), ChooserStatus::Loading);

        let (_, cache, _, _) = fixture();
        staged
            .ctx
            .wallet_backend()
            .unwrap()
            .auth_pubkey_cache()
            .put(staged.ctx.network, &seed_hash, &cache)
            .unwrap();
        screen.display_backend_task_result(
            &own_context,
            BackendTaskSuccessResult::IdentityAuthPubkeysWarmed { identity_index },
        );
        assert_eq!(screen.derivation.status(), ChooserStatus::Ready);
    }

    /// Another wallet's slot-load failure is not this form's failed
    /// submission, and leaves this chooser's own load untouched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_key_another_wallet_warm_error_does_not_fail_the_form() {
        let (staged, identity) = staged_screen_parts(false).await;
        let mut screen = AddKeyScreen::new(identity, &staged.ctx);
        let (_, own_context) = screen.derivation.take_warm_task().unwrap();
        let (mut other_seed_hash, identity_index) =
            own_context.identity_auth_pubkey_warm().unwrap();
        other_seed_hash[0] ^= 1;
        let other_context = BackendTaskContext::IdentityAuthPubkeyWarm {
            seed_hash: other_seed_hash,
            identity_index,
        };

        screen.display_backend_task_error(&other_context, &TaskError::WalletLocked);
        screen.display_message("The wallet is locked.", MessageType::Error);

        assert!(
            screen.add_key_status == AddKeyStatus::NotStarted,
            "another wallet's slot load is not a failed submission"
        );
        assert_eq!(screen.derivation.status(), ChooserStatus::Loading);
    }

    /// A refresh that drops the identity's wallet path while a slot load is in
    /// flight, then restores it, starts a fresh load instead of waiting
    /// forever on a result the chooser no longer accepts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_key_wallet_change_while_loading_restarts_the_load() {
        let (staged, identity) = staged_screen_parts(false).await;
        let mut screen = AddKeyScreen::new(identity.clone(), &staged.ctx);
        let (_, stale_context) = screen.derivation.take_warm_task().unwrap();
        let (seed_hash, identity_index) = stale_context.identity_auth_pubkey_warm().unwrap();

        let mut without_wallet = identity.clone();
        without_wallet.wallet_index = Some(identity_index + 1);
        screen.derivation.reload(&staged.ctx, &without_wallet);
        assert_eq!(screen.derivation.status(), ChooserStatus::NoWallet);

        screen.derivation.reload(&staged.ctx, &identity);
        // The first wallet's stale completion arrives after the change and is
        // ignored.
        screen.display_backend_task_result(
            &stale_context,
            BackendTaskSuccessResult::IdentityAuthPubkeysWarmed { identity_index },
        );
        assert_eq!(screen.derivation.status(), ChooserStatus::Loading);
        let Some((
            BackendTask::WalletTask(WalletTask::WarmIdentityAuthPubkeys {
                seed_hash: warmed_seed_hash,
                ..
            }),
            _,
        )) = screen.derivation.take_warm_task()
        else {
            panic!("the restored wallet must dispatch a fresh slot load");
        };
        assert_eq!(warmed_seed_hash, seed_hash);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_key_warm_that_leaves_the_cache_cold_does_not_loop() {
        let (staged, identity) = staged_screen_parts(false).await;
        let mut screen = AddKeyScreen::new(identity, &staged.ctx);
        let (_, context) = screen.derivation.take_warm_task().unwrap();
        screen.display_backend_task_result(
            &context,
            BackendTaskSuccessResult::IdentityAuthPubkeysWarmed { identity_index: 0 },
        );
        assert_eq!(screen.derivation.status(), ChooserStatus::LoadFailed);
        assert!(screen.derivation.take_warm_task().is_none());
    }

    /// RUST-005: a slot the backend rejects is dropped, the identity is
    /// reloaded from the network, and a new free slot is selected.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_key_rejected_slot_refreshes_and_selects_another() {
        let (staged, identity) = staged_screen_parts(true).await;
        for (seed, wallet) in &identity.associated_wallets {
            staged
                .ctx
                .wallet_context()
                .insert_test_wallet(*seed, Arc::clone(wallet));
        }
        let mut screen = AddKeyScreen::new(identity.clone(), &staged.ctx);
        assert_eq!(screen.derivation.selected_index(), Some(1));

        let AppAction::BackendTaskWithContext { context, .. } = screen.validate_and_add_key()
        else {
            panic!("a derived add is dispatched with its context");
        };
        screen.add_key_status = AddKeyStatus::WaitingForResult;
        screen.display_backend_task_error(&context, &TaskError::DerivedKeyIndexUnavailable);
        screen.display_message("rejected", MessageType::Error);
        assert!(screen.add_key_status == AddKeyStatus::Error);
        assert_eq!(
            screen.derivation.status(),
            ChooserStatus::RefreshingIdentity
        );
        assert!(screen.add_blocked_reason().is_some());
        assert!(screen.derivation.take_identity_refresh());
        assert!(!screen.derivation.take_identity_refresh());

        screen.display_task_result(BackendTaskSuccessResult::RefreshedIdentity(identity));
        assert_eq!(screen.derivation.status(), ChooserStatus::Ready);
        assert_eq!(screen.derivation.selected_index(), Some(2));
        assert!(screen.derivation.is_occupied(1));
    }

    /// A slot changed while the add is pending does not take the blame for
    /// the submitted slot's rejection: the submitted slot is marked used and
    /// the new selection survives the reload.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_key_rejection_marks_the_submitted_slot_not_the_current_one() {
        let (staged, identity) = staged_screen_parts(true).await;
        for (seed, wallet) in &identity.associated_wallets {
            staged
                .ctx
                .wallet_context()
                .insert_test_wallet(*seed, Arc::clone(wallet));
        }
        let mut screen = AddKeyScreen::new(identity.clone(), &staged.ctx);
        assert_eq!(screen.derivation.selected_index(), Some(1));

        let action = screen.validate_and_add_key();
        let AppAction::BackendTaskWithContext {
            task: BackendTask::IdentityTask(IdentityTask::AddDerivedKeyToIdentity { index, .. }),
            context,
        } = action
        else {
            panic!("a derived add must dispatch AddDerivedKeyToIdentity");
        };
        assert_eq!(index, 1);
        screen.add_key_status = AddKeyStatus::WaitingForResult;

        // The user picks another slot before the rejection arrives.
        *screen.derivation.index_mut() = Some(3);
        screen.display_backend_task_error(&context, &TaskError::DerivedKeyIndexUnavailable);
        screen.display_message("rejected", MessageType::Error);
        assert!(screen.derivation.take_identity_refresh());

        screen.display_task_result(BackendTaskSuccessResult::RefreshedIdentity(identity));
        assert_eq!(screen.derivation.status(), ChooserStatus::Ready);
        assert!(
            screen.derivation.is_occupied(1),
            "the submitted slot is used"
        );
        assert!(
            !screen.derivation.is_occupied(3),
            "the slot selected later is not blamed"
        );
        assert_eq!(screen.derivation.selected_index(), Some(3));
    }

    /// SEC-103: when the network assigned a different key id than the one the
    /// slot was chosen against, the selection is dropped (not blacklisted),
    /// the identity is reloaded, and the default slot and expected key id
    /// follow the fresh record.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_key_id_change_refreshes_and_reselects_the_matching_slot() {
        use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
        use dash_sdk::dpp::secp256k1::{PublicKey, SecretKey};
        let secret_9 = crate::test_support::keys::secret_bytes();

        let (staged, mut identity) = staged_screen_parts(true).await;
        identity.identity.set_id(staged.id);
        for (seed, wallet) in &identity.associated_wallets {
            staged
                .ctx
                .wallet_context()
                .insert_test_wallet(*seed, Arc::clone(wallet));
        }
        staged
            .ctx
            .update_local_qualified_identity(&identity)
            .unwrap();
        let mut screen = AddKeyScreen::new(identity.clone(), &staged.ctx);
        assert_eq!(screen.derivation.selected_index(), Some(1));
        assert_eq!(screen.derivation.expected_key_id(), 1);

        let own_add = pending_add(&mut screen);
        screen.display_backend_task_error(&own_add, &TaskError::DerivedKeyIdChanged);
        screen.display_message("changed", MessageType::Error);
        assert_eq!(
            screen.derivation.status(),
            ChooserStatus::RefreshingIdentity
        );
        assert!(screen.derivation.take_identity_refresh());

        // Another device added a key (not from this wallet) at id 1.
        let mut refreshed = identity.clone();
        let mut foreign = identity.identity.public_keys()[&0].clone();
        foreign.set_id(1);
        let secret = SecretKey::from_secret_bytes(secret_9).unwrap();
        foreign.set_data(
            PublicKey::from_secret_key(&secret)
                .serialize()
                .to_vec()
                .into(),
        );
        refreshed.identity.add_public_key(foreign);
        staged
            .ctx
            .update_local_qualified_identity(&refreshed)
            .unwrap();
        screen.display_task_result(BackendTaskSuccessResult::RefreshedIdentity(refreshed));

        assert_eq!(screen.derivation.status(), ChooserStatus::Ready);
        assert_eq!(screen.derivation.expected_key_id(), 2);
        assert_eq!(screen.derivation.selected_index(), Some(2));
        assert!(
            !screen.derivation.is_occupied(1),
            "a key-id change does not mark the slot used"
        );
    }

    /// The rescue view shows and copies the key as it was submitted: editing
    /// the form field afterwards cannot change the key the user copies.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_rescued_key_is_the_submitted_key_not_the_live_field() {
        let secret_11 = crate::test_support::keys::secret_bytes();
        let secret_22 = crate::test_support::keys::secret_bytes();
        let (staged, identity) = staged_screen_parts(true).await;
        let mut harness = source_harness(AddKeyScreen::new(identity, &staged.ctx));
        harness.run();
        harness.get_by_label("Create from wallet").click();
        harness.run();
        let mut screen = harness.into_state();
        assert!(!screen.derivation.derived());

        let submitted = hex::encode(secret_11);
        screen.private_key_input.set_text(submitted.clone());
        let AppAction::BackendTaskWithContext {
            task: BackendTask::IdentityTask(IdentityTask::AddKeyToIdentity(..)),
            context: own_context,
        } = screen.validate_and_add_key()
        else {
            panic!("a valid key submits an add");
        };
        screen.add_key_status = AddKeyStatus::WaitingForResult;
        // A stray edit lands in the form after the submit.
        screen.private_key_input.set_text(hex::encode(secret_22));

        // An unrelated task fails while the add is still running.
        let unrelated = TaskError::WalletLocked;
        screen.display_backend_task_error(&BackendTaskContext::Other, &unrelated);
        assert!(!screen.display_task_error(&unrelated));
        screen.display_message("unrelated", MessageType::Error);
        assert!(
            screen.add_key_status == AddKeyStatus::WaitingForResult,
            "another task's error does not end the add"
        );
        assert_eq!(screen.submitted_private_key.text(), submitted);

        // A post-broadcast failure for another identity's add is not ours.
        let other_context = BackendTaskContext::IdentityKeyAdd(Identifier::from([0x5A; 32]));
        let not_saved = TaskError::IdentityKeyAddedButIdentityUnloaded;
        screen.display_backend_task_error(&other_context, &not_saved);
        screen.display_task_error(&not_saved);
        screen.display_message("not saved elsewhere", MessageType::Error);
        assert!(screen.add_key_status == AddKeyStatus::WaitingForResult);

        screen.display_backend_task_error(&own_context, &not_saved);
        screen.display_task_error(&not_saved);
        screen.display_message("not saved", MessageType::Error);
        assert!(screen.add_key_status == AddKeyStatus::KeyOnNetworkNotSaved);

        let mut harness = Harness::builder().with_max_steps(30).build_ui_state(
            |ui, screen: &mut AddKeyScreen| {
                screen.show_key_not_saved(ui);
            },
            screen,
        );
        harness.run();
        harness.get_by_label("Copy private key").click();
        // One frame: the copy command is in that frame's output only.
        harness.step();
        let copied: Vec<String> = harness
            .output()
            .platform_output
            .commands
            .iter()
            .filter_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            copied,
            vec![submitted],
            "the submitted key is what is copied"
        );
    }

    /// Another identity's successful add must not end this screen's add nor
    /// drop the key it would rescue if its own add then fails.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_foreign_add_success_does_not_complete_this_add() {
        let secret_11 = crate::test_support::keys::secret_bytes();
        let (staged, identity) = staged_screen_parts(true).await;
        let mut screen = AddKeyScreen::new(identity, &staged.ctx);
        let own_add = pending_add(&mut screen);
        let submitted = hex::encode(secret_11);
        screen.submitted_private_key.set_text(submitted.clone());

        for foreign in [
            BackendTaskContext::IdentityKeyAdd(Identifier::from([0x5A; 32])),
            BackendTaskContext::Other,
        ] {
            screen.display_backend_task_result(
                &foreign,
                BackendTaskSuccessResult::AddedKeyToIdentity(FeeResult::new(1, 1)),
            );
            assert!(
                screen.add_key_status == AddKeyStatus::WaitingForResult,
                "a success that is not this screen's add leaves it running"
            );
            assert_eq!(screen.submitted_private_key.text(), submitted);
        }

        screen.display_backend_task_result(
            &own_add,
            BackendTaskSuccessResult::AddedKeyToIdentity(FeeResult::new(1, 1)),
        );
        assert!(screen.add_key_status == AddKeyStatus::Complete);
        assert!(screen.submitted_private_key.text().is_empty());
    }

    /// Submits `key_hex` as a user-entered key and returns the context the
    /// add's outcome arrives with.
    fn submit_entered_key(screen: &mut AddKeyScreen, key_hex: &str) -> BackendTaskContext {
        *screen.derivation.derived_mut() = false;
        screen.private_key_input.set_text(key_hex.to_owned());
        let AppAction::BackendTaskWithContext {
            task: BackendTask::IdentityTask(IdentityTask::AddKeyToIdentity(..)),
            context,
        } = screen.validate_and_add_key()
        else {
            panic!("a valid key submits an add");
        };
        screen.add_key_status = AddKeyStatus::WaitingForResult;
        context
    }

    /// An add left running by a closed Add Key screen for the same identity
    /// is not this screen's add: its success must neither complete the
    /// pending submission nor clear the key its rescue view offers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stale_same_identity_add_success_does_not_settle_this_add() {
        let secret_11 = crate::test_support::keys::secret_bytes();
        let secret_33 = crate::test_support::keys::secret_bytes();
        let (staged, identity) = staged_screen_parts(true).await;
        let mut closed = AddKeyScreen::new(identity.clone(), &staged.ctx);
        let stale_context = submit_entered_key(&mut closed, &hex::encode(secret_33));
        drop(closed);

        let mut screen = AddKeyScreen::new(identity, &staged.ctx);
        let submitted = hex::encode(secret_11);
        let own_context = submit_entered_key(&mut screen, &submitted);
        let stale_success = || BackendTaskSuccessResult::AddedKeyToIdentity(FeeResult::new(1, 1));

        screen.display_backend_task_result(&stale_context, stale_success());
        assert!(
            screen.add_key_status == AddKeyStatus::WaitingForResult,
            "a stale add's success leaves the pending add running"
        );
        assert_eq!(screen.submitted_private_key.text(), submitted);

        let not_saved = TaskError::IdentityKeyAddedButIdentityUnloaded;
        screen.display_backend_task_error(&own_context, &not_saved);
        screen.display_task_error(&not_saved);
        screen.display_message("not saved", MessageType::Error);
        assert!(screen.add_key_status == AddKeyStatus::KeyOnNetworkNotSaved);

        screen.display_backend_task_result(&stale_context, stale_success());
        assert!(
            screen.add_key_status == AddKeyStatus::KeyOnNetworkNotSaved,
            "a stale add's success keeps the rescue view"
        );
        assert_eq!(screen.submitted_private_key.text(), submitted);
    }

    /// A stale same-identity add's failure is not this screen's failure,
    /// neither while its add is pending nor once its rescue view is shown.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stale_same_identity_add_error_does_not_settle_this_add() {
        let secret_11 = crate::test_support::keys::secret_bytes();
        let secret_33 = crate::test_support::keys::secret_bytes();
        let (staged, identity) = staged_screen_parts(true).await;
        let mut closed = AddKeyScreen::new(identity.clone(), &staged.ctx);
        let stale_context = submit_entered_key(&mut closed, &hex::encode(secret_33));
        drop(closed);

        let mut screen = AddKeyScreen::new(identity, &staged.ctx);
        let submitted = hex::encode(secret_11);
        let own_context = submit_entered_key(&mut screen, &submitted);
        let derived_not_saved = || TaskError::DerivedIdentityKeyAddedButNotSaved {
            source: Box::new(TaskError::IdentityKeySlotOccupied),
        };

        for stale_error in [TaskError::WalletLocked, derived_not_saved()] {
            screen.display_backend_task_error(&stale_context, &stale_error);
            screen.display_task_error(&stale_error);
            screen.display_message("stale", MessageType::Error);
            assert!(
                screen.add_key_status == AddKeyStatus::WaitingForResult,
                "a stale add's failure leaves the pending add running"
            );
            assert_eq!(screen.submitted_private_key.text(), submitted);
        }

        let not_saved = TaskError::IdentityKeyAddedButIdentityUnloaded;
        screen.display_backend_task_error(&own_context, &not_saved);
        screen.display_task_error(&not_saved);
        screen.display_message("not saved", MessageType::Error);
        assert!(screen.add_key_status == AddKeyStatus::KeyOnNetworkNotSaved);

        let stale_error = derived_not_saved();
        screen.display_backend_task_error(&stale_context, &stale_error);
        screen.display_task_error(&stale_error);
        screen.display_message("stale", MessageType::Error);
        assert!(
            screen.add_key_status == AddKeyStatus::KeyOnNetworkNotSaved,
            "a stale add's failure keeps the rescue view and its copy button"
        );
        assert_eq!(screen.submitted_private_key.text(), submitted);
    }

    /// A derived key on the network but not saved here gets the no-copy
    /// state: no private key field and no copy button, since no private key
    /// exists. A user-entered key keeps both.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn derived_key_not_saved_offers_nothing_to_copy() {
        let not_saved_harness = |screen: AddKeyScreen| {
            Harness::builder().with_max_steps(30).build_ui_state(
                |ui, screen: &mut AddKeyScreen| {
                    if screen.add_key_status == AddKeyStatus::DerivedKeyOnNetworkNotSaved {
                        screen.show_derived_key_not_saved(ui);
                    } else {
                        screen.show_key_not_saved(ui);
                    }
                },
                screen,
            )
        };
        let (staged, identity) = staged_screen_parts(true).await;

        let mut screen = AddKeyScreen::new(identity.clone(), &staged.ctx);
        let own_add = pending_add(&mut screen);
        let not_saved = TaskError::DerivedIdentityKeyAddedButNotSaved {
            source: Box::new(TaskError::IdentityKeySlotOccupied),
        };
        screen.display_backend_task_error(&own_add, &not_saved);
        assert!(!screen.display_task_error(&not_saved));
        screen.display_message("not saved", MessageType::Error);
        assert!(screen.add_key_status == AddKeyStatus::DerivedKeyOnNetworkNotSaved);
        let mut harness = not_saved_harness(screen);
        harness.run();
        assert!(harness.query_by_label("Copy private key").is_none());
        assert!(harness.query_by_label("Private Key:").is_none());
        assert!(harness.query_by_label("Back").is_some());

        let mut screen = AddKeyScreen::new(identity, &staged.ctx);
        let own_add = pending_add(&mut screen);
        screen
            .display_backend_task_error(&own_add, &TaskError::IdentityKeyAddedButIdentityUnloaded);
        screen.display_task_error(&TaskError::IdentityKeyAddedButIdentityUnloaded);
        screen.display_message("not saved", MessageType::Error);
        assert!(screen.add_key_status == AddKeyStatus::KeyOnNetworkNotSaved);
        let mut harness = not_saved_harness(screen);
        harness.run();
        assert!(harness.query_by_label("Copy private key").is_some());
    }

    #[test]
    fn add_key_returns_to_its_caller() {
        use crate::context::test_support::{identity_holding, test_app_context};

        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(dir.path());
        for status in [
            AddKeyStatus::Complete,
            AddKeyStatus::KeyOnNetworkNotSaved,
            AddKeyStatus::DerivedKeyOnNetworkNotSaved,
        ] {
            let mut screen = AddKeyScreen::new(identity_holding(&[]), &ctx);
            screen.add_key_status = status;
            let mut harness = Harness::builder()
                .with_size(egui::vec2(1280.0, 900.0))
                .build_ui_state(
                    |ui, (screen, action): &mut (AddKeyScreen, AppAction)| {
                        let frame_action = screen.ui(ui);
                        if frame_action != AppAction::None {
                            *action = frame_action;
                        }
                    },
                    (screen, AppAction::None),
                );
            harness.run();
            harness.get_by_label("Back").click();
            harness.run();
            assert_eq!(harness.state().1, AppAction::PopScreenAndRefresh);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With contract bounds on and no wallet to derive from, the manual-entry
    /// form is taller than an 800x600 window; it scrolls so its Add Key action
    /// can be brought into view, and clicking it there dispatches nothing while
    /// the form is incomplete.
    #[test]
    fn contract_bound_form_scrolls_to_its_add_key_action() {
        use egui::accesskit::Role;
        use egui_kittest::kittest::Queryable;

        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let identity = crate::context::test_support::bare_user_identity(
            Identifier::random(),
            dash_sdk::dpp::dashcore::Network::Testnet,
        );
        let mut screen = AddKeyScreen::new(identity, &context);
        screen.enable_contract_bounds = true;
        // Unnamed key-type, purpose and security-level controls predate this
        // test; naming them is not this change.
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(800.0, 600.0))
            .with_accessibility_check(false)
            .with_context_setup(|ctx| {
                ctx.set_fonts(crate::bundled::fonts().expect("bundled fonts load"));
                crate::ui::theme::apply_theme(ctx, crate::ui::theme::ThemeMode::Light);
            })
            .build_ui_state(
                |ui, (screen, actions): &mut (AddKeyScreen, Vec<AppAction>)| {
                    actions.push(screen.ui(ui));
                },
                (screen, Vec::new()),
            );
        harness.run_steps(3);
        let action = |harness: &egui_kittest::Harness<'_, (AddKeyScreen, Vec<AppAction>)>| {
            harness
                .query_all_by_role_and_label(Role::Button, "Add Key")
                .filter(|node| node.rect().top() > 100.0)
                .last()
                .expect("the form's Add Key action, below the breadcrumb")
                .rect()
        };
        harness
            .query_all_by_role_and_label(Role::Button, "Add Key")
            .filter(|node| node.rect().top() > 100.0)
            .last()
            .expect("the form's Add Key action")
            .scroll_to_me();
        harness.run_steps(3);
        let rect = action(&harness);
        assert!(
            harness.ctx.content_rect().contains_rect(rect),
            "Add Key must be scrolled fully into view: {rect:?}"
        );
        harness
            .query_all_by_role_and_label(Role::Button, "Add Key")
            .filter(|node| node.rect().top() > 100.0)
            .last()
            .expect("the form's Add Key action")
            .click();
        harness.run_steps(3);
        assert!(
            !harness.state().1.iter().any(|action| matches!(
                action,
                AppAction::BackendTask(_)
                    | AppAction::BackendTasks(..)
                    | AppAction::BackendTaskWithContext { .. }
                    | AppAction::BackendTasksWithContexts(..)
            )),
            "an incomplete form must not dispatch a task"
        );
    }

    #[test]
    fn limit_fields_stay_available_before_protocol_verification() {
        use egui_kittest::kittest::Queryable;

        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        assert_eq!(context.protocol_version_info().verified_version, None);
        let identity = crate::context::test_support::bare_user_identity(
            dash_sdk::platform::Identifier::random(),
            dash_sdk::dpp::dashcore::Network::Testnet,
        );
        let mut screen = AddKeyScreen::new(identity, &context);
        screen.purpose = Purpose::AUTHENTICATION;
        screen.security_level = SecurityLevel::HIGH;
        screen.enable_budget = true;
        screen.enable_expiry = true;
        screen.validity_days_input = "30".to_string();
        let mut harness = egui_kittest::Harness::builder().build_ui_state(
            |ui, screen: &mut AddKeyScreen| {
                egui::Grid::new("limits").show(ui, |ui| screen.render_limits_rows(ui));
            },
            screen,
        );
        harness.run();
        assert!(harness.state().enable_budget);
        assert!(harness.state().enable_expiry);
        assert!(
            harness
                .query_by_role_and_label(egui::accesskit::Role::TextInput, "Spending Limit (DASH):")
                .is_some()
        );
        assert!(
            harness
                .query_by_role_and_label(egui::accesskit::Role::TextInput, "Expires After (days):")
                .is_some()
        );
    }

    /// Regression: a mistyped number of days surfaced as a global error banner
    /// that put the whole screen into its error state, instead of a note
    /// under the field like the app's other form fields.
    #[test]
    fn a_mistyped_expiry_is_reported_under_its_field() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        crate::context::test_support::prove_protocol_version(&context, 14);
        let identity = crate::context::test_support::bare_user_identity(
            dash_sdk::platform::Identifier::new([0xA1; 32]),
            dash_sdk::dpp::dashcore::Network::Testnet,
        );
        let mut screen = AddKeyScreen::new(identity, &context);
        screen.purpose = Purpose::AUTHENTICATION;
        screen.security_level = SecurityLevel::HIGH;
        screen.enable_expiry = true;
        screen.validity_days_input = "thirty".to_string();

        let action = screen.validate_and_add_key();
        assert!(matches!(action, AppAction::None));
        assert!(
            !matches!(screen.add_key_status, AddKeyStatus::Error),
            "a typo must not put the screen into its error state"
        );
        assert_eq!(
            screen.validity_days_error.as_deref(),
            Some(KeyLimitsError::DaysNotANumber.to_string().as_str())
        );
    }

    /// SEC-104: both "on the network, not saved here" outcomes switch the
    /// screen to keeping the private key on hand; the derived-key ones switch
    /// it to the no-copy state; ordinary failures do neither.
    #[test]
    fn only_post_broadcast_save_failures_keep_the_private_key_on_screen() {
        let status = |error: TaskError| on_network_not_saved_status(&error);
        assert!(
            status(TaskError::IdentityKeyAddedButNotSaved {
                source: Box::new(TaskError::IdentityKeyProtectionDowngrade),
            }) == Some(AddKeyStatus::KeyOnNetworkNotSaved)
        );
        assert!(
            status(TaskError::IdentityKeyAddedButIdentityUnloaded)
                == Some(AddKeyStatus::KeyOnNetworkNotSaved)
        );
        assert!(
            status(TaskError::IdentityKeyAddedButNotSavedWhileProtected)
                == Some(AddKeyStatus::KeyOnNetworkNotSaved)
        );
        assert!(
            status(TaskError::IdentityKeyAddedButSlotOccupied)
                == Some(AddKeyStatus::KeyOnNetworkNotSaved)
        );
        assert!(
            status(TaskError::DerivedIdentityKeyAddedButNotSaved {
                source: Box::new(TaskError::IdentityKeySlotOccupied),
            }) == Some(AddKeyStatus::DerivedKeyOnNetworkNotSaved)
        );
        assert!(
            status(TaskError::DerivedIdentityKeyAddedButIdentityUnloaded)
                == Some(AddKeyStatus::DerivedKeyOnNetworkNotSaved)
        );
        assert!(status(TaskError::MasterKeyNotFound).is_none());
        assert!(status(TaskError::IdentityKeyProtectionDowngrade).is_none());
    }
    #[test]
    fn review_1120_budget_fields_name_their_dash_unit() {
        use egui_kittest::kittest::Queryable;
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let identity = crate::context::test_support::bare_user_identity(
            dash_sdk::platform::Identifier::random(),
            dash_sdk::dpp::dashcore::Network::Testnet,
        );
        let mut screen = AddKeyScreen::new(identity, &ctx);
        screen.purpose = Purpose::AUTHENTICATION;
        screen.security_level = SecurityLevel::HIGH;
        screen.enable_budget = true;
        screen.enable_expiry = true;
        let mut harness = egui_kittest::Harness::builder().build_ui_state(
            |ui, screen: &mut AddKeyScreen| {
                egui::Grid::new("limits").show(ui, |ui| screen.render_limits_rows(ui));
            },
            screen,
        );
        harness.run();
        assert!(
            harness
                .query_by_role_and_label(egui::accesskit::Role::TextInput, "Spending Limit (DASH):")
                .is_some()
        );
        assert!(harness.query_by_label("Enable spending limit").is_some());
        assert!(harness.query_by_label("Enable expiry").is_some());
    }
}
