//! Creating the token: the footer's Create, and the one dialog that chooses
//! the owner, checks the settings and pays.

use super::review::{copy_id, human_review, json_tools};
use super::*;
use crate::backend_task::error::TaskError;
use crate::backend_task::tokens::TokenTask;
use crate::model::token_creator::{
    DraftError, DraftField, TokenDraft, registration::RegistrationStatus,
};
use crate::ui::theme::ResponseExt;
use dash_sdk::dpp::{
    data_contract::accessors::{v0::DataContractV0Getters, v1::DataContractV1Getters},
    identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0,
    platform_value::string_encoding::Encoding,
    version::PlatformVersion,
};
use dash_sdk::platform::Identifier;

const DIALOG: &str = "creator_create";
const WAIT: &str = "Wait for the current request to finish.";
const UNLOCK: &str = "Unlock the wallet to continue.";

impl TokensScreen {
    /// Why Create is unavailable, if it is.
    fn create_blocked(&self) -> Option<&'static str> {
        if self.creator_workspace.pending.is_some() {
            return Some(WAIT);
        }
        if !self.creator_workspace.recovery_loaded {
            return Some(
                "Creation is unavailable until the record can be read. Try opening Review again.",
            );
        }
        let record = self.creator_workspace.recovery.as_ref()?;
        Some(match record.status {
            RegistrationStatus::Confirmed if self.receipt_saved(record) => {
                "This token was created. Choose Create another token to start a new one."
            }
            RegistrationStatus::Confirmed => {
                "This token was created, but its local receipt is not saved. Choose Restore local receipt, then Create another token."
            }
            RegistrationStatus::Conflict => {
                "A contract with this ID already exists with different settings. Check its status above."
            }
            RegistrationStatus::ReportedRejection
            | RegistrationStatus::ReportedExistingContract
            | RegistrationStatus::ReportedMissingGroupMember(_)
            | RegistrationStatus::ReportedContractIssue(_) => {
                "The network reported a problem with the previous creation. Check its status above."
            }
            RegistrationStatus::NotSubmitted
            | RegistrationStatus::Submitted
            | RegistrationStatus::Unknown
            | RegistrationStatus::Rejected => {
                "A previous creation is not confirmed yet. Check its status above."
            }
        })
    }

    /// Closes the creation dialog; a later opening asks for the confirmation again.
    pub(super) fn close_create_dialog(&mut self) {
        self.creator_workspace.creating = false;
        self.creator_workspace.acknowledged = false;
    }

    /// The last step's footer action: checks the draft offline, then opens
    /// the creation dialog or leads to the problem.
    pub(super) fn footer_create(&mut self, ui: &mut Ui) {
        let blocked = self.create_blocked();
        let create = ui
            .add_enabled_ui(blocked.is_none(), |ui| {
                ComponentStyles::add_primary_button(ui, "Create")
            })
            .inner;
        if let Some(reason) = blocked {
            create.disabled_tooltip(reason);
            ui.small(reason);
            return;
        }
        if !create.clicked() {
            return;
        }
        let owner = self.checked_owner();
        let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
        let (network, version) = (
            self.app_context.network,
            self.app_context.platform_version(),
        );
        let workspace = &mut self.creator_workspace;
        // Without the owner: the dialog chooses it, and Continue checks the draft against it.
        match workspace.draft.validate(None, network, version, now_ms) {
            Ok(()) => {
                let draft = &workspace.draft;
                // Recheck existing problems against the last chosen owner without
                // preventing the user from choosing a different one in the dialog.
                workspace
                    .problems
                    .passed_offline(draft, |field| match field {
                        // Only the whole-draft check above judges the document types.
                        DraftField::DocumentTypes => Some(Ok(())),
                        _ => draft.check_field(field, owner, network, version, now_ms),
                    });
                workspace.creating = true;
            }
            Err(source) => {
                let checked = (owner, self.creator_workspace.draft.clone());
                // The same wording the check before payment reports.
                let error = TaskError::InvalidTokenDraft {
                    source: Box::new(source),
                };
                if let TaskError::InvalidTokenDraft { source } = &error {
                    self.show_draft_problem(source, error.to_string(), checked);
                }
            }
        }
    }

    /// The selected owner identity.
    pub(super) fn creator_owner(&self) -> Option<Identifier> {
        self.selected_identity
            .as_ref()
            .map(|identity| identity.identity.id())
    }

    /// The owner draft checks judge owner rows against: none until Continue
    /// checks one, as the creation dialog chooses it.
    pub(super) fn checked_owner(&self) -> Option<Identifier> {
        self.creator_owner()
            .filter(|_| self.creator_workspace.problems.owner_chosen)
    }

    /// Shows a failed check's problem in its banner and at its field. Only a
    /// check of the draft and owner still in place leads there.
    pub(super) fn show_draft_problem(
        &mut self,
        source: &DraftError,
        message: String,
        checked: (Option<Identifier>, TokenDraft),
    ) {
        let current =
            checked.0 == self.checked_owner() && checked.1 == self.creator_workspace.draft;
        if current {
            self.creator_workspace.section = source.section;
        }
        self.close_create_dialog();
        self.creator_workspace
            .problems
            .report(source, checked, message, current);
    }

    /// The creation dialog: the owner and its key, then the checked settings
    /// and the charge. Only this dialog prepares and submits the creation.
    pub(super) fn show_create_dialog(&mut self, context: &Context) -> AppAction {
        let mut action = AppAction::None;
        // The owner-stage wallet unlock prompt shows alone; the payment's password prompt opens above the dialog.
        if !self.creator_workspace.creating || self.wallet_unlock_popup.is_open() {
            return action;
        }
        let pending = self.creator_workspace.pending.is_some();
        if !pending && self.create_blocked().is_some() {
            self.close_create_dialog();
            return action;
        }
        let mut cancel = false;
        let area = context.content_rect();
        let modal = egui::Modal::new(egui::Id::unique(DIALOG)).show(context, |ui| {
            ui.set_width(640.0_f32.min(area.width() - 60.0));
            ui.heading("Create your token");
            ui.add_space(8.0);
            // The buttons stay below the scrolled content in a short window.
            let content_height = (area.height() - 220.0).max(120.0);
            let mut unlocked = false;
            egui::ScrollArea::vertical()
                .id_salt("creator_create_content")
                .max_height(content_height)
                .show(ui, |ui| {
                    // A change of signing wallet can invalidate the confirmation.
                    if self.creator_workspace.prepared.is_some() {
                        self.update_selected_wallet();
                    }
                    self.invalidate_creator_review();
                    if self
                        .creator_workspace
                        .prepared
                        .as_ref()
                        .is_some_and(|prepared| {
                            prepared.network != self.app_context.network
                                || prepared.protocol_version
                                    != self.app_context.platform_version().protocol_version
                        })
                    {
                        self.creator_workspace.prepared = None;
                        self.creator_workspace.acknowledged = false;
                    }
                    if let Some(notice) = &self.creator_workspace.notice {
                        ui.colored_label(ui.visuals().error_fg_color, notice);
                    }
                    let reviewed = self
                        .creator_workspace
                        .prepared
                        .clone()
                        .zip(self.creator_workspace.reviewed_draft.clone());
                    match &reviewed {
                        None => {
                            action |= self.create_owner(ui, pending);
                            self.update_selected_wallet();
                        }
                        Some((prepared, draft)) => {
                            action |= self.create_confirmation(ui, prepared, draft, pending)
                        }
                    }
                    unlocked = self.ensure_wallet_unlocked(ui);
                });
            ui.separator();
            // The confirmation stays next to the payment, however long the review.
            if self.creator_workspace.prepared.is_some() {
                ui.add_enabled_ui(!pending, |ui| {
                    checkbox(
                        ui,
                        "I reviewed the amounts, recipients, permissions and irreversible settings.",
                        "review",
                        &mut self.creator_workspace.acknowledged,
                        &mut self.creator_workspace.help,
                    );
                });
            }
            ui.horizontal(|ui| {
                let close = ui
                    .add_enabled(!pending, egui::Button::new("Cancel"))
                    .disabled_tooltip(WAIT);
                cancel = close.clicked();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // The stage may have changed while its content was drawn.
                    let reviewed = self
                        .creator_workspace
                        .prepared
                        .clone()
                        .zip(self.creator_workspace.reviewed_draft.clone());
                    action |= match reviewed {
                        None => self.create_continue(ui, pending, unlocked),
                        Some((prepared, draft)) => {
                            self.create_pay(ui, prepared, draft, pending, unlocked)
                        }
                    };
                });
            });
        });
        // Continue or Pay may have started a request in the same frame as Escape.
        if !self.wallet_unlock_popup.is_open()
            && (cancel || modal.should_close())
            && self.creator_workspace.pending.is_none()
        {
            self.close_create_dialog();
        }
        action
    }

    /// The owner step: who owns the token and signs its creation.
    fn create_owner(&mut self, ui: &mut Ui, pending: bool) -> AppAction {
        let mut action = AppAction::None;
        ui.label("Choose the identity that will own the token and pay the charge. The settings are checked without spending credits.");
        self.selected_key = self.selected_identity.as_ref().and_then(|identity| {
            self.selected_key.as_ref().and_then(|key| {
                crate::ui::helpers::signable_key_now(
                    identity,
                    key,
                    self.app_context.contract_signing_scope(),
                )
                .cloned()
            })
        });
        let mut issuers = self
            .identities
            .values()
            .filter(|identity| super::super::offered_by_token_creator(identity))
            .peekable();
        let no_issuers = issuers.peek().is_none();
        let previous_issuer = self.creator_owner();
        ui.add_enabled_ui(!pending, |ui| {
            action |= crate::ui::helpers::add_identity_key_chooser(
                ui,
                &self.app_context,
                issuers,
                &mut self.selected_identity,
                &mut self.selected_key,
                crate::ui::helpers::TransactionType::RegisterContract,
                self.app_context.contract_signing_scope(),
            );
        });
        let issuer = self.creator_owner();
        if issuer != previous_issuer {
            self.app_context.set_selected_identity(issuer);
        }
        if no_issuers && ui.button("Load identity").clicked() {
            action = AppAction::AddScreen(
                crate::ui::ScreenType::AddExistingIdentity.create_screen(&self.app_context),
            );
        }
        if let Some((owner, key)) = self
            .selected_identity
            .as_ref()
            .zip(self.selected_key.as_ref())
        {
            ui.label(format!(
                "Selected owner: {}",
                owner.identity.id().to_string(Encoding::Base58)
            ));
            ui.label(format!("Signing key: {}", key.id()));
        }
        action
    }

    /// Checks the settings for the chosen owner: nonce, balance, group
    /// members and the charge.
    fn create_continue(&mut self, ui: &mut Ui, pending: bool, unlocked: bool) -> AppAction {
        let binding = self
            .selected_identity
            .as_ref()
            .zip(self.selected_key.as_ref())
            .map(|(owner, key)| (owner.identity.id(), key.clone()));
        let blocked = if pending {
            Some(WAIT)
        } else if binding.is_none() {
            Some("Choose an identity and an available authentication key.")
        } else if !unlocked {
            Some(UNLOCK)
        } else {
            None
        };
        let check = primary(ui, "Continue", blocked);
        if check.clicked()
            && let Some((owner, key)) = binding
        {
            let draft = self.creator_workspace.draft.clone();
            self.creator_workspace.pending_draft = Some((owner, draft.clone()));
            self.creator_workspace.problems.owner_chosen = true;
            return self.begin_workspace_task(TokenTask::PrepareTokenCreation {
                draft: Box::new(draft),
                owner,
                signing_key: Box::new(key),
            });
        }
        AppAction::None
    }

    /// The checked settings, the charge and the owner's balance.
    fn create_confirmation(
        &mut self,
        ui: &mut Ui,
        prepared: &crate::model::token_creator::registration::PreparedRegistration,
        draft: &TokenDraft,
        pending: bool,
    ) -> AppAction {
        let mut action = AppAction::None;
        ui.label(format!("Network: {}", prepared.network));
        egui::CollapsingHeader::new("Technical details").show(ui, |ui| {
            ui.label(format!("Protocol version: {}", prepared.protocol_version));
        });
        copy_id(ui, "Owner", prepared.contract.owner_id());
        if ui
            .add_enabled(!pending, egui::Button::new("Back to owner"))
            .disabled_tooltip(WAIT)
            .clicked()
        {
            self.creator_workspace.prepared = None;
            self.creator_workspace.acknowledged = false;
        }
        copy_id(ui, "Contract ID to be signed", prepared.contract.id());
        if let Some(id) = prepared.contract.token_id(0) {
            copy_id(ui, "Token ID to be created", id);
        }
        ui.label("These IDs are prepared, not registered. If another operation changes the creation details, a new review is required.");
        label(
            ui,
            "Creation charge",
            "fee",
            &mut self.creator_workspace.help,
        );
        ui.label(format!(
            "Registration charge: {dash} ({credits} credits)",
            dash = crate::model::fee_estimation::format_credits_as_dash(prepared.registration_cost),
            credits = prepared.registration_cost,
        ));
        ui.label(format!(
            "Owner balance when checked: {dash} ({credits} credits)",
            dash = crate::model::fee_estimation::format_credits_as_dash(prepared.owner_balance),
            credits = prepared.owner_balance,
        ));
        ui.label("Processing and storage charges are additional. This is not a settled total fee; the app does not yet receive an exact final fee for this operation.");
        if prepared.owner_balance < prepared.registration_cost
            && let Some(identity) = self.selected_identity.clone()
            && ui.button("Add identity credits").clicked()
        {
            action = AppAction::AddScreen(
                crate::ui::ScreenType::TopUpIdentity(identity).create_screen(&self.app_context),
            );
        }
        human_review(ui, draft);
        if let Ok(version) = PlatformVersion::get(prepared.protocol_version) {
            json_tools(ui, &prepared.contract, version);
        }
        action
    }

    /// Pays for and submits the reviewed creation.
    fn create_pay(
        &mut self,
        ui: &mut Ui,
        prepared: crate::model::token_creator::registration::PreparedRegistration,
        draft: TokenDraft,
        pending: bool,
        unlocked: bool,
    ) -> AppAction {
        let blocked = if pending {
            Some(WAIT)
        } else if prepared.owner_balance < prepared.registration_cost {
            Some("Add credits to this identity, then go back to the owner and check again.")
        } else if !unlocked {
            Some(UNLOCK)
        } else if !self.creator_workspace.acknowledged {
            Some("Confirm that you reviewed the settings.")
        } else {
            None
        };
        if primary(ui, "Create token and pay fees", blocked).clicked() {
            self.creator_workspace.pending_draft = Some((prepared.contract.owner_id(), draft));
            return self.begin_workspace_task(TokenTask::SubmitTokenCreation {
                prepared: Box::new(prepared),
            });
        }
        AppAction::None
    }
}

/// A primary button, disabled with its visible reason when `blocked`.
fn primary(ui: &mut Ui, caption: &str, blocked: Option<&str>) -> egui::Response {
    let response = ui
        .add_enabled_ui(blocked.is_none(), |ui| {
            ComponentStyles::add_primary_button(ui, caption)
        })
        .inner;
    match blocked {
        Some(reason) => {
            ui.small(reason);
            response.disabled_tooltip(reason)
        }
        None => response,
    }
}
