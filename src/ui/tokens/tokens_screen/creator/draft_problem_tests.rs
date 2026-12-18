//! A draft problem is shown at its field, its step and in a banner that leads there.

use super::super::{TokensScreen, TokensSubscreen};
use crate::backend_task::error::TaskError;
use crate::backend_task::{BackendTask, BackendTaskContext};
use crate::model::token_creator::{DraftError, DraftField, Section, TokenDraft};
use crate::ui::ScreenLike;
use crate::ui::components::MessageBanner;
use crate::ui::components::message_banner::global_banner_texts;
use dash_sdk::dpp::version::PlatformVersion;
use dash_sdk::platform::Identifier;
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};

const NAME_FORMAT: &str = "Use 3 to 25 UTF-8 bytes without spaces or control characters.";
const NARROW: f32 = 600.0;
const BELOW_INITIAL: &str = "Choose a maximum supply at least as large as the initial supply.";
const BANNER: &str = "The Basics step needs a correction. Token names and languages: Use 3 to 25 UTF-8 bytes without spaces or control characters.";

/// The creator with the global banners above it, as the app renders them.
fn creator(section: Section, width: f32) -> (Harness<'static, TokensScreen>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("test tmpdir");
    let context = crate::context::test_support::test_app_context(dir.path());
    let mut screen = TokensScreen::new(&context, TokensSubscreen::TokenCreator);
    screen.creator_workspace.draft = TokenDraft::example(false);
    screen.creator_workspace.section = section;
    let mut harness = crate::test_support::harness_builder_with_app_fonts()
        .with_size(egui::vec2(width, 780.0))
        .build_ui_state(
            |ui, screen: &mut TokensScreen| {
                MessageBanner::show_global(ui);
                let _ = screen.render_token_workspace(&ui.ctx().clone(), ui);
            },
            screen,
        );
    harness.run();
    (harness, dir)
}

fn token_name<'a>(harness: &'a Harness<'static, TokensScreen>) -> egui_kittest::Node<'a> {
    harness.get_by_role_and_label(Role::TextInput, "Token name")
}

fn plural_name<'a>(harness: &'a Harness<'static, TokensScreen>) -> egui_kittest::Node<'a> {
    harness.get_by_role_and_label(Role::TextInput, "Plural name")
}

fn set_token_name(harness: &mut Harness<'static, TokensScreen>, text: &str) {
    token_name(harness).focus();
    harness.run();
    token_name(harness).set_text_value_accesskit(text);
    harness.run();
}

/// The check fails on the token name while the creator shows Review.
fn fail_the_check(harness: &mut Harness<'static, TokensScreen>) {
    let screen = harness.state_mut();
    screen.creator_workspace.draft.names[0].singular = "Bad Name".into();
    let source = screen
        .creator_workspace
        .draft
        .parse(
            Identifier::from([7; 32]),
            screen.app_context.network,
            PlatformVersion::latest(),
            0,
        )
        .expect_err("a token name with a space is invalid");
    report_failed_check(harness, source);
}

/// The problem `field` of the current draft has.
fn problem_of(harness: &Harness<'static, TokensScreen>, field: DraftField) -> DraftError {
    let screen = harness.state();
    screen
        .creator_workspace
        .draft
        .check_field(
            field,
            None,
            screen.app_context.network,
            PlatformVersion::latest(),
            0,
        )
        .expect("the field is checked on its own")
        .expect_err("the field has a problem")
}

/// The check of the current draft fails with `source`.
fn report_failed_check(harness: &mut Harness<'static, TokensScreen>, source: DraftError) {
    let screen = harness.state_mut();
    let network = screen.app_context.network;
    let request = BackendTaskContext::for_dispatch_on(&BackendTask::None, network);
    screen.creator_workspace.pending = Some(request.clone());
    screen.display_backend_task_error(
        &request,
        &TaskError::InvalidTokenDraft {
            source: Box::new(source),
        },
    );
    harness.run();
}

#[test]
fn leaving_a_token_name_with_a_space_shows_the_problem_at_the_field() {
    let (mut harness, _dir) = creator(Section::Basics, 1260.0);
    assert!(
        harness.query_by_label(NAME_FORMAT).is_none(),
        "an untouched field shows no problem"
    );

    set_token_name(&mut harness, "Bad Name");
    assert!(
        harness.query_by_label(NAME_FORMAT).is_none(),
        "no problem while the field is being edited"
    );
    harness.key_press(egui::Key::Tab);
    harness.run();
    harness.get_by_label(NAME_FORMAT);
    harness.get_by_label("1  Basics, needs a correction");

    set_token_name(&mut harness, "GoodName");
    assert!(
        harness.query_by_label(NAME_FORMAT).is_none(),
        "the problem clears once the name is fixed"
    );
    harness.get_by_label("1  Basics");
}

/// Whether the step's tab lies inside the visible part of the tab strip.
fn tab_in_view(harness: &Harness<'static, TokensScreen>, label: &str, width: f32) -> bool {
    let tab = harness.get_by_label(label).rect();
    tab.left() >= 0.0 && tab.right() <= width
}

#[test]
fn a_failed_check_names_the_step_and_leads_to_the_field() {
    let (mut harness, _dir) = creator(Section::Review, NARROW);
    assert!(
        !tab_in_view(&harness, "1  Basics", NARROW),
        "the strip overflows, so revealing the step is observable"
    );
    fail_the_check(&mut harness);

    assert_eq!(harness.state().creator_workspace.section, Section::Basics);
    assert!(
        global_banner_texts(&harness.ctx)
            .iter()
            .any(|text| text == BANNER),
        "{:?}",
        global_banner_texts(&harness.ctx)
    );
    assert!(
        tab_in_view(&harness, "1  Basics, needs a correction", NARROW),
        "the marked step is scrolled into view"
    );
    assert!(token_name(&harness).is_focused());
    harness.get_by_label(NAME_FORMAT);
    assert_eq!(
        harness.query_all_by_label("Go to Basics").count(),
        1,
        "only the banner leads to the step"
    );
    assert!(
        harness
            .query_by_label(&format!("Token names and languages: {NAME_FORMAT}"))
            .is_none(),
        "the problem is not repeated above the editor"
    );

    // Arrival focuses the field once; the user can move on.
    plural_name(&harness).focus();
    harness.run();
    assert!(plural_name(&harness).is_focused());
    assert!(!token_name(&harness).is_focused());

    // The banner leads back from another step.
    harness.get_by_label_contains("Continue:").click();
    harness.run();
    assert_eq!(harness.state().creator_workspace.section, Section::Supply);
    harness
        .get_by_role_and_label(Role::Button, "Go to Basics")
        .click();
    harness.run();
    assert_eq!(harness.state().creator_workspace.section, Section::Basics);
    assert!(token_name(&harness).is_focused());

    set_token_name(&mut harness, "GoodName");
    assert!(harness.query_by_label(NAME_FORMAT).is_none());
    assert!(
        !global_banner_texts(&harness.ctx)
            .iter()
            .any(|text| text == BANNER),
        "the banner goes once the problem is fixed"
    );
    harness.get_by_label("1  Basics");
}

#[test]
fn leaving_a_maximum_below_the_initial_supply_explains_it() {
    let (mut harness, _dir) = creator(Section::Supply, 1260.0);
    let decimals = {
        let draft = &mut harness.state_mut().creator_workspace.draft;
        draft.initial.text = "1000".into();
        draft.no_maximum = false;
        draft.decimals
    };
    harness.run();
    const MAXIMUM: &str = "Maximum outstanding supply";
    let set_maximum = |harness: &mut Harness<'static, TokensScreen>, text: &str| {
        harness
            .get_by_role_and_label(Role::TextInput, MAXIMUM)
            .focus();
        harness.run();
        harness
            .get_by_role_and_label(Role::TextInput, MAXIMUM)
            .set_text_value_accesskit(text);
        harness.run();
        harness.key_press(egui::Key::Tab);
        harness.run();
    };

    set_maximum(&mut harness, "1");
    harness.get_by_label(BELOW_INITIAL);
    harness.get_by_label("2  Supply & permissions, needs a correction");

    // A problem the input already shows is not repeated.
    set_maximum(&mut harness, "abc");
    let unreadable = crate::model::token_creator::amount::TokenAmountInput {
        text: "abc".into(),
        ..Default::default()
    }
    .parse(decimals)
    .expect_err("not an amount")
    .to_string();
    assert_eq!(harness.query_all_by_label(&unreadable).count(), 1);
    assert!(harness.query_by_label(BELOW_INITIAL).is_none());
}

/// A check of the owner's draft with a bad token name fails while the
/// creator shows Supply; `edited` changes the draft before the result.
fn check_fails_while_on_supply(
    edited: bool,
) -> (Harness<'static, TokensScreen>, tempfile::TempDir) {
    let (mut harness, dir) = creator(Section::Supply, 1260.0);
    let screen = harness.state_mut();
    let network = screen.app_context.network;
    let owner = Identifier::from([7; 32]);
    screen.selected_identity = Some(crate::context::test_support::bare_user_identity(
        owner, network,
    ));
    screen.creator_workspace.draft.names[0].singular = "Bad Name".into();
    let checked = screen.creator_workspace.draft.clone();
    let source = checked
        .parse(owner, network, PlatformVersion::latest(), 0)
        .expect_err("a token name with a space is invalid");
    if edited {
        screen.creator_workspace.draft.names[0].singular = "GoodName".into();
    }
    let request = BackendTaskContext::for_dispatch_on(&BackendTask::None, network);
    screen.creator_workspace.pending = Some(request.clone());
    screen.creator_workspace.pending_draft = Some((owner, checked));
    // Continue chose the owner it checks.
    screen.creator_workspace.problems.owner_chosen = true;
    screen.display_backend_task_error(
        &request,
        &TaskError::InvalidTokenDraft {
            source: Box::new(source),
        },
    );
    harness.run();
    (harness, dir)
}

#[test]
fn a_check_result_for_an_edited_draft_neither_moves_nor_takes_focus() {
    let (harness, _dir) = check_fails_while_on_supply(true);
    assert_eq!(harness.state().creator_workspace.section, Section::Supply);
    assert!(harness.state().creator_workspace.problems.arrive.is_none());
    assert!(
        !global_banner_texts(&harness.ctx)
            .iter()
            .any(|text| text == BANNER),
        "the edited draft no longer has the problem"
    );
    harness.get_by_label("1  Basics");
}

#[test]
fn a_check_result_for_the_current_draft_leads_to_the_field() {
    let (harness, _dir) = check_fails_while_on_supply(false);
    assert_eq!(harness.state().creator_workspace.section, Section::Basics);
    assert!(token_name(&harness).is_focused());
    assert!(
        global_banner_texts(&harness.ctx)
            .iter()
            .any(|text| text == BANNER)
    );
    // The banner stays until the problem is fixed.
    for seconds in 1..=10 {
        assert!(
            harness.query_by_label(&format!("({seconds}s)")).is_none(),
            "the banner does not count down"
        );
    }
}

#[test]
fn a_step_marked_on_leaving_stays_in_view_in_a_narrow_window() {
    let (mut harness, _dir) = creator(Section::Basics, NARROW);
    set_token_name(&mut harness, "Bad Name");
    harness.state_mut().creator_workspace.section = Section::Review;
    harness.run();
    assert!(
        tab_in_view(&harness, "1  Basics, needs a correction", NARROW),
        "the newly marked step is scrolled into view"
    );
}

/// A focused widget of another layer drawn over a field, such as the
/// progress overlay's button, is not that field's input.
#[test]
fn an_overlay_above_a_field_does_not_check_the_field() {
    let dir = tempfile::tempdir().expect("test tmpdir");
    let context = crate::context::test_support::test_app_context(dir.path());
    let mut screen = TokensScreen::new(&context, TokensSubscreen::TokenCreator);
    screen.creator_workspace.draft.names[0].singular.clear();
    screen.creator_workspace.draft.names[0].plural.clear();
    // Where the overlay's button is, and its step: each step's button is new.
    let overlay = std::rc::Rc::new(std::cell::Cell::new(None::<(egui::Pos2, u8)>));
    let at = overlay.clone();
    let mut harness = crate::test_support::harness_builder_with_app_fonts()
        .with_size(egui::vec2(1260.0, 780.0))
        .build_ui_state(
            move |ui, screen: &mut TokensScreen| {
                let _ = screen.render_token_workspace(&ui.ctx().clone(), ui);
                if let Some((position, step)) = at.get() {
                    egui::Area::new(egui::Id::unique("overlay"))
                        .order(egui::Order::Foreground)
                        .fixed_pos(position)
                        .show(ui.ctx(), |ui| {
                            ui.push_id(step, |ui| ui.button("Cancel").request_focus())
                        });
                }
            },
            screen,
        );
    harness.run();
    let position = token_name(&harness).rect().center();
    for step in 1..=2 {
        overlay.set(Some((position, step)));
        harness.run();
        assert!(
            harness
                .get_by_role_and_label(Role::Button, "Cancel")
                .is_focused()
        );
    }
    overlay.set(None);
    harness.run();
    assert!(
        harness
            .query_by_label("Enter both the singular and plural token names.")
            .is_none(),
        "the untouched names stay quiet"
    );
    harness.get_by_label("1  Basics");
}

#[test]
fn revealing_a_marked_step_keeps_the_selected_step_in_view() {
    let (mut harness, _dir) = creator(Section::Distribution, NARROW);
    harness.state_mut().creator_workspace.draft.once_enabled = true;
    harness.run();
    const AMOUNT: &str = "Amount per identity";
    harness
        .get_by_role_and_label(Role::TextInput, AMOUNT)
        .focus();
    harness.run();
    harness
        .get_by_role_and_label(Role::TextInput, AMOUNT)
        .set_text_value_accesskit("0");
    harness.run();
    harness.state_mut().creator_workspace.section = Section::Documents;
    harness.run();
    assert!(tab_in_view(
        &harness,
        "3  Distribution, needs a correction",
        NARROW
    ));
    assert!(
        tab_in_view(&harness, "6  Search & documents", NARROW),
        "the selected step stays visible when both fit"
    );
}

#[test]
fn a_stepwise_phase_problem_leads_to_the_phases() {
    use crate::model::token_creator::DraftIssue;
    use crate::model::token_creator::amount::TokenAmountInput;
    use crate::model::token_creator::distributions::FunctionKind;
    let (mut harness, _dir) = creator(Section::Review, 1260.0);
    let recurring = &mut harness.state_mut().creator_workspace.draft.recurring;
    recurring.enabled = true;
    recurring.function = FunctionKind::Stepwise;
    recurring.functions[FunctionKind::Stepwise as usize].steps = vec![
        ("1".into(), TokenAmountInput::tokens("1")),
        ("1".into(), TokenAmountInput::tokens("2")),
    ];
    let source = problem_of(&harness, DraftField::RecurringFunction);
    assert!(matches!(source.issue, DraftIssue::DuplicateStep));
    report_failed_check(&mut harness, source);

    assert_eq!(
        harness.state().creator_workspace.section,
        Section::Distribution
    );
    assert!(
        harness.state().creator_workspace.problems.arrive.is_none(),
        "the recurring block is where the problem leads"
    );
    assert!(
        harness.ctx.memory(|memory| memory.focused()).is_some(),
        "an input of the recurring block holds focus"
    );
}

#[test]
fn the_banner_goes_when_its_field_fails_for_another_reason() {
    let (mut harness, _dir) = creator(Section::Review, 1260.0);
    let draft = &mut harness.state_mut().creator_workspace.draft;
    draft.initial.text = "1000".into();
    draft.no_maximum = false;
    draft.maximum.text = "1".into();
    let source = problem_of(&harness, DraftField::MaximumSupply);
    report_failed_check(&mut harness, source);
    let below_initial = |harness: &Harness<'static, TokensScreen>| {
        global_banner_texts(&harness.ctx)
            .iter()
            .any(|text| text.contains(BELOW_INITIAL))
    };
    assert!(below_initial(&harness));

    const MAXIMUM: &str = "Maximum outstanding supply";
    harness
        .get_by_role_and_label(Role::TextInput, MAXIMUM)
        .focus();
    harness.run();
    harness
        .get_by_role_and_label(Role::TextInput, MAXIMUM)
        .set_text_value_accesskit("abc");
    harness.run();
    harness.key_press(egui::Key::Tab);
    harness.run();
    assert!(
        harness
            .state()
            .creator_workspace
            .problems
            .marks(Section::Supply)
    );
    assert!(
        !below_initial(&harness),
        "the banner does not describe a problem the field no longer has"
    );
}

#[test]
fn fixing_a_draft_checked_out_of_view_retires_its_banner() {
    use crate::backend_task::tokens::TokenTask;
    use crate::ui::task_feedback::{self, Feedback, ResultDelivery};
    const FALLBACK: &str = "needs a correction. Open Token Creator";
    let (mut harness, _dir) = creator(Section::Basics, 1260.0);
    let ctx = harness.ctx.clone();
    let screen = harness.state_mut();
    let network = screen.app_context.network;
    let owner = Identifier::from([7; 32]);
    screen.selected_identity = Some(crate::context::test_support::bare_user_identity(
        owner, network,
    ));
    screen.creator_workspace.draft.names[0].singular = "Bad Name".into();
    let checked = screen.creator_workspace.draft.clone();
    let source = checked
        .parse(owner, network, PlatformVersion::latest(), 0)
        .expect_err("a token name with a space is invalid");
    let task = BackendTask::TokenTask(Box::new(TokenTask::PrepareTokenCreation {
        draft: Box::new(checked.clone()),
        owner,
        signing_key: Box::new(
            dash_sdk::platform::IdentityPublicKey::default_versioned(PlatformVersion::latest())
                .expect("a test key"),
        ),
    }));
    let request = BackendTaskContext::for_dispatch_on(&task, network);
    screen.creator_workspace.pending = Some(request.clone());
    screen.creator_workspace.pending_draft = Some((owner, checked));
    let error = TaskError::InvalidTokenDraft {
        source: Box::new(source),
    };
    // The check settles while another screen is in view.
    let feedback = Feedback {
        ctx: &ctx,
        active_network: network,
        contexts: &Default::default(),
        delivery: ResultDelivery {
            sender_in_view: false,
            sender_gone: false,
        },
    };
    assert!(task_feedback::on_error(&feedback, &request, &error));
    screen.display_backend_task_error(&request, &error);
    harness.run();
    let fallback = |harness: &Harness<'static, TokensScreen>| {
        global_banner_texts(&harness.ctx)
            .iter()
            .any(|text| text.contains(FALLBACK))
    };
    assert!(fallback(&harness));

    set_token_name(&mut harness, "GoodName");
    assert!(
        !fallback(&harness),
        "the banner raised out of view goes once the draft changes"
    );
}

#[test]
fn a_policy_problem_focuses_the_first_policy_choice() {
    use crate::model::token_creator::Policy;
    let (mut harness, _dir) = creator(Section::Review, 1260.0);
    harness.state_mut().creator_workspace.draft.policy = Policy::Unselected;
    let source = problem_of(&harness, DraftField::StartingPolicy);
    report_failed_check(&mut harness, source);

    assert_eq!(harness.state().creator_workspace.section, Section::Basics);
    assert!(
        harness
            .get_by_role_and_label(Role::Button, "Compare fixed example")
            .is_focused()
    );
    assert!(
        harness.state().creator_workspace.draft.policy == Policy::Unselected,
        "focusing a choice selects nothing"
    );
}

#[test]
fn a_rule_with_a_problem_is_shown_whatever_the_filter() {
    use crate::model::token_creator::rules::{ActorDraft, RuleKind};
    use crate::ui::state::token_creator::RuleFilter;
    let (mut harness, _dir) = creator(Section::Review, 1260.0);
    let workspace = &mut harness.state_mut().creator_workspace;
    workspace.rule_filter = RuleFilter::Changeable;
    let rule = workspace.draft.permissions.get_mut(RuleKind::Mint);
    rule.performer = ActorDraft::Identity("not an identity".into());
    rule.administrator = ActorDraft::NoOne;
    let source = problem_of(&harness, DraftField::Rule(RuleKind::Mint));
    let issue = source.to_string();
    report_failed_check(&mut harness, source);

    assert_eq!(harness.state().creator_workspace.section, Section::Supply);
    harness.get_by_label(&issue);
    assert!(
        harness.state().creator_workspace.problems.arrive.is_none(),
        "the rule is where the problem leads"
    );
}

#[test]
fn a_default_recipient_problem_focuses_the_recipient_chooser() {
    use crate::model::token_creator::Recipient;
    use crate::model::token_creator::rules::{ActorDraft, RuleKind};
    let (mut harness, _dir) = creator(Section::Review, 1260.0);
    let draft = &mut harness.state_mut().creator_workspace.draft;
    draft.mint_recipient = Recipient::None;
    draft.permissions.allow_mint_recipient_choice = false;
    draft.permissions.get_mut(RuleKind::Override).performer = ActorDraft::Owner;
    let source = problem_of(&harness, DraftField::DefaultMintRecipient);
    report_failed_check(&mut harness, source);

    assert_eq!(harness.state().creator_workspace.section, Section::Supply);
    assert!(
        harness
            .get_by_role_and_label(Role::ComboBox, "Recipient")
            .is_focused()
    );
}

/// The `index`-th input labelled `label`.
fn nth_input<'a>(
    harness: &'a Harness<'static, TokensScreen>,
    role: Role,
    label: &'a str,
    index: usize,
) -> egui_kittest::Node<'a> {
    harness
        .query_all_by_role_and_label(role, label)
        .nth(index)
        .unwrap_or_else(|| panic!("input {index} labelled {label} is shown"))
}

/// Runs one more frame: after `Harness::run`, egui can still report the
/// widget rects from before the last scroll.
fn settle(harness: &mut Harness<'static, TokensScreen>) {
    harness.step();
}

/// Whether `node` shows whole: the editor's scroll view clips nothing of it.
/// Call [`settle`] first.
fn whole_in_view(harness: &Harness<'static, TokensScreen>, node: &egui_kittest::Node<'_>) -> bool {
    // SAFETY: the value is an egui `Id` that egui itself gave to AccessKit.
    let id = unsafe { egui::Id::from_high_entropy_bits(node.accesskit_node().locate().0.0) };
    harness
        .ctx
        .read_response(id)
        .is_some_and(|input| input.interact_rect.contains_rect(input.rect))
}

/// Whether the `index`-th input labelled `label` holds focus and shows whole
/// in the editor.
fn nth_input_focused_in_view(
    harness: &mut Harness<'static, TokensScreen>,
    role: Role,
    label: &str,
    index: usize,
) -> bool {
    settle(harness);
    let node = nth_input(harness, role, label, index);
    node.is_focused() && whole_in_view(harness, &node)
}

#[test]
fn a_name_problem_in_a_later_language_leads_to_that_input() {
    use crate::model::token_creator::NameDraft;
    let (mut harness, _dir) = creator(Section::Review, 1260.0);
    harness
        .state_mut()
        .creator_workspace
        .draft
        .names
        .push(NameDraft {
            language: "es".into(),
            singular: "Credito".into(),
            plural: String::new(),
            searchable: false,
        });
    let source = problem_of(&harness, DraftField::TokenNames);
    report_failed_check(&mut harness, source);

    assert_eq!(harness.state().creator_workspace.section, Section::Basics);
    assert!(nth_input_focused_in_view(
        &mut harness,
        Role::TextInput,
        "Plural name",
        1
    ));

    // The banner leads back to the same input.
    harness.get_by_label_contains("Continue:").click();
    harness.run();
    harness
        .get_by_role_and_label(Role::Button, "Go to Basics")
        .click();
    harness.run();
    assert!(nth_input_focused_in_view(
        &mut harness,
        Role::TextInput,
        "Plural name",
        1
    ));
}

#[test]
fn a_blank_plural_name_leads_to_the_plural_name() {
    let (mut harness, _dir) = creator(Section::Review, 1260.0);
    harness.state_mut().creator_workspace.draft.names[0]
        .plural
        .clear();
    let source = problem_of(&harness, DraftField::TokenNames);
    report_failed_check(&mut harness, source);
    assert!(plural_name(&harness).is_focused());
}

#[test]
fn a_recurring_problem_leads_to_its_parameter_or_phase() {
    use crate::model::token_creator::amount::TokenAmountInput;
    use crate::model::token_creator::distributions::{FunctionKind, Parameter};
    let (mut harness, _dir) = creator(Section::Review, 1260.0);
    let recurring = &mut harness.state_mut().creator_workspace.draft.recurring;
    recurring.enabled = true;
    recurring.function = FunctionKind::Linear;
    recurring.functions[FunctionKind::Linear as usize] =
        crate::model::token_creator::distributions::FunctionDraft::example(FunctionKind::Linear);
    recurring.functions[FunctionKind::Linear as usize]
        .values
        .insert(Parameter::A, "not a number".into());
    let source = problem_of(&harness, DraftField::RecurringFunction);
    assert_eq!(source.field, DraftField::FunctionParameter(Parameter::A));
    report_failed_check(&mut harness, source);
    assert_eq!(
        harness.state().creator_workspace.section,
        Section::Distribution
    );
    assert!(nth_input_focused_in_view(
        &mut harness,
        Role::TextInput,
        Parameter::A.label(),
        0
    ));

    let recurring = &mut harness.state_mut().creator_workspace.draft.recurring;
    recurring.function = FunctionKind::Stepwise;
    recurring.functions[FunctionKind::Stepwise as usize].steps = vec![
        ("1".into(), TokenAmountInput::tokens("1")),
        ("2".into(), TokenAmountInput::tokens("x")),
    ];
    harness.state_mut().creator_workspace.section = Section::Review;
    harness.run();
    let source = problem_of(&harness, DraftField::RecurringFunction);
    report_failed_check(&mut harness, source);
    assert!(nth_input_focused_in_view(
        &mut harness,
        Role::TextInput,
        "Amount until the next phase",
        1
    ));
}

#[test]
fn a_scheduled_problem_leads_to_the_input_of_its_row() {
    use crate::model::token_creator::amount::TokenAmountInput;
    use crate::model::token_creator::{Recipient, ScheduleDraft};
    let (mut harness, _dir) = creator(Section::Review, 1260.0);
    let draft = &mut harness.state_mut().creator_workspace.draft;
    draft.scheduled_enabled = true;
    for (id, amount) in [(0, "1"), (1, "0")] {
        draft.scheduled.push(ScheduleDraft {
            id,
            timestamp: Some(4_000_000_000_000 + id * 60_000),
            recipient: Recipient::Owner,
            amount: TokenAmountInput::tokens(amount),
        });
    }
    harness.state_mut().creator_workspace.next_schedule_id = 2;
    let source = problem_of(&harness, DraftField::ScheduledAllocation);
    report_failed_check(&mut harness, source);
    assert!(nth_input_focused_in_view(
        &mut harness,
        Role::TextInput,
        "Scheduled amount",
        1
    ));

    harness.state_mut().creator_workspace.draft.scheduled[1].amount = TokenAmountInput::tokens("1");
    harness.state_mut().creator_workspace.draft.scheduled[1].timestamp = Some(0);
    harness.state_mut().creator_workspace.section = Section::Review;
    harness.run();
    let source = problem_of(&harness, DraftField::ScheduledAllocation);
    report_failed_check(&mut harness, source);
    let dates: Vec<_> = harness
        .query_all_by(|node| {
            node.role() == Role::TextInput
                && node
                    .label()
                    .is_some_and(|label| label.starts_with("Allocation date and time ("))
        })
        .collect();
    assert_eq!(dates.len(), 2);
    assert!(dates[1].is_focused());
}

#[test]
fn a_group_problem_leads_to_the_input_of_its_group_and_member() {
    use crate::model::token_creator::groups::GroupDraft;
    use crate::model::token_creator::rules::ActorDraft;
    use dash_sdk::dpp::platform_value::string_encoding::Encoding;
    let (mut harness, _dir) = creator(Section::Groups, 1260.0);
    let draft = &mut harness.state_mut().creator_workspace.draft;
    let member = |byte| Identifier::from([byte; 32]).to_string(Encoding::Base58);
    draft.groups = vec![GroupDraft::new(0), GroupDraft::new(3)];
    for (group, byte) in draft.groups.iter_mut().zip([1, 3]) {
        group.members[0].identity = member(byte);
        group.members[1].identity = member(byte + 1);
    }
    draft.groups[1].members[1].identity = "not an identity".into();
    harness.run();
    settle(&mut harness);
    assert!(
        !whole_in_view(
            &harness,
            &nth_input(&harness, Role::TextInput, "Member identity ID", 3)
        ),
        "the input starts below the editor's view"
    );
    let source = problem_of(&harness, DraftField::Groups);
    report_failed_check(&mut harness, source);
    assert_eq!(harness.state().creator_workspace.section, Section::Groups);
    assert!(nth_input_focused_in_view(
        &mut harness,
        Role::TextInput,
        "Member identity ID",
        3
    ));

    let draft = &mut harness.state_mut().creator_workspace.draft;
    draft.groups[1].members[1].identity = member(4);
    draft.permissions.main_group_change = ActorDraft::Group(9);
    harness.state_mut().creator_workspace.section = Section::Review;
    harness.run();
    let source = problem_of(&harness, DraftField::MainGroupReplacement);
    report_failed_check(&mut harness, source);
    assert!(nth_input_focused_in_view(
        &mut harness,
        Role::ComboBox,
        "Who can change the main group",
        0
    ));
}

/// Two groups; the second is where the problem is.
fn two_groups(harness: &mut Harness<'static, TokensScreen>) {
    use crate::model::token_creator::groups::GroupDraft;
    use dash_sdk::dpp::platform_value::string_encoding::Encoding;
    let draft = &mut harness.state_mut().creator_workspace.draft;
    let member = |byte| Identifier::from([byte; 32]).to_string(Encoding::Base58);
    draft.groups = vec![GroupDraft::new(0), GroupDraft::new(3)];
    for (group, byte) in draft.groups.iter_mut().zip([1, 3]) {
        group.members[0].identity = member(byte);
        group.members[1].identity = member(byte + 1);
    }
}

#[test]
fn a_member_power_over_the_requirement_leads_to_that_power() {
    let (mut harness, _dir) = creator(Section::Review, 1260.0);
    two_groups(&mut harness);
    harness.state_mut().creator_workspace.draft.groups[1].members[1].weight = "3".into();
    let source = problem_of(&harness, DraftField::Groups);
    report_failed_check(&mut harness, source);
    assert!(nth_input_focused_in_view(
        &mut harness,
        Role::TextInput,
        "Power",
        3
    ));
}

#[test]
fn a_group_with_too_few_members_leads_to_add_member() {
    let (mut harness, _dir) = creator(Section::Review, 1260.0);
    two_groups(&mut harness);
    let group = &mut harness.state_mut().creator_workspace.draft.groups[1];
    group.members.remove(0);
    group.threshold = "1".into();
    let source = problem_of(&harness, DraftField::Groups);
    report_failed_check(&mut harness, source);
    assert!(nth_input_focused_in_view(
        &mut harness,
        Role::Button,
        "Add member",
        1
    ));
}

#[test]
fn an_evonode_interval_problem_leads_to_the_epochs_choice() {
    use crate::model::token_creator::{IntervalKind, Recipient};
    let (mut harness, _dir) = creator(Section::Review, 1260.0);
    let recurring = &mut harness.state_mut().creator_workspace.draft.recurring;
    recurring.enabled = true;
    recurring.recipient = Recipient::EvoNodes;
    recurring.interval_kind = IntervalKind::Blocks;
    recurring.interval = "1000".into();
    let source = problem_of(&harness, DraftField::RecurringInterval);
    report_failed_check(&mut harness, source);
    assert!(nth_input_focused_in_view(
        &mut harness,
        Role::Button,
        "Platform epochs",
        0
    ));
}

#[test]
fn an_allocation_expired_before_broadcast_leads_to_its_date() {
    use crate::model::token_creator::amount::TokenAmountInput;
    use crate::model::token_creator::contract::{canonical_contract, validate_submission_time};
    use crate::model::token_creator::{Recipient, ScheduleDraft};
    let (mut harness, _dir) = creator(Section::Review, 1260.0);
    let owner = Identifier::from([7; 32]);
    let draft = &mut harness.state_mut().creator_workspace.draft;
    draft.scheduled_enabled = true;
    for (id, timestamp) in [(0, 4_000_000_060_000), (1, 4_000_000_000_000)] {
        draft.scheduled.push(ScheduleDraft {
            id,
            timestamp: Some(timestamp),
            recipient: Recipient::Owner,
            amount: TokenAmountInput::tokens("1"),
        });
    }
    harness.state_mut().creator_workspace.next_schedule_id = 2;
    let screen = harness.state();
    let version = PlatformVersion::latest();
    let params = screen
        .creator_workspace
        .draft
        .parse(owner, screen.app_context.network, version, 0)
        .expect("the allocations are valid when prepared");
    let contract = canonical_contract(owner, 1, params, version).expect("a contract");
    let source = validate_submission_time(&contract, 4_000_000_030_000)
        .expect_err("the second row's allocation expired during review");
    report_failed_check(&mut harness, source);
    settle(&mut harness);
    let dates: Vec<_> = harness
        .query_all_by(|node| {
            node.role() == Role::TextInput
                && node
                    .label()
                    .is_some_and(|label| label.starts_with("Allocation date and time ("))
        })
        .collect();
    assert_eq!(dates.len(), 2);
    assert!(dates[1].is_focused());
    assert!(whole_in_view(&harness, &dates[1]));
}

#[test]
fn inputs_are_recorded_as_targets_only_while_a_problem_is_followed() {
    let (mut harness, _dir) = creator(Section::Groups, 1260.0);
    two_groups(&mut harness);
    harness.run();
    let recorded = |harness: &Harness<'static, TokensScreen>| {
        harness.ctx.data_mut(|data| {
            data.get_temp::<super::Targets>(egui::Id::unique(super::TARGETS))
                .map_or(0, |targets| targets.len())
        })
    };
    assert_eq!(recorded(&harness), 0, "no problem is being followed");

    harness.state_mut().creator_workspace.draft.groups[1].members[1].weight = "3".into();
    let source = problem_of(&harness, DraftField::Groups);
    report_failed_check(&mut harness, source);
    assert!(nth_input_focused_in_view(
        &mut harness,
        Role::TextInput,
        "Power",
        3
    ));
    assert_eq!(recorded(&harness), 0, "the followed problem has arrived");
}
