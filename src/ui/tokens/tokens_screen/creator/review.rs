use super::*;
use crate::backend_task::error::TaskError;
use crate::backend_task::tokens::TokenTask;
use crate::backend_task::{BackendTask, BackendTaskContext, BackendTaskSuccessResult};
use crate::model::token_creator::{
    TokenDraft,
    registration::{RegistrationStatus, review_json},
};
use crate::ui::state::token_creator::json_export::ContractJsonExport;
use dash_sdk::dpp::{
    data_contract::accessors::{v0::DataContractV0Getters, v1::DataContractV1Getters},
    identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0,
    platform_value::string_encoding::Encoding,
    version::PlatformVersion,
};

impl TokensScreen {
    pub(super) fn render_workspace_review(&mut self, ui: &mut Ui) -> AppAction {
        let mut action = AppAction::None;
        if !self.creator_workspace.recovery_loaded {
            match self.app_context.token_registration_record() {
                Ok(record) => {
                    self.creator_workspace.recovery = record.filter(|record| {
                        !record.status.can_retry()
                            && (record.blocks_registration()
                                || Some(record.attempt_id)
                                    != self.creator_workspace.dismissed_receipt)
                    });
                    self.creator_workspace.recovery_loaded = true;
                }
                Err(error) => {
                    ui.colored_label(ui.visuals().error_fg_color, error.to_string());
                    return action;
                }
            }
        }
        let pending = self.creator_workspace.pending.is_some();
        if pending {
            ui.spinner();
            ui.label(
                "The token creation request is running. Wait for its result before continuing.",
            );
        }
        if let Some(record) = self.creator_workspace.recovery.clone() {
            card(ui, |ui| {
                ui.heading(match record.status {
                    RegistrationStatus::Confirmed => "Token created",
                    RegistrationStatus::Conflict => "Creation conflict",
                    RegistrationStatus::ReportedExistingContract => "Contract already exists",
                    RegistrationStatus::ReportedRejection
                    | RegistrationStatus::ReportedContractIssue(_)
                    | RegistrationStatus::ReportedMissingGroupMember(_) => {
                        "Network reported a rejection"
                    }
                    _ => "Creation not yet confirmed",
                });
                ui.label(format!("Network: {}", record.network));
                copy_id(ui, "Contract ID", record.contract_id);
                if record.status == RegistrationStatus::Confirmed {
                    copy_id(ui, "Token ID", record.token_id);
                }
                copy_id(ui, "Owner", record.owner);
                if record.blocks_registration() {
                    help(ui, &mut self.creator_workspace.help, "unknownOutcome");
                }
                if record.status == RegistrationStatus::Confirmed {
                    ui.label("These identifiers come from the accepted contract. A draft or a broadcast alone is not proof of creation.");
                    if self
                        .creator_workspace
                        .outcome
                        .as_ref()
                        .is_none_or(|outcome| {
                            !outcome.local_cache_saved
                                || !outcome.journal_saved
                                || outcome.record != record
                        })
                    {
                        ui.label("The token was created, but a local save did not finish. Restore the local receipt to save it and the token again; this does not create or pay for another token.");
                    }
                    if ui.button("Open contract").clicked() {
                        let mut details = TokensScreen::new(
                            &self.app_context,
                            super::super::TokensSubscreen::SearchTokens,
                        );
                        details.selected_contract_id = Some(record.contract_id);
                        details.contract_details_from_receipt = true;
                        details.contract_details_loading = true;
                        details.pending_backend_task = Some(BackendTask::ContractTask(Box::new(
                            crate::backend_task::contract::ContractTask::FetchContractsWithDescriptions(
                                vec![record.contract_id],
                            ),
                        )));
                        action = AppAction::AddScreen(crate::ui::Screen::TokensScreen(Box::new(
                            details,
                        )));
                    }
                    if ui
                        .add_enabled(
                            !pending
                                && self
                                    .creator_workspace
                                    .outcome
                                    .as_ref()
                                    .is_some_and(|outcome| {
                                        outcome.journal_saved
                                            && outcome.local_cache_saved
                                            && outcome.record == record
                                    }),
                            egui::Button::new("Create another token"),
                        )
                        .clicked()
                    {
                        self.creator_workspace = CreatorWorkspace {
                            recovery_loaded: true,
                            dismissed_receipt: Some(record.attempt_id),
                            ..Default::default()
                        };
                    }
                } else {
                    if record.status == RegistrationStatus::Conflict {
                        ui.label("A contract with this ID contains different settings. This app will not treat it as your reviewed token or make another paid attempt.");
                    } else {
                        ui.label(
                            record
                                .status
                                .pending_message(record.network, record.contract_id),
                        );
                        ui.label("Closing this screen or restarting the app preserves this record and the block on another creation.");
                    }
                }
                if ui
                    .add_enabled(
                        !pending,
                        egui::Button::new(if record.status == RegistrationStatus::Confirmed {
                            "Restore local receipt · no payment"
                        } else {
                            "Check status · no payment"
                        }),
                    )
                    .clicked()
                {
                    // A confirmed record is already proven; saving it needs no network read.
                    action = self.begin_workspace_task(
                        if record.status == RegistrationStatus::Confirmed {
                            TokenTask::SaveConfirmedTokenCreation {
                                record: Box::new(record.clone()),
                            }
                        } else {
                            TokenTask::CheckTokenCreation
                        },
                    );
                }
                if let Ok(contract) = record.contract() {
                    use dash_sdk::dpp::data_contract::associated_token::{
                        token_configuration::accessors::v0::TokenConfigurationV0Getters,
                        token_configuration_convention::accessors::v0::TokenConfigurationConventionV0Getters,
                        token_distribution_rules::accessors::v0::TokenDistributionRulesV0Getters,
                    };
                    if let Ok(token) = contract.expected_token_configuration(0) {
                        ui.label(format!(
                            "Initial allocation: {} tokens ({} base units)",
                            format_amount(token.base_supply(), token.conventions().decimals()),
                            token.base_supply()
                        ));
                        copy_id(
                            ui,
                            "Initial recipient",
                            token
                                .distribution_rules()
                                .new_tokens_destination_identity()
                                .copied()
                                .unwrap_or(record.owner),
                        );
                    }
                    if let Ok(version) = PlatformVersion::get(record.protocol_version) {
                        json_tools(
                            ui,
                            &contract,
                            version,
                            &mut self.creator_workspace.json_export,
                        );
                    }
                }
            });
            return action;
        }
        self.invalidate_creator_review();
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
        let mut unlocked = false;
        card(ui, |ui| {
            heading(
                ui,
                "Review your token",
                "review",
                &mut self.creator_workspace.help,
            );
            ui.label("Check the choices your holders will live with.");
            ui.label("Check the settings and owner without spending credits. You will confirm creation separately. Editing the draft requires another check.");
            heading(
                ui,
                "Issuer, fees & readiness",
                "readiness",
                &mut self.creator_workspace.help,
            );
            let mut issuers = self
                .identities
                .values()
                .filter(|identity| super::super::offered_by_token_creator(identity))
                .peekable();
            let no_issuers = issuers.peek().is_none();
            let previous_issuer = self.selected_identity.as_ref().map(|qi| qi.identity.id());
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
            let issuer = self.selected_identity.as_ref().map(|qi| qi.identity.id());
            if issuer != previous_issuer {
                self.app_context.set_selected_identity(issuer);
            }
            if no_issuers && ui.button("Load identity").clicked() {
                action = AppAction::AddScreen(
                    crate::ui::ScreenType::AddExistingIdentity.create_screen(&self.app_context),
                );
            }
            self.update_selected_wallet();
            unlocked = self.ensure_wallet_unlocked(ui);
            let binding = self
                .selected_identity
                .as_ref()
                .zip(self.selected_key.as_ref());
            if self
                .creator_workspace
                .prepared
                .as_ref()
                .is_some_and(|prepared| {
                    binding.is_none_or(|(owner, key)| {
                        owner.identity.id() != prepared.contract.owner_id() || *key != prepared.key
                    }) || prepared.network != self.app_context.network
                        || prepared.protocol_version
                            != self.app_context.platform_version().protocol_version
                })
            {
                self.creator_workspace.prepared = None;
                self.creator_workspace.acknowledged = false;
            }
            if let Some((owner, key)) = binding {
                ui.label(format!(
                    "Selected owner: {}",
                    owner.identity.id().to_string(Encoding::Base58)
                ));
                ui.label(format!("Signing key: {}", key.id()));
            } else {
                ui.label(
                    "Choose an identity and an available authentication key to prepare the review.",
                );
            }
            if ui
                .add_enabled(
                    !pending && unlocked && binding.is_some(),
                    egui::Button::new("Check settings"),
                )
                .clicked()
                && let Some((owner, key)) = binding
            {
                let task = TokenTask::PrepareTokenCreation {
                    draft: Box::new(self.creator_workspace.draft.clone()),
                    owner: owner.identity.id(),
                    signing_key: Box::new(key.clone()),
                };
                self.creator_workspace.pending_draft =
                    Some((owner.identity.id(), self.creator_workspace.draft.clone()));
                action = self.begin_workspace_task(task);
            }
        });
        if self.creator_workspace.prepared.is_none() {
            card(ui, |ui| {
                ui.heading("Draft overview");
                ui.label("Inspect these settings while drafting. Choose an owner and check the settings when you are ready for the final review.");
                human_review(ui, &self.creator_workspace.draft);
            });
        }
        if let (Some(prepared), Some(draft)) = (
            self.creator_workspace.prepared.clone(),
            self.creator_workspace.reviewed_draft.clone(),
        ) {
            card(ui, |ui| {
                ui.heading("Final review");
                ui.label(format!("Network: {}", prepared.network));
                egui::CollapsingHeader::new("Technical details").show(ui, |ui| {
                    ui.label(format!("Protocol version: {}", prepared.protocol_version));
                });
                copy_id(ui, "Owner", prepared.contract.owner_id());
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
                    dash = crate::model::fee_estimation::format_credits_as_dash(
                        prepared.registration_cost
                    ),
                    credits = prepared.registration_cost,
                ));
                ui.label(format!(
                    "Owner balance when checked: {dash} ({credits} credits)",
                    dash = crate::model::fee_estimation::format_credits_as_dash(
                        prepared.owner_balance
                    ),
                    credits = prepared.owner_balance,
                ));
                ui.label("Processing and storage charges are additional. This is not a settled total fee; the app does not yet receive an exact final fee for this operation.");
                if prepared.owner_balance < prepared.registration_cost {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        "Add credits to this identity, then prepare the review again.",
                    );
                    if let Some(identity) = self.selected_identity.clone()
                        && ui.button("Add identity credits").clicked()
                    {
                        action = AppAction::AddScreen(
                            crate::ui::ScreenType::TopUpIdentity(identity)
                                .create_screen(&self.app_context),
                        );
                    }
                }
                human_review(ui, &draft);
                if let Ok(version) = PlatformVersion::get(prepared.protocol_version) {
                    json_tools(
                        ui,
                        &prepared.contract,
                        version,
                        &mut self.creator_workspace.json_export,
                    );
                }
                checkbox(
                    ui,
                    "I reviewed the amounts, recipients, permissions and irreversible settings.",
                    "review",
                    &mut self.creator_workspace.acknowledged,
                    &mut self.creator_workspace.help,
                );
                if ui
                    .add_enabled(
                        !pending
                            && self.creator_workspace.acknowledged
                            && unlocked
                            && prepared.owner_balance >= prepared.registration_cost,
                        egui::Button::new("Create token and pay fees"),
                    )
                    .clicked()
                {
                    self.creator_workspace.pending_draft =
                        Some((prepared.contract.owner_id(), draft));
                    action = self.begin_workspace_task(TokenTask::SubmitTokenCreation {
                        prepared: Box::new(prepared),
                    });
                }
            });
        }
        action
    }
    fn begin_workspace_task(&mut self, task: TokenTask) -> AppAction {
        if self.creator_workspace.pending.is_some() {
            return AppAction::None;
        }
        let task = BackendTask::TokenTask(Box::new(task));
        let context = BackendTaskContext::for_dispatch_on(&task, self.app_context.network);
        self.creator_workspace.pending = Some(context.clone());
        self.creator_workspace.error = None;
        self.creator_workspace.notice = None;
        self.creator_workspace.error_section = None;
        AppAction::BackendTaskWithContext { task, context }
    }
    pub(in crate::ui::tokens::tokens_screen) fn workspace_result(
        &mut self,
        context: &BackendTaskContext,
        result: &BackendTaskSuccessResult,
    ) {
        if self
            .creator_workspace
            .json_export
            .as_mut()
            .is_some_and(|export| export.result(context, result))
        {
            self.creator_workspace.json_export = None;
        }
        if self.creator_workspace.pending.as_ref() != Some(context) {
            return;
        }
        match result {
            BackendTaskSuccessResult::TokenCreationPrepared(prepared) => {
                if let Some((owner, draft)) = self.creator_workspace.pending_draft.take()
                    && self.is_current_creator_draft(owner, &draft)
                {
                    self.creator_workspace.reviewed_draft = Some(draft);
                    self.creator_workspace.prepared = Some(*prepared.clone());
                } else {
                    self.creator_workspace.prepared = None;
                    self.creator_workspace.notice = Some("The draft or its owner changed during preparation. Check the settings again.".into());
                }
                self.creator_workspace.acknowledged = false;
            }
            BackendTaskSuccessResult::TokenCreationOutcome(outcome) => {
                self.creator_workspace.recovery = Some(outcome.record.clone());
                self.creator_workspace.outcome = Some(*outcome.clone());
                self.creator_workspace.prepared = None;
            }
            _ => return,
        }
        self.creator_workspace.pending = None;
    }
    pub(in crate::ui::tokens::tokens_screen) fn workspace_error(
        &mut self,
        context: &BackendTaskContext,
        error: &TaskError,
    ) {
        if let Some(export) = &mut self.creator_workspace.json_export {
            export.error(context, error);
        }
        if self.creator_workspace.pending.as_ref() != Some(context) {
            return;
        }
        self.creator_workspace.pending = None;
        self.creator_workspace.prepared = None;
        self.creator_workspace.notice = Some(error.to_string());
        self.creator_workspace.error_section = None;
        if let TaskError::InvalidTokenDraft { source } = error {
            self.creator_workspace.notice = Some(format!("{}: {source}", source.field));
            self.creator_workspace.error_section = Some(source.section);
        }
        // The submitted draft stays on record through failed checks. Only a refusal of it
        // corrects that draft, even when a status check delivers it; payment and status
        // warnings stay.
        self.creator_workspace.notice_scoped =
            matches!(error, TaskError::TokenCreatorRejected { .. })
                || (matches!(
                    context.operation(),
                    BackendTaskContext::TokenCreatorDraft { .. }
                ) && !matches!(
                    error,
                    TaskError::TokenCreatorUnconfirmed { .. }
                        | TaskError::TokenCreatorConflict { .. }
                ));
        // A creation Platform already confirmed stays shown; the journal may still lag it.
        let confirmed = self
            .creator_workspace
            .outcome
            .as_ref()
            .is_some_and(|outcome| outcome.record.status == RegistrationStatus::Confirmed);
        if !confirmed {
            self.creator_workspace.recovery_loaded = false;
        }
    }
}

fn copy_id(ui: &mut Ui, caption: &str, id: dash_sdk::platform::Identifier) {
    ui.horizontal_wrapped(|ui| {
        ui.label(format!("{caption}: {}", id.to_string(Encoding::Base58)));
        if ui.button(format!("Copy {caption}")).clicked() {
            ui.ctx().copy_text(id.to_string(Encoding::Base58));
        }
    });
}
fn json_tools(
    ui: &mut Ui,
    contract: &dash_sdk::platform::DataContract,
    version: &PlatformVersion,
    export: &mut Option<ContractJsonExport>,
) {
    match review_json(contract, version) {
        Ok(json) => {
            ui.horizontal(|ui| {
                if ui.button("Copy contract JSON").clicked() {
                    ui.ctx().copy_text(json.clone());
                }
                if ui.button("Save contract JSON").clicked() {
                    *export = Some(ContractJsonExport::new(json.clone()));
                }
            });
            egui::CollapsingHeader::new("Inspect complete contract JSON · amounts are base units")
                .show(ui, |ui| {
                    egui::ScrollArea::both().max_height(300.0).show(ui, |ui| {
                        ui.monospace(&json);
                    });
                });
        }
        Err(error) => {
            ui.colored_label(
                ui.visuals().error_fg_color,
                "The contract could not be shown. Prepare the review again.",
            );
            tracing::warn!(?error, "Cannot serialize reviewed token contract");
        }
    }
}
fn human_review(ui: &mut Ui, draft: &TokenDraft) {
    for section in Section::ALL
        .into_iter()
        .filter(|section| *section != Section::Review)
    {
        egui::CollapsingHeader::new(format!("Reviewed {}",section.label())).default_open(section==Section::Supply).show(ui,|ui| {
            match section {
                Section::Basics=>{for name in &draft.names {ui.label(format!("{}: {} / {} · searchable: {}",name.language,name.singular,name.plural,supply::yes(name.searchable)));}ui.label(format!("Capitalized names: {}",supply::yes(draft.capitalize)));},
                Section::Supply=>{
                    for (name,value) in [("Initial supply",&draft.initial),("Maximum outstanding supply",&draft.maximum)] {
                        if name=="Maximum outstanding supply"&&draft.no_maximum {ui.label("Maximum outstanding supply: no configured limit");}else if let Ok(raw)=value.parse(draft.decimals){ui.label(format!("{name}: {} tokens ({raw} base units)",format_amount(raw,draft.decimals)));}
                    }
                    ui.label(supply::cap_consequence(draft));
                    ui.label(format!("Precision: {} decimal places", draft.decimals));
                    ui.small("Burning tokens can free capacity for future mints; this is not a lifetime minting limit.");
                    ui.label(format!("Initial and default mint recipient: {}",recipient_label(&draft.mint_recipient)));
                    ui.label(format!("Choose a recipient per mint: {} · ordinary transfers: {} · starts paused: {} · receive while frozen: {}",supply::yes(draft.permissions.allow_mint_recipient_choice),supply::yes(draft.transferable),supply::yes(draft.start_paused),supply::yes(draft.allow_receive_frozen)));
                    ui.small("Transferability is permanent after creation. A pause and other token actions have separate rules.");
                    ui.label("No marketplace sale or direct-purchase price is configured at creation. Review who could change these settings later.");
                    ui.strong("Powers and consequences");
                    for kind in RuleKind::ALL {let rule=draft.permissions.get(kind);ui.separator();ui.strong(kind.label());ui.label(format!("Performer: {} · administrator: {}",rule.performer.label(),rule.administrator.label()));ui.label(format!("Allow disabling action: {} · allow removing administrator: {} · allow replacing administrator: {}",supply::yes(rule.allow_disable_action),supply::yes(rule.allows_removing_administrators()),supply::yes(rule.allow_replace_administrator)));}
                },
                Section::Distribution=>{
                    ui.label(format!("Recurring: {}",on_off(draft.recurring.enabled)));
                    ui.label(distribution::recurring_authority(draft));
                    ui.small("Recipients must claim eligible allocations. Available supply can limit claims; no claim balance is promised.");
                    if draft.recurring.enabled {ui.label(format!("Interval: {} {:?} · time unit: {} · recipient: {}",draft.recurring.interval,draft.recurring.interval_kind,draft.recurring.time_unit.label(),recipient_label(&draft.recurring.recipient)));let function=&draft.recurring.functions[draft.recurring.function as usize];ui.strong(function.kind.label());for (parameter,value) in &function.values {ui.label(format!("{}: {value}",parameter.label()));}for (parameter,value) in &function.amounts {ui.label(format!("{}: {} {}",parameter.label(),value.text,if value.base_units {"base units"}else{"tokens"}));}for (index,value) in &function.steps {ui.label(format!("Period {index}: {} {}",value.text,if value.base_units {"base units"}else{"tokens"}));}}
                    if !draft.recurring.enabled {ui.small("Saved recurring settings are kept in the draft but are not included as an active allocation.");}
                    ui.label(format!("Scheduled distributions: {status} · {count} saved allocations", status = on_off(draft.scheduled_enabled), count = draft.scheduled.len()));
                    if draft.scheduled_enabled {for row in &draft.scheduled {if let (Some(time),Ok(raw))=(row.timestamp,row.amount.parse(draft.decimals)){ui.label(format!("{} · {} · {} tokens ({raw} base units)",crate::model::datetime::local_date_time_from_unix_millis(time),recipient_label(&row.recipient),format_amount(raw,draft.decimals)));}}}
                    ui.label(format!("Once per identity: {}",on_off(draft.once_enabled)));ui.small("One person can control multiple identities.");if draft.once_enabled {ui.label(format!("Amount: {} {}",draft.once_amount.text,if draft.once_amount.base_units {"base units"}else{"tokens"}));}
                },
                Section::Groups=>{for (position,group) in draft.groups.iter().enumerate(){ui.strong(format!("{} · local group {} → contract position {position}",group.label,group.position));ui.label(format!("Required power: {}",group.threshold));for member in &group.members {ui.label(format!("{} · voting power {}",member.identity,member.weight));}}ui.label(format!("Main group: {} · replacement authority: {}",draft.main_group.map_or_else(|| "None".into(), |id| format!("Draft group {id}")),draft.permissions.main_group_change.label()));},
                Section::History=>{for (label,on) in ["Transfers","Freezes and unfreezes","Mints","Burns","Direct-pricing changes","Direct purchases"].into_iter().zip(draft.history){ui.label(format!("{label}: {}",if on {"kept"}else{"omitted"}));}},
                Section::Documents=>{ui.label(format!("Description: {}",draft.description));ui.label(format!("Additional keywords: {}",draft.keywords));ui.label("Searchable names are also included as keywords. The complete document schema is in the contract JSON.");if let Ok(Some(documents))=draft.parse_documents(){for name in documents.keys(){ui.label(format!("Document type: {name}"));}}else{ui.label("No document types");}},
                Section::Review=>{},
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_json_export_opens_cancellable_path_form_without_native_dialog() {
        use egui_kittest::kittest::Queryable;
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let contract = prepared(&context).contract;
        let mut export = None;
        let mut harness = egui_kittest::Harness::new_ui(|ui| {
            json_tools(ui, &contract, PlatformVersion::latest(), &mut export);
            super::super::json_export::show(ui.ctx(), &mut export, context.network);
        });
        harness.get_by_label("Save contract JSON").click();
        harness.run_steps(2);
        harness.get_by_role_and_label(egui::accesskit::Role::TextInput, "File path");
        harness.get_by_label("Cancel").click();
        harness.run_steps(2);
        assert!(
            harness
                .query_by_role_and_label(egui::accesskit::Role::TextInput, "File path")
                .is_none()
        );
    }

    fn prepared(
        context: &crate::context::AppContext,
    ) -> crate::model::token_creator::registration::PreparedRegistration {
        let version = PlatformVersion::latest();
        let owner = dash_sdk::platform::Identifier::from([17; 32]);
        let draft = TokenDraft::example(false);
        let contract = crate::model::token_creator::contract::canonical_contract(
            owner,
            3,
            draft.parse(owner, context.network, version, 0).unwrap(),
            version,
        )
        .unwrap();
        crate::model::token_creator::registration::PreparedRegistration {
            contract,
            nonce: 3,
            key: dash_sdk::platform::IdentityPublicKey::default_versioned(version).unwrap(),
            network: context.network,
            protocol_version: version.protocol_version,
            alias: "Fixture".into(),
            registration_cost: 1,
            owner_balance: 2,
        }
    }
    /// A prepared review was built for its owner. When a reload deselects that
    /// identity, the review goes, so it cannot be submitted under whichever
    /// identity is chosen next.
    #[test]
    fn deselecting_the_owner_drops_its_prepared_review() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let mut screen =
            TokensScreen::new(&context, super::super::super::TokensSubscreen::TokenCreator);
        screen.selected_identity = Some(crate::context::test_support::bare_user_identity(
            dash_sdk::platform::Identifier::from([17; 32]),
            context.network,
        ));
        screen.creator_workspace.prepared = Some(prepared(&context));
        screen.creator_workspace.acknowledged = true;

        // The identity is no longer stored.
        screen.refresh_token_creator_identity();

        assert!(screen.selected_identity.is_none());
        assert!(screen.creator_workspace.prepared.is_none());
        assert!(!screen.creator_workspace.acknowledged);
    }
    fn authorized_review(context: &std::sync::Arc<crate::context::AppContext>) -> TokensScreen {
        let mut prepared = prepared(context);
        let identity = crate::context::test_support::user_identity_with_signing_key(
            prepared.contract.owner_id(),
            context.network,
            true,
        );
        prepared.key = identity.identity.public_keys()[&1].clone();
        let mut screen =
            TokensScreen::new(context, super::super::super::TokensSubscreen::TokenCreator);
        screen.selected_key = Some(prepared.key.clone());
        screen.selected_identity = Some(identity);
        screen.creator_workspace.prepared = Some(prepared);
        screen.creator_workspace.acknowledged = true;
        screen
    }

    #[test]
    fn an_expired_published_key_invalidates_an_authorized_review() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let mut screen = authorized_review(&context);
        screen.invalidate_creator_review();
        assert!(screen.creator_workspace.prepared.is_some());
        assert!(screen.creator_workspace.acknowledged);

        let expired = screen
            .selected_key
            .clone()
            .unwrap()
            .with_limits(None, Some(1));
        screen
            .selected_identity
            .as_mut()
            .unwrap()
            .identity
            .add_public_key(expired);
        screen.invalidate_creator_review();

        assert!(screen.creator_workspace.prepared.is_none());
        assert!(!screen.creator_workspace.acknowledged);
    }

    #[test]
    fn losing_the_signing_wallet_invalidates_the_review_and_clears_the_wallet() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let mut screen = authorized_review(&context);
        screen.selected_wallet = Some(std::sync::Arc::new(std::sync::RwLock::new(
            crate::model::wallet::test_support::open_wallet(),
        )));
        screen.wallet_open_attempted = true;
        screen.selected_key = None;

        screen.update_selected_wallet();

        assert!(screen.selected_wallet.is_none());
        assert!(!screen.wallet_open_attempted);
        assert!(screen.creator_workspace.prepared.is_none());
        assert!(!screen.creator_workspace.acknowledged);
    }

    #[test]
    fn token_registration_preparation_result_never_approves_a_draft_edited_while_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let mut screen =
            TokensScreen::new(&context, super::super::super::TokensSubscreen::TokenCreator);
        screen.creator_workspace.draft = TokenDraft::example(false);
        let owner = prepared(&context).contract.owner_id();
        screen.selected_identity = Some(crate::context::test_support::bare_user_identity(
            owner,
            context.network,
        ));
        screen.creator_workspace.pending_draft =
            Some((owner, screen.creator_workspace.draft.clone()));
        let request = BackendTaskContext::for_dispatch_on(&BackendTask::None, context.network);
        screen.creator_workspace.pending = Some(request.clone());
        screen.creator_workspace.draft.names[0].singular = "Edited while waiting".into();
        screen.workspace_result(
            &request,
            &BackendTaskSuccessResult::TokenCreationPrepared(Box::new(prepared(&context))),
        );
        assert!(screen.creator_workspace.prepared.is_none());
        assert_eq!(
            screen.creator_workspace.draft.names[0].singular,
            "Edited while waiting"
        );
        assert!(screen.creator_workspace.pending.is_none());
    }
    #[test]
    fn creator_feedback_corrected_draft_and_confirmed_receipt_retire_stale_banners() {
        use crate::ui::components::message_banner::global_banner_texts;
        use crate::ui::task_feedback::{self, Feedback, ResultDelivery};
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (screen, record) = confirmed_but_unsaved(&context);
        let ctx = context.egui_ctx();
        let feedback = Feedback {
            ctx,
            active_network: context.network,
            contexts: &Default::default(),
            delivery: ResultDelivery {
                sender_in_view: true,
                sender_gone: false,
            },
        };
        let request = BackendTaskContext::for_dispatch_on(&BackendTask::None, context.network);
        MessageBanner::set_global(ctx, "Independent notice", MessageType::Warning);
        let invalid = TaskError::InvalidTokenDraft {
            source: Box::new(crate::model::token_creator::DraftError::new(
                Section::Supply,
                "Supply",
                crate::model::token_creator::DraftIssue::Supply,
            )),
        };
        for error in [
            invalid,
            TaskError::TokenCreatorUnconfirmed {
                network: record.network,
                contract_id: record.contract_id,
                source: Box::new(dash_sdk::Error::Generic("response lost".into())),
            },
        ] {
            if !task_feedback::on_error(&feedback, &request, &error) {
                MessageBanner::set_global_with_error(ctx, &error);
            }
        }
        let outcome = screen.creator_workspace.outcome.unwrap();
        task_feedback::on_success(
            &feedback,
            &request,
            &BackendTaskSuccessResult::TokenCreationOutcome(Box::new(outcome)),
        );
        let texts = global_banner_texts(ctx);
        assert!(texts.iter().any(|text| text == "Independent notice"));
        assert!(texts.iter().any(|text| text.contains("token was created")));
        assert_eq!(texts.len(), 2, "{texts:?}");
    }

    #[test]
    fn creator_review_feedback_final_receipt_retires_rejections_and_conflicts() {
        use crate::ui::components::message_banner::global_banner_texts;
        use crate::ui::task_feedback::{self, Feedback, ResultDelivery};
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (screen, record) = confirmed_but_unsaved(&context);
        let feedback = Feedback {
            ctx: context.egui_ctx(),
            active_network: context.network,
            contexts: &Default::default(),
            delivery: ResultDelivery {
                sender_in_view: false,
                sender_gone: true,
            },
        };
        let request = BackendTaskContext::for_dispatch_on(&BackendTask::None, context.network);
        let rejection = TaskError::RegistrationGroupMemberNotFound {
            member_id: record.owner,
            source: Box::new(dash_sdk::Error::Generic("test refusal".into())),
        };
        for error in [
            TaskError::TokenCreatorRejected {
                network: record.network,
                contract_id: record.contract_id,
                owner: record.owner,
                source: std::sync::Arc::new(rejection),
            },
            TaskError::TokenCreatorConflict {
                network: record.network,
                contract_id: record.contract_id,
            },
        ] {
            if !task_feedback::on_error(&feedback, &request, &error) {
                MessageBanner::set_global_with_error(feedback.ctx, &error);
            }
        }
        let outcome = screen.creator_workspace.outcome.unwrap();
        task_feedback::on_success(
            &feedback,
            &request,
            &BackendTaskSuccessResult::TokenCreationOutcome(Box::new(outcome)),
        );
        let texts = global_banner_texts(feedback.ctx);
        assert!(
            texts.iter().all(|text| text.contains("token was created")),
            "{texts:?}"
        );
    }

    #[test]
    fn creator_review_feedback_hidden_draft_remains_actionable_until_its_issuer_prepares_again() {
        use crate::ui::components::message_banner::global_banner_texts;
        use crate::ui::task_feedback::{self, Feedback, ResultDelivery};
        let dir = tempfile::tempdir().unwrap();
        let app = crate::context::test_support::test_app_context(dir.path());
        let prepared = prepared(&app);
        let owner = prepared.contract.owner_id();
        let other = dash_sdk::platform::Identifier::from([9; 32]);
        let error = TaskError::InvalidTokenDraft {
            source: Box::new(crate::model::token_creator::DraftError::new(
                Section::Supply,
                "Supply",
                crate::model::token_creator::DraftIssue::Supply,
            )),
        };
        let feedback = Feedback {
            ctx: app.egui_ctx(),
            active_network: app.network,
            contexts: &Default::default(),
            delivery: ResultDelivery {
                sender_in_view: false,
                sender_gone: true,
            },
        };
        for issuer in [owner, other] {
            let task = BackendTask::TokenTask(Box::new(TokenTask::PrepareTokenCreation {
                draft: Box::new(TokenDraft::example(false)),
                owner: issuer,
                signing_key: Box::new(prepared.key.clone()),
            }));
            let request = BackendTaskContext::for_dispatch_on(&task, app.network);
            if !task_feedback::on_error(&feedback, &request, &error) {
                MessageBanner::set_global_with_error(feedback.ctx, &error);
            }
        }
        let texts = global_banner_texts(feedback.ctx);
        assert!(texts.iter().any(|text| text.contains(&format!("{owner}"))));
        task_feedback::on_success(
            &feedback,
            &BackendTaskContext::Other,
            &BackendTaskSuccessResult::TokenCreationPrepared(Box::new(prepared)),
        );
        let texts = global_banner_texts(feedback.ctx);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains(&format!("{other}")));
    }

    #[test]
    fn registration_feedback_owner_change_corrects_duplicate_schedule_without_editing_draft() {
        use crate::model::token_creator::{
            DraftIssue, Recipient, ScheduleDraft, amount::TokenAmountInput,
        };
        use crate::ui::ScreenLike;
        use egui_kittest::kittest::Queryable;
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let mut screen = authorized_review(&context);
        let issuer = screen.selected_identity.clone().unwrap();
        let owner = issuer.identity.id();
        screen.identities.insert(owner, issuer);
        let new_owner = dash_sdk::platform::Identifier::from([94; 32]);
        let draft = &mut screen.creator_workspace.draft;
        *draft = TokenDraft::example(false);
        draft.scheduled_enabled = true;
        for (i, recipient) in [
            Recipient::Owner,
            Recipient::Identity(owner.to_string(Encoding::Base58)),
        ]
        .into_iter()
        .enumerate()
        {
            draft.scheduled.push(ScheduleDraft {
                id: i as u64,
                timestamp: Some(4_000_000_000_000),
                recipient,
                amount: TokenAmountInput::tokens("1"),
            });
        }
        draft.reconcile_policy();
        let checked = draft.clone();
        let source = checked
            .parse(owner, context.network, context.platform_version(), 0)
            .unwrap_err();
        assert!(matches!(source.issue, DraftIssue::DuplicateSchedule));
        checked
            .parse(new_owner, context.network, context.platform_version(), 0)
            .unwrap();
        let message = format!("{}: {source}", source.field);
        let (mut harness, _) = render_review(screen);
        harness.get_by_label("Check settings").click();
        harness.run_steps(2);
        let request = harness.state().creator_workspace.pending.clone().unwrap();
        harness.state_mut().display_backend_task_error(
            &request,
            &TaskError::InvalidTokenDraft {
                source: Box::new(source),
            },
        );
        let mut harness = crate::test_support::harness_builder_with_app_fonts()
            .with_size(egui::vec2(1250.0, 1700.0))
            .build_ui_state(
                |ui, screen: &mut TokensScreen| {
                    screen.render_token_workspace(&ui.ctx().clone(), ui);
                },
                harness.into_state(),
            );
        harness.run();
        harness.get_by_label(&message);
        harness.state_mut().selected_identity = Some(
            crate::context::test_support::bare_user_identity(new_owner, context.network),
        );
        harness.run_steps(2);
        assert_eq!(harness.state().creator_workspace.draft, checked);
        assert!(harness.query_by_label(&message).is_none());
    }

    #[test]
    fn creator_review_feedback_submit_validation_tracks_the_submitted_draft() {
        use crate::model::token_creator::{
            Recipient, ScheduleDraft,
            amount::TokenAmountInput,
            contract::{canonical_contract, validate_submission_time},
        };
        use crate::ui::ScreenLike;
        use egui_kittest::kittest::Queryable;
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let mut screen = authorized_review(&context);
        let mut prepared = screen.creator_workspace.prepared.take().unwrap();
        let owner = prepared.contract.owner_id();
        let issuer = screen.selected_identity.clone().unwrap();
        screen.identities.insert(owner, issuer);
        let draft = &mut screen.creator_workspace.draft;
        *draft = TokenDraft::example(false);
        draft.scheduled_enabled = true;
        draft.scheduled.push(ScheduleDraft {
            id: 1,
            timestamp: Some(1000),
            recipient: Recipient::Owner,
            amount: TokenAmountInput::tokens("1"),
        });
        draft.reconcile_policy();
        let version = context.platform_version();
        prepared.contract = canonical_contract(
            owner,
            3,
            draft.parse(owner, context.network, version, 0).unwrap(),
            version,
        )
        .unwrap();
        prepared.protocol_version = version.protocol_version;
        screen.creator_workspace.recovery_loaded = true;
        let (mut harness, actions) = render_review(screen);
        harness.get_by_label("Check settings").click();
        harness.run_steps(2);
        let request = harness.state().creator_workspace.pending.clone().unwrap();
        harness.state_mut().display_backend_task_result(
            &request,
            BackendTaskSuccessResult::TokenCreationPrepared(Box::new(prepared)),
        );
        harness.run_steps(2);
        harness
            .get_by_label(
                "I reviewed the amounts, recipients, permissions and irreversible settings.",
            )
            .click();
        harness.run_steps(2);
        assert!(harness.state().creator_workspace.acknowledged);
        harness.get_by_label("Create token and pay fees").click();
        harness.run_steps(2);
        let actions = actions.borrow();
        let Some(AppAction::BackendTaskWithContext {
            task: BackendTask::TokenTask(task),
            context: submitted,
        }) = actions.last()
        else {
            panic!("expected a submission")
        };
        let TokenTask::SubmitTokenCreation { prepared } = task.as_ref() else {
            panic!("expected immutable submission")
        };
        let source = validate_submission_time(&prepared.contract, 1000).unwrap_err();
        let message = format!("{}: {source}", source.field);
        harness.state_mut().display_backend_task_error(
            submitted,
            &TaskError::InvalidTokenDraft {
                source: Box::new(source),
            },
        );
        let mut harness = crate::test_support::harness_builder_with_app_fonts()
            .with_size(egui::vec2(1250.0, 1700.0))
            .build_ui_state(
                |ui, screen: &mut TokensScreen| {
                    screen.render_token_workspace(&ui.ctx().clone(), ui);
                },
                harness.into_state(),
            );
        harness.run();
        harness.get_by_label(&message);
        harness.get_by_label("Go to Distribution").click();
        harness.run_steps(2);
        harness
            .get_by_label("Enable scheduled distributions")
            .click();
        harness.run_steps(2);
        assert!(!harness.state().creator_workspace.draft.scheduled_enabled);
        assert!(harness.query_by_label(&message).is_none());
    }

    #[test]
    fn checkpoint_p4_invalid_draft_keeps_the_field_and_safe_correction() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let mut screen =
            TokensScreen::new(&context, super::super::super::TokensSubscreen::TokenCreator);
        let request = BackendTaskContext::for_dispatch_on(&BackendTask::None, context.network);
        screen.creator_workspace.pending = Some(request.clone());
        let mut draft = TokenDraft::example(false);
        draft.initial.text = "100".into();
        draft.maximum.text = "10".into();
        let source = draft
            .parse(
                dash_sdk::platform::Identifier::from([8; 32]),
                context.network,
                PlatformVersion::latest(),
                0,
            )
            .unwrap_err();
        let expected = format!("{}: {source}", source.field);
        screen.workspace_error(
            &request,
            &TaskError::InvalidTokenDraft {
                source: Box::new(source),
            },
        );
        assert_eq!(
            screen.creator_workspace.notice.as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(
            screen.creator_workspace.error_section,
            Some(Section::Supply)
        );
    }
    #[test]
    fn token_registration_unrelated_error_does_not_finish_the_current_request() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let mut screen =
            TokensScreen::new(&context, super::super::super::TokensSubscreen::TokenCreator);
        let request = BackendTaskContext::for_dispatch_on(&BackendTask::None, context.network);
        let other = BackendTaskContext::for_dispatch_on(&BackendTask::None, context.network);
        screen.creator_workspace.pending = Some(request.clone());
        screen.workspace_error(&other, &TaskError::TokenCreatorChanged);
        assert_eq!(screen.creator_workspace.pending, Some(request.clone()));
        screen.workspace_error(&request, &TaskError::TokenCreatorChanged);
        assert!(screen.creator_workspace.pending.is_none());
    }

    /// A creation Platform confirmed, with the receipt journal still at
    /// `Submitted` because saving it failed.
    fn confirmed_but_unsaved(
        context: &std::sync::Arc<crate::context::AppContext>,
    ) -> (
        TokensScreen,
        crate::model::token_creator::registration::RegistrationRecord,
    ) {
        use crate::model::token_creator::registration::{RegistrationOutcome, RegistrationRecord};
        use dash_sdk::dpp::serialization::PlatformSerializableWithPlatformVersion;
        let version = PlatformVersion::latest();
        let contract = prepared(context).contract;
        let mut record = RegistrationRecord {
            attempt_id: [5; 32],
            network: context.network,
            owner: contract.owner_id(),
            contract_id: contract.id(),
            token_id: contract.token_id(0).unwrap(),
            nonce: 3,
            key_id: 0,
            protocol_version: version.protocol_version,
            contract_bytes: contract
                .serialize_to_bytes_with_platform_version(version)
                .unwrap(),
            alias: "Fixture".into(),
            status: RegistrationStatus::Submitted,
        };
        context
            .token_registration_journal()
            .unwrap()
            .claim(&record)
            .unwrap();
        record.status = RegistrationStatus::Confirmed;
        let mut screen =
            TokensScreen::new(context, super::super::super::TokensSubscreen::TokenCreator);
        screen.creator_workspace.recovery = Some(record.clone());
        screen.creator_workspace.recovery_loaded = true;
        screen.creator_workspace.outcome = Some(RegistrationOutcome {
            record: record.clone(),
            local_cache_saved: false,
            journal_saved: false,
        });
        (screen, record)
    }

    #[test]
    fn reported_existing_contract_offers_to_check_whether_it_was_accepted() {
        use egui_kittest::kittest::Queryable;
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (mut screen, mut record) = confirmed_but_unsaved(&context);
        record.status = RegistrationStatus::ReportedExistingContract;
        screen.creator_workspace.recovery = Some(record);
        screen.creator_workspace.outcome = None;
        let (harness, _) = render_review(screen);
        harness.get_by_label("Contract already exists");
        harness.get_by_label("Check status · no payment");
    }

    fn render_review(
        screen: TokensScreen,
    ) -> (
        egui_kittest::Harness<'static, TokensScreen>,
        std::rc::Rc<std::cell::RefCell<Vec<AppAction>>>,
    ) {
        let actions = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = actions.clone();
        let mut harness = crate::test_support::harness_builder_with_app_fonts()
            .with_size(egui::vec2(1000.0, 3200.0))
            .build_ui_state(
                move |ui, screen: &mut TokensScreen| {
                    let action = screen.render_workspace_review(ui);
                    if !matches!(action, AppAction::None) {
                        seen.borrow_mut().push(action);
                    }
                },
                screen,
            );
        harness.run();
        (harness, actions)
    }

    #[test]
    fn review_regression_unsaved_confirmation_cannot_be_dismissed() {
        use egui_kittest::kittest::{NodeT, Queryable};
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (screen, record) = confirmed_but_unsaved(&context);
        let (mut harness, _) = render_review(screen);
        assert!(
            harness
                .get_by_label("Create another token")
                .accesskit_node()
                .is_disabled()
        );
        assert!(
            !harness
                .get_by_label("Restore local receipt · no payment")
                .accesskit_node()
                .is_disabled()
        );
        assert_eq!(
            harness.state().creator_workspace.recovery.as_ref(),
            Some(&record)
        );
        harness
            .state_mut()
            .creator_workspace
            .outcome
            .as_mut()
            .unwrap()
            .journal_saved = true;
        harness.run_steps(2);
        assert!(
            harness
                .get_by_label("Create another token")
                .accesskit_node()
                .is_disabled()
        );
        harness
            .state_mut()
            .creator_workspace
            .outcome
            .as_mut()
            .unwrap()
            .local_cache_saved = true;
        harness.run_steps(2);
        assert!(
            !harness
                .get_by_label("Create another token")
                .accesskit_node()
                .is_disabled()
        );
        harness.get_by_label("Create another token").click();
        harness.run_steps(2);
        assert!(harness.state().creator_workspace.recovery.is_none());
    }

    #[test]
    fn open_contract_then_return_to_creator_preserves_receipt() {
        use crate::ui::ScreenLike;
        use egui_kittest::kittest::Queryable;
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (screen, record) = confirmed_but_unsaved(&context);
        let (mut harness, actions) = render_review(screen);
        harness.get_by_label("Open contract").click();
        harness.run_steps(2);
        let Some(AppAction::AddScreen(crate::ui::Screen::TokensScreen(mut details))) =
            actions.borrow_mut().pop()
        else {
            panic!("Opening the contract should push its details screen.");
        };
        assert_eq!(details.selected_contract_id, Some(record.contract_id));
        assert!(details.contract_details_loading);
        details.contract_details_loading = false;
        let contract_id = record.contract_id;
        let mut details_harness = crate::test_support::harness_builder_with_app_fonts()
            .build_ui_state(
                move |ui, (screen, action): &mut (Box<TokensScreen>, AppAction)| {
                    let result = screen.render_contract_details(ui, &contract_id);
                    if !matches!(result, AppAction::None) {
                        *action = result;
                    }
                },
                (details, AppAction::None),
            );
        details_harness.run();
        details_harness
            .get_by_label("Back to Token Creator")
            .click();
        details_harness.run_steps(2);
        assert!(matches!(details_harness.state().1, AppAction::PopScreen));
        harness.state_mut().reset_to_root_view();
        harness.state_mut().refresh_on_arrival();
        assert!(matches!(
            harness.state().tokens_subscreen,
            super::super::super::TokensSubscreen::TokenCreator
        ));
        harness.run_steps(2);
        assert!(harness.query_by_label("Token created").is_some());
        assert!(
            harness
                .query_by_label("Restore local receipt · no payment")
                .is_some()
        );
        assert!(harness.query_by_label("Create another token").is_some());
        assert_eq!(
            harness.state().creator_workspace.recovery.as_ref(),
            Some(&record)
        );
    }

    #[test]
    fn confirmed_receipt_after_restart_requires_restore() {
        use egui_kittest::kittest::{NodeT, Queryable};
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (mut screen, _) = confirmed_but_unsaved(&context);
        screen.creator_workspace.outcome = None;
        let (harness, _) = render_review(screen);
        assert!(
            harness
                .get_by_label("Create another token")
                .accesskit_node()
                .is_disabled()
        );
        assert!(
            !harness
                .get_by_label("Restore local receipt · no payment")
                .accesskit_node()
                .is_disabled()
        );
    }

    /// A failed retry must not hide a creation Platform already confirmed.
    #[test]
    fn a_failed_receipt_retry_keeps_the_confirmed_token_shown() {
        use egui_kittest::kittest::Queryable;
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (mut screen, record) = confirmed_but_unsaved(&context);
        let request = BackendTaskContext::for_dispatch_on(&BackendTask::None, context.network);
        screen.creator_workspace.pending = Some(request.clone());
        screen.workspace_error(&request, &TaskError::TokenCreatorChanged);
        let (harness, _) = render_review(screen);
        assert!(harness.query_by_label("Token created").is_some());
        assert!(
            harness
                .query_by_label_contains(&record.token_id.to_string(Encoding::Base58))
                .is_some()
        );
    }

    /// The retry of a confirmed creation's local save sends the proven record,
    /// so it never needs the network.
    #[test]
    fn restoring_a_confirmed_receipt_sends_the_proven_record() {
        use egui_kittest::kittest::Queryable;
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (screen, record) = confirmed_but_unsaved(&context);
        let (mut harness, actions) = render_review(screen);
        harness
            .get_by_label("Restore local receipt · no payment")
            .click();
        harness.run_steps(2);
        let sent = actions.borrow();
        let tasks: Vec<&BackendTask> =
            sent.iter()
                .filter_map(|action| match action {
                    AppAction::BackendTask(task)
                    | AppAction::BackendTaskWithContext { task, .. } => Some(task),
                    _ => None,
                })
                .collect();
        assert!(
            matches!(tasks.as_slice(), [BackendTask::TokenTask(task)]
                if matches!(task.as_ref(), TokenTask::SaveConfirmedTokenCreation { record: sent }
                    if **sent == record)),
            "{tasks:?}"
        );
    }

    /// Fails a submission as AppState does and renders the workspace with its notice.
    fn failed_submission(
        via_status_check: bool,
        error: impl FnOnce(
            &crate::model::token_creator::registration::PreparedRegistration,
        ) -> TaskError,
    ) -> (
        egui_kittest::Harness<'static, TokensScreen>,
        String,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let mut screen = authorized_review(&context);
        let prepared = screen.creator_workspace.prepared.take().unwrap();
        let issuer = screen.selected_identity.clone().unwrap();
        screen
            .identities
            .insert(prepared.contract.owner_id(), issuer);
        screen.creator_workspace.draft = TokenDraft::example(false);
        screen.creator_workspace.pending_draft = Some((
            prepared.contract.owner_id(),
            screen.creator_workspace.draft.clone(),
        ));
        let error = error(&prepared);
        let task = BackendTask::TokenTask(Box::new(if via_status_check {
            TokenTask::CheckTokenCreation
        } else {
            TokenTask::SubmitTokenCreation {
                prepared: Box::new(prepared),
            }
        }));
        let request = BackendTaskContext::for_dispatch_on(&task, context.network);
        screen.creator_workspace.pending = Some(request.clone());
        let mut harness = crate::test_support::harness_builder_with_app_fonts()
            .with_size(egui::vec2(1250.0, 1700.0))
            .build_ui_state(
                |ui, screen: &mut TokensScreen| {
                    screen.render_token_workspace(&ui.ctx().clone(), ui);
                },
                screen,
            );
        MessageBanner::set_global(&harness.ctx, "Independent notice", MessageType::Warning);
        deliver(&mut harness, &request, &error);
        (harness, error.to_string(), dir)
    }

    /// Delivers a creator failure as AppState does: domain feedback, banner, screen.
    fn deliver(
        harness: &mut egui_kittest::Harness<'static, TokensScreen>,
        request: &BackendTaskContext,
        error: &TaskError,
    ) {
        use crate::ui::ScreenLike;
        use crate::ui::task_feedback::{self, Feedback, ResultDelivery};
        let ctx = harness.ctx.clone();
        let feedback = Feedback {
            ctx: &ctx,
            active_network: harness.state().app_context.network,
            contexts: &Default::default(),
            delivery: ResultDelivery {
                sender_in_view: true,
                sender_gone: false,
            },
        };
        if !task_feedback::on_error(&feedback, request, error) {
            MessageBanner::set_global_with_error(&ctx, error);
        }
        harness
            .state_mut()
            .display_backend_task_error(request, error);
        harness.run();
    }

    /// Fails one Check status press.
    fn fail_status_check(
        harness: &mut egui_kittest::Harness<'static, TokensScreen>,
        error: &TaskError,
    ) {
        let task = BackendTask::TokenTask(Box::new(TokenTask::CheckTokenCreation));
        let request =
            BackendTaskContext::for_dispatch_on(&task, harness.state().app_context.network);
        harness.state_mut().creator_workspace.pending = Some(request.clone());
        deliver(harness, &request, error);
    }

    /// A status check that fails before the refusal arrives does not unbind the
    /// submitted draft, so the later refusal still retires after a draft change.
    #[test]
    fn a_rejection_after_a_failed_status_check_is_retired_after_a_draft_change() {
        use crate::ui::components::message_banner::global_banner_texts;
        use egui_kittest::kittest::Queryable;
        let (mut harness, _, _dir) = failed_submission(false, |_| TaskError::TokenCreatorBusy);
        fail_status_check(&mut harness, &TaskError::TokenCreatorChanged);
        let state = harness.state();
        let rejection = TaskError::TokenCreatorRejected {
            network: state.app_context.network,
            owner: state.selected_identity.as_ref().unwrap().identity.id(),
            contract_id: dash_sdk::platform::Identifier::from([6; 32]),
            source: std::sync::Arc::new(TaskError::TokenCreatorChanged),
        };
        let hint = rejection.to_string();
        fail_status_check(&mut harness, &rejection);
        harness.get_by_label(&hint);
        harness.state_mut().creator_workspace.draft.names[0].singular = "Edited".into();
        harness.run_steps(2);
        assert!(harness.query_by_label(&hint).is_none());
        assert_eq!(
            global_banner_texts(&harness.ctx),
            vec!["Independent notice".to_string()]
        );
    }

    fn rejected(
        prepared: &crate::model::token_creator::registration::PreparedRegistration,
    ) -> TaskError {
        TaskError::TokenCreatorRejected {
            network: prepared.network,
            owner: prepared.contract.owner_id(),
            contract_id: prepared.contract.id(),
            source: std::sync::Arc::new(TaskError::RegistrationGroupMemberNotFound {
                member_id: dash_sdk::platform::Identifier::from([4; 32]),
                source: Box::new(dash_sdk::Error::Generic("test refusal".into())),
            }),
        }
    }

    fn assert_hint_retired_after(change: impl FnOnce(&mut TokensScreen)) {
        assert_hint_retired(false, change);
    }

    fn assert_hint_retired(via_status_check: bool, change: impl FnOnce(&mut TokensScreen)) {
        use crate::ui::components::message_banner::global_banner_texts;
        use egui_kittest::kittest::Queryable;
        let (mut harness, hint, _dir) = failed_submission(via_status_check, rejected);
        harness.get_by_label(&hint);
        assert!(global_banner_texts(&harness.ctx).contains(&hint));
        change(harness.state_mut());
        harness.run_steps(2);
        assert!(harness.query_by_label(&hint).is_none());
        let texts = global_banner_texts(&harness.ctx);
        assert_eq!(texts, vec!["Independent notice".to_string()]);
    }

    /// A refusal that a status check delivers, after the submission's save failed,
    /// still belongs to the submitted draft.
    #[test]
    fn a_rejection_from_a_status_check_is_retired_after_a_draft_change() {
        assert_hint_retired(true, |screen| {
            screen.creator_workspace.draft.names[0].singular = "Edited".into();
        });
    }

    #[test]
    fn a_changed_draft_retires_the_previous_submissions_hints() {
        assert_hint_retired_after(|screen| {
            screen.creator_workspace.draft.names[0].singular = "Edited".into();
        });
    }

    #[test]
    fn a_changed_issuer_retires_the_previous_submissions_hints() {
        assert_hint_retired_after(|screen| {
            let network = screen.app_context.network;
            screen.selected_identity = Some(crate::context::test_support::bare_user_identity(
                dash_sdk::platform::Identifier::from([94; 32]),
                network,
            ));
        });
    }

    /// An unresolved payment stays reported whatever the draft becomes.
    #[test]
    fn a_changed_draft_keeps_an_unresolved_payment_warning() {
        use crate::ui::components::message_banner::global_banner_texts;
        use egui_kittest::kittest::Queryable;
        let (mut harness, warning, _dir) =
            failed_submission(false, |prepared| TaskError::TokenCreatorUnconfirmed {
                network: prepared.network,
                contract_id: prepared.contract.id(),
                source: Box::new(dash_sdk::Error::Generic("response lost".into())),
            });
        harness.state_mut().creator_workspace.draft.names[0].singular = "Edited".into();
        harness.run_steps(2);
        harness.get_by_label(&warning);
        assert!(global_banner_texts(&harness.ctx).contains(&warning));
    }
}
