//! The sequential Token Creator workspace and screen-specific controls.

mod basics;
mod create;
#[cfg(test)]
mod create_tests;
mod dialogs;
mod distribution;
mod documents;
#[cfg(test)]
mod draft_problem_tests;
mod groups;
mod review;
mod supply;
mod wallet;

use super::TokensScreen;
use crate::app::AppAction;
use crate::model::token_creator::amount::{TokenAmountInput, format_amount};
use crate::model::token_creator::rules::{ActorDraft, RuleKind};
use crate::model::token_creator::{DraftField, DraftInput, Policy, Recipient, Section};
use crate::ui::MessageType;
use crate::ui::components::MessageBanner;
use crate::ui::components::inline_notice::InlineNotice;
use crate::ui::state::token_creator::CreatorWorkspace;
use crate::ui::theme::ComponentStyles;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use egui::{Context, RichText, Ui};

const TUTORIAL_URL: &str =
    "https://drive.google.com/drive/folders/1ECWS2d_-OeHXTW-Ur-qFlf_mZzYUIqQ1?usp=sharing";

/// The "Go to" action of a failed check's banner.
#[derive(Clone)]
struct GoToDraftProblem {
    section: Section,
    field: DraftField,
}

impl TokensScreen {
    fn is_current_creator_draft(
        &self,
        owner: dash_sdk::platform::Identifier,
        draft: &crate::model::token_creator::TokenDraft,
    ) -> bool {
        self.selected_identity
            .as_ref()
            .is_some_and(|identity| identity.identity.id() == owner)
            && draft == &self.creator_workspace.draft
    }

    pub(super) fn render_token_workspace(&mut self, context: &Context, ui: &mut Ui) -> AppAction {
        let mut action = AppAction::None;
        self.creator_workspace.draft.reconcile_policy();
        context.data_mut(|data| data.remove::<Vec<String>>(egui::Id::unique(LIVE_ERRORS)));
        self.show_draft_problem_banner(context);
        if self
            .creator_workspace
            .reviewed_draft
            .as_ref()
            .is_some_and(|draft| *draft != self.creator_workspace.draft)
        {
            self.creator_workspace.prepared = None;
            self.creator_workspace.acknowledged = false;
        }
        let stale_owner = self
            .creator_workspace
            .pending_draft
            .as_ref()
            .filter(|(owner, checked)| {
                self.creator_workspace.pending.is_none()
                    && !self.is_current_creator_draft(*owner, checked)
            })
            .map(|(owner, _)| *owner);
        if let Some(owner) = stale_owner {
            crate::ui::tokens::task_feedback::retire_submission_hints(
                context,
                self.app_context.network,
                owner,
                self.creator_workspace.notice_scoped,
            );
            self.creator_workspace.pending_draft = None;
            if std::mem::take(&mut self.creator_workspace.notice_scoped) {
                self.creator_workspace.notice = None;
            }
        }
        ui.horizontal(|ui| {
            ui.heading("Create a token");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.hyperlink_to("Video tutorial ↗", TUTORIAL_URL);
            });
        });
        ui.label("Start with its purpose. Decide what can change later.");
        ui.horizontal_wrapped(|ui| {
            ui.strong(format!("Network: {}", self.app_context.network));
            if let Some(identity) = &self.selected_identity {
                ui.label(format!("Owner: {}", identity.display_string()));
            } else {
                ui.label("Drafting is available. You choose the owner identity when you create the token.");
            }
            help(ui, &mut self.creator_workspace.help, "readiness");
        });
        ui.add_space(12.0);
        let navigation = (
            self.creator_workspace.section,
            ui.available_width().to_bits(),
        );
        let reveal_selected = self.creator_workspace.last_navigation != Some(navigation);
        self.creator_workspace.last_navigation = Some(navigation);
        egui::ScrollArea::horizontal()
            .id_salt("creator_sections")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (mut reveal_marked, mut selected_index) = (None, 0);
                    for (index, section) in Section::ALL.into_iter().enumerate() {
                        let selected = self.creator_workspace.section == section;
                        let marked = self.creator_workspace.problems.marks(section);
                        let (number, name) = (index + 1, section.label());
                        let caption = format!("{number}  {name}");
                        let text = if marked {
                            RichText::new(format!("{caption} \u{26A0}"))
                                .color(ui.visuals().error_fg_color)
                        } else {
                            RichText::new(&caption)
                        };
                        let response = ui.add(
                            egui::Button::selectable(selected, text)
                                .wrap_mode(egui::TextWrapMode::Extend),
                        );
                        if marked {
                            response.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::Role::Button,
                                    ui.is_enabled(),
                                    selected,
                                    format!("{number}  {name}, needs a correction"),
                                )
                            });
                        }
                        if response.clicked() {
                            self.creator_workspace.section = section;
                        }
                        if selected {
                            selected_index = index;
                        }
                        if selected && reveal_selected {
                            response.scroll_to_me(Some(egui::Align::Center));
                        }
                        if self.creator_workspace.problems.reveal == Some(section) {
                            reveal_marked = Some((index, response));
                        }
                    }
                    // The marked step goes to the edge on the selected step's
                    // side, so the selected step stays visible when both fit.
                    if let Some((index, response)) = reveal_marked {
                        self.creator_workspace.problems.reveal = None;
                        response.scroll_to_me(Some(if index < selected_index {
                            egui::Align::Min
                        } else {
                            egui::Align::Max
                        }));
                    }
                });
            });
        ui.add_space(16.0);
        if let Some(error) = &self.creator_workspace.error {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    format!("{}: {error}", error.field),
                );
                if ui
                    .link(format!("Go to {}", error.section.label()))
                    .clicked()
                {
                    self.creator_workspace.section = error.section;
                }
            });
        }
        if let Some(notice) = &self.creator_workspace.notice {
            ui.label(notice);
        }
        let wide = ui.available_width() >= 760.0;
        if !wide {
            egui::CollapsingHeader::new("Your token · draft summary").show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("compact_summary")
                    .max_height(160.0)
                    .show(ui, |ui| summary(ui, &mut self.creator_workspace));
            });
        }
        let width = ui.available_width() - if wide { 248.0 } else { 0.0 };
        let body_height = (ui.available_height() - 48.0).max(100.0);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(width, body_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(width);
                    egui::ScrollArea::vertical()
                        .id_salt(("creator_editor", self.creator_workspace.section.label()))
                        .auto_shrink([false, false])
                        .max_height(body_height)
                        .show(ui, |ui| match self.creator_workspace.section {
                            Section::Basics => basics::show(ui, &mut self.creator_workspace),
                            Section::Supply => supply::show(ui, &mut self.creator_workspace),
                            Section::Distribution => distribution::show(
                                ui,
                                &mut self.creator_workspace,
                                self.app_context.network,
                                self.app_context.platform_version(),
                            ),
                            Section::Groups => groups::show(
                                ui,
                                &mut self.creator_workspace,
                                self.app_context.platform_version(),
                            ),
                            Section::History => documents::history(ui, &mut self.creator_workspace),
                            Section::Documents => documents::show(ui, &mut self.creator_workspace),
                            Section::Review => action |= self.render_workspace_review(ui),
                        });
                },
            );
            if wide {
                ui.add_space(8.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(232.0, body_height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(232.0);
                        egui::ScrollArea::vertical()
                            .id_salt("creator_summary")
                            .auto_shrink([false, false])
                            .max_height(body_height)
                            .show(ui, |ui| summary(ui, &mut self.creator_workspace));
                    },
                );
            }
        });
        ui.separator();
        ui.horizontal(|ui| {
            let position = Section::ALL
                .iter()
                .position(|section| *section == self.creator_workspace.section)
                .unwrap_or(0);
            if ui
                .add_enabled(
                    self.creator_workspace.section != Section::Basics,
                    egui::Button::new("← Back").min_size(egui::vec2(80.0, 32.0)),
                )
                .clicked()
            {
                self.creator_workspace.navigate(false);
            }
            ui.small(format!(
                "Step {step} of 7. Your draft is kept as you continue.",
                step = position + 1
            ));
            ui.with_layout(
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| match Section::ALL.get(position + 1) {
                    Some(next) => {
                        if ComponentStyles::add_primary_button(
                            ui,
                            format!("Continue: {} →", next.label()),
                        )
                        .clicked()
                        {
                            self.creator_workspace.navigate(true);
                        }
                    }
                    None => self.footer_create(ui),
                },
            );
        });
        // Help opened from the creation dialog shows above it.
        action |= self.show_create_dialog(context);
        dialogs::show(context, &mut self.creator_workspace);
        let (network, version) = (
            self.app_context.network,
            self.app_context.platform_version(),
        );
        let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
        let owner = self
            .creator_owner()
            .filter(|_| self.creator_workspace.problems.owner_chosen);
        let workspace = &mut self.creator_workspace;
        let changed =
            workspace
                .problems
                .end_frame(owner, &workspace.draft, workspace.section, |field| {
                    workspace
                        .draft
                        .check_field(field, owner, network, version, now_ms)
                });
        if changed {
            context.request_repaint();
        }
        action
    }

    /// Raises the banner of a failed check, and follows its "Go to" action.
    fn show_draft_problem_banner(&mut self, context: &Context) {
        let problems = &mut self.creator_workspace.problems;
        if let Some(GoToDraftProblem { section, field }) = MessageBanner::take_typed_action(context)
        {
            self.creator_workspace.section = section;
            problems.arrive = Some(field);
        }
        if let Some((section, field, message)) = problems.raise.take() {
            if let Some((_, previous)) = problems.banner.take() {
                previous.clear();
            }
            let banner = MessageBanner::set_global(context, message, MessageType::Error);
            // Stays until the problem is fixed or replaced; a problem
            // outside any field has no other text.
            banner.disable_auto_dismiss();
            banner.with_typed_action(
                format!("Go to {section}", section = section.label()),
                GoToDraftProblem { section, field },
                Some(crate::ui::RootScreenType::RootScreenTokenCreator),
            );
            problems.banner = Some((field, banner));
        }
    }
}

fn card(ui: &mut Ui, content: impl FnOnce(&mut Ui)) {
    egui::Frame::group(ui.style())
        .fill(ui.visuals().panel_fill)
        .inner_margin(16)
        .corner_radius(8)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            content(ui);
        });
    ui.add_space(12.0);
}

const HELP_OPENER: &str = "creator_help_opener";

fn help(ui: &mut Ui, topic: &mut Option<String>, key: &str) {
    let name = format!("Help: {}", dialogs::topic_title(key));
    let response = ui
        .add(egui::Button::new("?").min_size(egui::vec2(32.0, 32.0)))
        .on_hover_text(&name);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), &name));
    let restore = ui.ctx().data(|data| {
        data.get_temp::<bool>(egui::Id::unique("creator_restore_help_focus")) == Some(true)
            && data.get_temp::<egui::Id>(egui::Id::unique(HELP_OPENER)) == Some(response.id)
    });
    if restore {
        if ui.memory(|memory| memory.allows_interaction(response.layer_id)) {
            response.request_focus();
            ui.ctx().data_mut(|data| {
                data.remove::<bool>(egui::Id::unique("creator_restore_help_focus"));
                data.remove::<egui::Id>(egui::Id::unique(HELP_OPENER));
            });
        } else {
            // Modal focus restrictions clear at frame end; wait until the opener's layer is active.
            ui.ctx().request_repaint();
        }
    }
    if response.clicked() {
        ui.ctx()
            .data_mut(|data| data.insert_temp(egui::Id::unique(HELP_OPENER), response.id));
        *topic = Some(key.into());
    }
}

fn heading(ui: &mut Ui, text: &str, key: &str, topic: &mut Option<String>) {
    ui.horizontal_wrapped(|ui| {
        ui.heading(text);
        help(ui, topic, key);
    });
    ui.add_space(6.0);
}

fn label(ui: &mut Ui, text: &str, key: &str, topic: &mut Option<String>) -> egui::Response {
    ui.horizontal_wrapped(|ui| {
        let response = ui.strong(text);
        help(ui, topic, key);
        response
    })
    .inner
}

fn text(
    ui: &mut Ui,
    caption: &str,
    key: &str,
    value: &mut String,
    topic: &mut Option<String>,
) -> egui::Response {
    let caption = label(ui, caption, key, topic);
    let response = ui
        .add(egui::TextEdit::singleline(value).desired_width(f32::INFINITY))
        .labelled_by(caption.id);
    ui.add_space(8.0);
    response
}

/// Where [`live_error`] records the errors the inputs show themselves.
const LIVE_ERRORS: &str = "creator_live_errors";

/// Shows an input's own error and records it, so its field does not repeat it.
/// Display-only: identical sentences are shown once, different wording shows
/// both, and nothing is derived from the text.
fn live_error(ui: &mut Ui, error: impl ToString) {
    let text = error.to_string();
    ui.colored_label(ui.visuals().error_fg_color, &text);
    ui.data_mut(|data| {
        data.get_temp_mut_or_default::<Vec<String>>(egui::Id::unique(LIVE_ERRORS))
            .push(text)
    });
}

/// What a problem leads to: a whole field, or one input of a field with several.
#[derive(Clone, Copy, PartialEq)]
enum Target {
    Field(DraftField),
    Input(DraftInput),
}

/// Where [`target`] records the inputs a problem can lead to; a later record
/// replaces an earlier one, and `None` means the input shows from a later frame.
const TARGETS: &str = "creator_targets";
type Targets = Vec<(Target, Option<(egui::Id, egui::Rect)>)>;
/// The targets [`target`] records: the failing input and its field, only
/// while a problem is being followed.
const WANTED: &str = "creator_wanted_targets";

impl From<DraftField> for Target {
    fn from(field: DraftField) -> Self {
        Self::Field(field)
    }
}

impl From<DraftInput> for Target {
    fn from(input: DraftInput) -> Self {
        Self::Input(input)
    }
}

/// Records `input` as where a problem at `target` leads.
fn target(ui: &Ui, target: impl Into<Target>, input: Option<&egui::Response>) {
    let target = target.into();
    let wanted = egui::Id::unique(WANTED);
    if !ui.data(|data| {
        data.get_temp::<[Target; 2]>(wanted)
            .is_some_and(|w| w.contains(&target))
    }) {
        return;
    }
    ui.data_mut(|data| {
        data.get_temp_mut_or_default::<Targets>(egui::Id::unique(TARGETS))
            .push((target, input.map(|input| (input.id, input.rect))))
    });
}

/// The inputs of `fields`, framed and followed by their problem unless an
/// input already shows it. Leaving one of the inputs checks it; a failed
/// check scrolls to and focuses the failing input recorded by [`target`],
/// or else the input `content` returns.
fn field(
    ui: &mut Ui,
    state: &mut CreatorWorkspace,
    fields: &[DraftField],
    content: impl FnOnce(&mut Ui, &mut CreatorWorkspace) -> Option<egui::Response>,
) {
    let problem = state.problems.problem(fields).map(str::to_owned);
    let stroke = if problem.is_some() {
        ComponentStyles::input_stroke_error()
    } else {
        egui::Stroke::new(2.0, egui::Color32::TRANSPARENT)
    };
    // An explicit scope keeps the inputs' ids, and so their focus, when a
    // banner above the creator appears or goes.
    let scope = ui.scope_id().with(("creator_field", fields[0].label()));
    let live = egui::Id::unique(LIVE_ERRORS);
    ui.data_mut(|data| data.remove::<Vec<String>>(live));
    let targets = egui::Id::unique(TARGETS);
    let wanted = egui::Id::unique(WANTED);
    let arrive = state
        .problems
        .arrive
        .filter(|arrive| fields.contains(arrive));
    ui.data_mut(|data| {
        data.remove::<Targets>(targets);
        match arrive {
            Some(arrive) => {
                let input = state
                    .problems
                    .input(arrive)
                    .map_or(Target::Field(arrive), Target::Input);
                data.insert_temp(wanted, [input, Target::Field(arrive)]);
            }
            None => data.remove::<[Target; 2]>(wanted),
        }
    });
    let shown = ui
        .scope_builder(egui::UiBuilder::new().scope_id(scope), |ui| {
            egui::Frame::new()
                .stroke(stroke)
                .corner_radius(crate::ui::theme::Shape::RADIUS_SM)
                .inner_margin(4)
                .show(ui, |ui| content(ui, state))
        })
        .inner;
    let repeated = problem.as_ref().is_some_and(|problem| {
        ui.data_mut(|data| data.remove_temp::<Vec<String>>(live))
            .is_some_and(|shown| shown.contains(problem))
    });
    if !repeated && let Some(problem) = &problem {
        InlineNotice::new(MessageType::Error, problem).show(ui);
        ui.add_space(8.0);
    }
    let rect = shown.response.rect;
    if let Some(id) = ui.memory(|memory| memory.focused())
        && ui.ctx().read_response(id).is_some_and(|input| {
            // A dialog or overlay drawn above the field is not its input.
            input.layer_id == ui.layer_id() && rect.contains_rect(input.rect)
        })
    {
        state.problems.focused(fields[0], id);
    }
    if let Some(arrive) = arrive {
        let targets = ui
            .data_mut(|data| {
                data.remove::<[Target; 2]>(wanted);
                data.remove_temp::<Targets>(targets)
            })
            .unwrap_or_default();
        let found = |wanted| targets.iter().rev().find(|(target, _)| *target == wanted);
        let found = state
            .problems
            .input(arrive)
            .and_then(|input| found(Target::Input(input)))
            .or_else(|| found(Target::Field(arrive)));
        // The click that led here would take the focus away again.
        if ui.input(|input| input.pointer.any_down() || input.pointer.any_released())
            || found.is_some_and(|(_, at)| at.is_none())
        {
            ui.ctx().request_repaint();
            return;
        }
        state.problems.arrive = None;
        match found.and_then(|(_, at)| *at) {
            Some((id, input)) => {
                ui.scroll_to_rect(input, Some(egui::Align::Center));
                ui.memory_mut(|memory| memory.request_focus(id));
            }
            None => {
                ui.scroll_to_rect(rect, Some(egui::Align::Center));
                if let Some(input) = shown.inner {
                    input.request_focus();
                }
            }
        }
    }
}

fn checkbox(ui: &mut Ui, caption: &str, key: &str, value: &mut bool, topic: &mut Option<String>) {
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(value, caption);
        help(ui, topic, key);
    });
}

fn amount(
    ui: &mut Ui,
    caption: &str,
    key: &str,
    value: &mut TokenAmountInput,
    decimals: u8,
    topic: &mut Option<String>,
) -> egui::Response {
    let caption_response = label(ui, caption, key, topic);
    let input = ui
        .horizontal(|ui| {
            let input = ui
                .add(egui::TextEdit::singleline(&mut value.text).desired_width(180.0))
                .labelled_by(caption_response.id);
            let mut raw = value.base_units;
            egui::ComboBox::from_id_salt((caption, "units"))
                .selected_text(if raw { "base units" } else { "tokens" })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut raw, false, "tokens");
                    ui.selectable_value(&mut raw, true, "base units");
                })
                .response
                .widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::Role::ComboBox,
                        ui.is_enabled(),
                        format!("{caption} units"),
                    )
                });
            if let Err(error) = value.change_units(raw, decimals) {
                live_error(ui, error);
            }
            input
        })
        .inner;
    if !value.text.trim().is_empty() {
        match value.parse(decimals) {
            Ok(raw) => {
                ui.small(format!(
                    "{} tokens = {raw} base units",
                    format_amount(raw, decimals)
                ));
            }
            Err(error) => live_error(ui, error),
        }
    }
    ui.add_space(8.0);
    input
}

fn policy_label(policy: Policy) -> &'static str {
    match policy {
        Policy::Unselected => "Supply policy not chosen",
        Policy::Fixed => "Fixed supply",
        Policy::LimitedOwner => "Owner-managed, with a hard cap",
        Policy::Custom => "Custom rules",
        Policy::Preset(features) => preset_label(features),
    }
}

fn preset_label(
    features: dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationPresetFeatures,
) -> &'static str {
    use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationPresetFeatures::*;
    match features {
        MostRestrictive => "Most restrictive",
        WithOnlyEmergencyAction => "Emergency action",
        WithMintingAndBurningActions => "Minting and burning",
        WithExtremeActions => "Extreme actions",
        WithAllAdvancedActions => "All advanced actions",
    }
}

fn recipient_label(recipient: &Recipient) -> String {
    match recipient {
        Recipient::Owner => "Contract owner".into(),
        Recipient::None => "No fixed destination (initial supply goes to the owner)".into(),
        Recipient::Identity(id) => format!("Identity {id}"),
        Recipient::EvoNodes => "EvoNodes by participation".into(),
    }
}

fn summary(ui: &mut Ui, state: &mut CreatorWorkspace) {
    state.draft.reconcile_policy();
    card(ui, |ui| {
        heading(ui, "Your token", "review", &mut state.help);
        ui.label(
            RichText::new(state.draft.names.first().map_or("Untitled token", |name| {
                if name.singular.is_empty() {
                    "Untitled token"
                } else {
                    &name.singular
                }
            }))
            .strong(),
        );
        ui.label(policy_label(state.draft.policy));
        ui.separator();
        for (label, amount) in [
            ("Initial supply", &state.draft.initial),
            ("Maximum supply", &state.draft.maximum),
        ] {
            if label == "Maximum supply" && state.draft.no_maximum {
                ui.label("Maximum supply: no configured limit");
            } else {
                ui.label(format!(
                    "{label}: {}",
                    amount
                        .parse(state.draft.decimals)
                        .map(|raw| format!("{} tokens", format_amount(raw, state.draft.decimals)))
                        .unwrap_or_else(|_| "not valid yet".into())
                ));
            }
        }
        ui.small(supply::cap_consequence(&state.draft));
        ui.small(format!("{} decimal places", state.draft.decimals));
        ui.label(format!(
            "Initial recipient: {}",
            recipient_label(&state.draft.mint_recipient)
        ));
        ui.separator();
        ui.label(if state.draft.transferable {
            "Transfers: allowed · permanent choice"
        } else {
            "Transfers: not allowed · permanent choice"
        });
        if state.draft.start_paused {
            ui.small("Transfers start paused.");
        }
        ui.separator();
        ui.strong("Distribution");
        ui.label(format!(
            "Recurring: {}",
            on_off(state.draft.recurring.enabled)
        ));
        ui.small(distribution::recurring_authority(&state.draft));
        ui.label(format!(
            "Scheduled: {status} · {count} saved allocations",
            status = on_off(state.draft.scheduled_enabled),
            count = state.draft.scheduled.len()
        ));
        ui.label(format!(
            "Once per identity: {}",
            on_off(state.draft.once_enabled)
        ));
        ui.label(format!("Groups: {}", state.draft.groups.len()));
        ui.label(format!(
            "History: {count} of 6",
            count = state
                .draft
                .history
                .iter()
                .filter(|enabled| **enabled)
                .count()
        ));
        ui.separator();
        ui.strong("Powers and consequences");
        for kind in RuleKind::ALL {
            let rule = state.draft.permissions.get(kind);
            if !rule.is_fixed() {
                ui.label(kind.label());
                ui.small(format!("Performer: {}", rule.performer.label()));
                ui.small(format!("Administrator: {}", rule.administrator.label()));
                // Allowances only bind an administrator; without one nothing can change.
                if rule.administrator != ActorDraft::NoOne {
                    if kind == RuleKind::Recurring {
                        ui.small("The administrator can change who holds this authority, but the recurring distribution itself cannot change after creation.");
                    } else {
                        ui.small("Later changes are allowed. Review the rule's three allowances.");
                    }
                }
            }
        }
        if state
            .draft
            .permissions
            .rules
            .iter()
            .all(|rule| rule.is_fixed())
        {
            ui.label("All 13 action rules are permanently disabled.");
        }
        ui.separator();
        ui.small("Creation fees come from the issuer's Platform balance. Review all permanent choices before signing.");
        ui.small("Draft only. Nothing is created or charged before the final confirmation.");
    });
}

fn on_off(enabled: bool) -> &'static str {
    if enabled { "On" } else { "Off" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::token_creator::rules::RuleBundle;
    use crate::ui::state::token_creator::RuleFilter;
    use egui_kittest::kittest::Queryable;

    /// Every rule has neither performer nor administrator; Mint keeps an
    /// allowance that nobody can ever use.
    fn locked_workspace() -> CreatorWorkspace {
        let mut state = CreatorWorkspace::default();
        state.draft.permissions = RuleBundle::default();
        state
            .draft
            .permissions
            .get_mut(RuleKind::Mint)
            .allow_disable_action = true;
        state
    }

    fn render(
        state: CreatorWorkspace,
        show: fn(&mut Ui, &mut CreatorWorkspace),
    ) -> egui_kittest::Harness<'static, CreatorWorkspace> {
        let mut harness = crate::test_support::harness_builder_with_app_fonts()
            .with_size(egui::vec2(900.0, 4000.0))
            .build_ui_state(
                move |ui, state: &mut CreatorWorkspace| show(ui, state),
                state,
            );
        harness.run();
        harness
    }

    fn supply_section(ui: &mut Ui, state: &mut CreatorWorkspace) {
        supply::show(ui, state);
    }

    /// Allowances bind only an administrator, so a rule with neither performer
    /// nor administrator is permanent whatever its allowances.
    #[test]
    fn rules_without_performer_or_administrator_read_as_permanent() {
        let summary = render(locked_workspace(), summary);
        assert!(
            summary
                .query_by_label_contains("Later changes are allowed")
                .is_none()
        );
        assert!(
            summary
                .query_by_label("All 13 action rules are permanently disabled.")
                .is_some()
        );

        let supply = render(locked_workspace(), supply_section);
        assert_eq!(
            supply
                .query_all_by_label("Permanently disabled by this configuration.")
                .count(),
            13
        );
        let mut changeable = locked_workspace();
        changeable.rule_filter = RuleFilter::Changeable;
        let supply = render(changeable, supply_section);
        assert!(supply.query_by_label("Edit rule").is_none());
    }

    /// An administrator can appoint a performer without any allowance, so a
    /// rule with an administrator stays open to later changes.
    #[test]
    fn a_rule_with_an_administrator_reads_as_changeable_without_allowances() {
        let mut state = locked_workspace();
        let mint = state.draft.permissions.get_mut(RuleKind::Mint);
        mint.administrator = ActorDraft::Owner;
        mint.allow_disable_action = false;
        let summary = render(state, summary);
        assert!(
            summary
                .query_by_label_contains("Later changes are allowed")
                .is_some()
        );
    }

    /// Recurring distribution never changes after creation; only who holds
    /// the authority can.
    #[test]
    fn summary_never_promises_later_recurring_changes() {
        let mut state = locked_workspace();
        state
            .draft
            .permissions
            .get_mut(RuleKind::Mint)
            .allow_disable_action = false;
        state
            .draft
            .permissions
            .get_mut(RuleKind::Recurring)
            .administrator = ActorDraft::Owner;
        let summary = render(state, summary);
        assert!(
            summary
                .query_by_label(RuleKind::Recurring.label())
                .is_some()
        );
        assert!(
            summary
                .query_by_label_contains("Later changes are allowed")
                .is_none()
        );
    }

    /// The Supply card shows the removal permission the network will apply,
    /// as Review does: removal also needs the replace allowance.
    #[test]
    fn supply_card_shows_the_effective_administrator_removal() {
        let mut state = locked_workspace();
        let mint = state.draft.permissions.get_mut(RuleKind::Mint);
        mint.administrator = ActorDraft::Owner;
        mint.allow_remove_administrator = true;
        let supply = render(state, supply_section);
        assert!(
            supply
                .query_by_label_contains("Remove administrator: allowed")
                .is_none()
        );
    }
}
