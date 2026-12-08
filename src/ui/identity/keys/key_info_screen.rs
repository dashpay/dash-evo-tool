use crate::app::AppAction;
use crate::backend_task::error::TaskError;
use crate::backend_task::identity::IdentityTask;
use crate::backend_task::wallet::WalletTask;
use crate::backend_task::{BackendTask, BackendTaskContext, BackendTaskSuccessResult};
use crate::context::AppContext;
use crate::model::amount::Amount;
use crate::model::datetime::local_date_time_from_unix_millis;
use crate::model::fee_estimation::format_credits_as_dash;
use crate::model::identity_key_limits::{
    KeyLimitsError, KeyLimitsRaise, key_limits_update_signer, parse_key_validity_days,
};
use crate::model::identity_key_protection::validate_protection_password;
use crate::model::identity_key_usability::now_ms;
use crate::model::legacy_recovery::RecoveryItem;
use crate::model::qualified_identity::encrypted_key_storage::{
    PrivateKeyData, WalletDerivationPath,
};
use crate::model::qualified_identity::key_placement::KeyPlacement;
use crate::model::qualified_identity::{PrivateKeyTarget, QualifiedIdentity};
use crate::model::secret::Secret;
use crate::model::wallet::Wallet;
use crate::model::wallet::passphrase::PassphraseError;
use crate::ui::components::MessageBanner;
use crate::ui::components::amount_input::AmountInput;
use crate::ui::components::component_trait::{Component, ComponentResponse};
use crate::ui::components::info_popup::InfoPopup;
use crate::ui::components::left_panel::add_left_panel;
use crate::ui::components::legacy_recovery_section::host_offer;
use crate::ui::components::message_banner::{BannerHandle, OptionBannerExt};
use crate::ui::components::password_input::PasswordInput;
use crate::ui::components::styled::{ConfirmationDialog, ConfirmationStatus, island_central_panel};
use crate::ui::components::styled::{styled_text_edit_multiline, styled_text_edit_singleline};
use crate::ui::components::top_panel::add_top_panel;
use crate::ui::components::wallet_unlock_popup::{
    WalletUnlockPopup, WalletUnlockResult, try_open_wallet_no_password, wallet_needs_unlock,
};
use crate::ui::masternodes::{KeyVocabulary, key_role_label};
use crate::ui::state::legacy_recovery::LegacyRecoveryState;
use crate::ui::theme::DashColors;
use crate::ui::{MessageType, ScreenLike};
use crate::wallet_backend::IdentityKeyView;
use crate::wallet_backend::poison::RwLockRecover;
use crate::wallet_backend::secret_seam::SecretScheme;
use dash_sdk::dashcore_rpc::dashcore::PrivateKey as RPCPrivateKey;
use dash_sdk::dpp::dashcore::address::Payload;
use dash_sdk::dpp::dashcore::ecdsa::EcdsaSecretKey;
use dash_sdk::dpp::dashcore::{Address, PrivateKey, PubkeyHash, ScriptHash};
use dash_sdk::dpp::fee::Credits;
use dash_sdk::dpp::identity::KeyType::BIP13_SCRIPT_HASH;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::hash::IdentityPublicKeyHashMethodsV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v1::IdentityPublicKeyGettersV1;
use dash_sdk::dpp::identity::identity_public_key::contract_bounds::ContractBounds;
use dash_sdk::dpp::identity::{KeyID, KeyType};
use dash_sdk::dpp::key_wallet::bip32::DerivationPath;
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::platform::IdentityPublicKey;
use eframe::egui::{self};
use egui::{Color32, RichText, ScrollArea};
use std::sync::{Arc, RwLock};
use zeroize::Zeroizing;
use zxcvbn::zxcvbn;

pub struct KeyInfoScreen {
    pub identity: QualifiedIdentity,
    pub key: IdentityPublicKey,
    pub private_key_data: Option<(PrivateKeyData, Option<WalletDerivationPath>)>,
    pub decrypted_private_key: Option<RPCPrivateKey>,
    pub app_context: Arc<AppContext>,
    private_key_input: PasswordInput,
    selected_wallet: Option<Arc<RwLock<Wallet>>>,
    wallet_unlock_popup: WalletUnlockPopup,
    wallet_open_attempted: bool,
    message_input: String,
    signed_message: Option<String>,
    view_wallet_unlock: bool,
    wallet_open: bool,
    view_private_key_even_if_encrypted_or_in_wallet: bool,
    show_pop_up_info: Option<String>,
    remove_private_key_dialog: Option<ConfirmationDialog>,
    /// A queued "derive private key for display" request for a wallet-derived
    /// key. Drained at the end of `ui()` into a `WalletTask::DeriveKeyForDisplay`
    /// backend task — the seed is fetched just-in-time and only the WIF returns.
    pending_key_display_request: Option<DerivationPath>,
    /// `true` once a display derivation has been dispatched, so the same
    /// request is not re-queued every frame while the result is in flight.
    key_display_requested: bool,
    /// A queued "sign message" request for a wallet-derived key. Drained at the
    /// end of `ui()` into a `WalletTask::SignMessageWithKey` backend task — the
    /// seed is fetched just-in-time and only the public signature returns.
    pending_sign_request: Option<DerivationPath>,
    /// A queued "derive for display" request for a vault-backed (`InVault`)
    /// identity key. Drained into `WalletTask::DeriveIdentityKeyForDisplay`.
    pending_identity_key_display: bool,
    /// A queued "sign message" request for a vault-backed identity key. Drained
    /// into `WalletTask::SignMessageWithIdentityKey`.
    pending_identity_sign: bool,
    /// Identity key password protection: cached at-rest protection status of
    /// this identity's vault keys. `None` until first probed; invalidated
    /// after a migration so the status line re-reads the vault.
    protection_status: Option<Result<IdentityProtectionStatus, TaskError>>,
    /// Which step of the opt-in / opt-out flow is active.
    protection_stage: ProtectionStage,
    /// The danger confirmation dialog gating the active flow.
    protection_confirm: Option<ConfirmationDialog>,
    /// Opt-in password entry (new password + confirmation + hint).
    protection_new_password: PasswordInput,
    protection_confirm_password: PasswordInput,
    protection_hint: String,
    /// Opt-out password entry (verify the current password).
    protection_verify_password: PasswordInput,
    /// Inline validation error for the protection password form.
    protection_form_error: Option<String>,
    /// True while a Protect/Unprotect task is in flight (disables the
    /// action button so the same migration is not dispatched twice).
    protection_in_flight: bool,
    /// A queued opt-in dispatch (password + hint), drained in `ui()`.
    pending_protect: Option<(Secret, Option<String>)>,
    /// A queued opt-out dispatch (current password), drained in `ui()`.
    pending_unprotect: Option<Secret>,
    /// The offer to restore keys this identity left behind in the previous
    /// version's saved data (issue #889). Scoped to the identity, not to the
    /// key on screen, so it appears wherever a key of a partially-restored
    /// identity is opened.
    recovery: LegacyRecoveryState,
    /// A queued restore (the approved items), drained in `ui()`.
    pending_recovery_restore: Option<Vec<RecoveryItem>>,
    /// The screen this key was opened from, for the breadcrumb back to it.
    parent: Option<&'static str>,
    /// What is left of this key's budget, for a key that has one.
    remaining_budget: RemainingBudget,
    budget_request: crate::ui::state::PendingRequest,
    /// The amount to add to the key's spending limit (Raise Limits form).
    raise_budget_input: Option<AmountInput>,
    raise_budget: Option<Amount>,
    raise_budget_valid: bool,
    /// The number of days to extend the key's expiry by (Raise Limits form).
    raise_days_input: String,
    /// Why the Raise Limits form cannot be sent, shown under it.
    raise_form_error: Option<String>,
    /// A limits raise is in flight; the form is disabled until it settles.
    raise_in_flight: bool,
    /// The progress banner of the raise in flight, cleared when it settles.
    raise_banner: Option<BannerHandle>,
    /// The confirmation of a quoted raise, open while the user decides.
    raise_confirmation: Option<ConfirmationDialog>,
    /// The raise the open confirmation shows; the one dispatched on confirm.
    quoted_raise: Option<KeyLimitsRaise>,
    /// A confirmed raise waiting for dispatch.
    pending_raise: Option<KeyLimitsRaise>,
    masternode_origin: bool,
}

/// What the screen knows about the remaining budget of a budgeted key. Only
/// Platform tracks it: the key carries the lifetime total, never what is left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RemainingBudget {
    /// Not asked for yet (or asked again after a refresh).
    #[default]
    NotRequested,
    /// The read is in flight.
    Loading,
    /// Platform's answer: `None` when it tracks no budget for the key.
    Known(Option<Credits>),
    /// The read failed; the total is still shown.
    Unavailable,
}

/// At-rest protection posture of an identity's vault-stored keys.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IdentityProtectionStatus {
    /// No keys live in the identity vault (e.g. only wallet-derived keys); the
    /// per-identity protection control does not apply.
    NoVaultKeys,
    /// Every vault key is keyless (Tier-1) — signs prompt-free (the default).
    Unprotected,
    /// Every vault key is password-protected (Tier-2).
    Protected,
    /// A partial state (some protected, some not) — typically a crash mid
    /// migration. The UI offers "Finish protecting".
    Mixed,
}

/// Which step of the Key Protection opt-in / opt-out flow is on screen.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum ProtectionStage {
    /// Status line + action button only.
    #[default]
    Idle,
    /// The danger warning before opt-in is showing.
    ConfirmAdd,
    /// The new-password form (opt-in) is showing.
    EnterNewPassword,
    /// The danger warning before opt-out is showing.
    ConfirmRemove,
    /// The verify-password form (opt-out) is showing.
    EnterVerifyPassword,
}

impl ScreenLike for KeyInfoScreen {
    fn cached_data_changed(&mut self, update: crate::backend_task::CacheUpdate) {
        if update.network == self.app_context.network
            && matches!(
                update.domain,
                crate::backend_task::CacheDomain::Identities
                    | crate::backend_task::CacheDomain::All
            )
        {
            self.reload_identity();
            self.remaining_budget = RemainingBudget::NotRequested;
            self.budget_request.clear();
            self.protection_status = None;
        }
    }
    fn accepts_legacy_recovery_result(
        &self,
        context: &BackendTaskContext,
        completed: bool,
    ) -> bool {
        self.recovery.accepts_result(context, completed)
    }

    /// Re-read the record this screen persists, because another writer may have
    /// changed it while the screen sat in the stack.
    ///
    /// A restore run from the node page — or any backend task whose result
    /// reached whichever screen was visible at the time — writes this identity
    /// behind this screen's back. Its key add and remove paths persist the whole
    /// clone taken when it opened, so a clone that missed a write puts the
    /// pre-write record back on the next key edit. The masternode detail view
    /// re-reads on arrival for the same reason.
    ///
    /// This is the hook that has to carry it: `AppState` dispatches
    /// `refresh_on_arrival` only to root screens, and this screen is always
    /// pushed onto the screen stack. What reaches a pushed screen is `refresh` —
    /// from `AppAction::Refresh` and from the
    /// `PopScreenAndRefresh` that reveals it. `refresh_on_arrival` defaults to
    /// delegating here, so both hooks run this.
    fn refresh(&mut self) {
        self.reload_identity();
        self.protection_status = None;
        self.recovery.refresh_on_arrival();
        self.remaining_budget = RemainingBudget::NotRequested;
        self.budget_request.clear();
    }

    fn display_backend_task_result(
        &mut self,
        context: &BackendTaskContext,
        result: BackendTaskSuccessResult,
    ) {
        if matches!(
            result,
            BackendTaskSuccessResult::IdentityKeyRemainingBudgets { .. }
        ) && self.budget_request.settle(context).is_none()
        {
            return;
        }
        self.display_task_result(result);
    }

    fn display_task_result(&mut self, backend_task_success_result: BackendTaskSuccessResult) {
        match backend_task_success_result {
            BackendTaskSuccessResult::WalletKeyForDisplay { wif, .. } => {
                // The backend derived the key just-in-time; reconstruct the
                // RPC private key from the WIF only to render WIF + hex. The
                // seed never crossed into the UI.
                match RPCPrivateKey::from_wif(wif.expose_secret()) {
                    Ok(private_key) => self.decrypted_private_key = Some(private_key),
                    Err(e) => {
                        self.key_display_requested = false;
                        let banner = MessageBanner::set_global(
                            self.app_context.egui_ctx(),
                            "Could not display the private key. Please retry.",
                            MessageType::Error,
                        );
                        banner.with_details(e);
                        banner.disable_auto_dismiss();
                    }
                }
            }
            BackendTaskSuccessResult::WalletMessageSigned { signature, .. } => {
                self.signed_message = Some(signature);
            }
            BackendTaskSuccessResult::IdentityKeyForDisplay { wif, .. } => {
                match RPCPrivateKey::from_wif(wif.expose_secret()) {
                    Ok(private_key) => self.decrypted_private_key = Some(private_key),
                    Err(e) => {
                        self.key_display_requested = false;
                        let banner = MessageBanner::set_global(
                            self.app_context.egui_ctx(),
                            "Could not display the private key. Please retry.",
                            MessageType::Error,
                        );
                        banner.with_details(e);
                        banner.disable_auto_dismiss();
                    }
                }
            }
            BackendTaskSuccessResult::IdentityMessageSigned { signature, .. } => {
                self.signed_message = Some(signature);
            }
            BackendTaskSuccessResult::IdentityKeysProtected { .. } => {
                self.protection_in_flight = false;
                self.protection_status = None; // re-probe the vault on next render
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "This identity's keys are now password-protected. You will be asked for the password each time they sign.",
                    MessageType::Success,
                );
            }
            BackendTaskSuccessResult::IdentityKeyRemainingBudgets {
                identity_id,
                ref budgets,
            } if identity_id == self.identity.identity.id() => {
                // The answer holds an entry for every key it was asked about:
                // no entry means it is about other keys, not this one.
                if let Some(budget) = budgets.get(&self.key.id()) {
                    self.remaining_budget = RemainingBudget::Known(*budget);
                }
            }
            BackendTaskSuccessResult::IdentityKeyLimitsRaised {
                identity_id,
                ref key,
            } if identity_id == self.identity.identity.id() && key.id() == self.key.id() => {
                self.raise_in_flight = false;
                self.raise_banner.take();
                self.raise_budget_input = None;
                self.raise_budget = None;
                self.raise_budget_valid = true;
                self.raise_days_input.clear();
                self.raise_form_error = None;
                // The backend stored the raised key; show it and read what is
                // left of the new budget.
                self.reload_identity();
                self.remaining_budget = RemainingBudget::NotRequested;
                self.budget_request.clear();
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "The key's limits were raised.",
                    MessageType::Success,
                );
            }
            BackendTaskSuccessResult::IdentityKeysUnprotected { .. } => {
                self.protection_in_flight = false;
                self.protection_status = None; // re-probe the vault on next render
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "Password protection removed. This identity's keys will now sign automatically.",
                    MessageType::Success,
                );
            }
            ref result => {
                // The offer attributes the result, re-arms itself and reports
                // the outcome; what is left is this screen's own. The clone it
                // persists on every key edit is now stale — writing it back
                // would erase the keys just restored — and restored keys land
                // in the vault, so the protection line has to re-read it.
                if self
                    .recovery
                    .absorb_result(self.app_context.egui_ctx(), result)
                {
                    self.reload_identity();
                    self.protection_status = None;
                }
            }
        }
    }

    fn display_message(&mut self, _message: &str, message_type: MessageType) {
        // A migration that failed surfaces as an error banner (set centrally by
        // AppState); clear the in-flight gate so the user can retry, and
        // re-probe the vault in case a partial change landed.
        if self.protection_in_flight && matches!(message_type, MessageType::Error) {
            self.protection_in_flight = false;
            self.protection_status = None;
        }
    }

    fn display_backend_task_error(&mut self, context: &BackendTaskContext, _error: &TaskError) {
        self.recovery.absorb_error(context);
        if context.key_remaining_budgets_identity() == Some(self.identity.identity.id())
            && self.budget_request.settle(context).is_some()
        {
            self.remaining_budget = RemainingBudget::Unavailable;
        }
        if context.raise_key_limits_target() == Some((self.identity.identity.id(), self.key.id())) {
            self.raise_in_flight = false;
            self.raise_banner.take();
            // A refused raise may have stored the key as Platform holds it:
            // show that, so the next quote starts from it.
            self.reload_identity();
            self.remaining_budget = RemainingBudget::NotRequested;
            self.budget_request.clear();
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> AppAction {
        let ctx = ui.ctx().clone();
        let ctx = &ctx;
        let mut action = add_top_panel(ui, &self.app_context, self.breadcrumb(), vec![]);

        action |= add_left_panel(
            ui,
            &self.app_context,
            if self.masternode_origin {
                crate::ui::RootScreenType::RootScreenMasternodes
            } else {
                crate::ui::RootScreenType::RootScreenIdentityHub
            },
        );

        action |= island_central_panel(ui, |ui| {
            let inner_action = AppAction::None;

            ScrollArea::vertical().show(ui, |ui| {
                let text_primary = DashColors::text_primary(ui.style().visuals.dark_mode);
                ui.heading(RichText::new("Key Information").color(text_primary));
                ui.add_space(10.0);

                egui::Grid::new("key_info_grid")
                    .num_columns(2)
                    .spacing([10.0, 10.0])
                    .striped(false)
                    .show(ui, |ui| {
                        // Key ID
                        ui.label(RichText::new("Key ID:").strong().color(text_primary));
                        ui.label(RichText::new(format!("{}", self.key.id())).color(text_primary));
                        ui.end_row();

                        // Purpose, in the same words the keys list and the
                        // restore offer use for this key — one key cannot be
                        // called three things across three screens.
                        ui.label(RichText::new("Purpose:").strong().color(text_primary));
                        let (role, role_tip) = key_role_label(
                            KeyVocabulary::from(self.identity.identity_type),
                            &self.published_on(),
                            &self.key,
                        );
                        let purpose_label = ui.label(RichText::new(role).color(text_primary));
                        if let Some(tip) = role_tip {
                            purpose_label.on_hover_text(tip);
                        }
                        ui.end_row();

                        // The raw Platform purpose is Expert diagnostics, so it
                        // gets a labelled field of its own beside Security Level
                        // and Type rather than being spliced into the caption
                        // above, which has to stay one translatable phrase.
                        if self
                            .app_context
                            .user_role()
                            .at_least(crate::model::user_role::UserRole::Power)
                        {
                            ui.label(
                                RichText::new("Platform purpose:")
                                    .strong()
                                    .color(text_primary),
                            );
                            ui.label(
                                RichText::new(format!("{:?}", self.key.purpose()))
                                    .color(text_primary),
                            );
                            ui.end_row();
                        }

                        // Security Level
                        ui.label(
                            RichText::new("Security Level:")
                                .strong()
                                .color(text_primary),
                        );
                        ui.label(
                            RichText::new(format!("{:?}", self.key.security_level()))
                                .color(text_primary),
                        );
                        ui.end_row();

                        // Type
                        ui.label(RichText::new("Type:").strong().color(text_primary));
                        ui.label(
                            RichText::new(format!("{:?}", self.key.key_type())).color(text_primary),
                        );
                        ui.end_row();

                        // Read Only
                        ui.label(RichText::new("Read Only:").strong().color(text_primary));
                        ui.label(
                            RichText::new(format!("{}", self.key.read_only())).color(text_primary),
                        );
                        ui.end_row();

                        // Disabled
                        ui.label(
                            RichText::new("Active/Disabled:")
                                .strong()
                                .color(text_primary),
                        );
                        if !self.key.is_disabled() {
                            ui.label(RichText::new("Active").color(text_primary));
                        } else {
                            ui.label(RichText::new("Disabled").color(text_primary));
                        }
                        ui.end_row();

                        self.render_key_limits_rows(ui, text_primary);

                        if let Some((_, Some(wallet_derivation_path))) =
                            self.private_key_data.as_ref()
                        {
                            // Disabled
                            ui.label(
                                RichText::new("In local Wallet")
                                    .strong()
                                    .color(text_primary),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "At derivation path {}",
                                    wallet_derivation_path.derivation_path
                                ))
                                .strong()
                                .color(text_primary),
                            );
                            ui.end_row();
                        }

                        // Contract Bounds
                        if let Some(contract_bounds) = self.key.contract_bounds() {
                            ui.label(
                                RichText::new("Contract Bounds:")
                                    .strong()
                                    .color(text_primary),
                            );
                            match contract_bounds {
                                ContractBounds::SingleContract { id } => {
                                    ui.label(
                                        RichText::new(format!("Contract ID: {}", id))
                                            .color(text_primary),
                                    );
                                }
                                ContractBounds::SingleContractDocumentType {
                                    id,
                                    document_type_name,
                                } => {
                                    ui.label(
                                        RichText::new(format!(
                                            "Contract ID: {}\nDocument Type: {}",
                                            id, document_type_name
                                        ))
                                        .color(text_primary),
                                    );
                                }
                                ContractBounds::ContractGroup { id } => {
                                    ui.label(
                                        RichText::new(format!(
                                            "This key can only sign for the contracts, document types and tokens in contract group {id}."
                                        ))
                                        .color(text_primary),
                                    );
                                }
                            }
                            ui.end_row();
                        }

                        ui.end_row();
                    });

                self.render_raise_limits(ui, text_primary);

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(10.0);

                // Display the public key information
                ui.heading(RichText::new("Public Key Information").color(text_primary));
                ui.add_space(10.0);

                egui::Grid::new("public_key_info_grid")
                    .num_columns(2)
                    .spacing([10.0, 10.0])
                    .striped(false)
                    .show(ui, |ui| {
                        match self.key.key_type() {
                            KeyType::ECDSA_SECP256K1 | KeyType::BLS12_381 => {
                                // Public Key Hex
                                ui.label(
                                    RichText::new("Public Key (Hex):")
                                        .strong()
                                        .color(text_primary),
                                );
                                ui.label(
                                    RichText::new(self.key.data().to_string(Encoding::Hex))
                                        .color(text_primary),
                                );
                                ui.end_row();

                                // Public Key Hex
                                ui.label(
                                    RichText::new("Public Key (Base64):")
                                        .strong()
                                        .color(text_primary),
                                );
                                ui.label(
                                    RichText::new(self.key.data().to_string(Encoding::Base64))
                                        .color(text_primary),
                                );
                                ui.end_row();
                            }
                            _ => {}
                        }

                        // Public Key Hash
                        ui.label(
                            RichText::new("Public Key Hash:")
                                .strong()
                                .color(text_primary),
                        );
                        match self.key.public_key_hash() {
                            Ok(hash) => {
                                let hash_hex = hex::encode(hash);
                                ui.label(RichText::new(hash_hex).color(text_primary));
                            }
                            Err(e) => {
                                ui.colored_label(egui::Color32::RED, format!("Error: {}", e));
                            }
                        }

                        if self.key.key_type().is_core_address_key_type() {
                            // Public Key Hash
                            ui.label(RichText::new("Address:").strong().color(text_primary));
                            match self.key.public_key_hash() {
                                Ok(hash) => {
                                    let address = if self.key.key_type() == BIP13_SCRIPT_HASH {
                                        Address::new(
                                            self.app_context.network,
                                            Payload::ScriptHash(ScriptHash::from_byte_array(hash)),
                                        )
                                    } else {
                                        Address::new(
                                            self.app_context.network,
                                            Payload::PubkeyHash(PubkeyHash::from_byte_array(hash)),
                                        )
                                    };
                                    ui.label(
                                        RichText::new(address.to_string()).color(text_primary),
                                    );
                                }
                                Err(e) => {
                                    ui.colored_label(egui::Color32::RED, format!("Error: {}", e));
                                }
                            }
                        }

                        ui.end_row();
                    });

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(10.0);

                // Display the private key if available
                if let Some((private_key, _)) = self.private_key_data.as_mut() {
                    ui.heading(RichText::new("Private Key").color(text_primary));
                    ui.add_space(10.0);

                    match private_key {
                        PrivateKeyData::Clear(clear) | PrivateKeyData::AlwaysClear(clear) => {
                            egui::Grid::new("private_key_grid")
                                .num_columns(2)
                                .spacing([10.0, 10.0])
                                .show(ui, |ui| {
                                    if let Ok(private_key) =
                                        PrivateKey::from_byte_array(clear, self.app_context.network)
                                    {
                                        ui.label(
                                            RichText::new("Private Key (WIF):")
                                                .strong()
                                                .color(ui.visuals().text_color()),
                                        );
                                        let wif = Secret::new(private_key.to_wif());
                                        // WIF displayed as plaintext label — user-initiated key view.
                                        // Secret wrapper provides zeroize-on-drop for the Rust-side variable.
                                        ui.label(
                                            RichText::new(wif.expose_secret())
                                                .color(ui.visuals().text_color()),
                                        );
                                        ui.end_row();
                                    }

                                    ui.label(
                                        RichText::new("Private Key (Hex):")
                                            .strong()
                                            .color(ui.visuals().text_color()),
                                    );
                                    let private_key_hex = Secret::new(hex::encode(clear));
                                    // WIF displayed as plaintext label — user-initiated key view.
                                    // Secret wrapper provides zeroize-on-drop for the Rust-side variable.
                                    ui.label(
                                        RichText::new(private_key_hex.expose_secret())
                                            .color(ui.visuals().text_color()),
                                    );
                                    ui.end_row();
                                });
                            ui.add_space(10.0);
                            if ui.button("Remove private key from DET").clicked() {
                                self.remove_private_key_dialog = Some(
                                    ConfirmationDialog::new(
                                        "Remove Private Key",
                                        "Are you sure you want to remove the private key?",
                                    )
                                    .confirm_text(Some("Remove"))
                                    .cancel_text(Some("Cancel"))
                                    .danger_mode(true),
                                );
                            }
                            self.render_sign_input(ui);
                        }
                        PrivateKeyData::Encrypted(_) => {
                            // This version cannot open the per-key envelope of
                            // early versions; entering the key again files a
                            // copy it can use in the same place.
                            ui.label(
                                RichText::new(
                                    "This key was saved by an older version of Dash Evo Tool and must be entered again before it can be used.",
                                )
                                .color(text_primary),
                            );
                            ui.add_space(10.0);
                            ui.label(RichText::new("Enter Private Key:").color(text_primary));
                            self.private_key_input.show(ui);
                            if ui.button("Add Private Key").clicked() {
                                self.validate_and_store_private_key();
                            }
                        }
                        PrivateKeyData::AtWalletDerivationPath(derivation_path) => {
                            if self.wallet_open
                                && self.view_private_key_even_if_encrypted_or_in_wallet
                                && self.selected_wallet.is_some()
                            {
                                if let Some(private_key) = &self.decrypted_private_key {
                                    Self::render_decrypted_key_grid(ui, private_key);
                                } else {
                                    Self::queue_key_display(
                                        &mut self.pending_key_display_request,
                                        &mut self.key_display_requested,
                                        &derivation_path.derivation_path,
                                    );
                                    ui.label(
                                        RichText::new("Deriving private key…")
                                            .color(ui.visuals().text_color()),
                                    );
                                }
                                self.render_sign_input(ui);
                            } else if self.wallet_open {
                                let notice = wallet_key_notice(
                                    self.selected_wallet
                                        .as_ref()
                                        .map(|wallet| wallet.read_recover())
                                        .as_deref(),
                                );
                                ui.label(RichText::new(notice).color(text_primary));
                                ui.add_space(10.0);

                                if ui.button("View Private Key").clicked() {
                                    self.view_private_key_even_if_encrypted_or_in_wallet = true;
                                    self.view_wallet_unlock = true;
                                }
                                if let Some(private_key) = &self.decrypted_private_key {
                                    Self::render_decrypted_key_grid(ui, private_key);
                                } else {
                                    Self::queue_key_display(
                                        &mut self.pending_key_display_request,
                                        &mut self.key_display_requested,
                                        &derivation_path.derivation_path,
                                    );
                                    ui.label(
                                        RichText::new("Deriving private key…")
                                            .color(ui.visuals().text_color()),
                                    );
                                }
                                self.render_sign_input(ui);
                            } else {
                                let notice = wallet_key_notice(
                                    self.selected_wallet
                                        .as_ref()
                                        .map(|wallet| wallet.read_recover())
                                        .as_deref(),
                                );
                                ui.label(RichText::new(notice).color(text_primary));
                                ui.add_space(10.0);

                                if ui.button("View Private Key").clicked() {
                                    self.view_private_key_even_if_encrypted_or_in_wallet = true;
                                    self.view_wallet_unlock = true;
                                }

                                if ui.button("Sign Message").clicked() {
                                    self.view_wallet_unlock = true;
                                }
                            }
                        }
                        PrivateKeyData::InVault => {
                            // Vault-backed identity key: the raw bytes are
                            // fetched just-in-time by a backend task. The UI
                            // only ever sees the derived WIF for display.
                            ui.label(
                                RichText::new(
                                    "This signing key is stored securely on this device.",
                                )
                                .color(text_primary),
                            );
                            ui.add_space(10.0);
                            if let Some(private_key) = &self.decrypted_private_key {
                                Self::render_decrypted_key_grid(ui, private_key);
                            } else if ui.button("View Private Key").clicked() {
                                self.pending_identity_key_display = true;
                                self.key_display_requested = true;
                            }
                            self.render_sign_input(ui);
                            ui.add_space(10.0);
                            ui.separator();
                            self.render_key_protection_section(ui);
                        }
                    }
                } else {
                    ui.label(RichText::new("Enter Private Key:").color(text_primary));
                    self.private_key_input.show(ui);

                    if ui.button("Add Private Key").clicked() {
                        self.validate_and_store_private_key();
                    }
                    // Error display is handled by the global MessageBanner
                }

                if self.view_wallet_unlock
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
                    } else {
                        self.wallet_open = true;
                    }
                }

                // Show the remove private key confirmation popup
                if self.remove_private_key_dialog.is_some() {
                    self.show_remove_private_key_dialog(ui);
                }

                // Identity-scoped, so it renders whatever this key's own state
                // is: the keys it offers are precisely the ones this identity
                // does not hold.
                self.render_recovery_section(ui);

                ui.add_space(10.0);
            });

            inner_action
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

        // Show the popup window if `show_popup` is true
        if let Some(show_pop_up_info_text) = self.show_pop_up_info.clone() {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    let mut popup = InfoPopup::new(
                        egui::Id::unique("identity_key_sign_message_info_popup"),
                        "Sign Message Info",
                        &show_pop_up_info_text,
                    );
                    if popup.show(ui).inner {
                        self.show_pop_up_info = None;
                    }
                });
        }

        // Drain queued wallet-key requests into backend tasks that fetch the
        // seed just-in-time and derive/sign off the UI thread. Only the public
        // result (WIF for display, signature) returns to the UI.
        if let Some(seed_hash) = self.wallet_seed_hash() {
            if let Some(derivation_path) = self.pending_key_display_request.take() {
                action |= AppAction::BackendTask(BackendTask::WalletTask(
                    WalletTask::DeriveKeyForDisplay {
                        seed_hash,
                        derivation_path,
                    },
                ));
            }
            if let Some(derivation_path) = self.pending_sign_request.take() {
                action |= AppAction::BackendTask(BackendTask::WalletTask(
                    WalletTask::SignMessageWithKey {
                        seed_hash,
                        derivation_path,
                        message: self.message_input.clone(),
                        key_type: self.key.key_type(),
                    },
                ));
            }
        }

        // Vault-backed (InVault) identity-key requests: the raw key is fetched
        // JIT in the backend and only the public WIF / signature returns.
        let identity_id = self.identity.identity.id();
        let key_id = self.key.id();
        let wants_display = std::mem::take(&mut self.pending_identity_key_display);
        let wants_sign = std::mem::take(&mut self.pending_identity_sign);
        if wants_display || wants_sign {
            // The request names the placement this screen sees; the backend
            // chokepoint verifies that label is live and falls through to a
            // sibling placement filing the same key when it is not.
            match self.filed_at() {
                Ok(target) => {
                    if wants_display {
                        action |= AppAction::BackendTask(BackendTask::WalletTask(
                            WalletTask::DeriveIdentityKeyForDisplay {
                                identity_id,
                                target: target.clone(),
                                key_id,
                            },
                        ));
                    }
                    if wants_sign {
                        action |= AppAction::BackendTask(BackendTask::WalletTask(
                            WalletTask::SignMessageWithIdentityKey {
                                identity_id,
                                target,
                                key_id,
                                message: self.message_input.clone(),
                                key_type: self.key.key_type(),
                            },
                        ));
                    }
                }
                Err(error) => {
                    // Each failure mode speaks its own typed message and
                    // remedy, worded for this read path as much as the paste.
                    MessageBanner::set_global_with_error(ctx, error);
                }
            }
        }

        // Drain a queued identity-key protection opt-in / opt-out.
        if let Some((password, hint)) = self.pending_protect.take() {
            MessageBanner::set_global(
                ctx,
                "Protecting this identity's keys. Please wait.",
                MessageType::Info,
            );
            action |= AppAction::BackendTask(BackendTask::IdentityTask(
                IdentityTask::ProtectIdentityKeys {
                    identity_id,
                    password,
                    hint,
                },
            ));
        }
        if let Some(password) = self.pending_unprotect.take() {
            MessageBanner::set_global(
                ctx,
                "Removing password protection. Please wait.",
                MessageType::Info,
            );
            action |= AppAction::BackendTask(BackendTask::IdentityTask(
                IdentityTask::UnprotectIdentityKeys {
                    identity_id,
                    password,
                },
            ));
        }

        self.queued_requests(action)
    }
}

impl KeyInfoScreen {
    /// Add the requests this screen sends on its own (budget read, queued
    /// raise, legacy recovery) to `action`, the frame's action so far.
    fn queued_requests(&mut self, mut action: AppAction) -> AppAction {
        if let Some(raise) = self.pending_raise.take() {
            action |= self.owned_request(BackendTask::IdentityTask(IdentityTask::RaiseKeyLimits {
                identity: Box::new(self.identity.clone()),
                raise,
            }));
        }

        // Legacy recovery: the passive check goes out once per opened screen,
        // and a restore only after the user pressed Restore — so the two can
        // never contend for `action`, which keeps only its most recent value.
        if let Some((task, context)) = self.recovery.ensure_checked() {
            action |= AppAction::BackendTaskWithContext { task, context };
        }
        if let Some(approved) = self.pending_recovery_restore.take()
            && let Some((task, context)) = self.recovery.restore(approved)
        {
            action |= AppAction::BackendTaskWithContext { task, context };
        }

        // A budgeted key: ask Platform what is left of the budget, once per
        // opened (or refreshed) screen. An action carries one request, so the
        // read waits for a frame nothing else claimed, and counts as sent only
        // once it actually goes out.
        if self.remaining_budget == RemainingBudget::NotRequested
            && self.limits_key().total_budget().is_some()
        {
            if matches!(action, AppAction::None) {
                self.remaining_budget = RemainingBudget::Loading;
                action = self.budget_request.dispatch_on_with(
                    BackendTask::IdentityTask(IdentityTask::FetchKeyRemainingBudgets {
                        identity_id: self.identity.identity.id(),
                        key_ids: vec![self.key.id()],
                    }),
                    self.app_context.network(),
                    (),
                );
            } else {
                self.app_context.egui_ctx().request_repaint();
            }
        }

        action
    }

    /// Dispatch `task` with a context, so its result comes back to this
    /// screen even if another screen covers it before the task finishes.
    fn owned_request(&self, task: BackendTask) -> AppAction {
        let context = BackendTaskContext::for_dispatch_on(&task, self.app_context.network());
        if context.raise_key_limits_target().is_some()
            && let Some(banner) = &self.raise_banner
            && let Some(id) = context.dispatch_id()
        {
            self.app_context.egui_ctx().data_mut(|data| {
                data.get_temp_mut_or_default::<std::collections::BTreeMap<u64, BannerHandle>>(
                    egui::Id::unique("key_limits_raises"),
                )
                .insert(id, banner.clone());
            });
        }
        AppAction::BackendTaskWithContext { task, context }
    }

    pub fn new(
        identity: QualifiedIdentity,
        key: IdentityPublicKey,
        private_key_data: Option<(PrivateKeyData, Option<WalletDerivationPath>)>,
        app_context: &Arc<AppContext>,
    ) -> Self {
        let selected_wallet =
            if let Some((_, Some(wallet_derivation_path))) = private_key_data.as_ref() {
                app_context
                    .wallet_context()
                    .hd_wallet(&wallet_derivation_path.wallet_seed_hash)
            } else {
                None
            };
        let recovery = LegacyRecoveryState::new(app_context, identity.identity.id());
        Self {
            identity,
            key,
            private_key_data,
            decrypted_private_key: None,
            app_context: app_context.clone(),
            private_key_input: PasswordInput::new()
                .with_hint_text("Private key (WIF or hex)")
                .with_monospace(),
            selected_wallet,
            wallet_unlock_popup: WalletUnlockPopup::new(),
            wallet_open_attempted: false,
            message_input: "".to_string(),
            signed_message: None,
            view_wallet_unlock: false,
            wallet_open: false,
            view_private_key_even_if_encrypted_or_in_wallet: false,
            show_pop_up_info: None,
            remove_private_key_dialog: None,
            pending_key_display_request: None,
            key_display_requested: false,
            pending_sign_request: None,
            pending_identity_key_display: false,
            pending_identity_sign: false,
            protection_status: None,
            protection_stage: ProtectionStage::Idle,
            protection_confirm: None,
            protection_new_password: PasswordInput::new().with_hint_text("New password"),
            protection_confirm_password: PasswordInput::new().with_hint_text("Confirm password"),
            protection_hint: String::new(),
            protection_verify_password: PasswordInput::new().with_hint_text("Current password"),
            protection_form_error: None,
            protection_in_flight: false,
            pending_protect: None,
            pending_unprotect: None,
            recovery,
            pending_recovery_restore: None,
            parent: None,
            remaining_budget: RemainingBudget::default(),
            budget_request: Default::default(),
            raise_budget_input: None,
            raise_budget: None,
            raise_budget_valid: true,
            raise_days_input: String::new(),
            raise_form_error: None,
            raise_in_flight: false,
            raise_banner: None,
            raise_confirmation: None,
            quoted_raise: None,
            pending_raise: None,
            masternode_origin: false,
        }
    }

    /// The key as the identity currently holds it, for its usage limits: the
    /// snapshot this screen was opened with may be stale
    /// ([`QualifiedIdentity::live_public_key`]).
    fn limits_key(&self) -> &IdentityPublicKey {
        self.identity.live_public_key(&self.key)
    }

    /// The spending limit and expiry rows of the key details grid. A key
    /// without limits shows neither.
    fn render_key_limits_rows(&mut self, ui: &mut egui::Ui, text_primary: Color32) {
        let key = self.limits_key().clone();
        let dark_mode = ui.style().visuals.dark_mode;

        if let Some(total_budget) = key.total_budget() {
            ui.label(
                RichText::new("Spending Limit:")
                    .strong()
                    .color(text_primary),
            );
            let text = match self.remaining_budget {
                RemainingBudget::Known(Some(0)) => format!(
                    "{total} in total. The limit is used up, so the network rejects actions signed with this key.",
                    total = format_credits_as_dash(total_budget)
                ),
                RemainingBudget::Known(Some(remaining)) => format!(
                    "{remaining} left of {total}.",
                    remaining = format_credits_as_dash(remaining),
                    total = format_credits_as_dash(total_budget)
                ),
                RemainingBudget::NotRequested | RemainingBudget::Loading => format!(
                    "{total} in total. Checking how much is left.",
                    total = format_credits_as_dash(total_budget)
                ),
                RemainingBudget::Known(None) | RemainingBudget::Unavailable => format!(
                    "{total} in total. How much is left could not be read. Select Retry to try again.",
                    total = format_credits_as_dash(total_budget)
                ),
            };
            let color = if self.remaining_budget == RemainingBudget::Known(Some(0)) {
                DashColors::error_color(dark_mode)
            } else {
                text_primary
            };
            ui.label(RichText::new(text).color(color)).on_hover_text(
                "This budget covers credits charged to the identity. The final processing fee can exceed the remaining budget. It does not limit token values.",
            );
            ui.end_row();
            if matches!(
                self.remaining_budget,
                RemainingBudget::Known(None) | RemainingBudget::Unavailable
            ) {
                ui.label("");
                if ui.button("Retry").clicked() {
                    self.refresh();
                }
                ui.end_row();
            }
        }

        if let Some(expires_at) = key.expires_at() {
            ui.label(RichText::new("Expires:").strong().color(text_primary));
            let date = local_date_time_from_unix_millis(expires_at);
            if key.is_expired_at(now_ms()) {
                ui.label(
                    RichText::new(format!(
                        "Expired on {date}. The network rejects actions signed with this key."
                    ))
                    .color(DashColors::error_color(dark_mode)),
                );
            } else {
                ui.label(RichText::new(date).color(text_primary));
            }
            ui.end_row();
        }
    }

    /// The Raise Limits section for a key with a spending limit or an expiry:
    /// add to the limit and/or extend the expiry. Requires a key on this device
    /// allowed to sign the change; otherwise it says which key to import.
    fn render_raise_limits(&mut self, ui: &mut egui::Ui, text_primary: Color32) {
        let key = self.limits_key().clone();
        if !key.has_limits() {
            return;
        }
        let dark_mode = ui.style().visuals.dark_mode;

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);
        ui.heading(RichText::new("Raise Limits").color(text_primary));
        ui.add_space(6.0);

        if key.disabled_at().is_some() {
            ui.label(
                RichText::new("This key is disabled, so its limits cannot be raised.")
                    .color(DashColors::text_secondary(dark_mode)),
            );
            return;
        }
        let signer_id =
            key_limits_update_signer(self.identity.identity.public_keys().values(), |candidate| {
                self.identity.holds_obtainable_key(candidate)
            })
            .map(|signer| signer.id());
        let Some(signer_id) = signer_id else {
            ui.label(
                RichText::new(TaskError::NoKeyLimitsSigningKey.to_string())
                    .color(DashColors::text_secondary(dark_mode)),
            );
            return;
        };

        egui::Grid::new("raise_key_limits_grid")
            .num_columns(2)
            .spacing([10.0, 10.0])
            .show(ui, |ui| {
                if key.total_budget().is_some() {
                    let budget_label = ui.label(
                        RichText::new("Add to Spending Limit (DASH):")
                            .strong()
                            .color(text_primary),
                    );
                    let input = self.raise_budget_input.get_or_insert_with(|| {
                        AmountInput::new(Amount::new_dash(0.0)).with_hint_text("0.1")
                    });
                    let response = input.show(ui);
                    response.inner.response.clone().labelled_by(budget_label.id);
                    response.inner.update(&mut self.raise_budget);
                    self.raise_budget_valid = response.inner.is_valid();
                    ui.end_row();
                }
                if key.expires_at().is_some() {
                    let expiry_label = ui.label(
                        RichText::new("Extend Expiry by (days):")
                            .strong()
                            .color(text_primary),
                    );
                    let response = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.raise_days_input)
                                .hint_text("30")
                                .desired_width(80.0),
                        )
                        .labelled_by(expiry_label.id)
                        .on_hover_text(
                            "Counted from the current expiry, or from today if the key has already expired.",
                        );
                    if response.changed() {
                        self.raise_form_error = None;
                    }
                    if response.lost_focus() && !self.raise_days_input.trim().is_empty() {
                        self.raise_form_error = parse_key_validity_days(&self.raise_days_input)
                            .err()
                            .map(|error| error.to_string());
                    }
                    ui.end_row();
                }
            });

        if let Some(error) = &self.raise_form_error {
            ui.colored_label(DashColors::VALIDATION_WARNING, error);
        }

        ui.add_space(6.0);
        let clicked = ui
            .add_enabled(
                !self.raise_in_flight && self.raise_budget_valid,
                egui::Button::new("Raise Limits"),
            )
            .clicked();
        if clicked && self.raise_budget_valid {
            match self.quoted_raise(&key, signer_id) {
                Ok(raise) => {
                    self.raise_form_error = None;
                    self.raise_confirmation = Some(ConfirmationDialog::new(
                        "Raise key limits".to_string(),
                        raise_confirmation_text(&raise),
                    ));
                    self.quoted_raise = Some(raise);
                }
                Err(error) => self.raise_form_error = Some(error.to_string()),
            }
        }

        let response = self
            .raise_confirmation
            .as_mut()
            .and_then(|dialog| dialog.show(ui).inner.dialog_response);
        match response {
            Some(ConfirmationStatus::Confirmed) => {
                self.raise_confirmation = None;
                if let Some(raise) = self.quoted_raise.take() {
                    self.start_raise(raise);
                }
            }
            Some(ConfirmationStatus::Canceled) => {
                self.raise_confirmation = None;
                self.quoted_raise = None;
            }
            None => {}
        }
    }

    /// Queue the confirmed `raise` for dispatch and say it is under way.
    fn start_raise(&mut self, raise: KeyLimitsRaise) {
        self.raise_in_flight = true;
        self.pending_raise = Some(raise);
        self.raise_banner.take_and_clear();
        let handle = MessageBanner::set_global(
            self.app_context.egui_ctx(),
            "Raising the key's limits. Please wait.",
            MessageType::Info,
        );
        handle.with_elapsed();
        self.raise_banner = Some(handle);
    }

    /// The Raise Limits form as a quoted raise of `key`, signed by
    /// `signer_id`, checked so a raise Platform would refuse never leaves
    /// the screen.
    fn quoted_raise(
        &self,
        key: &IdentityPublicKey,
        signer_id: KeyID,
    ) -> Result<KeyLimitsRaise, KeyLimitsError> {
        let add_budget = self
            .raise_budget
            .as_ref()
            .map(Amount::value)
            .filter(|credits| *credits > 0);
        let extend_days = match self.raise_days_input.trim() {
            "" => None,
            days => Some(parse_key_validity_days(days)?),
        };
        KeyLimitsRaise::quote(key, add_budget, extend_days, signer_id, now_ms())
    }

    /// The store this key is *published* under, for naming it.
    ///
    /// Deliberately the structural answer rather than [`Self::filed_at`]'s: a key's
    /// name follows the identity list it belongs to — which is what
    /// `identity_keys` pairs it with on every list that shows it — not wherever
    /// its private half happens to be filed. Naming it from the material's
    /// location would let one key be called two things depending on which build
    /// saved it. `Unknown` names the main identity, which is where a key not yet
    /// on any list is being added.
    fn published_on(&self) -> PrivateKeyTarget {
        self.identity
            .placement_of(&self.key)
            .resolved()
            .unwrap_or(PrivateKeyTarget::PrivateKeyOnMainIdentity)
    }

    /// Name the screen this key was opened from, so the breadcrumb can lead back
    /// to it.
    ///
    /// Unset leaves the two-level `Identities > Key Info` trail every other
    /// caller has: the screen has nine parents, and naming one of them for all
    /// of them would simply mislabel the other eight.
    pub fn with_parent(mut self, label: &'static str) -> Self {
        self.parent = Some(label);
        self
    }

    /// Return to the open node detail when this key was opened from Masternodes.
    pub fn with_masternode_origin(mut self) -> Self {
        self.masternode_origin = true;
        self
    }

    /// The root follows the caller's section; a named parent pops just one screen.
    fn breadcrumb(&self) -> Vec<(&'static str, AppAction)> {
        let root = if self.masternode_origin {
            ("Masternodes", AppAction::GoToMainScreen)
        } else {
            ("Identities", AppAction::OpenIdentityPicker)
        };
        let mut crumbs = vec![root];
        if let Some(parent) = self.parent {
            crumbs.push((parent, AppAction::PopScreenAndRefresh));
        }
        crumbs.push(("Key Info", AppAction::None));
        crumbs
    }

    /// The key store this screen's key is filed under.
    ///
    /// Resolved from the identity's own records every time it is asked, so no
    /// caller has to supply it and none can supply a wrong one. An existing
    /// placement wins — that is where the material actually is — and only when
    /// nothing is held does the identity's on-chain lists decide where a new
    /// private half would go.
    ///
    /// The placement is picked by
    /// [`first_live_candidate`](crate::model::qualified_identity::encrypted_key_storage::KeyStorage::first_live_candidate),
    /// the same rule that produced the `private_key_data` this screen displays.
    /// The two must agree: the vault reads the label this names, so a screen
    /// naming one store while showing material from another asks the vault for
    /// a key it never stored.
    ///
    /// # Errors
    ///
    /// With nothing held for the key, the identity's own lists decide, and both
    /// their failure modes are distinct answers the user can act on:
    /// [`TaskError::IdentityKeyPlacementAmbiguous`] when several lists publish
    /// it, [`TaskError::IdentityKeyNotOnIdentityRecord`] when none does.
    fn filed_at(&self) -> Result<PrivateKeyTarget, TaskError> {
        Self::filed_at_in(&self.identity, &self.key)
    }

    /// [`Self::filed_at`]'s rule against a caller-supplied record. The paste
    /// path applies it to the record freshly re-read inside its locked
    /// read-modify-write, where `self.identity` would be the stale clone.
    fn filed_at_in(
        identity: &QualifiedIdentity,
        key: &IdentityPublicKey,
    ) -> Result<PrivateKeyTarget, TaskError> {
        if let Some((target, _)) = identity.private_keys.first_live_candidate(key) {
            return Ok(target);
        }
        match identity.placement_of(key) {
            KeyPlacement::Resolved(target) => Ok(target),
            KeyPlacement::Ambiguous(_) => Err(TaskError::IdentityKeyPlacementAmbiguous),
            KeyPlacement::Unknown => Err(TaskError::IdentityKeyNotOnIdentityRecord),
        }
    }

    /// Re-read this screen's identity from the store, after a backend task
    /// wrote it.
    ///
    /// The screen keeps a clone taken when it opened. Its key add / remove
    /// paths persist through a locked read-modify-write of the record and
    /// adopt the result, so a stale clone cannot write another writer's change
    /// away — but everything the screen *shows* between edits comes from the
    /// clone, so a change another writer makes still has to be picked up here.
    /// The key on screen is refreshed from the same record. A read failure
    /// leaves the clone alone and says so — the change landed, this screen
    /// just cannot show it.
    fn reload_identity(&mut self) {
        let identity_id = self.identity.identity.id();
        match self.app_context.get_local_qualified_identity(&identity_id) {
            Ok(Some(fresh)) => {
                // Resolved against the record just read, not the stale clone:
                // the write being picked up here may be the one that filed this
                // key in the first place.
                self.private_key_data = fresh.private_keys.held_private_key_data(&self.key);
                self.identity = fresh;
            }
            Ok(None) => {}
            Err(error) => {
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "This identity's keys could not be reloaded. Close this key and open it again to see them.",
                    MessageType::Error,
                )
                .with_details(error);
            }
        }
    }

    /// Render the offer, queueing the approved items for dispatch. The rule
    /// above it is this screen's own: the offer arrives after the key's details
    /// and has to be told apart from them.
    fn render_recovery_section(&mut self, ui: &mut egui::Ui) {
        if !self.recovery.has_offer() {
            return;
        }
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);
        self.pending_recovery_restore = host_offer(
            &self.recovery,
            KeyVocabulary::from(self.identity.identity_type),
            ui,
        );
    }

    /// Open the protection prompt, or explain why locally stored keys cannot be protected.
    pub fn new_with_protection_prompt(
        identity: QualifiedIdentity,
        key: IdentityPublicKey,
        private_key_data: Option<(PrivateKeyData, Option<WalletDerivationPath>)>,
        app_context: &Arc<AppContext>,
    ) -> Self {
        let mut screen = Self::new(identity, key, private_key_data, app_context);
        let status = screen.compute_protection_status();
        match &status {
            Ok(IdentityProtectionStatus::NoVaultKeys) => {
                MessageBanner::set_global(
                    app_context.egui_ctx(),
                    "Password protection is not available for this identity because none of its keys are stored on this device. Add a private key to this identity, then try again.",
                    MessageType::Warning,
                );
            }
            Ok(_) => screen.open_add_confirm(),
            Err(error) => {
                MessageBanner::set_global(
                    app_context.egui_ctx(),
                    "Key protection status is unavailable. Try again to reload it.",
                    MessageType::Warning,
                )
                .with_details(error);
            }
        }
        screen.protection_status = Some(status);
        screen
    }

    fn validate_and_store_private_key(&mut self) {
        // Convert the input string to bytes (hex, then WIF). The parsed key is
        // held in `Zeroizing`, so it is wiped when this function returns.
        let input = self.private_key_input.text();
        let is_hex =
            input.len().is_multiple_of(2) && input.bytes().all(|byte| byte.is_ascii_hexdigit());
        let private_key_bytes = if is_hex {
            // Decoded straight into the zeroizing buffer, so no plain copy of
            // the key is left behind; the only error left is a wrong length.
            let mut bytes = Zeroizing::new([0u8; 32]);
            if hex::decode_to_slice(input, bytes.as_mut_slice()).is_err() {
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "Private key not 32 bytes",
                    MessageType::Error,
                );
                return;
            }
            bytes
        } else {
            match PrivateKey::from_wif(input) {
                Ok(key) => key.inner.to_bytes(),
                Err(_) => {
                    MessageBanner::set_global(
                        self.app_context.egui_ctx(),
                        "Invalid hex string or WIF for private key.",
                        MessageType::Error,
                    );
                    return;
                }
            }
        };

        let validation_result = self
            .key
            .validate_private_key_bytes(&private_key_bytes, self.app_context.network);
        if let Err(error) = validation_result {
            MessageBanner::set_global(
                self.app_context.egui_ctx(),
                "The private key could not be verified. Check the key and try again.",
                MessageType::Error,
            )
            .with_details(error);
        } else if validation_result.expect("invariant: Err handled in the preceding branch") {
            // Every reason the key might not be storable is settled before the
            // screen calls it held: a key shown as held offers to sign, to be
            // revealed and to be removed, none of which a refused key can do.
            //
            // The whole edit is a locked read-modify-write of the record on
            // disk, so both the placement decision and the occupied-slot check
            // see what is stored *now* — a key another writer landed while
            // this screen was open survives the paste instead of being written
            // away with the screen's stale clone. An existing placement is
            // reused so a re-entered key overwrites itself rather than growing
            // a second copy under another store; otherwise the identity's own
            // lists say where it belongs.
            let identity_id = self.identity.identity.id();
            let updated = self
                .app_context
                .edit_local_qualified_identity(&identity_id, |fresh| {
                    let target = Self::filed_at_in(fresh, &self.key)?;
                    fresh.private_keys.insert_non_encrypted(
                        (target, self.key.id()),
                        (self.key.clone().into(), *private_key_bytes),
                    )
                });
            match updated {
                Ok(edited) => {
                    // `edited` is the record as changed in memory, holding the
                    // key in plaintext; the store filed it in the vault. Drop
                    // that copy and show the record as stored, and clear the
                    // input so a later removal does not offer the key again.
                    drop(edited);
                    self.private_key_input.clear();
                    self.reload_identity();
                }
                Err(error) => {
                    // An input refusal dismisses on its own; a record that
                    // could not be persisted stays up until acknowledged.
                    let refused_input = matches!(
                        error,
                        TaskError::IdentityKeySlotOccupied
                            | TaskError::IdentityKeyPlacementAmbiguous
                            | TaskError::IdentityKeyNotOnIdentityRecord
                    );
                    let banner =
                        MessageBanner::set_global_with_error(self.app_context.egui_ctx(), error);
                    if !refused_input {
                        banner.disable_auto_dismiss();
                    }
                }
            }
        } else {
            MessageBanner::set_global(
                self.app_context.egui_ctx(),
                "Private key does not match the public key.",
                MessageType::Error,
            );
        }
    }

    fn render_sign_input(&mut self, ui: &mut egui::Ui) {
        let text_primary = DashColors::text_primary(ui.style().visuals.dark_mode);
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);

        ui.horizontal(|ui| {
            ui.heading(RichText::new("Sign").color(text_primary));

            // Create an info icon button
            let response = crate::ui::helpers::info_icon_button(ui, "Enter a message and click Sign to encrypt it with your private key. You can send the encrypted message to someone and they can decrypt it using your public key. This is useful for proving you own the private key.");

            // Check if the label was clicked
            if response.clicked() {
                self.show_pop_up_info = Some("Enter a message click Sign to encrypt it with your private key. You can can send the encrypted message to someone and they can decrypt it using your public key. This is useful for proving you own the private key.".to_string());
            }
        });
        ui.add_space(5.0);

        let message_label = ui.label(RichText::new("Enter message to sign:").color(text_primary));
        ui.add_space(5.0);
        ui.add(
            styled_text_edit_multiline(&mut self.message_input)
                .desired_width(f32::INFINITY)
                .desired_rows(3),
        )
        .labelled_by(message_label.id);
        ui.add_space(5.0);

        if ui.button("Sign Message").clicked() {
            // Attempt to sign the message
            self.sign_message();
        }

        // Sign error display is handled by the global MessageBanner

        if let Some(signed_message) = &self.signed_message {
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(10.0);

            let signed_label =
                ui.label(RichText::new("Signed Message (Base64):").color(text_primary));
            ui.add_space(5.0);
            ui.add(
                styled_text_edit_multiline(&mut signed_message.as_str().to_owned())
                    .desired_width(f32::INFINITY)
                    .desired_rows(3),
            )
            .labelled_by(signed_label.id);
        }
    }

    fn sign_message(&mut self) {
        let Some((private_key_data, _)) = &self.private_key_data else {
            MessageBanner::set_global(
                self.app_context.egui_ctx(),
                "Private key is not available.",
                MessageType::Error,
            );
            return;
        };

        if !matches!(
            self.key.key_type(),
            KeyType::ECDSA_SECP256K1 | KeyType::ECDSA_HASH160
        ) {
            MessageBanner::set_global(
                self.app_context.egui_ctx(),
                "Unsupported key type for signing.",
                MessageType::Error,
            );
            return;
        }

        match private_key_data {
            // Keys that carry their own plaintext sign locally — no wallet seed
            // is involved, so there is nothing to fetch through the chokepoint.
            PrivateKeyData::Clear(bytes) | PrivateKeyData::AlwaysClear(bytes) => {
                match Self::sign_ecdsa_local(bytes, &self.message_input) {
                    Ok(signature) => self.signed_message = Some(signature),
                    Err(error) => {
                        MessageBanner::set_global(
                            self.app_context.egui_ctx(),
                            error.to_string(),
                            MessageType::Error,
                        );
                    }
                }
            }
            // Wallet-derived keys sign in the backend: the seed is fetched
            // just-in-time through the JIT chokepoint and only the public
            // signature returns. Queue the request; `ui()` dispatches it.
            PrivateKeyData::AtWalletDerivationPath(wdp) => {
                self.pending_sign_request = Some(wdp.derivation_path.clone());
            }
            PrivateKeyData::Encrypted(_) => {
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "Private key is not available.",
                    MessageType::Error,
                );
            }
            // Vault-backed identity key: signs in the backend via the JIT
            // chokepoint (InVault route). Queue the request; `ui()` dispatches it.
            PrivateKeyData::InVault => {
                self.pending_identity_sign = true;
            }
        }
    }

    /// Sign `message` with a locally-held ECDSA secret, returning the
    /// Base64-encoded Dash signed-message envelope. Used only for keys that
    /// already carry their plaintext in the UI — never for wallet-derived keys.
    ///
    /// The envelope is a recoverable signature: a header byte (`27 + recId`,
    /// `+4` for a compressed key) followed by the 64-byte signature. These keys
    /// are compressed by convention, so a verifier can recover the signer's
    /// public key and address from the signature alone.
    fn sign_ecdsa_local(private_key_bytes: &[u8; 32], message: &str) -> Result<String, TaskError> {
        let secret_key = EcdsaSecretKey::from_bytes(private_key_bytes)
            .expect("clear private key is a valid 32-byte secret");
        crate::backend_task::wallet::dash_signed_message(message, &secret_key, true)
    }

    /// Render the WIF + hex of an already-derived private key. The key is
    /// derived in the backend via `WalletTask::DeriveKeyForDisplay` and the
    /// reconstructed [`RPCPrivateKey`] passed here only for rendering.
    fn render_decrypted_key_grid(ui: &mut egui::Ui, private_key: &RPCPrivateKey) {
        egui::Grid::new("private_key_grid_wallet")
            .num_columns(2)
            .spacing([10.0, 10.0])
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Private Key (WIF):")
                        .strong()
                        .color(ui.visuals().text_color()),
                );
                let wif = Secret::new(private_key.to_wif());
                ui.label(RichText::new(wif.expose_secret()).color(ui.visuals().text_color()));
                ui.end_row();

                ui.label(
                    RichText::new("Private Key (Hex):")
                        .strong()
                        .color(ui.visuals().text_color()),
                );
                let private_key_hex = Secret::new(hex::encode(private_key.inner.to_bytes()));
                ui.label(
                    RichText::new(private_key_hex.expose_secret()).color(ui.visuals().text_color()),
                );
                ui.end_row();
            });
    }

    /// Queue a one-shot "derive private key for display" request the first time
    /// a wallet-derived key needs to be shown. Idempotent within a view session
    /// via `requested`, so the backend task is dispatched once, not every frame.
    fn queue_key_display(
        pending: &mut Option<DerivationPath>,
        requested: &mut bool,
        path: &DerivationPath,
    ) {
        if !*requested {
            *pending = Some(path.clone());
            *requested = true;
        }
    }

    /// The HD wallet this key derives from, or `None` for keys that carry their
    /// own plaintext. Used to scope the JIT chokepoint for display/sign tasks.
    fn wallet_seed_hash(&self) -> Option<crate::model::wallet::WalletSeedHash> {
        match self.private_key_data.as_ref()? {
            (PrivateKeyData::AtWalletDerivationPath(wdp), _) => Some(wdp.wallet_seed_hash),
            _ => None,
        }
    }

    fn show_remove_private_key_dialog(&mut self, ui: &mut egui::Ui) {
        if let Some(dialog) = self.remove_private_key_dialog.as_mut() {
            let response = dialog.show(ui);
            if let Some(result) = response.inner.dialog_response {
                self.remove_private_key_dialog = None;
                if result == ConfirmationStatus::Confirmed
                    && let Err(error) = self.remove_held_private_key()
                {
                    MessageBanner::set_global_with_error(ui.ctx(), error).disable_auto_dismiss();
                }
            }
        }
    }

    /// Drop this device's copy of the on-screen key's private half — its vault
    /// secret and its record entry both — and persist the result.
    ///
    /// Removes **every** placement holding *this* key, so a duplicate written
    /// under another convention cannot survive the removal the user asked for.
    /// The placements come from
    /// [`candidates`](crate::model::qualified_identity::encrypted_key_storage::KeyStorage::candidates),
    /// which selects on the public half — a removal keyed on the id alone lands
    /// on whichever key happens to occupy the derived slot, and on a masternode
    /// the voter and main id spaces overlap, so that can be a different key
    /// entirely.
    ///
    /// Vault first, then the record: the stored placement is the only thing
    /// that makes a vault label enumerable, so bytes outliving their entry are
    /// bytes nothing can reach or delete afterwards. A vault-secret failure
    /// aborts with the record, the screen, and the vault as they were,
    /// leaving a removal the user can simply repeat.
    ///
    /// The whole removal is a locked read-modify-write of the record on disk,
    /// so the placements deleted are the ones stored *now* — a key another
    /// writer landed while this screen was open survives, instead of being
    /// written away with the screen's stale clone — and the screen's own
    /// state changes only after the persist succeeds, so it never reports a
    /// key as gone that the record on disk still holds. A persist refusal
    /// reached *after* the vault secrets are already gone leaves the stored
    /// map entry as the only remaining place tracking the key as held;
    /// retrying the removal finds an already-empty vault and simply finishes
    /// the job.
    fn remove_held_private_key(&mut self) -> Result<(), TaskError> {
        let identity_id = self.identity.identity.id();
        let updated = self
            .app_context
            .edit_local_qualified_identity(&identity_id, |fresh| {
                let placements: Vec<_> = fresh.private_keys.candidates(&self.key).collect();
                self.app_context
                    .delete_identity_key_secrets(&identity_id, placements.clone())?;
                for placement in &placements {
                    fresh.private_keys.remove_at(placement);
                }
                Ok(())
            })?;
        self.private_key_data = None;
        self.identity = updated;
        Ok(())
    }

    // --- Identity key password protection (per-identity at-rest key encryption) ---

    /// At-rest protection posture of this identity's vault keys, by probing the
    /// vault scheme of each key. Cheap (a handful of local vault reads). Cached
    /// in `protection_status`; invalidated after a migration.
    fn compute_protection_status(&self) -> Result<IdentityProtectionStatus, TaskError> {
        let backend = self.app_context.wallet_backend()?;
        let id = self.identity.identity.id().to_buffer();
        let view = IdentityKeyView::new(backend.secret_store(), id);
        let (mut protected, mut unprotected) = (0usize, 0usize);
        let mut placements = self.identity.private_keys.keys_set();
        placements.extend(
            self.app_context
                .retained_identity_import_keys(&self.identity.identity.id())?,
        );
        for (target, key_id) in placements {
            match view.scheme(&target, key_id)? {
                SecretScheme::Protected => protected += 1,
                SecretScheme::Unprotected => unprotected += 1,
                SecretScheme::Absent => {}
            }
        }
        Ok(match (protected, unprotected) {
            (0, 0) => IdentityProtectionStatus::NoVaultKeys,
            (_, 0) => IdentityProtectionStatus::Protected,
            (0, _) => IdentityProtectionStatus::Unprotected,
            _ => IdentityProtectionStatus::Mixed,
        })
    }

    /// Render the collapsible "Key Protection" section (default closed). Hidden
    /// entirely when the identity has no vault-stored keys.
    fn render_key_protection_section(&mut self, ui: &mut egui::Ui) {
        if self.protection_status.is_none() {
            let status = self.compute_protection_status();
            if let Err(error) = &status {
                MessageBanner::set_global(
                    ui.ctx(),
                    "Key protection status is unavailable. Try again to reload it.",
                    MessageType::Warning,
                )
                .with_details(error);
            }
            self.protection_status = Some(status);
        }
        let Some(Ok(status)) = self.protection_status.as_ref() else {
            ui.label("Key protection status is unavailable. Try again to reload it.");
            if ui.button("Try again").clicked() {
                self.protection_status = None;
            }
            return;
        };
        let status = *status;
        if status == IdentityProtectionStatus::NoVaultKeys {
            return;
        }
        let dark_mode = ui.style().visuals.dark_mode;

        egui::CollapsingHeader::new("Key Protection")
            .default_open(false)
            // Keep the header open so an active protection form or dialog remains visible.
            .open((self.protection_stage != ProtectionStage::Idle).then_some(true))
            .show(ui, |ui| {
                let status_text = match status {
                    IdentityProtectionStatus::Unprotected => {
                        "This identity's keys sign automatically. No password is required."
                    }
                    IdentityProtectionStatus::Protected => {
                        "This identity's keys require a password each time they sign."
                    }
                    IdentityProtectionStatus::Mixed => {
                        "Password protection for this identity's keys is incomplete. Finish protecting them with the same password you set."
                    }
                    IdentityProtectionStatus::NoVaultKeys => "",
                };
                ui.label(
                    RichText::new(status_text).color(DashColors::text_secondary(dark_mode)),
                );
                ui.add_space(8.0);

                match self.protection_stage {
                    ProtectionStage::Idle => self.render_protection_idle(ui, status),
                    ProtectionStage::EnterNewPassword => self.render_new_password_form(ui),
                    ProtectionStage::EnterVerifyPassword => self.render_verify_password_form(ui),
                    // The confirm dialogs draw as modals (below), not inline.
                    ProtectionStage::ConfirmAdd | ProtectionStage::ConfirmRemove => {}
                }
            });

        // The danger confirmation dialog (opt-in / opt-out) draws as a modal.
        self.handle_protection_confirm(ui);
    }

    /// The idle status row: the action button whose meaning depends on the
    /// current protection posture.
    fn render_protection_idle(&mut self, ui: &mut egui::Ui, status: IdentityProtectionStatus) {
        let (label, is_add) = match status {
            IdentityProtectionStatus::Protected => ("Remove password protection…", false),
            IdentityProtectionStatus::Mixed => ("Finish protecting…", true),
            _ => ("Add password protection…", true),
        };
        let resp = ui.add_enabled(!self.protection_in_flight, egui::Button::new(label));
        if resp.clicked() {
            if is_add {
                self.open_add_confirm();
            } else {
                self.open_remove_confirm();
            }
        }
        if self.protection_in_flight {
            ui.add_space(4.0);
            ui.label(
                RichText::new("Working…")
                    .color(DashColors::text_secondary(ui.style().visuals.dark_mode)),
            );
        }
    }

    /// Open the danger warning before opt-in.
    fn open_add_confirm(&mut self) {
        self.protection_form_error = None;
        self.protection_new_password.clear();
        self.protection_confirm_password.clear();
        self.protection_hint.clear();
        self.protection_stage = ProtectionStage::ConfirmAdd;
        self.protection_confirm = Some(
            ConfirmationDialog::new(
                "Protect this identity's keys with a password?",
                "Adding a password means this identity's keys will ask for the password each time they are used to sign. Keep this in mind:\n\n\
                 • If you forget the password, these keys cannot be recovered. There is no reset option.\n\n\
                 • Automatic tools (such as scripts or the command-line interface) will no longer be able to sign with this identity without the password.\n\n\
                 Are you sure you want to continue?",
            )
            .danger_mode(true)
            .confirm_text(Some("Yes, add protection"))
            .cancel_text(Some("Cancel"))
            .open(true),
        );
    }

    /// Open the danger warning before opt-out.
    fn open_remove_confirm(&mut self) {
        self.protection_form_error = None;
        self.protection_verify_password.clear();
        self.protection_stage = ProtectionStage::ConfirmRemove;
        self.protection_confirm = Some(
            ConfirmationDialog::new(
                "Remove password protection?",
                "Removing the password means this identity's keys will sign automatically without any password. Anyone with access to this device could use them to sign on behalf of this identity.\n\n\
                 You will need to enter the current password to confirm this change.",
            )
            .danger_mode(true)
            .confirm_text(Some("Yes, remove protection"))
            .cancel_text(Some("Cancel"))
            .open(true),
        );
    }

    /// Drive the danger confirmation dialog; on confirm, advance to the
    /// matching password form; on cancel, return to idle.
    fn handle_protection_confirm(&mut self, ui: &mut egui::Ui) {
        let Some(dialog) = self.protection_confirm.as_mut() else {
            return;
        };
        let response = dialog.show(ui);
        if let Some(result) = response.inner.dialog_response {
            self.protection_confirm = None;
            match (self.protection_stage, result) {
                (ProtectionStage::ConfirmAdd, ConfirmationStatus::Confirmed) => {
                    self.protection_stage = ProtectionStage::EnterNewPassword;
                }
                (ProtectionStage::ConfirmRemove, ConfirmationStatus::Confirmed) => {
                    self.protection_stage = ProtectionStage::EnterVerifyPassword;
                }
                _ => self.protection_stage = ProtectionStage::Idle,
            }
        }
    }

    /// The opt-in password form: new password + confirmation + strength + hint.
    fn render_new_password_form(&mut self, ui: &mut egui::Ui) {
        let dark_mode = ui.style().visuals.dark_mode;
        ui.label(
            RichText::new(format!(
                "This password protects the signing keys for {}.",
                self.identity
            ))
            .color(DashColors::text_primary(dark_mode)),
        );
        ui.add_space(6.0);

        ui.label("New password:");
        self.protection_new_password.show(ui);
        ui.add_space(4.0);
        let pw = self.protection_new_password.text().to_string();
        render_password_strength(ui, &pw);

        ui.add_space(8.0);
        ui.label("Confirm password:");
        self.protection_confirm_password.show(ui);

        ui.add_space(8.0);
        ui.label(
            "Password hint (optional — visible in plain text. Do not use the password itself as a hint.):",
        );
        ui.add(styled_text_edit_singleline(&mut self.protection_hint).hint_text("Password hint"));

        if let Some(err) = &self.protection_form_error {
            ui.add_space(6.0);
            ui.colored_label(DashColors::error_color(ui.visuals().dark_mode), err);
        }

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if ui.button("Protect keys").clicked() {
                self.submit_new_password();
            }
            if ui.button("Cancel").clicked() {
                self.cancel_protection_flow();
            }
        });
    }

    /// The opt-out password form: verify the current password.
    fn render_verify_password_form(&mut self, ui: &mut egui::Ui) {
        let dark_mode = ui.style().visuals.dark_mode;
        ui.label(
            RichText::new(format!(
                "Enter the current password for the signing keys for {}.",
                self.identity
            ))
            .color(DashColors::text_primary(dark_mode)),
        );
        ui.add_space(6.0);
        self.protection_verify_password.show(ui);

        if let Some(err) = &self.protection_form_error {
            ui.add_space(6.0);
            ui.colored_label(DashColors::error_color(ui.visuals().dark_mode), err);
        }

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if ui.button("Verify and remove").clicked() {
                self.submit_verify_password();
            }
            if ui.button("Cancel").clicked() {
                self.cancel_protection_flow();
            }
        });
    }

    /// Validate the opt-in form and queue the `ProtectIdentityKeys` dispatch.
    fn submit_new_password(&mut self) {
        let pw = self.protection_new_password.text().to_string();
        let confirm = self.protection_confirm_password.text().to_string();
        let password = match validate_identity_password_form(pw, &confirm) {
            Ok(password) => password,
            Err(error) => {
                self.protection_form_error = Some(error);
                return;
            }
        };
        let hint = {
            let h = self.protection_hint.trim();
            if h.is_empty() {
                None
            } else {
                Some(h.to_string())
            }
        };
        self.pending_protect = Some((password, hint));
        self.finish_protection_flow();
    }

    /// Queue the `UnprotectIdentityKeys` dispatch (the backend verifies the
    /// password — a wrong one returns a typed error, no client-side oracle).
    fn submit_verify_password(&mut self) {
        let pw = self.protection_verify_password.text().to_string();
        if pw.is_empty() {
            self.protection_form_error =
                Some("Enter the current password to remove protection.".to_string());
            return;
        }
        self.pending_unprotect = Some(Secret::new(pw));
        self.finish_protection_flow();
    }

    /// Mark a migration as dispatched: clear the forms, flip to in-flight, and
    /// return to the idle status row.
    fn finish_protection_flow(&mut self) {
        self.protection_in_flight = true;
        self.protection_form_error = None;
        self.protection_new_password.clear();
        self.protection_confirm_password.clear();
        self.protection_verify_password.clear();
        self.protection_hint.clear();
        self.protection_stage = ProtectionStage::Idle;
    }

    /// Abandon the active flow with no change.
    fn cancel_protection_flow(&mut self) {
        self.protection_form_error = None;
        self.protection_new_password.clear();
        self.protection_confirm_password.clear();
        self.protection_verify_password.clear();
        self.protection_hint.clear();
        self.protection_stage = ProtectionStage::Idle;
    }
}

/// Render a zxcvbn-backed password-strength bar (0–4 score). Mirrors the
/// wallet-creation strength UI so the two surfaces feel identical.
fn render_password_strength(ui: &mut egui::Ui, password: &str) {
    let score = if password.is_empty() {
        0u8
    } else {
        u8::from(zxcvbn(password, &[]).score())
    };
    let fraction = f32::from(score) / 4.0;
    let (fill, label) = match score {
        0 => (DashColors::STRENGTH_WEAK, "None"),
        1 => (DashColors::STRENGTH_WEAK, "Very weak"),
        2 => (DashColors::STRENGTH_FAIR, "Weak"),
        3 => (DashColors::STRENGTH_GOOD, "Strong"),
        _ => (DashColors::STRENGTH_STRONG, "Very strong"),
    };
    ui.horizontal(|ui| {
        ui.label("Password strength:");
        ui.add(
            egui::ProgressBar::new(fraction)
                .desired_width(180.0)
                .text(label)
                .fill(fill),
        );
    });
}

fn validate_identity_password_form(password: String, confirmation: &str) -> Result<Secret, String> {
    let password = Secret::new(password);
    validate_protection_password(&password).map_err(|error| error.to_string())?;
    if password.expose_secret() != confirmation {
        return Err(PassphraseError::Mismatch.to_string());
    }
    Ok(password)
}

/// The confirmation of a limits raise, in complete sentences: the resulting
/// absolute limits and the key that signs the change.
fn raise_confirmation_text(raise: &KeyLimitsRaise) -> String {
    let mut sentences = vec![format!(
        "You are about to raise the limits of key {key_id}.",
        key_id = raise.key_id
    )];
    if let (Some(from), Some(to)) = (raise.seen_total_budget, raise.total_budget) {
        sentences.push(format!(
            "Its total spending limit goes from {from} to {to}.",
            from = format_credits_as_dash(from),
            to = format_credits_as_dash(to)
        ));
    }
    if let (Some(from), Some(to)) = (raise.seen_expires_at, raise.expires_at) {
        sentences.push(format!(
            "Its expiry moves from {from} to {to}.",
            from = local_date_time_from_unix_millis(from),
            to = local_date_time_from_unix_millis(to)
        ));
    }
    sentences.push(format!(
        "The change is signed with key {signer_id}, and a network fee applies. Do you want to continue?",
        signer_id = raise.signing_key_id
    ));
    sentences.join(" ")
}

/// Where a wallet-derived key's private key comes from, phrased for the
/// wallet's actual protection: only a password wallet is called protected.
fn wallet_key_notice(wallet: Option<&Wallet>) -> &'static str {
    match wallet {
        Some(wallet) if wallet.requires_password_unlock() => {
            "The private key is in your password-protected wallet. Unlock the wallet to view it."
        }
        Some(wallet) if wallet.uses_password => {
            "The private key is in your password-protected wallet."
        }
        _ => "The private key is derived from your wallet's recovery phrase.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The confirmation names the resulting absolute limits and the signer,
    /// so the user consents to exactly what is signed.
    #[test]
    fn a_raise_confirmation_shows_the_resulting_limits_and_the_signer() {
        let raise = KeyLimitsRaise {
            key_id: 4,
            seen_total_budget: Some(100_000_000_000),
            seen_expires_at: None,
            total_budget: Some(250_000_000_000),
            expires_at: None,
            signing_key_id: 0,
        };
        let text = raise_confirmation_text(&raise);
        assert!(text.contains("key 4"), "{text}");
        assert!(text.contains("goes from 1 DASH to 2.5 DASH"), "{text}");
        assert!(text.contains("signed with key 0"), "{text}");
        assert!(!text.contains("expiry"), "no expiry change, got: {text}");
    }
    use crate::app::TaskResult;
    use crate::app_dir::ensure_env_file;
    use crate::context::connection_status::ConnectionStatus;
    use crate::context::test_support::identity_public_key;
    use crate::database::test_helpers::create_database_at_path;
    use crate::model::legacy_recovery::RecoveryPlan;
    use crate::model::qualified_identity::encrypted_key_storage::KeyStorage;
    use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
    use crate::model::qualified_identity::{IdentityStatus, IdentityType, PrivateKeyTarget};
    use crate::utils::egui_mpsc::SenderAsync;
    use crate::utils::tasks::TaskManager;
    use dash_sdk::dpp::dashcore::Network;
    use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
    use dash_sdk::dpp::identity::{Identity, KeyID, KeyType, Purpose, SecurityLevel};
    use dash_sdk::dpp::platform_value::BinaryData;
    use dash_sdk::dpp::secp256k1::SecretKey;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::Identifier;
    use std::collections::BTreeMap;

    const MAIN: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;
    const VOTER: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnVoterIdentity;

    fn wallet_with_password(protected: bool) -> Wallet {
        use crate::test_support::keys;
        let password = protected.then(|| Secret::new(hex::encode(keys::secret_bytes())));
        Wallet::new_from_seed(keys::seed(), Network::Testnet, None, password.as_ref())
            .expect("wallet")
    }

    #[test]
    fn a_passwordless_wallet_key_is_not_called_password_protected() {
        let wallet = wallet_with_password(false);

        assert_eq!(
            wallet_key_notice(Some(&wallet)),
            "The private key is derived from your wallet's recovery phrase."
        );
        assert_eq!(
            wallet_key_notice(None),
            "The private key is derived from your wallet's recovery phrase."
        );
    }

    #[test]
    fn a_password_wallet_key_asks_for_an_unlock_only_while_locked() {
        let mut wallet = wallet_with_password(true);
        assert_eq!(
            wallet_key_notice(Some(&wallet)),
            "The private key is in your password-protected wallet."
        );

        wallet.wallet_seed.close();

        assert_eq!(
            wallet_key_notice(Some(&wallet)),
            "The private key is in your password-protected wallet. Unlock the wallet to view it."
        );
    }

    #[test]
    fn identity_password_form_names_the_identity_credential_when_too_long() {
        use platform_wallet_storage::secrets::MAX_PASSPHRASE_LEN;

        let error = validate_identity_password_form(
            "a".repeat(MAX_PASSPHRASE_LEN + 1),
            &"a".repeat(MAX_PASSPHRASE_LEN + 1),
        )
        .expect_err("overlong password must be rejected");

        assert_eq!(
            error,
            "This identity password is too long. Pick a shorter password and try again."
        );
    }

    /// An offline, wired context on a throwaway data dir — the identity store
    /// refuses writes until the wallet backend is up.
    async fn offline_ctx() -> (Arc<AppContext>, tempfile::TempDir) {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let data_dir = temp_dir.path().to_path_buf();
        ensure_env_file(&data_dir).expect("write .env");
        let db = Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("db"));
        let app_kv = AppContext::open_app_kv(&data_dir).expect("app kv");
        let secret_store = AppContext::open_secret_store(&data_dir).expect("secret store");
        let ctx = AppContext::new(
            data_dir,
            Network::Testnet,
            db,
            Arc::new(TaskManager::new()),
            Arc::new(ConnectionStatus::new()),
            egui::Context::default(),
            app_kv,
            secret_store,
            crate::model::user_role::UserRoleCell::default(),
        )
        .expect("offline testnet AppContext::new");
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
        ctx.ensure_wallet_backend(sender)
            .await
            .expect("wire wallet backend offline");
        (ctx, temp_dir)
    }

    fn public_key(id: KeyID, purpose: Purpose) -> IdentityPublicKey {
        identity_public_key(
            id,
            purpose,
            SecurityLevel::HIGH,
            KeyType::ECDSA_HASH160,
            BinaryData::new(vec![id as u8; 20]),
        )
    }

    fn identity_with(id: u8, keys: &[(IdentityPublicKey, [u8; 32])]) -> QualifiedIdentity {
        let mut private_keys = KeyStorage::default();
        for (key, secret) in keys {
            private_keys.insert_at(
                (MAIN, key.id()),
                (
                    QualifiedIdentityPublicKey::from(key.clone()),
                    PrivateKeyData::Clear(*secret),
                ),
            );
        }
        QualifiedIdentity {
            identity: Identity::create_basic_identity(
                Identifier::from([id; 32]),
                PlatformVersion::latest(),
            )
            .expect("basic identity"),
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::User,
            alias: None,
            private_keys,
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: BTreeMap::new(),
            status: IdentityStatus::Active,
            network: dash_sdk::dpp::dashcore::Network::Testnet,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn protection_status_includes_retained_import_keys() {
        let secret_9 = crate::test_support::keys::secret_bytes();
        let (ctx, _dir) = offline_ctx().await;
        let key = public_key(9, Purpose::AUTHENTICATION);
        let qi = identity_with(0x5C, &[]);
        let id = qi.identity.id();
        ctx.insert_local_qualified_identity(&qi, &None).unwrap();
        let lock = ctx.identity_record_lock(id);
        {
            let _guard = lock.lock().unwrap();
            ctx.record_identity_import_keys(&id, &[(MAIN, 9)].into_iter().collect())
                .unwrap();
            let backend = ctx.wallet_backend().unwrap();
            IdentityKeyView::new(backend.secret_store(), id.to_buffer())
                .store_protected(
                    &MAIN,
                    9,
                    &secret_9,
                    &platform_wallet_storage::secrets::SecretString::new(
                        "synthetic-protection-password",
                    ),
                )
                .unwrap();
        }
        let screen = KeyInfoScreen::new(qi, key, None, &ctx);
        assert!(screen.compute_protection_status().unwrap() == IdentityProtectionStatus::Protected);
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn protection_status_reports_inventory_decode_failure() {
        let (ctx, _dir) = offline_ctx().await;
        let key = public_key(9, Purpose::AUTHENTICATION);
        let secret = rand::random::<[u8; 32]>();
        let password = hex::encode(rand::random::<[u8; 32]>());
        let qi = identity_with(0x5D, &[(key.clone(), secret)]);
        let id = qi.identity.id();
        ctx.insert_local_qualified_identity(&qi, &None).unwrap();
        let backend = ctx.wallet_backend().unwrap();
        IdentityKeyView::new(backend.secret_store(), id.to_buffer())
            .store_protected(
                &MAIN,
                9,
                &secret,
                &platform_wallet_storage::secrets::SecretString::new(&password),
            )
            .unwrap();
        ctx.det_kv()
            .unwrap()
            .put(
                crate::wallet_backend::DetScope::Global,
                &format!(
                    "det:identity_import_keys:v1:{}",
                    id.to_string(Encoding::Base58)
                ),
                &1u8,
            )
            .unwrap();
        for retained_only in [false, true] {
            let mut identity = qi.clone();
            if retained_only {
                identity.private_keys = KeyStorage::default();
            }
            let screen = KeyInfoScreen::new(identity, key.clone(), None, &ctx);
            assert!(matches!(
                screen.compute_protection_status(),
                Err(TaskError::IdentityStorage {
                    source: crate::wallet_backend::KvAdapterError::Decode(_),
                })
            ));
            let prompt = KeyInfoScreen::new_with_protection_prompt(
                screen.identity.clone(),
                key.clone(),
                None,
                &ctx,
            );
            assert!(prompt.protection_stage == ProtectionStage::Idle);
            assert!(matches!(prompt.protection_status, Some(Err(_))));
        }
        backend.shutdown().await;
    }

    /// Removing this device's copy of one key must not touch a *different* key
    /// that happens to share its id.
    ///
    /// The shape this reaches needs two writers, which is how a real install gets
    /// it: the structural loader files a main-identity `VOTING` key under `Main`
    /// (`load_identity` files every main-identity key structurally, purpose
    /// included), while an older build's paste path filed an unrelated key under
    /// `Voter` at the same id — the voter and main id spaces overlap, so id 0
    /// names two keys on a masternode. A removal that derived its slot from the
    /// key's purpose would send this one to `Voter` and delete the wrong key's
    /// private half, leaving the key the user asked about still on the device.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removing_one_key_leaves_a_different_key_sharing_its_id_alone() {
        let secret_11 = crate::test_support::keys::secret_bytes();
        let secret_22 = crate::test_support::keys::secret_bytes();
        let (app_context, _dir) = offline_ctx().await;

        // Same id, different keys: purpose is what tells them apart.
        let on_screen = public_key(0, Purpose::VOTING);
        let other = identity_public_key(
            0,
            Purpose::AUTHENTICATION,
            SecurityLevel::HIGH,
            KeyType::ECDSA_HASH160,
            BinaryData::new(vec![0xEE; 20]),
        );

        let mut stored = identity_with(0x5A, &[(on_screen.clone(), secret_11)]);
        stored.private_keys.insert_at(
            (VOTER, other.id()),
            (
                QualifiedIdentityPublicKey::from(other.clone()),
                PrivateKeyData::Clear(secret_22),
            ),
        );
        app_context
            .insert_local_qualified_identity(&stored, &None)
            .expect("insert the record");

        let mut screen =
            KeyInfoScreen::new(stored, on_screen.clone(), None, &app_context).with_parent("Keys");
        screen
            .remove_held_private_key()
            .expect("the removal must persist");

        assert!(
            screen
                .identity
                .private_keys
                .candidates(&on_screen)
                .next()
                .is_none(),
            "the key the user asked to remove must be gone",
        );
        assert!(
            screen
                .identity
                .private_keys
                .candidates(&other)
                .next()
                .is_some(),
            "a different key sharing the id must survive the removal",
        );
    }

    /// The bytes behind a saved key live in the vault, addressed by the same
    /// placement the stored map files the key under. Removing this device's copy
    /// has to take those bytes with it: the map entry is what makes the vault
    /// label enumerable, so a secret left behind once the entry is gone is
    /// reachable by nothing — not even the whole-identity delete sweep, which
    /// reads its delete set from that same map.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removing_a_key_also_removes_its_vault_secret() {
        let secret_33 = crate::test_support::keys::secret_bytes();
        let (app_context, _dir) = offline_ctx().await;

        let on_screen = public_key(3, Purpose::AUTHENTICATION);
        let stored = identity_with(0x7C, &[(on_screen.clone(), secret_33)]);
        let identity_id = stored.identity.id();
        app_context
            .insert_local_qualified_identity(&stored, &None)
            .expect("insert the record");

        let backend = app_context.wallet_backend().expect("backend");
        let vault = IdentityKeyView::new(backend.secret_store(), identity_id.to_buffer());
        assert_eq!(
            vault
                .get(&MAIN, on_screen.id())
                .expect("vault read")
                .as_deref()
                .copied(),
            Some(secret_33),
            "saving the key put its bytes in the vault",
        );

        let mut screen = KeyInfoScreen::new(stored, on_screen.clone(), None, &app_context);
        screen
            .remove_held_private_key()
            .expect("the removal must persist");

        assert!(
            vault
                .get(&MAIN, on_screen.id())
                .expect("vault read")
                .is_none(),
            "the removed key's bytes must not outlive the record that points at them",
        );

        backend.shutdown().await;
    }

    /// Write `key` into `identity_id`'s stored record, the way a restore or any
    /// other backend writer does — behind whatever screen holds a clone of it.
    fn write_key_behind_the_screen(
        app_context: &Arc<AppContext>,
        identity_id: Identifier,
        key: &IdentityPublicKey,
        secret: [u8; 32],
    ) {
        let mut record = app_context
            .get_local_qualified_identity(&identity_id)
            .expect("read the record")
            .expect("record stored");
        record.private_keys.insert_at(
            (MAIN, key.id()),
            (
                QualifiedIdentityPublicKey::from(key.clone()),
                PrivateKeyData::Clear(secret),
            ),
        );
        app_context
            .update_local_qualified_identity(&record)
            .expect("the other writer's write");
    }

    /// This screen persists the identity clone it was opened with on every key
    /// add or remove. A restore writes that same record behind its back, so the
    /// completion has to refresh the clone — otherwise the next ordinary key
    /// edit writes the pre-restore copy back and the restored keys vanish,
    /// right after a banner said they were back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_finished_restore_refreshes_the_identity_this_screen_writes_back() {
        let secret_11 = crate::test_support::keys::secret_bytes();
        let (app_context, _dir) = offline_ctx().await;

        let on_screen_key = public_key(1, Purpose::AUTHENTICATION);
        let stored = identity_with(0x4E, &[(on_screen_key.clone(), secret_11)]);
        let identity_id = stored.identity.id();
        app_context
            .insert_local_qualified_identity(&stored, &None)
            .expect("insert the record");

        let mut screen = KeyInfoScreen::new(stored, on_screen_key, None, &app_context);

        // What the restore writes: the record gains the stranded key.
        let restored_key = public_key(2, Purpose::TRANSFER);
        write_key_behind_the_screen(&app_context, identity_id, &restored_key, [0x22; 32]);

        screen.display_task_result(BackendTaskSuccessResult::LegacyRecoveryCompleted {
            identity_id,
            applied: vec![],
            skipped_stale: vec![],
            excluded: vec![],
        });

        assert!(
            screen.identity.private_keys.has(&(MAIN, restored_key.id())),
            "the screen must hold the restored record, not the clone it opened with",
        );

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// A restore that lands while this screen is off-screen never reaches its
    /// `display_task_result` — it is not this screen's dispatched task, so its
    /// result goes to the screen in view (see `app/request_routing.rs`). Returning
    /// to it must re-read the record, or the clone it opened with is written
    /// back over the restored keys by the next ordinary key edit, silently and
    /// with no error to show for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restore_that_landed_off_screen_survives_the_next_key_edit() {
        let secret_11 = crate::test_support::keys::secret_bytes();
        let (app_context, _dir) = offline_ctx().await;

        let on_screen_key = public_key(1, Purpose::AUTHENTICATION);
        let stored = identity_with(0x4E, &[(on_screen_key.clone(), secret_11)]);
        let identity_id = stored.identity.id();
        app_context
            .insert_local_qualified_identity(&stored, &None)
            .expect("insert the record");
        let mut screen = KeyInfoScreen::new(stored, on_screen_key, None, &app_context);

        // The restore lands while another screen is the visible one, so this
        // screen is never told about it.
        let restored_key = public_key(2, Purpose::TRANSFER);
        write_key_behind_the_screen(&app_context, identity_id, &restored_key, [0x22; 32]);

        screen.refresh_on_arrival();

        // What every key add and remove on this screen does with its clone.
        app_context
            .update_local_qualified_identity(&screen.identity)
            .expect("the next key edit's write");

        assert!(
            app_context
                .get_local_qualified_identity(&identity_id)
                .expect("read back")
                .expect("still stored")
                .private_keys
                .has(&(MAIN, restored_key.id())),
            "a key edit on this screen must not erase keys restored while it was away",
        );

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// The paste persists through a locked read-modify-write of the record on
    /// disk — never by writing out the clone this screen opened with. A key
    /// another writer lands while the screen is open must survive the next
    /// paste, with no refresh delivered in between; nothing at runtime
    /// guarantees one arrives.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_write_behind_the_screen_survives_a_paste() {
        let (app_context, _dir) = offline_ctx().await;

        let (pasted, secret) = keypair(7, Purpose::AUTHENTICATION);
        let mut stored = identity_with(0x51, &[]);
        stored.identity = Identity::new_with_id_and_keys(
            Identifier::from([0x51; 32]),
            BTreeMap::from([(pasted.id(), pasted.clone())]),
            PlatformVersion::latest(),
        )
        .expect("identity publishing the pasted key");
        let identity_id = stored.identity.id();
        app_context
            .insert_local_qualified_identity(&stored, &None)
            .expect("insert the record");
        let mut screen = KeyInfoScreen::new(stored, pasted.clone(), None, &app_context);

        // Another writer lands a key after the screen took its clone.
        let concurrent = public_key(2, Purpose::TRANSFER);
        write_key_behind_the_screen(&app_context, identity_id, &concurrent, [0x22; 32]);

        screen.private_key_input.set_text(hex::encode(secret));
        screen.validate_and_store_private_key();

        let on_disk = app_context
            .get_local_qualified_identity(&identity_id)
            .expect("read back")
            .expect("still stored");
        assert!(
            on_disk.private_keys.has(&(MAIN, concurrent.id())),
            "the concurrent writer's key must survive the paste",
        );
        assert!(
            on_disk.private_keys.candidates(&pasted).next().is_some(),
            "and the pasted key was saved alongside it",
        );
        assert!(
            screen.identity.private_keys.has(&(MAIN, concurrent.id())),
            "the screen must adopt the record it persisted, not keep its stale clone",
        );

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// Pastes `input(secret)` as the private key of a key the identity
    /// publishes, and reports whether the record on disk then holds that key.
    async fn held_after_paste(id_byte: u8, input: impl FnOnce(&[u8; 32]) -> String) -> bool {
        let (app_context, _dir) = offline_ctx().await;

        let (pasted, secret) = keypair(7, Purpose::AUTHENTICATION);
        let mut stored = identity_with(id_byte, &[]);
        stored.identity = Identity::new_with_id_and_keys(
            Identifier::from([id_byte; 32]),
            BTreeMap::from([(pasted.id(), pasted.clone())]),
            PlatformVersion::latest(),
        )
        .expect("identity publishing the pasted key");
        let identity_id = stored.identity.id();
        app_context
            .insert_local_qualified_identity(&stored, &None)
            .expect("insert the record");
        let mut screen = KeyInfoScreen::new(stored, pasted.clone(), None, &app_context);

        screen.private_key_input.set_text(input(&secret));
        screen.validate_and_store_private_key();

        let held = app_context
            .get_local_qualified_identity(&identity_id)
            .expect("read back")
            .expect("still stored")
            .private_keys
            .candidates(&pasted)
            .next()
            .is_some();
        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
        held
    }

    /// A key pasted as WIF is read and saved, like one pasted as hex.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_key_pasted_as_wif_is_saved() {
        let held = held_after_paste(0x5A, |secret| {
            PrivateKey::from_byte_array(secret, Network::Testnet)
                .expect("valid secret key")
                .to_wif()
        })
        .await;
        assert!(held, "a valid WIF key must be saved");
    }

    /// Valid hex that is not 32 bytes long is refused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hex_key_of_the_wrong_length_is_not_saved() {
        let held = held_after_paste(0x5B, |secret| hex::encode(&secret[..31])).await;
        assert!(!held, "a 31-byte hex key must not be saved");
    }

    /// The removal's mirror of `a_write_behind_the_screen_survives_a_paste`:
    /// removing one key must not write away a key another writer landed while
    /// the screen was open — for a private key, silently and irreversibly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_write_behind_the_screen_survives_a_removal() {
        let secret_11 = crate::test_support::keys::secret_bytes();
        let (app_context, _dir) = offline_ctx().await;

        let on_screen = public_key(1, Purpose::AUTHENTICATION);
        let stored = identity_with(0x52, &[(on_screen.clone(), secret_11)]);
        let identity_id = stored.identity.id();
        app_context
            .insert_local_qualified_identity(&stored, &None)
            .expect("insert the record");
        let mut screen = KeyInfoScreen::new(stored, on_screen.clone(), None, &app_context);

        let concurrent = public_key(2, Purpose::TRANSFER);
        write_key_behind_the_screen(&app_context, identity_id, &concurrent, [0x22; 32]);

        screen
            .remove_held_private_key()
            .expect("the removal must persist");

        let on_disk = app_context
            .get_local_qualified_identity(&identity_id)
            .expect("read back")
            .expect("still stored");
        assert!(
            on_disk.private_keys.has(&(MAIN, concurrent.id())),
            "the concurrent writer's key must survive the removal",
        );
        assert!(
            on_disk.private_keys.candidates(&on_screen).next().is_none(),
            "while the key the user asked to remove is gone",
        );

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// A key and the private key that opens it, so the paste path's validation
    /// passes and the placement check is what decides the outcome.
    fn keypair(id: KeyID, purpose: Purpose) -> (IdentityPublicKey, [u8; 32]) {
        let secret_bytes = crate::test_support::keys::secret_bytes();
        let secret = SecretKey::from_secret_bytes(secret_bytes).expect("a valid secret key");
        let data = PrivateKey::from_byte_array(secret.as_secret_bytes(), Network::Testnet)
            .expect("valid secret key")
            .public_key()
            .to_bytes();
        (
            identity_public_key(
                id,
                purpose,
                SecurityLevel::HIGH,
                KeyType::ECDSA_SECP256K1,
                BinaryData::new(data),
            ),
            secret_bytes,
        )
    }

    /// A key on none of this identity's lists has no store to be filed under,
    /// so the paste is refused. The screen must not report it as held anyway:
    /// a key the app just rejected would otherwise offer to sign, to be shown,
    /// and to be removed — none of which it can do, since nothing was saved.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_key_that_cannot_be_placed_is_not_reported_as_held() {
        let (app_context, _dir) = offline_ctx().await;

        // The record publishes no keys at all, so this one is on no list.
        let (unlisted, secret) = keypair(7, Purpose::AUTHENTICATION);
        let stored = identity_with(0x6B, &[]);
        app_context
            .insert_local_qualified_identity(&stored, &None)
            .expect("insert the record");

        let mut screen = KeyInfoScreen::new(stored, unlisted.clone(), None, &app_context);
        screen.private_key_input.set_text(hex::encode(secret));
        screen.validate_and_store_private_key();

        assert!(
            screen.private_key_data.is_none(),
            "a refused key must not be left on screen as held",
        );
        assert!(
            screen
                .identity
                .private_keys
                .candidates(&unlisted)
                .next()
                .is_none(),
            "and nothing was filed for it either",
        );

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// A password-protected identity for `app_context`'s vault: `sealed` is
    /// published, held as an `InVault` placeholder, and its secret is sealed
    /// Tier-2 — so any keyless persist of new resident plaintext is refused
    /// with [`TaskError::IdentityKeyProtectionDowngrade`]. The cheapest real
    /// persist refusal there is: no I/O fault injection needed.
    fn protected_identity(
        app_context: &Arc<AppContext>,
        id_byte: u8,
        sealed: &IdentityPublicKey,
        also_published: &[IdentityPublicKey],
    ) -> QualifiedIdentity {
        let secret_31 = crate::test_support::keys::secret_bytes();
        let identifier = Identifier::from([id_byte; 32]);
        crate::wallet_backend::SecretSeam::new(&app_context.secret_store())
            .put_secret_protected(
                &platform_wallet_storage::secrets::WalletId::from(identifier.to_buffer()),
                &crate::wallet_backend::SecretScope::identity_key_label(&MAIN, sealed.id()),
                &platform_wallet_storage::secrets::SecretBytes::from_slice(&secret_31),
                &platform_wallet_storage::secrets::SecretString::new("identity-object-password"),
            )
            .expect("seal the existing key Tier-2");

        let mut private_keys = KeyStorage::default();
        private_keys.insert_at(
            (MAIN, sealed.id()),
            (
                QualifiedIdentityPublicKey::from(sealed.clone()),
                PrivateKeyData::InVault,
            ),
        );
        let mut identity = identity_with(id_byte, &[]);
        identity.identity = Identity::new_with_id_and_keys(
            identifier,
            std::iter::once(sealed)
                .chain(also_published)
                .map(|key| (key.id(), key.clone()))
                .collect(),
            PlatformVersion::latest(),
        )
        .expect("identity publishing its keys");
        identity.private_keys = private_keys;
        identity
    }

    /// A key whose persist is refused must not be reported as held, and the
    /// refusal must be explained by the refusal itself. On a password-protected
    /// identity the keyless paste persist is refused every time; leaving the
    /// key on screen as held offers sign/reveal/remove for material the record
    /// never accepted, and blaming disk space names a remedy that cannot work
    /// while the real one — remove the protection first — goes unsaid.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_key_the_persist_refuses_is_not_reported_as_held() {
        let (app_context, _dir) = offline_ctx().await;

        let sealed = public_key(0, Purpose::AUTHENTICATION);
        let (pasted, secret) = keypair(1, Purpose::AUTHENTICATION);
        let stored = protected_identity(&app_context, 0x7C, &sealed, std::slice::from_ref(&pasted));
        app_context
            .insert_local_qualified_identity(&stored, &None)
            .expect("a record with no resident plaintext inserts cleanly");

        let mut screen = KeyInfoScreen::new(stored, pasted.clone(), None, &app_context);
        screen.private_key_input.set_text(hex::encode(secret));
        screen.validate_and_store_private_key();

        assert!(
            screen.private_key_data.is_none(),
            "a key the persist refused must not be left on screen as held",
        );
        assert!(
            screen
                .identity
                .private_keys
                .candidates(&pasted)
                .next()
                .is_none(),
            "the in-memory record must stay what is on disk",
        );
        let banner_texts =
            crate::ui::components::message_banner::global_banner_texts(app_context.egui_ctx());
        assert!(
            banner_texts.contains(&TaskError::IdentityKeyProtectionDowngrade.to_string()),
            "the refusal must speak through its own typed message, got {banner_texts:?}",
        );

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// `identity` with `key` published and its private half held only in the
    /// per-key encrypted form of early versions, which this version cannot
    /// open.
    fn hold_as_legacy(identity: &mut QualifiedIdentity, key: &IdentityPublicKey) {
        use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
        let mut published = identity.identity.public_keys().clone();
        published.insert(key.id(), key.clone());
        identity.identity.set_public_keys(published);
        identity.private_keys.insert_at(
            (MAIN, key.id()),
            (
                QualifiedIdentityPublicKey::from(key.clone()),
                PrivateKeyData::Encrypted(rand::random::<[u8; 48]>().to_vec()),
            ),
        );
    }

    /// The data `identity` holds for `key`, without its wallet details.
    fn held_data(identity: &QualifiedIdentity, key: &IdentityPublicKey) -> Option<PrivateKeyData> {
        identity
            .private_keys
            .held_private_key_data(key)
            .map(|(data, _)| data)
    }

    /// Re-entering a key an early version saved in its legacy encrypted form
    /// overwrites that slot in the vault. Afterwards the screen holds no
    /// plaintext copy, and the input is empty, so removing the key later does
    /// not show it again for a one-click re-add.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reentering_a_legacy_key_files_it_in_the_vault_and_forgets_it() {
        let (app_context, _dir) = offline_ctx().await;
        let (key, secret) = keypair(1, Purpose::AUTHENTICATION);
        let mut stored = identity_with(0x5D, &[]);
        hold_as_legacy(&mut stored, &key);
        let identity_id = stored.identity.id();
        app_context
            .insert_local_qualified_identity(&stored, &None)
            .expect("insert the record");

        let held = stored.private_keys.held_private_key_data(&key);
        let mut screen = KeyInfoScreen::new(stored, key.clone(), held, &app_context);
        screen.private_key_input.set_text(hex::encode(secret));
        screen.validate_and_store_private_key();

        let on_disk = app_context
            .get_local_qualified_identity(&identity_id)
            .expect("read back")
            .expect("still stored");
        assert_eq!(
            held_data(&on_disk, &key),
            Some(PrivateKeyData::InVault),
            "the legacy slot is overwritten with the vault copy",
        );
        assert_eq!(
            screen.private_key_data.as_ref().map(|(data, _)| data),
            Some(&PrivateKeyData::InVault),
            "the screen shows the stored placement, not the plaintext",
        );
        assert_eq!(
            held_data(&screen.identity, &key),
            Some(PrivateKeyData::InVault)
        );
        assert!(
            screen.private_key_input.is_empty(),
            "the entered key does not stay in the input",
        );

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// A key that does not match is refused while the slot holds the legacy
    /// encrypted form, and the slot is left as it was.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wrong_key_does_not_replace_a_legacy_key() {
        let (app_context, _dir) = offline_ctx().await;
        let (key, _) = keypair(1, Purpose::AUTHENTICATION);
        let (_, other_secret) = keypair(2, Purpose::AUTHENTICATION);
        let mut stored = identity_with(0x5E, &[]);
        hold_as_legacy(&mut stored, &key);
        let identity_id = stored.identity.id();
        app_context
            .insert_local_qualified_identity(&stored, &None)
            .expect("insert the record");

        let held = stored.private_keys.held_private_key_data(&key);
        let mut screen = KeyInfoScreen::new(stored, key.clone(), held, &app_context);
        screen.private_key_input.set_text(hex::encode(other_secret));
        screen.validate_and_store_private_key();

        let on_disk = app_context
            .get_local_qualified_identity(&identity_id)
            .expect("read back")
            .expect("still stored");
        assert!(matches!(
            held_data(&on_disk, &key),
            Some(PrivateKeyData::Encrypted(_))
        ));
        assert!(matches!(
            screen.private_key_data,
            Some((PrivateKeyData::Encrypted(_), _))
        ));
        assert_eq!(
            crate::ui::components::message_banner::global_banner_texts(app_context.egui_ctx()),
            ["Private key does not match the public key."]
        );

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// On a password-protected identity a re-entered legacy key cannot be
    /// stored without its password, so the keyless persist is refused with
    /// its own message and the legacy slot is left as it was.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reentering_a_legacy_key_of_a_protected_identity_is_refused() {
        let (app_context, _dir) = offline_ctx().await;
        let sealed = public_key(0, Purpose::AUTHENTICATION);
        let (key, secret) = keypair(1, Purpose::AUTHENTICATION);
        let mut stored = protected_identity(&app_context, 0x7D, &sealed, &[]);
        hold_as_legacy(&mut stored, &key);
        let identity_id = stored.identity.id();
        app_context
            .insert_local_qualified_identity(&stored, &None)
            .expect("a record with no resident plaintext inserts cleanly");

        let held = stored.private_keys.held_private_key_data(&key);
        let mut screen = KeyInfoScreen::new(stored, key.clone(), held, &app_context);
        screen.private_key_input.set_text(hex::encode(secret));
        screen.validate_and_store_private_key();

        let on_disk = app_context
            .get_local_qualified_identity(&identity_id)
            .expect("read back")
            .expect("still stored");
        assert!(matches!(
            held_data(&on_disk, &key),
            Some(PrivateKeyData::Encrypted(_))
        ));
        assert!(matches!(
            screen.private_key_data,
            Some((PrivateKeyData::Encrypted(_), _))
        ));
        let banner_texts =
            crate::ui::components::message_banner::global_banner_texts(app_context.egui_ctx());
        assert!(
            banner_texts.contains(&TaskError::IdentityKeyProtectionDowngrade.to_string()),
            "got {banner_texts:?}",
        );

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// The mirror of the paste refusal: a removal that cannot persist must not
    /// leave the screen claiming the key is gone. The locked read-modify-write
    /// edits the record as stored, so a record that vanished while this screen
    /// was open — the identity removed from another screen — refuses the
    /// removal with its own typed error, and the screen keeps reporting what
    /// it still holds rather than declaring anything removed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removal_that_cannot_persist_keeps_the_key_held() {
        let secret_22 = crate::test_support::keys::secret_bytes();
        let (app_context, _dir) = offline_ctx().await;

        // Deliberately never inserted: the record is gone by the time the
        // removal runs, the way another screen's identity removal leaves it.
        let on_screen = public_key(1, Purpose::AUTHENTICATION);
        let identity = identity_with(0x7D, &[(on_screen.clone(), secret_22)]);

        let mut screen = KeyInfoScreen::new(
            identity,
            on_screen.clone(),
            Some((PrivateKeyData::Clear(secret_22), None)),
            &app_context,
        );
        let error = screen
            .remove_held_private_key()
            .expect_err("with no stored record there is nothing to remove from");
        assert!(
            matches!(error, TaskError::IdentityNotFoundLocally),
            "expected the missing-record refusal, got {error:?}",
        );
        assert!(
            screen
                .identity
                .private_keys
                .candidates(&on_screen)
                .next()
                .is_some(),
            "a removal that did not persist must leave the in-memory record alone",
        );
        assert!(
            screen.private_key_data.is_some(),
            "and the screen must keep reporting the key as held",
        );

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// Pressing Show or Sign on a key whose placement cannot be resolved must
    /// surface the typed error's own message. The two failure modes carry
    /// different remedies, and for a key on two lists at once "enter its
    /// private key on this page" is the one instruction guaranteed to be
    /// refused — by the same ambiguity, one screen interaction later.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_show_request_that_cannot_resolve_speaks_through_the_typed_error() {
        let (app_context, _dir) = offline_ctx().await;

        // The key published on both the main and the voter list — ambiguous —
        // and held nowhere.
        let key = public_key(0, Purpose::VOTING);
        let published = |id_byte: u8| {
            Identity::new_with_id_and_keys(
                Identifier::from([id_byte; 32]),
                BTreeMap::from([(key.id(), key.clone())]),
                PlatformVersion::latest(),
            )
            .expect("identity publishing the key")
        };
        let mut identity = identity_with(0x7E, &[]);
        identity.identity = published(0x7E);
        identity.associated_voter_identity = Some((published(0x7F), key.clone()));
        identity.identity_type = IdentityType::Masternode;

        let mut screen = KeyInfoScreen::new(identity, key, None, &app_context);
        screen.pending_identity_key_display = true;

        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1100.0, 900.0))
            .build_ui(move |ui| {
                screen.ui(ui);
            });
        harness.run_steps(2);

        let banner_texts = crate::ui::components::message_banner::global_banner_texts(&harness.ctx);
        assert!(
            banner_texts.contains(&TaskError::IdentityKeyPlacementAmbiguous.to_string()),
            "the ambiguity's own message and remedy must reach the user, got {banner_texts:?}",
        );

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// Both placement errors surface on the Show/Sign read path as well as the
    /// paste path — `filed_at` is one function serving both — so neither
    /// remedy may presume the user was saving a key: a user who pressed Show
    /// entered nothing and asked to save nothing.
    #[test]
    fn the_placement_errors_advise_an_action_both_paths_can_perform() {
        for error in [
            TaskError::IdentityKeyPlacementAmbiguous,
            TaskError::IdentityKeyNotOnIdentityRecord,
        ] {
            let message = error.to_string();
            for save_word in ["sav", "enter"] {
                assert!(
                    !message.to_lowercase().contains(save_word),
                    "a remedy shown for a Show or Sign press must not presume a save: {message}",
                );
            }
            assert!(
                message.contains("Refresh this identity"),
                "the remedy both paths share is refreshing the identity: {message}",
            );
        }
    }

    /// A restore dispatched from one identity's Key Info screen can complete
    /// after the user has opened another's, and results reach whichever screen
    /// is visible. The stray completion must touch nothing here: not the clone,
    /// not this identity's own recovery offer, not the banner — it says
    /// "restored to this identity" about an identity that is not on screen.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_completion_for_another_identity_is_ignored() {
        let secret_11 = crate::test_support::keys::secret_bytes();
        let (app_context, _dir) = offline_ctx().await;

        let on_screen_key = public_key(1, Purpose::AUTHENTICATION);
        let on_screen = identity_with(0xB0, &[(on_screen_key.clone(), secret_11)]);
        let on_screen_id = on_screen.identity.id();
        app_context
            .insert_local_qualified_identity(&on_screen, &None)
            .expect("insert the record");
        let mut screen = KeyInfoScreen::new(on_screen, on_screen_key, None, &app_context);

        // This identity has a restore of its own running.
        screen
            .recovery
            .offered(on_screen_id, RecoveryPlan::default());
        screen.recovery.restore(vec![]).expect("dispatch a restore");

        // A change to this identity's record that only a reload would pick up,
        // so a wrongly-attributed reload is observable.
        let other_writer_key = public_key(2, Purpose::TRANSFER);
        write_key_behind_the_screen(&app_context, on_screen_id, &other_writer_key, [0x22; 32]);

        screen.display_task_result(BackendTaskSuccessResult::LegacyRecoveryCompleted {
            identity_id: Identifier::from([0xA0; 32]),
            applied: vec![],
            skipped_stale: vec![],
            excluded: vec![],
        });

        assert!(
            screen.recovery.is_restoring(),
            "another identity's completion must not end this identity's restore",
        );
        assert!(
            !screen
                .identity
                .private_keys
                .has(&(MAIN, other_writer_key.id())),
            "another identity's completion must not be acted on here at all",
        );

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// Whether `action` asks Platform for the remaining budget of a key, with
    /// a dispatch context so the result comes back to this screen.
    fn requests_budget(action: &AppAction) -> bool {
        matches!(
            action,
            AppAction::BackendTaskWithContext {
                task: BackendTask::IdentityTask(IdentityTask::FetchKeyRemainingBudgets { .. }),
                ..
            }
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn opening_key_info_reads_the_budget_before_protocol_verification() {
        use dash_sdk::platform::identity_keys_remaining_budgets::{
            IdentityKeysRemainingBudgets, IdentityKeysRemainingBudgetsQuery,
        };

        let (app_context, _dir) = offline_ctx().await;
        assert_eq!(app_context.protocol_version_info().verified_version, None);
        let key = public_key(1, Purpose::AUTHENTICATION).with_limits(Some(5_000), None);
        let identity = identity_with(
            0xB9,
            &[(key.clone(), crate::test_support::keys::secret_bytes())],
        );
        let mut sdk = dash_sdk::Sdk::new_mock();
        sdk.mock()
            .expect_fetch::<IdentityKeysRemainingBudgets, _>(
                IdentityKeysRemainingBudgetsQuery {
                    identity_id: identity.identity.id(),
                    key_ids: vec![key.id()],
                },
                Some([(key.id(), Some(3_000))].into_iter().collect()),
            )
            .await
            .expect("budget response");
        let mut screen = KeyInfoScreen::new(identity, key, None, &app_context);
        let AppAction::BackendTaskWithContext {
            task: BackendTask::IdentityTask(task),
            ..
        } = screen.queued_requests(AppAction::None)
        else {
            panic!("opening Key Info must request the budget");
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let result = app_context
            .run_identity_task(
                task,
                &sdk,
                SenderAsync::new(tx, app_context.egui_ctx().clone()),
            )
            .await;
        let result = result.expect("an unverified version must not reject the budget read");
        screen.display_task_result(result);
        assert_eq!(screen.remaining_budget, RemainingBudget::Known(Some(3_000)));
        assert!(
            crate::ui::components::message_banner::global_banner_texts(app_context.egui_ctx())
                .is_empty()
        );
        app_context.wallet_backend().unwrap().shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_budget_read_is_inline_without_hiding_paid_task_errors() {
        use crate::ui::task_feedback::{Feedback, ResultDelivery};
        use egui_kittest::kittest::Queryable;

        let (app_context, _dir) = offline_ctx().await;
        let key = public_key(1, Purpose::AUTHENTICATION).with_limits(Some(5_000), None);
        let identity = identity_with(
            0xBA,
            &[(key.clone(), crate::test_support::keys::secret_bytes())],
        );
        let mut screen = KeyInfoScreen::new(identity.clone(), key, None, &app_context);
        let AppAction::BackendTaskWithContext { context, .. } =
            screen.queued_requests(AppAction::None)
        else {
            panic!("budget request");
        };
        let error = TaskError::IdentityNotFoundLocally;
        let paid =
            BackendTaskContext::from(&BackendTask::IdentityTask(IdentityTask::RaiseKeyLimits {
                identity: Box::new(identity),
                raise: KeyLimitsRaise {
                    key_id: 1,
                    seen_total_budget: Some(5_000),
                    seen_expires_at: None,
                    total_budget: Some(10_000),
                    expires_at: None,
                    signing_key_id: 0,
                },
            }));
        for (sender_in_view, sender_gone) in [(true, false), (false, false), (false, true)] {
            let feedback = Feedback {
                ctx: app_context.egui_ctx(),
                active_network: app_context.network,
                contexts: &BTreeMap::new(),
                delivery: ResultDelivery {
                    sender_in_view,
                    sender_gone,
                },
            };
            assert!(crate::ui::task_feedback::on_error(
                &feedback, &context, &error
            ));
            assert!(!crate::ui::task_feedback::on_error(
                &feedback, &paid, &error
            ));
        }
        screen.display_backend_task_error(&context, &error);
        assert_eq!(screen.remaining_budget, RemainingBudget::Unavailable);
        let mut harness = egui_kittest::Harness::builder().build_ui_state(
            |ui, screen: &mut KeyInfoScreen| {
                egui::Grid::new("budget").show(ui, |ui| {
                    screen.render_key_limits_rows(ui, Color32::BLACK);
                });
            },
            screen,
        );
        harness.run();
        harness.get_by_label("Retry").click();
        harness.run();
        assert_eq!(
            harness.state().remaining_budget,
            RemainingBudget::NotRequested
        );
        assert!(requests_budget(
            &harness.state_mut().queued_requests(AppAction::None)
        ));
        app_context.wallet_backend().unwrap().shutdown().await;
    }

    /// The Raise Limits progress banner stays while the raise is in flight and
    /// goes once it settles, whether it succeeded or failed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_raise_progress_banner_goes_when_the_raise_settles() {
        use crate::ui::components::message_banner::global_banner_texts;
        use crate::ui::identity::task_feedback::IdentityFeedback;
        use crate::ui::task_feedback::{DomainFeedback, Feedback, ResultDelivery};
        const PROGRESS: &str = "Raising the key's limits. Please wait.";

        let (app_context, _dir) = offline_ctx().await;
        let ctx = app_context.egui_ctx().clone();
        let contexts = BTreeMap::new();
        let feedback = Feedback {
            ctx: &ctx,
            active_network: app_context.network,
            contexts: &contexts,
            delivery: ResultDelivery {
                sender_in_view: true,
                sender_gone: false,
            },
        };
        let budgeted = public_key(1, Purpose::AUTHENTICATION).with_limits(Some(5_000), None);
        let identity = identity_with(
            0xB8,
            &[(budgeted.clone(), crate::test_support::keys::secret_bytes())],
        );
        let identity_id = identity.identity.id();
        let mut screen = KeyInfoScreen::new(identity, budgeted.clone(), None, &app_context);
        let raise = KeyLimitsRaise {
            key_id: budgeted.id(),
            seen_total_budget: Some(5_000),
            seen_expires_at: None,
            total_budget: Some(10_000),
            expires_at: None,
            signing_key_id: 0,
        };
        let shows_progress = || global_banner_texts(&ctx).iter().any(|t| t == PROGRESS);

        // Settled by success.
        screen.start_raise(raise);
        assert!(shows_progress());
        let AppAction::BackendTaskWithContext { context, .. } =
            screen.queued_requests(AppAction::None)
        else {
            panic!("raise dispatch")
        };
        screen.display_task_result(BackendTaskSuccessResult::IdentityKeyLimitsRaised {
            identity_id,
            key: budgeted.clone(),
        });
        IdentityFeedback.on_success(
            &feedback,
            &context,
            &BackendTaskSuccessResult::IdentityKeyLimitsRaised {
                identity_id,
                key: budgeted.clone(),
            },
        );
        assert!(!shows_progress(), "got {:?}", global_banner_texts(&ctx));

        // Settled by an error.
        screen.start_raise(raise);
        let AppAction::BackendTaskWithContext { context, .. } =
            screen.queued_requests(AppAction::None)
        else {
            panic!("the raise goes out with a context");
        };
        screen.display_backend_task_error(&context, &TaskError::NoKeyLimitsSigningKey);
        IdentityFeedback.on_error(&feedback, &context, &TaskError::NoKeyLimitsSigningKey);
        assert!(!shows_progress(), "got {:?}", global_banner_texts(&ctx));

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// The budget read and a limits raise carry a dispatch context, so their
    /// results reach Key Info even if another screen covers it meanwhile.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn key_limit_requests_come_back_to_this_screen() {
        let (app_context, _dir) = offline_ctx().await;

        let budgeted = public_key(1, Purpose::AUTHENTICATION).with_limits(Some(5_000), None);
        let identity = identity_with(
            0xB7,
            &[(budgeted.clone(), crate::test_support::keys::secret_bytes())],
        );
        let mut screen = KeyInfoScreen::new(identity, budgeted.clone(), None, &app_context);

        let read = screen.queued_requests(AppAction::None);
        assert!(requests_budget(&read), "got {read:?}");

        screen.pending_raise = Some(KeyLimitsRaise {
            key_id: budgeted.id(),
            seen_total_budget: Some(5_000),
            seen_expires_at: None,
            total_budget: Some(10_000),
            expires_at: None,
            signing_key_id: 0,
        });
        let raise = screen.queued_requests(AppAction::None);
        assert!(
            matches!(
                raise,
                AppAction::BackendTaskWithContext {
                    task: BackendTask::IdentityTask(IdentityTask::RaiseKeyLimits { .. }),
                    ..
                }
            ),
            "got {raise:?}"
        );

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// Regression: on an install with the previous version's identities, the
    /// legacy recovery check went out in the same frame as the budget read and
    /// replaced it (an action keeps only its last task). The budget then stayed
    /// "loading" for good, since it was marked as requested.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_budget_read_is_sent_even_when_the_recovery_check_goes_out() {
        let (app_context, _dir) = offline_ctx().await;

        let budgeted = public_key(1, Purpose::AUTHENTICATION).with_limits(Some(5_000), None);
        let identity = identity_with(
            0xB6,
            &[(budgeted.clone(), crate::test_support::keys::secret_bytes())],
        );
        let identity_id = identity.identity.id();
        let mut screen = KeyInfoScreen::new(identity, budgeted, None, &app_context);
        // Arm the recovery check, as on an install with legacy identities.
        screen
            .recovery
            .offered(identity_id, RecoveryPlan::default());
        screen.recovery.completed();

        let first = screen.queued_requests(AppAction::None);
        assert!(
            matches!(first, AppAction::BackendTaskWithContext { .. }),
            "the recovery check goes out on the first frame"
        );
        let second = screen.queued_requests(AppAction::None);
        assert!(
            requests_budget(&first) || requests_budget(&second),
            "the budget read must go out once the recovery check took the first frame"
        );
        assert_eq!(screen.remaining_budget, RemainingBudget::Loading);

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// Regression: a budget answer that does not include the key on screen
    /// (a late answer for another key of the same identity) replaced its
    /// budget with "none tracked". Only an answer naming the key counts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_budget_answer_for_another_key_leaves_this_one_alone() {
        let (app_context, _dir) = offline_ctx().await;

        let budgeted = public_key(1, Purpose::AUTHENTICATION).with_limits(Some(5_000), None);
        let identity = identity_with(
            0xB7,
            &[(budgeted.clone(), crate::test_support::keys::secret_bytes())],
        );
        let identity_id = identity.identity.id();
        let mut screen = KeyInfoScreen::new(identity, budgeted, None, &app_context);
        screen.remaining_budget = RemainingBudget::Loading;

        screen.display_task_result(BackendTaskSuccessResult::IdentityKeyRemainingBudgets {
            identity_id,
            budgets: BTreeMap::from([(7, Some(10))]),
        });
        assert_eq!(screen.remaining_budget, RemainingBudget::Loading);

        screen.display_task_result(BackendTaskSuccessResult::IdentityKeyRemainingBudgets {
            identity_id,
            budgets: BTreeMap::from([(1, Some(3_000))]),
        });
        assert_eq!(screen.remaining_budget, RemainingBudget::Known(Some(3_000)));

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// Regression: every failing backend task routed to the visible screen used
    /// to end the restore, so an unrelated failure re-enabled the Restore button
    /// while the original task still held the identity — pressing it again only
    /// reported that a load was already in progress. Only this restore's own
    /// failure may return the offer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_this_restores_own_failure_returns_it_to_its_offer() {
        let secret_11 = crate::test_support::keys::secret_bytes();
        let (app_context, _dir) = offline_ctx().await;

        let on_screen_key = public_key(1, Purpose::AUTHENTICATION);
        let on_screen = identity_with(0xB4, &[(on_screen_key.clone(), secret_11)]);
        let on_screen_id = on_screen.identity.id();
        app_context
            .insert_local_qualified_identity(&on_screen, &None)
            .expect("insert the record");
        let mut screen = KeyInfoScreen::new(on_screen, on_screen_key, None, &app_context);
        screen
            .recovery
            .offered(on_screen_id, RecoveryPlan::default());
        screen.recovery.restore(vec![]).expect("dispatch a restore");

        let error = TaskError::IdentityNotFoundLocally;
        for unrelated in [
            BackendTaskContext::Other,
            BackendTaskContext::TokenBalanceRefresh,
            BackendTaskContext::LegacyRecoveryRestore(Identifier::from([0xA0; 32])),
        ] {
            screen.display_backend_task_error(&unrelated, &error);
            screen.display_message("something else failed", MessageType::Error);
            assert!(
                screen.recovery.is_restoring(),
                "{unrelated:?} is not this restore, so it must stay in flight",
            );
        }

        let own_context = screen.recovery.pending_context_for_test();
        screen.display_backend_task_error(&own_context, &error);
        assert!(
            !screen.recovery.is_restoring(),
            "this restore's own failure must return the offer so it can be retried",
        );

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    /// Pins the hex-or-WIF split of the Key Info paste: input that is valid
    /// hex is decoded as hex, so a hex key of the wrong length says so rather
    /// than being blamed on WIF, while anything else is tried as WIF.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_paste_is_read_as_hex_when_it_is_hex_and_as_wif_otherwise() {
        let (app_context, _dir) = offline_ctx().await;
        let (pasted, secret) = keypair(7, Purpose::AUTHENTICATION);
        let stored = identity_with(0x5C, &[]);
        let mut screen = KeyInfoScreen::new(stored, pasted, None, &app_context);

        let not_32_bytes = "Private key not 32 bytes";
        let not_hex_or_wif = "Invalid hex string or WIF for private key.";
        for (input, expected) in [
            // Valid hex, one byte short.
            (hex::encode(&secret[..31]), not_32_bytes),
            // Valid hex of a WIF key's length. It is not a valid WIF either,
            // so this does not prove hex is tried first; it pins the message.
            ("ab".repeat(26), not_32_bytes),
            // Odd length and non-hex input fall through to WIF.
            ("abc".to_owned(), not_hex_or_wif),
            ("z".repeat(52), not_hex_or_wif),
        ] {
            MessageBanner::clear_all_global(app_context.egui_ctx());
            screen.private_key_input.set_text(input.clone());
            screen.validate_and_store_private_key();

            let banner_texts =
                crate::ui::components::message_banner::global_banner_texts(app_context.egui_ctx());
            assert_eq!(banner_texts, [expected], "input {input:?}");
        }

        app_context
            .wallet_backend()
            .expect("backend")
            .shutdown()
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_1120_invalid_budget_cannot_confirm_expiry_only() {
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
        use egui_kittest::kittest::Queryable;
        let (ctx, _dir) = offline_ctx().await;
        let key = public_key(1, Purpose::AUTHENTICATION)
            .with_limits(Some(5_000), Some(now_ms() + 86_400_000));
        let mut master = public_key(0, Purpose::AUTHENTICATION);
        master.set_security_level(SecurityLevel::MASTER);
        let mut identity = identity_with(
            0xB9,
            &[(master.clone(), crate::test_support::keys::secret_bytes())],
        );
        identity.identity.add_public_key(master);
        identity.identity.add_public_key(key.clone());
        let mut screen = KeyInfoScreen::new(identity, key, None, &ctx);
        screen.raise_days_input = "30".into();
        let mut harness = egui_kittest::Harness::builder().build_ui_state(
            |ui, screen: &mut KeyInfoScreen| screen.render_raise_limits(ui, Color32::WHITE),
            screen,
        );
        harness.run();
        // Empty means the user intentionally requests only an expiry extension.
        assert!(
            harness
                .state()
                .quoted_raise(&harness.state().key, 0)
                .is_ok()
        );
        for text in ["invalid", "0", ""] {
            harness
                .query_by_role_and_label(
                    egui::accesskit::Role::TextInput,
                    "Add to Spending Limit (DASH):",
                )
                .or_else(|| harness.query_by_label("Amount"))
                .unwrap()
                .set_text_value_accesskit(text);
            harness.run();
            let input = harness
                .query_by_role_and_label(
                    egui::accesskit::Role::TextInput,
                    "Add to Spending Limit (DASH):",
                )
                .or_else(|| harness.query_by_label("Amount"))
                .unwrap();
            assert_eq!(
                input.value().as_deref(),
                Some(text),
                "the repro must actually edit the amount field"
            );
            harness.get_by_role(egui::accesskit::Role::Button).click();
            harness.run();
            assert_eq!(
                harness.state().raise_confirmation.is_some(),
                text.is_empty()
            );
        }
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_1120_closed_screen_settles_raise_banner() {
        use crate::ui::components::message_banner::global_banner_texts;
        use crate::ui::identity::task_feedback::IdentityFeedback;
        use crate::ui::task_feedback::{DomainFeedback, Feedback, ResultDelivery};
        let (ctx, _dir) = offline_ctx().await;
        let key = public_key(1, Purpose::AUTHENTICATION).with_limits(Some(5_000), None);
        let identity = identity_with(0xBA, &[]);
        let id = identity.identity.id();
        for success in [true, false] {
            let mut screen = KeyInfoScreen::new(identity.clone(), key.clone(), None, &ctx);
            screen.start_raise(KeyLimitsRaise::quote(&key, Some(100), None, 0, now_ms()).unwrap());
            let AppAction::BackendTaskWithContext { context, .. } =
                screen.queued_requests(AppAction::None)
            else {
                panic!("raise dispatch")
            };
            drop(screen);
            let contexts = BTreeMap::new();
            let feedback = Feedback {
                ctx: ctx.egui_ctx(),
                active_network: ctx.network,
                contexts: &contexts,
                delivery: ResultDelivery {
                    sender_in_view: false,
                    sender_gone: true,
                },
            };
            if success {
                IdentityFeedback.on_success(
                    &feedback,
                    &context,
                    &BackendTaskSuccessResult::IdentityKeyLimitsRaised {
                        identity_id: id,
                        key: key.clone(),
                    },
                );
            } else {
                IdentityFeedback.on_error(&feedback, &context, &TaskError::NoKeyLimitsSigningKey);
            }
            let texts = global_banner_texts(ctx.egui_ctx());
            assert!(
                !texts
                    .iter()
                    .any(|text| text == "Raising the key's limits. Please wait."),
                "{texts:?}"
            );
            if success {
                assert!(
                    texts
                        .iter()
                        .any(|text| text == "The key's limits were raised.")
                );
            }
        }
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_1120_quote_skips_unobtainable_master() {
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
        use egui_kittest::kittest::Queryable;
        let (ctx, _dir) = offline_ctx().await;
        let key =
            public_key(1, Purpose::AUTHENTICATION).with_limits(None, Some(now_ms() + 86_400_000));
        let mut master = public_key(0, Purpose::AUTHENTICATION);
        master.set_security_level(SecurityLevel::MASTER);
        let mut critical = public_key(2, Purpose::AUTHENTICATION);
        critical.set_security_level(SecurityLevel::CRITICAL);
        let mut identity = identity_with(
            0xBB,
            &[(critical.clone(), crate::test_support::keys::secret_bytes())],
        );
        identity.identity.add_public_key(critical);
        identity.identity.add_public_key(key.clone());
        hold_as_legacy(&mut identity, &master);
        let mut screen = KeyInfoScreen::new(identity, key, None, &ctx);
        screen.raise_days_input = "30".into();
        let mut harness = egui_kittest::Harness::builder().build_ui_state(
            |ui, screen: &mut KeyInfoScreen| screen.render_raise_limits(ui, Color32::WHITE),
            screen,
        );
        harness.run();
        harness.get_by_role(egui::accesskit::Role::Button).click();
        harness.run();
        assert_eq!(
            harness
                .state()
                .quoted_raise
                .as_ref()
                .map(|raise| raise.signing_key_id),
            Some(2)
        );
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_1120_old_budget_results_cannot_replace_a_new_read() {
        let (ctx, _dir) = offline_ctx().await;
        let key = public_key(1, Purpose::AUTHENTICATION).with_limits(Some(5_000), None);
        let identity = identity_with(0xBC, &[]);
        let id = identity.identity.id();
        let mut screen = KeyInfoScreen::new(identity, key.clone(), None, &ctx);
        let AppAction::BackendTaskWithContext { context: old, .. } =
            screen.queued_requests(AppAction::None)
        else {
            panic!("budget read")
        };
        screen.display_task_result(BackendTaskSuccessResult::IdentityKeyLimitsRaised {
            identity_id: id,
            key,
        });
        let reply = |remaining| BackendTaskSuccessResult::IdentityKeyRemainingBudgets {
            identity_id: id,
            budgets: BTreeMap::from([(1, Some(remaining))]),
        };
        screen.display_backend_task_result(&old, reply(0));
        assert_eq!(screen.remaining_budget, RemainingBudget::NotRequested);
        let AppAction::BackendTaskWithContext { context: new, .. } =
            screen.queued_requests(AppAction::None)
        else {
            panic!("replacement read")
        };
        screen.display_backend_task_result(&new, reply(6_000));
        screen.display_backend_task_result(&old, reply(0));
        screen.display_backend_task_error(&old, &TaskError::IdentityNotFoundLocally);
        assert_eq!(screen.remaining_budget, RemainingBudget::Known(Some(6_000)));
        screen.refresh();
        screen.display_backend_task_result(&new, reply(0));
        assert_eq!(screen.remaining_budget, RemainingBudget::NotRequested);
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cache_reload_invalidates_budget_and_rejects_stale_results() {
        let (ctx, _dir) = offline_ctx().await;
        let key = public_key(1, Purpose::AUTHENTICATION).with_limits(Some(5_000), None);
        let identity = identity_with(0xBC, &[]);
        let id = identity.identity.id();
        let mut screen = KeyInfoScreen::new(identity, key.clone(), None, &ctx);
        let AppAction::BackendTaskWithContext { context: old, .. } =
            screen.queued_requests(AppAction::None)
        else {
            panic!("budget read")
        };
        screen.cached_data_changed(crate::backend_task::CacheUpdate {
            network: ctx.network,
            domain: crate::backend_task::CacheDomain::Identities,
        });
        let reply = |remaining| BackendTaskSuccessResult::IdentityKeyRemainingBudgets {
            identity_id: id,
            budgets: BTreeMap::from([(1, Some(remaining))]),
        };
        screen.display_backend_task_result(&old, reply(0));
        assert_eq!(screen.remaining_budget, RemainingBudget::NotRequested);
        let AppAction::BackendTaskWithContext { context: new, .. } =
            screen.queued_requests(AppAction::None)
        else {
            panic!("replacement read")
        };
        screen.display_backend_task_result(&new, reply(6_000));
        screen.display_backend_task_result(&old, reply(0));
        screen.display_backend_task_error(&old, &TaskError::IdentityNotFoundLocally);
        assert_eq!(screen.remaining_budget, RemainingBudget::Known(Some(6_000)));
        screen.refresh();
        screen.display_backend_task_result(&new, reply(0));
        assert_eq!(screen.remaining_budget, RemainingBudget::NotRequested);
        ctx.wallet_backend().unwrap().shutdown().await;
    }
}
