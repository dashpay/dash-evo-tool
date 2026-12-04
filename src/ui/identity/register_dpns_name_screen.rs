//! Get a username for one identity: choose a name, consent to a community vote
//! when needed, confirm the payment, and see the result.

use crate::app::AppAction;
use crate::backend_task::error::TaskError;
use crate::backend_task::identity::{IdentityTask, RegisterDpnsNameInput};
use crate::backend_task::{BackendTask, BackendTaskContext, BackendTaskSuccessResult, FeeResult};
use crate::context::AppContext;
use crate::context::connection_status::OverallConnectionState;
use crate::model::dpns::{
    DpnsNameValidationResult, DpnsRegistrationOutcome, contest_durations, suggest_uncontested,
    validate_dpns_name,
};
use crate::model::dpns_usernames::{
    UsernameAvailability, dpns_security_levels, dpns_signing_requirement,
    missing_registration_wallets, registration_key_status,
};
use crate::model::fee_estimation::{
    contest_fee_credits, format_credits_as_dash, username_name_admission_reserve_credits,
};
use crate::model::identity_key_usability::SigningScope;
use crate::model::qualified_identity::QualifiedIdentity;
use crate::model::user_role::UserRole;
use crate::model::wallet::Wallet;
use crate::ui::components::component_trait::Component;
use crate::ui::components::confirmation_dialog::{ConfirmationDialog, ConfirmationStatus};
use crate::ui::components::left_panel::add_left_panel;
use crate::ui::components::styled::island_central_panel;
use crate::ui::components::top_panel::add_top_panel;
use crate::ui::components::wallet_unlock_popup::{
    WalletUnlockPopup, try_open_wallet_no_password, wallet_needs_unlock,
};
use crate::ui::components::{
    MessageBanner, OptionOverlayExt, OverlayConfig, OverlayHandle, ResultBannerExt,
};
use crate::ui::helpers::{TransactionType, add_key_chooser_with_security_levels};
use crate::ui::identity::username_copy::{
    self, AvailabilityRow, Tone, USERNAME_RULES, availability_line, offers_suggestions,
};
use crate::ui::identity::usernames_card::{KeyHint, key_hint_links};
use crate::ui::state::PendingRequest;
use crate::ui::theme::{ComponentStyles, DashColors, ResponseExt};
use crate::ui::{MessageType, RootScreenType, ScreenLike, ScreenType};
use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::platform::IdentityPublicKey;
use eframe::egui::{Context, Frame, Margin};
use egui::{RichText, Ui};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use super::{get_selected_wallet, wallet_for_signing_key};

/// Wait after the last keystroke before asking the network about a name.
const AVAILABILITY_DEBOUNCE: Duration = Duration::from_millis(400);

/// Where the user navigated from to reach this screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RegisterDpnsNameSource {
    /// The Identities hub, the only place that opens this screen.
    #[default]
    Identities,
}

/// Where the user is in the flow.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Choose,
    Confirm,
    Submitting,
    Done(DpnsRegistrationOutcome),
}

/// Live availability state of the typed label.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Availability {
    /// Nothing typed, or the format is invalid.
    Idle,
    /// Waiting for typing to settle.
    Debouncing { label: String, since: Instant },
    /// A check is in flight or answered.
    Row { label: String, row: AvailabilityRow },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RegistrationReview {
    label: String,
    identity_id: dash_sdk::platform::Identifier,
    network: dash_sdk::dpp::dashcore::Network,
    needs_vote: bool,
    registration_fee: u64,
    contest_fee: u64,
    /// Budget the balance must cover while the network checks the name.
    admission_reserve: u64,
}

impl RegistrationReview {
    /// What the registration charges.
    fn total(&self) -> u64 {
        self.registration_fee.saturating_add(self.contest_fee)
    }

    /// The balance the identity needs before the registration can start.
    fn required_balance(&self) -> u64 {
        self.total().saturating_add(self.admission_reserve)
    }
}

pub struct RegisterDpnsNameScreen {
    pub app_context: Arc<AppContext>,
    /// The identity the username is for, taken from the app's selected identity.
    pub selected_qualified_identity: Option<QualifiedIdentity>,
    name_input: String,
    availability: Availability,
    step: Step,
    consent_dialog: Option<ConfirmationDialog>,
    review: Option<RegistrationReview>,
    /// Signing key chosen under Advanced; `None` lets the backend pick the default.
    selected_key: Option<IdentityPublicKey>,
    selected_wallet: Option<Arc<RwLock<Wallet>>>,
    wallet_unlock_popup: WalletUnlockPopup,
    wallet_open_attempted: bool,
    completed_fee_result: Option<FeeResult>,
    /// Source of navigation to this screen
    pub source: RegisterDpnsNameSource,
    /// Full-window block while the registration runs; torn down on every terminal result.
    op_overlay: Option<OverlayHandle>,
    registration_context: PendingRequest,
    registration_error_handled: bool,
    /// Label of the availability check in flight. One check runs at a time, so a
    /// failure always belongs to this label.
    check_in_flight: Option<String>,
    /// The community vote fee the last answered check quoted, by label.
    contest_fund_quote: Option<(String, u64)>,
}

impl RegisterDpnsNameScreen {
    pub fn new(app_context: &Arc<AppContext>, source: RegisterDpnsNameSource) -> Self {
        let mut screen = Self {
            app_context: app_context.clone(),
            selected_qualified_identity: None,
            name_input: String::new(),
            availability: Availability::Idle,
            step: Step::Choose,
            consent_dialog: None,
            review: None,
            selected_key: None,
            selected_wallet: None,
            wallet_unlock_popup: WalletUnlockPopup::new(),
            wallet_open_attempted: false,
            completed_fee_result: None,
            source,
            op_overlay: None,
            registration_context: PendingRequest::default(),
            registration_error_handled: false,
            check_in_flight: None,
            contest_fund_quote: None,
        };
        screen.reload_identity();
        screen
    }

    /// Get the username for `identity_id` instead of the app's selected identity.
    pub fn select_identity(&mut self, identity_id: dash_sdk::platform::Identifier) {
        self.load_identity(Some(identity_id));
    }

    /// Re-read the identity so balance and keys stay current (e.g. after a top-up).
    fn reload_identity(&mut self) {
        let wanted = self
            .selected_qualified_identity
            .as_ref()
            .map(|qi| qi.identity.id())
            .or_else(|| self.app_context.selected_identity_id());
        self.load_identity(wanted);
    }

    fn load_identity(&mut self, wanted: Option<dash_sdk::platform::Identifier>) {
        let identities = self
            .app_context
            .load_local_user_identities()
            .unwrap_or_default();
        let current = self
            .selected_qualified_identity
            .as_ref()
            .map(|qi| qi.identity.id());
        let identity = wanted
            .and_then(|id| identities.iter().find(|qi| qi.identity.id() == id).cloned())
            .or_else(|| identities.first().cloned());
        let changed = identity.as_ref().map(|qi| qi.identity.id()) != current;
        if changed {
            self.on_label_changed();
            self.selected_key = None;
        }
        self.selected_qualified_identity = identity;
        if changed {
            self.select_wallet();
        }
    }

    /// Pick the wallet the registration's signing key comes from, to offer
    /// its unlock.
    fn select_wallet(&mut self) {
        self.selected_wallet = self.selected_qualified_identity.as_ref().and_then(|qi| {
            registration_wallet(qi, self.selected_key.as_ref(), &self.app_context)
                .or_show_error(self.app_context.egui_ctx())
                .unwrap_or(None)
        });
        self.wallet_open_attempted = false;
    }

    /// Read the identity again once a wallet its registration key comes from
    /// is on this device, so the refusal lifts without reopening this page.
    /// Decided from the loaded wallet list, which costs no storage read; a key
    /// added through this page's links arrives with `refresh` instead.
    fn reload_when_registration_wallet_arrives(&mut self) {
        let Some(identity) = &self.selected_qualified_identity else {
            return;
        };
        let required = dpns_signing_requirement(&self.app_context.dpns_contract());
        let wallets = self.app_context.wallet_context();
        let arrived = missing_registration_wallets(identity, required)
            .any(|seed_hash| wallets.contains_hd(seed_hash));
        if arrived {
            self.reload_identity();
            self.select_wallet();
        }
    }

    fn identity_label(&self) -> String {
        self.selected_qualified_identity
            .as_ref()
            .map(|qi| self.app_context.identity_display_label(qi))
            .unwrap_or_default()
    }

    fn label(&self) -> &str {
        self.name_input.trim()
    }

    /// The answered availability for the label currently typed, if any.
    fn current_availability(&self) -> Option<UsernameAvailability> {
        match &self.availability {
            Availability::Row {
                label,
                row: AvailabilityRow::Known(availability),
            } if label == self.label() => Some(*availability),
            _ => None,
        }
    }

    fn registration_fee(&self, needs_vote: bool) -> u64 {
        self.app_context
            .fee_estimator()
            .estimate_username_registration(self.label().chars().count(), needs_vote)
    }

    /// The community vote fee quoted for the label currently typed, once its
    /// check has answered. It grows with the requests already in the vote.
    fn contest_fee(&self) -> Option<u64> {
        self.contest_fund_quote
            .as_ref()
            .filter(|(label, _)| label == self.label())
            .map(|(_, contest_fund)| *contest_fund)
    }

    fn admission_reserve(&self, needs_vote: bool) -> u64 {
        self.app_context
            .dpns_contract()
            .document_type_for_name("domain")
            .map(|domain| {
                username_name_admission_reserve_credits(
                    domain,
                    self.label(),
                    needs_vote,
                    self.app_context.sdk_platform_version(),
                )
            })
            .unwrap_or(0)
    }

    /// Restart the debounce after the typed label changed.
    fn on_label_changed(&mut self) {
        self.review = None;
        self.consent_dialog = None;
        self.step = Step::Choose;
        let label = self.label().to_owned();
        self.availability = if validate_dpns_name(&label) == DpnsNameValidationResult::Valid {
            Availability::Debouncing {
                label,
                since: Instant::now(),
            }
        } else {
            Availability::Idle
        };
    }

    /// Dispatch the availability check once typing has settled.
    fn poll_debounce(&mut self, ctx: &Context) -> AppAction {
        let Availability::Debouncing { label, since } = &self.availability else {
            return AppAction::None;
        };
        let remaining = AVAILABILITY_DEBOUNCE.saturating_sub(since.elapsed());
        if !remaining.is_zero() || self.check_in_flight.is_some() {
            ctx.request_repaint_after(remaining.max(AVAILABILITY_DEBOUNCE / 4));
            return AppAction::None;
        }
        let label = label.clone();
        self.check_availability(label)
    }

    fn check_availability(&mut self, label: String) -> AppAction {
        let Some(identity_id) = self
            .selected_qualified_identity
            .as_ref()
            .map(|identity| identity.identity.id())
        else {
            return AppAction::None;
        };
        self.availability = Availability::Row {
            label: label.clone(),
            row: AvailabilityRow::Checking,
        };
        self.check_in_flight = Some(label.clone());
        AppAction::BackendTask(BackendTask::IdentityTask(
            IdentityTask::CheckUsernameAvailability { identity_id, label },
        ))
    }

    fn payment_review(&self) -> Option<RegistrationReview> {
        let availability = self.current_availability()?;
        if !availability.allows_registration() {
            return None;
        }
        Some(RegistrationReview {
            label: self.label().to_owned(),
            identity_id: self.selected_qualified_identity.as_ref()?.identity.id(),
            network: self.app_context.network,
            needs_vote: availability.needs_vote(),
            registration_fee: self.registration_fee(availability.needs_vote()),
            contest_fee: if availability.needs_vote() {
                self.contest_fee()?
            } else {
                0
            },
            admission_reserve: self.admission_reserve(availability.needs_vote()),
        })
    }

    fn review_is_current(&self) -> bool {
        self.review.is_some() && self.review == self.payment_review()
    }

    fn continue_clicked(&mut self) {
        let Some(review) = self.payment_review() else {
            return;
        };
        let needs_vote = review.needs_vote;
        let contest_fee = review.contest_fee;
        self.review = Some(review);
        if !needs_vote {
            self.step = Step::Confirm;
            return;
        }
        let durations = contest_durations(
            self.app_context.network,
            self.app_context.sdk_platform_version(),
        );
        let lines = username_copy::consent_lines(
            self.label(),
            durations.total,
            durations.join,
            contest_fee,
        );
        self.consent_dialog = Some(
            ConfirmationDialog::new(
                username_copy::consent_title(self.label()),
                lines.join("\n\n"),
            )
            .confirm_text(Some("I understand, continue"))
            .cancel_text(Some("Choose another name")),
        );
    }

    /// Dispatch the registration and raise the blocking overlay.
    fn begin_registration(&mut self, ctx: &Context) -> AppAction {
        if self.step != Step::Confirm {
            return AppAction::None;
        }
        if !self.review_is_current() {
            self.on_label_changed();
            return AppAction::None;
        }
        let Some(review) = &self.review else {
            return AppAction::None;
        };
        let Some(identity) = self.selected_qualified_identity.as_ref() else {
            return AppAction::None;
        };
        let task = IdentityTask::RegisterDpnsName(RegisterDpnsNameInput {
            qualified_identity: identity.clone(),
            name_input: review.label.clone(),
            approved_contest_fee: review.contest_fee,
            signing_key_id: self.selected_key.as_ref().map(|key| key.id()),
        });
        self.step = Step::Submitting;
        self.raise_progress_overlay(ctx);
        let task = BackendTask::IdentityTask(task);
        self.registration_context
            .dispatch_on(task, self.app_context.network())
    }

    fn raise_progress_overlay(&mut self, ctx: &Context) {
        let description = format!(
            "Registering @{name}. Keep Dash Evo Tool open until this finishes.",
            name = self.label()
        );
        self.op_overlay
            .raise(ctx, description, OverlayConfig::default());
    }

    /// Test seam: run the exact production overlay-raise the Pay button uses.
    #[doc(hidden)]
    pub fn raise_progress_overlay_for_test(&mut self, ctx: &Context) {
        self.raise_progress_overlay(ctx);
    }

    /// Test seam: press Pay, dispatching the registration and raising the overlay.
    #[doc(hidden)]
    pub fn begin_registration_for_test(&mut self, ctx: &Context) -> AppAction {
        self.begin_registration(ctx)
    }

    /// Test seam: type `label` as if the user had entered it.
    #[doc(hidden)]
    pub fn type_label_for_test(&mut self, label: &str) {
        self.name_input = label.to_owned();
        self.on_label_changed();
    }

    /// Test seam: the checked label as if the debounce had elapsed.
    #[doc(hidden)]
    pub fn flush_debounce_for_test(&mut self) -> AppAction {
        let label = self.label().to_owned();
        self.check_availability(label)
    }

    /// Test seam: move to the confirm step for the typed label.
    #[doc(hidden)]
    pub fn open_confirm_for_test(&mut self) {
        self.review = self.payment_review();
        self.step = Step::Confirm;
    }

    /// Test seam: whether the flow is on the confirm step.
    #[doc(hidden)]
    pub fn is_confirming_for_test(&self) -> bool {
        self.step == Step::Confirm
    }

    fn render_choose(&mut self, ui: &mut Ui) -> AppAction {
        let mut action = AppAction::None;
        let dark_mode = ui.style().visuals.dark_mode;
        let has_names = self
            .selected_qualified_identity
            .as_ref()
            .is_some_and(|qi| !qi.dpns_names.is_empty());
        ui.heading(if has_names {
            "Get another username"
        } else {
            "Get a username"
        });
        ui.label(
            RichText::new(format!(
                "For {identity}. People will use it to find and pay you. You can't change a username later.",
                identity = self.identity_label()
            ))
            .color(DashColors::text_secondary(dark_mode)),
        );
        ui.add_space(12.0);

        let username_label = ui.label(RichText::new("Username").strong());
        let edit = ui
            .horizontal(|ui| {
                ui.label("@");
                let response = ui
                    .text_edit_singleline(&mut self.name_input)
                    .labelled_by(username_label.id);
                ui.label(".dash");
                response
            })
            .inner;
        if edit.changed() {
            self.on_label_changed();
        }
        action |= self.poll_debounce(ui.ctx());

        let label = self.label().to_owned();
        if !label.is_empty() {
            ui.add_space(6.0);
            render_format_checks(ui, &label, dark_mode);
            if let Availability::Row {
                label: checked,
                row,
            } = &self.availability
                && checked == &label
            {
                let row = row.clone();
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    let (tone, text) = availability_line(&label, &row);
                    status_line(ui, tone, &text, dark_mode);
                    if row == AvailabilityRow::CantCheck && ui.button("Try again").clicked() {
                        action |= self.check_availability(label.clone());
                    }
                });
                if offers_suggestions(&row) {
                    let suggestions = suggest_uncontested(&label);
                    if !suggestions.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Try one without a vote:");
                            for suggestion in suggestions {
                                if ui.button(format!("@{suggestion}")).clicked() {
                                    self.name_input = suggestion;
                                    self.on_label_changed();
                                }
                            }
                        });
                    }
                }
            }
        }

        ui.add_space(10.0);
        egui::CollapsingHeader::new("Username rules")
            .default_open(false)
            .show(ui, |ui| {
                for rule in USERNAME_RULES {
                    ui.label(format!("• {rule}"));
                }
            });

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if ComponentStyles::add_secondary_button(ui, "Cancel", dark_mode).clicked() {
                action |= AppAction::PopScreen;
            }
            let can_continue = self
                .current_availability()
                .is_some_and(UsernameAvailability::allows_registration);
            if ComponentStyles::add_primary_button_enabled(ui, can_continue, "Continue")
                .disabled_tooltip("Choose an available username to continue.")
                .clicked()
                && can_continue
            {
                self.continue_clicked();
            }
        });
        action
    }

    fn render_confirm(&mut self, ui: &mut Ui) -> AppAction {
        if self.step == Step::Confirm && !self.review_is_current() {
            self.on_label_changed();
            return self.render_choose(ui);
        }
        let Some(review) = self.review.clone() else {
            return AppAction::None;
        };
        let mut action = AppAction::None;
        let dark_mode = ui.style().visuals.dark_mode;
        let Some(identity) = self.selected_qualified_identity.clone() else {
            return action;
        };
        let total = review.total();
        let required_balance = review.required_balance();
        let admission_reserve = review.admission_reserve;
        let contest_fee_raised =
            review.contest_fee > contest_fee_credits(self.app_context.sdk_platform_version());
        let name = review.label;
        let needs_vote = review.needs_vote;
        let registration_fee = review.registration_fee;
        let balance = identity.identity.balance();

        ui.heading("Review and pay");
        ui.add_space(8.0);
        Frame::new()
            .fill(DashColors::surface(dark_mode))
            .inner_margin(Margin::symmetric(12, 10))
            .corner_radius(6.0)
            .show(ui, |ui| {
                egui::Grid::new("username_confirm_rows")
                    .num_columns(2)
                    .spacing([24.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Username");
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(format!("@{name}")).strong());
                            if needs_vote {
                                crate::ui::components::pill::accent_pill(
                                    ui,
                                    "Community vote",
                                    DashColors::WARNING_BRIGHT,
                                    None,
                                );
                            }
                        });
                        ui.end_row();
                        ui.label("Registration fee");
                        ui.label(format!(
                            "about {fee}",
                            fee = format_credits_as_dash(registration_fee)
                        ));
                        ui.end_row();
                        if needs_vote {
                            ui.label("Community vote fee (not returned)");
                            ui.label(format_credits_as_dash(review.contest_fee));
                            ui.end_row();
                        }
                        ui.label(RichText::new("Total").strong());
                        ui.label(RichText::new(format_credits_as_dash(total)).strong());
                        ui.end_row();
                    });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "Paid from {identity}'s balance · Available {balance}",
                        identity = self.identity_label(),
                        balance = format_credits_as_dash(balance)
                    ))
                    .color(DashColors::text_secondary(dark_mode)),
                );
                if admission_reserve > 0 {
                    ui.label(
                        RichText::new(username_copy::admission_reserve_line(admission_reserve))
                            .color(DashColors::text_secondary(dark_mode)),
                    );
                }
                if contest_fee_raised {
                    ui.label(
                        RichText::new(username_copy::raised_contest_fee_line())
                            .color(DashColors::text_secondary(dark_mode)),
                    );
                }
            });

        let key_before = self.selected_key.as_ref().map(|key| key.id());
        if self.app_context.user_role().at_least(UserRole::Power) {
            egui::CollapsingHeader::new("Advanced")
                .default_open(false)
                .show(ui, |ui| {
                    let dpns_contract = self.app_context.dpns_contract();
                    // The levels both registration documents accept, as the
                    // automatic choice and the backend's check of a chosen
                    // key use them.
                    let levels = dpns_security_levels(dpns_signing_requirement(&dpns_contract));
                    if self.selected_key.is_none() {
                        self.selected_key =
                            identity.username_registration_key(&dpns_contract).cloned();
                    }
                    action |= add_key_chooser_with_security_levels(
                        ui,
                        &self.app_context,
                        &identity,
                        &mut self.selected_key,
                        TransactionType::UsernameRegistration,
                        &levels,
                        SigningScope::ContractWide {
                            contract_id: dpns_contract.id(),
                        },
                    );
                });
        }
        // The wallet to unlock follows the key the registration is signed
        // with, so a key chosen under Advanced brings its own wallet.
        if self.selected_key.as_ref().map(|key| key.id()) != key_before {
            self.select_wallet();
        }

        if let Some(wallet) = &self.selected_wallet {
            if !self.wallet_open_attempted {
                if let Err(e) = try_open_wallet_no_password(&self.app_context, wallet) {
                    MessageBanner::set_global(ui.ctx(), &e, MessageType::Error)
                        .disable_auto_dismiss();
                }
                self.wallet_open_attempted = true;
            }
            if wallet_needs_unlock(wallet) {
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    status_line(
                        ui,
                        Tone::Caution,
                        "Unlock the wallet that holds this identity's keys to continue.",
                        dark_mode,
                    );
                    if ui.button("Unlock wallet").clicked() {
                        self.wallet_unlock_popup.open();
                    }
                });
            }
        }

        let missing = required_balance.saturating_sub(balance);
        if missing > 0 {
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                status_line(
                    ui,
                    Tone::Caution,
                    &username_copy::low_balance_line(balance, missing),
                    dark_mode,
                );
                if ui.button("Top up").clicked() {
                    action |= AppAction::AddScreen(
                        ScreenType::TopUpIdentity(identity.clone())
                            .create_screen(&self.app_context),
                    );
                }
            });
        }

        let synced =
            self.app_context.connection_status().overall_state() == OverallConnectionState::Synced;
        let locked = self
            .selected_wallet
            .as_ref()
            .is_some_and(wallet_needs_unlock);
        let can_pay = synced && missing == 0 && !locked && self.step == Step::Confirm;
        let tooltip = if !synced {
            "Available after sync finishes."
        } else if locked {
            "Unlock the wallet to continue."
        } else {
            "Add funds to this identity to continue."
        };
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if ComponentStyles::add_secondary_button(ui, "Back", dark_mode).clicked() {
                self.step = Step::Choose;
            }
            let pay = ComponentStyles::add_primary_button_enabled(
                ui,
                can_pay,
                username_copy::pay_label(&name, total, needs_vote),
            )
            .disabled_tooltip(tooltip);
            if pay.clicked() && can_pay {
                action |= self.begin_registration(ui.ctx());
            }
        });
        action
    }

    fn render_done(&mut self, ui: &mut Ui, outcome: DpnsRegistrationOutcome) -> AppAction {
        let mut action = AppAction::None;
        let dark_mode = ui.style().visuals.dark_mode;
        let name = self.label().to_owned();
        ui.vertical_centered(|ui| {
            ui.add_space(40.0);
            match outcome {
                DpnsRegistrationOutcome::Registered => {
                    ui.heading(username_copy::registered_heading(&name));
                    ui.label(username_copy::NAME_REGISTERED_LINE);
                }
                DpnsRegistrationOutcome::PendingCommunityVote => {
                    ui.heading(username_copy::request_sent_heading(&name));
                    let request = self.selected_qualified_identity.as_ref().and_then(|qi| {
                        self.app_context
                            .username_requests_for(&qi.identity.id())
                            .into_iter()
                            .find(|r| r.label == name)
                    });
                    if let Some(request) = request
                        && let (Some(join_end), Some(end)) = (request.join_end, request.end)
                    {
                        ui.label(username_copy::request_schedule_line(join_end, end));
                    }
                    ui.label(username_copy::request_uncontested_line(&name));
                    ui.label(
                        RichText::new(username_copy::REQUEST_RESULT_NOTE)
                            .color(DashColors::text_secondary(dark_mode)),
                    );
                }
            }
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                if outcome == DpnsRegistrationOutcome::PendingCommunityVote
                    && let Some(identity) = &self.selected_qualified_identity
                    && ComponentStyles::add_secondary_button(ui, "View request status", dark_mode)
                        .clicked()
                {
                    let status = ScreenType::UsernameRequestStatus {
                        identity_id: identity.identity.id(),
                        normalized_label: crate::model::dpns::normalize_dpns_label(&name),
                    }
                    .create_screen(&self.app_context);
                    action = AppAction::PopThenAddScreenToMainScreen(
                        RootScreenType::RootScreenIdentityHub,
                        status,
                    );
                }
                if ComponentStyles::add_primary_button(ui, "Go to my identity").clicked() {
                    action = AppAction::SetMainScreenThenPopScreen(
                        RootScreenType::RootScreenIdentityHub,
                    );
                }
            });
        });
        action
    }
}

/// Per-keystroke format checks, each as text plus icon.
fn render_format_checks(ui: &mut Ui, label: &str, dark_mode: bool) {
    let validation = validate_dpns_name(label);
    let length_ok = !matches!(
        validation,
        DpnsNameValidationResult::TooShort | DpnsNameValidationResult::TooLong
    );
    let chars_ok = !matches!(validation, DpnsNameValidationResult::InvalidCharacter(_));
    let tone = |ok| if ok { Tone::Positive } else { Tone::Negative };
    status_line(
        ui,
        tone(length_ok),
        username_copy::LENGTH_CHECK_LABEL,
        dark_mode,
    );
    status_line(
        ui,
        tone(chars_ok),
        username_copy::CHARACTERS_CHECK_LABEL,
        dark_mode,
    );
    if matches!(
        validation,
        DpnsNameValidationResult::StartsWithHyphen | DpnsNameValidationResult::EndsWithHyphen
    ) && let Some(message) = validation.error_message()
    {
        status_line(ui, Tone::Negative, &message, dark_mode);
    }
}

/// One status line: icon plus text, colored by tone.
pub(crate) fn status_line(ui: &mut Ui, tone: Tone, text: &str, dark_mode: bool) {
    let color = match tone {
        Tone::Neutral => DashColors::text_secondary(dark_mode),
        Tone::Positive => DashColors::success_color(dark_mode),
        Tone::Caution => DashColors::warning_color(dark_mode),
        Tone::Negative => DashColors::error_color(dark_mode),
    };
    ui.label(RichText::new(format!("{} {text}", tone.icon())).color(color));
}

impl ScreenLike for RegisterDpnsNameScreen {
    fn cached_data_changed(&mut self, update: crate::backend_task::CacheUpdate) {
        use crate::backend_task::CacheDomain;
        if update.network == self.app_context.network
            && matches!(update.domain, CacheDomain::Identities | CacheDomain::All)
        {
            self.reload_identity();
        }
    }
    fn display_backend_task_error(&mut self, context: &BackendTaskContext, error: &TaskError) {
        self.registration_error_handled = false;
        if self.registration_context.settle(context).is_none() {
            return;
        }
        self.op_overlay.take_and_clear();
        let refused_as = match error {
            TaskError::UsernameNoLongerAvailable { availability } => Some(*availability),
            TaskError::UsernameContestFull { .. } => Some(UsernameAvailability::ContestFull),
            _ => None,
        };
        if let Some(availability) = refused_as {
            self.step = Step::Choose;
            self.availability = Availability::Row {
                label: self.label().to_owned(),
                row: AvailabilityRow::Known(availability),
            };
            self.registration_error_handled = true;
        } else if matches!(
            error,
            // An unconfirmed request may be paid for: Pay must not come back
            // without a fresh availability check and a fresh review.
            TaskError::UsernameRegistrationTermsChanged
                | TaskError::UsernameRegistrationUnconfirmed { .. }
        ) {
            self.on_label_changed();
        } else {
            self.step = Step::Confirm;
        }
    }

    fn display_task_error(&mut self, error: &TaskError) -> bool {
        if std::mem::take(&mut self.registration_error_handled) {
            return true;
        }
        if matches!(error, TaskError::UsernameAvailabilityCheckFailed { .. })
            && self.step != Step::Submitting
            && let Some(failed) = self.check_in_flight.take()
        {
            if let Availability::Row { label, row } = &mut self.availability
                && *row == AvailabilityRow::Checking
                && failed == *label
            {
                *row = AvailabilityRow::CantCheck;
            }
            return true;
        }
        false
    }

    fn display_backend_task_result(
        &mut self,
        context: &BackendTaskContext,
        result: BackendTaskSuccessResult,
    ) {
        if matches!(result, BackendTaskSuccessResult::RegisteredDpnsName { .. })
            && !self.registration_context.owns(context)
        {
            return;
        }
        self.display_task_result(result);
    }

    fn display_task_result(&mut self, result: BackendTaskSuccessResult) {
        match result {
            BackendTaskSuccessResult::RegisteredDpnsName {
                outcome,
                fee_result,
            } => {
                self.op_overlay.take_and_clear();
                self.registration_context.clear();
                self.completed_fee_result = Some(fee_result);
                self.step = Step::Done(outcome);
            }
            BackendTaskSuccessResult::UsernameAvailability {
                label,
                availability,
                contest_fund,
            } => {
                if self.check_in_flight.as_ref() == Some(&label) {
                    self.check_in_flight = None;
                }
                if matches!(&self.availability, Availability::Row { label: current, .. } if *current == label)
                {
                    self.contest_fund_quote = Some((label.clone(), contest_fund));
                    self.availability = Availability::Row {
                        label,
                        row: AvailabilityRow::Known(availability),
                    };
                }
            }
            _ => {}
        }
    }

    fn refresh(&mut self) {
        self.reload_identity();
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> AppAction {
        let ctx = ui.ctx().clone();
        let identity_label = self.identity_label();
        // An empty crumb would be a blank, nameless button.
        let identity_crumb = if identity_label.is_empty() {
            "Identity"
        } else {
            identity_label.as_str()
        };
        let breadcrumbs = vec![
            ("Identities", AppAction::OpenIdentityPicker),
            (identity_crumb, AppAction::PopScreen),
            ("Get a username", AppAction::None),
        ];
        let mut action = add_top_panel(ui, &self.app_context, breadcrumbs, vec![]);
        action |= add_left_panel(ui, &self.app_context, RootScreenType::RootScreenIdentityHub);

        action |= island_central_panel(ui, |ui| {
            let mut inner = AppAction::None;
            egui::ScrollArea::vertical()
                .auto_shrink([false; 2])
                .show(ui, |ui| {
                    let dark_mode = ui.style().visuals.dark_mode;
                    if let Step::Done(outcome) = self.step {
                        inner = self.render_done(ui, outcome);
                        return;
                    }
                    self.reload_when_registration_wallet_arrives();
                    let Some(identity) = &self.selected_qualified_identity else {
                        status_line(
                            ui,
                            Tone::Negative,
                            "Load or create an identity first, then come back to get a username.",
                            dark_mode,
                        );
                        return;
                    };
                    // The restore offer lives on the identity's Usernames card
                    // and Keys screen; this page only says what helps.
                    let key_status = registration_key_status(
                        identity,
                        dpns_signing_requirement(&self.app_context.dpns_contract()),
                    );
                    let updated_install = key_status.key_is_unusable_here()
                        && self.app_context.has_legacy_identities();
                    if let Some(hint) = KeyHint::for_status(key_status, false, updated_install) {
                        status_line(ui, Tone::Negative, hint.text(), dark_mode);
                        inner = key_hint_links(ui, &self.app_context, identity, hint);
                        return;
                    }
                    inner = match self.step.clone() {
                        Step::Choose => self.render_choose(ui),
                        Step::Confirm | Step::Submitting => self.render_confirm(ui),
                        Step::Done(_) => AppAction::None,
                    };
                });
            inner
        });

        if let Some(dialog) = self.consent_dialog.as_mut() {
            match dialog.show(ui).inner.dialog_response {
                Some(ConfirmationStatus::Confirmed) => {
                    self.consent_dialog = None;
                    if self.review_is_current() {
                        self.step = Step::Confirm;
                    } else {
                        self.on_label_changed();
                    }
                }
                Some(ConfirmationStatus::Canceled) => {
                    self.consent_dialog = None;
                    self.review = None;
                }
                None => {}
            }
        }

        if self.wallet_unlock_popup.is_open()
            && let Some(wallet) = &self.selected_wallet
        {
            self.wallet_unlock_popup
                .show(&ctx, wallet, &self.app_context);
        }

        action
    }
}

/// The wallet to unlock for a registration: the one holding the key the
/// user chose under Advanced, or, without a choice, the one holding the key
/// picked automatically.
fn registration_wallet(
    identity: &QualifiedIdentity,
    chosen_key: Option<&IdentityPublicKey>,
    app_context: &AppContext,
) -> Result<Option<Arc<RwLock<Wallet>>>, String> {
    match chosen_key {
        Some(key) => Ok(wallet_for_signing_key(identity, Some(key))),
        None => get_selected_wallet(identity, Some(app_context), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: the unlock prompt and the pay gate followed the
    /// automatically picked key's wallet, not the wallet of the key the user
    /// chose under Advanced.
    #[test]
    fn the_unlock_wallet_follows_the_chosen_registration_key() {
        use crate::context::test_support::{
            auth_key, bare_user_identity, hold_as_wallet_reference,
        };
        use crate::model::wallet::WalletSeed;
        use crate::model::wallet::test_support::open_wallet;
        use dash_sdk::dpp::identity::SecurityLevel;
        use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
        use dash_sdk::platform::Identifier;

        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let auto_wallet = open_wallet();
        let mut chosen_wallet = open_wallet();
        let WalletSeed::Open(seed) = &mut chosen_wallet.wallet_seed else {
            unreachable!("open_wallet builds an open wallet");
        };
        seed.wallet_info.seed_hash = [7; 32];
        let (auto_hash, chosen_hash) = (auto_wallet.seed_hash(), chosen_wallet.seed_hash());

        // Key 1 (HIGH) is the automatic choice; key 2 (CRITICAL) also signs.
        let auto_key = auth_key(1, SecurityLevel::HIGH);
        let chosen_key = auth_key(2, SecurityLevel::CRITICAL);
        let mut identity = bare_user_identity(Identifier::new([0xD2; 32]), ctx.network());
        identity.identity.set_public_keys(
            [(1, auto_key), (2, chosen_key.clone())]
                .into_iter()
                .collect(),
        );
        hold_as_wallet_reference(&mut identity, 1, auto_hash);
        hold_as_wallet_reference(&mut identity, 2, chosen_hash);
        let auto_wallet = Arc::new(RwLock::new(auto_wallet));
        let chosen_wallet = Arc::new(RwLock::new(chosen_wallet));
        identity
            .associated_wallets
            .insert(auto_hash, Arc::clone(&auto_wallet));
        identity
            .associated_wallets
            .insert(chosen_hash, Arc::clone(&chosen_wallet));

        let automatic = registration_wallet(&identity, None, &ctx).unwrap();
        assert!(automatic.is_some_and(|wallet| Arc::ptr_eq(&wallet, &auto_wallet)));
        let chosen = registration_wallet(&identity, Some(&chosen_key), &ctx).unwrap();
        assert!(chosen.is_some_and(|wallet| Arc::ptr_eq(&wallet, &chosen_wallet)));
    }

    #[test]
    fn review_regression_unrelated_error_keeps_paid_registration_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let mut screen = RegisterDpnsNameScreen::new(&ctx, RegisterDpnsNameSource::Identities);
        screen.step = Step::Submitting;
        screen.raise_progress_overlay(ctx.egui_ctx());
        screen.display_message("Background refresh failed.", MessageType::Error);
        assert_eq!(screen.step, Step::Submitting);
        assert!(screen.op_overlay.is_some());
    }

    #[test]
    fn only_the_matching_registration_dispatch_releases_payment() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let mut screen = RegisterDpnsNameScreen::new(&ctx, RegisterDpnsNameSource::Identities);
        let context = BackendTaskContext::for_dispatch(&BackendTask::ContestedResourceTask(
            crate::backend_task::contested_names::ContestedResourceTask::QueryDPNSContests,
        ));
        screen.registration_context.track(context.clone());
        screen.step = Step::Submitting;
        screen.raise_progress_overlay(ctx.egui_ctx());
        let error = TaskError::UsernameNoLongerAvailable {
            availability: UsernameAvailability::Locked,
        };
        screen.display_backend_task_error(&BackendTaskContext::Unknown, &error);
        assert!(!screen.display_task_error(&error));
        assert_eq!(screen.step, Step::Submitting);
        assert!(screen.op_overlay.is_some());
        screen.display_backend_task_error(&context, &error);
        assert!(screen.display_task_error(&error));
        assert_eq!(screen.step, Step::Choose);
        assert!(screen.op_overlay.is_none());
    }

    /// A vote that filled up before Pay landed sends the screen back to the
    /// name, showing it as full instead of a separate error banner.
    #[test]
    fn a_vote_full_at_pay_time_is_shown_on_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let mut screen = RegisterDpnsNameScreen::new(&ctx, RegisterDpnsNameSource::Identities);
        let context = BackendTaskContext::for_dispatch(&BackendTask::ContestedResourceTask(
            crate::backend_task::contested_names::ContestedResourceTask::QueryDPNSContests,
        ));
        screen.registration_context.track(context.clone());
        screen.name_input = "alice".to_owned();
        screen.step = Step::Submitting;
        screen.raise_progress_overlay(ctx.egui_ctx());
        let error = TaskError::UsernameContestFull {
            max_contenders: 1_000,
        };
        screen.display_backend_task_error(&context, &error);
        assert!(screen.display_task_error(&error), "no separate banner");
        assert_eq!(screen.step, Step::Choose);
        assert_eq!(
            screen.current_availability(),
            Some(UsernameAvailability::ContestFull)
        );
        assert!(screen.op_overlay.is_none());
    }

    /// The page keeps a snapshot of the identity. A wallet imported while it is
    /// open must lift the refusal: the snapshot is read again before refusing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn importing_the_wallet_lifts_the_missing_wallet_hint() {
        use egui_kittest::kittest::Queryable;
        const MISSING_WALLET: &str = "comes from a wallet that is not on this device";
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let wallet = crate::model::wallet::test_support::open_wallet();
        let seed_hash = wallet.seed_hash();
        let mut identity = crate::context::test_support::user_identity_with_signing_key(
            [1; 32].into(),
            dash_sdk::dpp::dashcore::Network::Testnet,
            false,
        );
        crate::context::test_support::hold_as_wallet_reference(&mut identity, 1, seed_hash);
        ctx.insert_local_qualified_identity(&identity, &None)
            .expect("seed identity");
        ctx.set_selected_identity(Some(identity.identity.id()));

        let screen = RegisterDpnsNameScreen::new(&ctx, RegisterDpnsNameSource::Identities);
        let mut harness = crate::test_support::harness_builder_with_app_fonts()
            .with_size(egui::vec2(1280.0, 900.0))
            .build_ui_state(
                |ui, screen: &mut RegisterDpnsNameScreen| {
                    screen.ui(ui);
                },
                screen,
            );
        harness.run();
        assert!(harness.query_by_label_contains(MISSING_WALLET).is_some());
        assert!(harness.query_by_label("Open wallets").is_some());
        assert!(harness.query_by_label("Open keys").is_none());

        let wallet = Arc::new(RwLock::new(wallet));
        ctx.wallet_context()
            .insert_test_wallet(seed_hash, Arc::clone(&wallet));
        harness.run();
        assert!(harness.query_by_label_contains(MISSING_WALLET).is_none());
        assert!(
            harness
                .state()
                .selected_wallet
                .as_ref()
                .is_some_and(|selected| Arc::ptr_eq(selected, &wallet)),
            "the wallet that now holds the key must be the one offered for unlock",
        );
    }

    /// A refusal left on screen must cost no storage read per repaint. The page
    /// reads the identity again only once the wallet its key comes from is on
    /// this device, and then stops reading again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_shown_refusal_reads_storage_only_when_the_wallet_arrives() {
        use egui_kittest::kittest::Queryable;
        const MISSING_WALLET: &str = "comes from a wallet that is not on this device";
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let wallet = crate::model::wallet::test_support::open_wallet();
        let seed_hash = wallet.seed_hash();
        let mut identity = crate::context::test_support::user_identity_with_signing_key(
            [1; 32].into(),
            dash_sdk::dpp::dashcore::Network::Testnet,
            false,
        );
        crate::context::test_support::hold_as_wallet_reference(&mut identity, 1, seed_hash);
        ctx.insert_local_qualified_identity(&identity, &None)
            .expect("seed identity");
        ctx.set_selected_identity(Some(identity.identity.id()));
        let storage = ctx.det_kv().expect("k/v store").failing_store();
        ctx.set_det_kv_override_for_test(crate::wallet_backend::DetKv::from_store(storage.clone()));

        let screen = RegisterDpnsNameScreen::new(&ctx, RegisterDpnsNameSource::Identities);
        let mut harness = crate::test_support::harness_builder_with_app_fonts()
            .with_size(egui::vec2(1280.0, 900.0))
            .build_ui_state(
                |ui, screen: &mut RegisterDpnsNameScreen| {
                    screen.ui(ui);
                },
                screen,
            );
        harness.run();
        assert!(harness.query_by_label_contains(MISSING_WALLET).is_some());

        let while_refused = storage.read_count();
        harness.run();
        assert_eq!(
            storage.read_count(),
            while_refused,
            "repainting a refusal that nothing can have changed must not read storage",
        );

        ctx.wallet_context()
            .insert_test_wallet(seed_hash, Arc::new(RwLock::new(wallet)));
        harness.run();
        assert!(harness.query_by_label_contains(MISSING_WALLET).is_none());
        let after_arrival = storage.read_count();
        assert!(
            after_arrival > while_refused,
            "the wallet's arrival is what the identity is read again for",
        );

        harness.run();
        assert_eq!(
            storage.read_count(),
            after_arrival,
            "once the refusal is lifted nothing is left to read again",
        );
    }

    /// USR-TC-035: the confirm step charges the community vote fee the
    /// availability check quoted for the typed name: the 0.1 DASH base on a
    /// protocol 14 network, or a doubled fund once the vote holds 250
    /// requests. Nothing is offered before the quote arrives.
    #[test]
    fn confirm_charges_the_quoted_community_vote_fee() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let pv14 = dash_sdk::dpp::version::PlatformVersion::get(14).expect("PV14");
        ctx.sdk.store(Arc::new(
            dash_sdk::SdkBuilder::new_mock()
                .with_version(pv14)
                .build()
                .expect("mock sdk"),
        ));
        let base = contest_fee_credits(pv14);
        assert_eq!(format_credits_as_dash(base), "0.1 DASH");
        let mut screen = RegisterDpnsNameScreen::new(&ctx, RegisterDpnsNameSource::Identities);
        screen.selected_qualified_identity = Some(
            crate::context::test_support::user_identity_with_signing_key(
                [1; 32].into(),
                ctx.network,
                false,
            ),
        );
        screen.name_input = "alice".to_owned();
        let checking = || Availability::Row {
            label: "alice".to_owned(),
            row: AvailabilityRow::Checking,
        };
        let joinable = UsernameAvailability::Joinable {
            contenders: 251,
            join_end: u64::MAX,
        };
        screen.availability = Availability::Row {
            label: "alice".to_owned(),
            row: AvailabilityRow::Known(joinable),
        };
        assert_eq!(screen.payment_review(), None, "no quote yet");

        for contest_fund in [base, base * 2] {
            screen.availability = checking();
            screen.display_task_result(BackendTaskSuccessResult::UsernameAvailability {
                label: "alice".to_owned(),
                availability: joinable,
                contest_fund,
            });
            let review = screen
                .payment_review()
                .expect("a joinable name can be reviewed");
            assert_eq!(review.contest_fee, contest_fund);
            assert_eq!(review.total(), review.registration_fee + contest_fund);
        }

        screen.name_input = "alicia".to_owned();
        assert_eq!(
            screen.contest_fee(),
            None,
            "a quote is for its own name only"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn confirm_requires_the_non_contested_reserve_to_enable_pay() {
        use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
        use egui_kittest::kittest::Queryable as _;
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
        crate::context::test_support::set_sdk_protocol_version(&ctx, 15);
        let status = ctx.connection_status();
        status.set_dapi_status(1, 1);
        status.set_spv_status(crate::model::spv_status::SpvStatus::Running);
        status.set_spv_connected_peers(1);
        status.refresh_state();
        assert_eq!(status.overall_state(), OverallConnectionState::Synced);
        let label = "alice-123";
        let charge = ctx
            .fee_estimator()
            .estimate_username_registration(label.len(), false);
        // The contested reserve is 112,000,000 credits. Registration without a vote
        // also reserves the competitor hashes, bringing its budget to 122,100,000.
        for (extra, enabled) in [(112_000_000, false), (122_100_000, true)] {
            let mut identity = crate::context::test_support::user_identity_with_signing_key(
                [1 + u8::from(enabled); 32].into(),
                ctx.network,
                true,
            );
            identity.identity.set_balance(charge + extra);
            ctx.insert_local_qualified_identity(&identity, &None)
                .unwrap();
            ctx.set_selected_identity(Some(identity.identity.id()));
            let mut screen = RegisterDpnsNameScreen::new(&ctx, RegisterDpnsNameSource::Identities);
            screen.type_label_for_test(label);
            let _ = screen.flush_debounce_for_test();
            screen.display_task_result(BackendTaskSuccessResult::UsernameAvailability {
                label: label.to_owned(),
                availability: UsernameAvailability::Available,
                contest_fund: 0,
            });
            screen.open_confirm_for_test();
            let mut harness = crate::test_support::harness_builder_with_app_fonts()
                .with_size(egui::vec2(1280.0, 900.0))
                .build_ui_state(
                    |ui, screen: &mut RegisterDpnsNameScreen| {
                        screen.ui(ui);
                    },
                    screen,
                );
            harness.run();
            assert_eq!(
                harness.state().payment_review().unwrap().required_balance(),
                charge + 122_100_000
            );
            assert_eq!(harness.query_by_label("Top up").is_some(), !enabled);
            harness.get_by_label_contains("and get @alice-123").click();
            harness.run();
            assert_eq!(
                harness.state().step == Step::Submitting,
                enabled,
                "balance above the charge: {extra}"
            );
        }
    }

    /// A DPNS contract that picks the first preorder of a name makes the
    /// network hold a reserve beyond the fees before it accepts the name, so
    /// the confirm step asks for that much more than it charges.
    #[test]
    fn confirm_requires_the_name_admission_reserve_beyond_the_charge() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::test_app_context(dir.path());
        // Protocol 15: the scan budget, the lookup query allowance and the
        // competitors' hashes of a 9-character name.
        for (version, reserve) in [(14, 0), (15, 122_100_000)] {
            let pv = dash_sdk::dpp::version::PlatformVersion::get(version).expect("version");
            ctx.sdk.store(Arc::new(
                dash_sdk::SdkBuilder::new_mock()
                    .with_version(pv)
                    .build()
                    .expect("mock sdk"),
            ));
            let mut screen = RegisterDpnsNameScreen::new(&ctx, RegisterDpnsNameSource::Identities);
            screen.name_input = "alice-123".to_owned();
            assert_eq!(
                screen.admission_reserve(false),
                reserve,
                "protocol {version}"
            );
            let review = RegistrationReview {
                label: "alice-123".to_owned(),
                identity_id: dash_sdk::platform::Identifier::from([7; 32]),
                network: ctx.network,
                needs_vote: false,
                registration_fee: 90_000_000,
                contest_fee: 0,
                admission_reserve: screen.admission_reserve(false),
            };
            assert_eq!(review.total(), 90_000_000, "protocol {version}");
            assert_eq!(
                review.required_balance(),
                90_000_000 + reserve,
                "protocol {version}"
            );
        }
    }
}
