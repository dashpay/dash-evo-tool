//! Step 7 offers Create in the footer; one dialog chooses the owner, checks
//! the settings and pays, and dispatches each request once.

use super::super::{TokensScreen, TokensSubscreen};
use crate::app::AppAction;
use crate::backend_task::tokens::TokenTask;
use crate::backend_task::{BackendTask, BackendTaskContext};
use crate::model::token_creator::registration::{
    PreparedRegistration, RegistrationOutcome, RegistrationRecord, RegistrationStatus,
};
use crate::model::token_creator::{Section, TokenDraft};
use crate::ui::components::MessageBanner;
use crate::ui::components::message_banner::global_banner_texts;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::version::PlatformVersion;
use dash_sdk::platform::Identifier;
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

const TITLE: &str = "Create your token";
const WAIT: &str = "Wait for the current request to finish.";
const CHOOSE_OWNER: &str = "Choose an identity and an available authentication key.";
const CONFIRM: &str = "Confirm that you reviewed the settings.";
const LOW_BALANCE: &str =
    "Add credits to this identity, then go back to the owner and check again.";
const PAY: &str = "Create token and pay fees";
const REVIEWED: &str = "I reviewed the amounts, recipients, permissions and irreversible settings.";

type Actions = Rc<RefCell<Vec<AppAction>>>;

/// Frames for the dialog to finish opening its sections; a running request's
/// spinner never lets the harness settle on its own.
const SETTLE: usize = 15;

struct Creator {
    harness: Harness<'static, TokensScreen>,
    actions: Actions,
    _dir: tempfile::TempDir,
}

fn screen(context: &Arc<crate::context::AppContext>) -> TokensScreen {
    let mut screen = TokensScreen::new(context, TokensSubscreen::TokenCreator);
    screen.creator_workspace.draft = TokenDraft::example(false);
    screen.creator_workspace.draft.reconcile_policy();
    screen.creator_workspace.section = Section::Review;
    screen.creator_workspace.recovery_loaded = true;
    screen
}

/// The creator as the app renders it: banners, the workspace, then the
/// wallet unlock prompt.
fn creator(dir: tempfile::TempDir, screen: TokensScreen, size: egui::Vec2) -> Creator {
    let actions = Actions::default();
    let seen = actions.clone();
    let mut harness = crate::test_support::harness_builder_with_app_fonts()
        .with_size(size)
        .build_ui_state(
            move |ui, screen: &mut TokensScreen| {
                MessageBanner::show_global(ui);
                let action = screen.render_token_workspace(&ui.ctx().clone(), ui);
                if !matches!(action, AppAction::None) {
                    seen.borrow_mut().push(action);
                }
                if screen.wallet_unlock_popup.is_open()
                    && let Some(wallet) = &screen.selected_wallet
                {
                    screen
                        .wallet_unlock_popup
                        .show(ui.ctx(), wallet, &screen.app_context);
                }
            },
            screen,
        );
    harness.run_steps(SETTLE);
    Creator {
        harness,
        actions,
        _dir: dir,
    }
}

fn context() -> (tempfile::TempDir, Arc<crate::context::AppContext>) {
    let dir = tempfile::tempdir().expect("test tmpdir");
    let context = crate::context::test_support::test_app_context(dir.path());
    (dir, context)
}

fn prepared(context: &crate::context::AppContext, owner: Identifier) -> PreparedRegistration {
    let version = context.platform_version();
    let draft = TokenDraft::example(false);
    let contract = crate::model::token_creator::contract::canonical_contract(
        owner,
        3,
        draft
            .parse(owner, context.network, version, 0)
            .expect("valid"),
        version,
    )
    .expect("valid contract");
    PreparedRegistration {
        contract,
        nonce: 3,
        key: dash_sdk::platform::IdentityPublicKey::default_versioned(version).expect("key"),
        network: context.network,
        protocol_version: version.protocol_version,
        alias: "Fixture".into(),
        registration_cost: 1,
        owner_balance: 2,
    }
}

/// An owner with a signing key, chosen in the creator.
fn with_owner(context: &Arc<crate::context::AppContext>) -> TokensScreen {
    let owner = Identifier::from([17; 32]);
    let identity =
        crate::context::test_support::user_identity_with_signing_key(owner, context.network, true);
    let mut screen = screen(context);
    screen.selected_key = Some(identity.identity.public_keys()[&1].clone());
    screen.identities.insert(owner, identity.clone());
    screen.selected_identity = Some(identity);
    screen
}

/// The owner's checked settings, waiting for the final confirmation.
fn checked(context: &Arc<crate::context::AppContext>) -> TokensScreen {
    let mut screen = with_owner(context);
    let mut prepared = prepared(context, Identifier::from([17; 32]));
    prepared.key = screen.selected_key.clone().expect("key");
    screen.creator_workspace.prepared = Some(prepared);
    screen.creator_workspace.reviewed_draft = Some(screen.creator_workspace.draft.clone());
    screen.creator_workspace.creating = true;
    screen
}

fn button<'a>(
    harness: &'a Harness<'static, TokensScreen>,
    label: &'a str,
) -> egui_kittest::Node<'a> {
    harness.get_by_role_and_label(Role::Button, label)
}

fn enabled(harness: &Harness<'static, TokensScreen>, label: &str) -> bool {
    !button(harness, label).accesskit_node().is_disabled()
}

fn tasks(actions: &Actions) -> Vec<TokenTask> {
    actions
        .borrow()
        .iter()
        .filter_map(|action| match action {
            AppAction::BackendTask(BackendTask::TokenTask(task))
            | AppAction::BackendTaskWithContext {
                task: BackendTask::TokenTask(task),
                ..
            } => Some(task.as_ref().clone()),
            _ => None,
        })
        .collect()
}

fn click(harness: &mut Harness<'static, TokensScreen>, label: &str) {
    button(harness, label).click();
    harness.run_steps(SETTLE);
}

#[test]
fn review_offers_create_in_the_footer() {
    let (dir, context) = context();
    let creator = creator(dir, screen(&context), egui::vec2(1260.0, 780.0));
    assert!(enabled(&creator.harness, "Create"));
    assert!(creator.harness.query_by_label(TITLE).is_none());
}

#[test]
fn create_with_a_problem_leads_to_the_field_instead_of_the_dialog() {
    let (dir, context) = context();
    let mut screen = screen(&context);
    screen.creator_workspace.draft.names[0].singular = "Bad Name".into();
    let mut creator = creator(dir, screen, egui::vec2(1260.0, 780.0));
    click(&mut creator.harness, "Create");

    let harness = &creator.harness;
    assert!(harness.query_by_label(TITLE).is_none());
    assert_eq!(harness.state().creator_workspace.section, Section::Basics);
    assert!(
        global_banner_texts(&harness.ctx)
            .iter()
            .any(|text| text.starts_with("The Basics step needs a correction.")),
        "{:?}",
        global_banner_texts(&harness.ctx)
    );
    harness.get_by_label("1  Basics, needs a correction");
    assert!(tasks(&creator.actions).is_empty());
}

#[test]
fn create_opens_the_dialog_when_only_the_selected_owner_conflicts() {
    use crate::model::token_creator::{Recipient, ScheduleDraft, amount::TokenAmountInput};
    use dash_sdk::dpp::platform_value::string_encoding::Encoding;
    let (dir, context) = context();
    let mut screen = with_owner(&context);
    let owner = Identifier::from([17; 32]);
    let draft = &mut screen.creator_workspace.draft;
    draft.scheduled_enabled = true;
    for (id, recipient) in [
        Recipient::Owner,
        Recipient::Identity(owner.to_string(Encoding::Base58)),
    ]
    .into_iter()
    .enumerate()
    {
        draft.scheduled.push(ScheduleDraft {
            id: id as u64,
            timestamp: Some(4_000_000_000_000),
            recipient,
            amount: TokenAmountInput::tokens("1"),
        });
    }
    draft.reconcile_policy();
    let mut creator = creator(dir, screen, egui::vec2(1260.0, 780.0));
    click(&mut creator.harness, "Create");

    // The dialog lets the user choose another owner; Continue checks the chosen one.
    let harness = &creator.harness;
    harness.get_by_label(TITLE);
    assert_eq!(harness.state().creator_workspace.section, Section::Review);
    assert!(
        global_banner_texts(&harness.ctx).is_empty(),
        "{:?}",
        global_banner_texts(&harness.ctx)
    );
}

#[test]
fn owner_rows_are_checked_against_the_owner_continue_checked() {
    use crate::backend_task::error::TaskError;
    use crate::model::token_creator::{
        DraftError, DraftField, DraftIssue, Recipient, ScheduleDraft, amount::TokenAmountInput,
    };
    use dash_sdk::dpp::platform_value::string_encoding::Encoding;
    let (dir, context) = context();
    let mut screen = with_owner(&context);
    let owner = Identifier::from([17; 32]);
    let before = screen.creator_workspace.draft.clone();
    let draft = &mut screen.creator_workspace.draft;
    draft.scheduled_enabled = true;
    for (id, recipient) in [
        Recipient::Owner,
        Recipient::Identity(owner.to_string(Encoding::Base58)),
    ]
    .into_iter()
    .enumerate()
    {
        draft.scheduled.push(ScheduleDraft {
            id: id as u64,
            timestamp: Some(4_000_000_000_000),
            recipient,
            amount: TokenAmountInput::tokens("1"),
        });
    }
    draft.reconcile_policy();
    // A shown schedule problem is checked again once the draft has changed.
    let empty = DraftError::new(
        Section::Distribution,
        DraftField::ScheduledAllocation,
        DraftIssue::EmptySchedule,
    );
    let message = empty.to_string();
    screen
        .creator_workspace
        .problems
        .report(&empty, (Some(owner), before), message, false);
    let mut creator = creator(dir, screen, egui::vec2(1260.0, 780.0));
    let shown = |harness: &Harness<'static, TokensScreen>| {
        harness
            .state()
            .creator_workspace
            .problems
            .problem(&[DraftField::ScheduledAllocation])
            .map(str::to_owned)
    };
    // The preselected identity is not the owner yet: the dialog chooses it.
    assert_eq!(shown(&creator.harness), None);

    click(&mut creator.harness, "Create");
    click(&mut creator.harness, "Continue");
    let request = creator
        .harness
        .state()
        .creator_workspace
        .pending
        .clone()
        .expect("Continue checks the owner");
    let duplicate = DraftError::new(
        Section::Distribution,
        DraftField::ScheduledAllocation,
        DraftIssue::DuplicateSchedule,
    );
    let expected = duplicate.to_string();
    creator.harness.state_mut().workspace_error(
        &request,
        &TaskError::InvalidTokenDraft {
            source: Box::new(duplicate),
        },
    );
    creator.harness.run_steps(SETTLE);
    let banners = global_banner_texts(&creator.harness.ctx);
    assert!(!banners.is_empty());
    creator.harness.state_mut().creator_workspace.section = Section::Review;
    creator.harness.run_steps(SETTLE);
    click(&mut creator.harness, "Create");
    creator.harness.get_by_label(TITLE);
    assert!(enabled(&creator.harness, "Continue"));
    assert_eq!(global_banner_texts(&creator.harness.ctx), banners);
    assert_eq!(shown(&creator.harness).as_deref(), Some(expected.as_str()));
    assert!(
        creator
            .harness
            .state()
            .creator_workspace
            .problems
            .marks(Section::Distribution)
    );
    click(&mut creator.harness, "Cancel");
    creator
        .harness
        .state_mut()
        .creator_workspace
        .draft
        .description = "Edited".into();
    creator.harness.run_steps(SETTLE);
    assert_eq!(
        shown(&creator.harness),
        Some(expected),
        "the owner Continue checked keeps its problem"
    );
    click(&mut creator.harness, "Create");
    assert_eq!(global_banner_texts(&creator.harness.ctx), banners);
    let other = Identifier::from([18; 32]);
    let identity =
        crate::context::test_support::user_identity_with_signing_key(other, context.network, true);
    let screen = creator.harness.state_mut();
    screen.identities.insert(other, identity.clone());
    screen.selected_key = Some(identity.identity.public_keys()[&1].clone());
    screen.selected_identity = Some(identity);
    creator.harness.run_steps(SETTLE);
    assert_eq!(shown(&creator.harness), None);
    assert!(global_banner_texts(&creator.harness.ctx).is_empty());
    click(&mut creator.harness, "Continue");
    assert!(matches!(tasks(&creator.actions).last(),
        Some(TokenTask::PrepareTokenCreation { owner, .. }) if *owner == other));
}

/// The creator after Continue reported an unavailable group member for
/// `checked`, a problem only the check before payment judges.
fn missing_member(context: &Arc<crate::context::AppContext>, edited: bool) -> TokensScreen {
    use crate::backend_task::error::TaskError;
    use crate::model::token_creator::{DraftError, DraftField, DraftIssue};
    let source = || {
        DraftError::new(
            Section::Groups,
            DraftField::GroupMemberIdentity,
            DraftIssue::GroupMemberNotFound {
                identity: Identifier::from([5; 32]),
            },
        )
    };
    let mut screen = screen(context);
    let mut checked = screen.creator_workspace.draft.clone();
    if edited {
        checked.description = "Before the correction".into();
    }
    let message = TaskError::InvalidTokenDraft {
        source: Box::new(source()),
    }
    .to_string();
    screen
        .creator_workspace
        .problems
        .report(&source(), (None, checked), message, false);
    screen
}

#[test]
fn a_passing_create_clears_the_problems_of_an_edited_draft() {
    let (dir, context) = context();
    let mut creator = creator(
        dir,
        missing_member(&context, true),
        egui::vec2(1260.0, 780.0),
    );
    assert!(!global_banner_texts(&creator.harness.ctx).is_empty());
    click(&mut creator.harness, "Create");

    let harness = &creator.harness;
    harness.get_by_label(TITLE);
    assert!(
        global_banner_texts(&harness.ctx).is_empty(),
        "{:?}",
        global_banner_texts(&harness.ctx)
    );
    assert!(
        !harness
            .state()
            .creator_workspace
            .problems
            .marks(Section::Groups)
    );
}

#[test]
fn a_passing_create_keeps_a_problem_it_cannot_check() {
    let (dir, context) = context();
    let mut creator = creator(
        dir,
        missing_member(&context, false),
        egui::vec2(1260.0, 780.0),
    );
    let banners = global_banner_texts(&creator.harness.ctx);
    assert!(!banners.is_empty());
    click(&mut creator.harness, "Create");

    // The dialog opens so Continue can check the member again.
    let harness = &creator.harness;
    harness.get_by_label(TITLE);
    assert_eq!(global_banner_texts(&harness.ctx), banners);
    assert!(
        harness
            .state()
            .creator_workspace
            .problems
            .marks(Section::Groups)
    );
}

/// The whole-draft offline check judges the document types, so a passing
/// Create clears an old document problem although the draft is unchanged.
#[test]
fn a_passing_create_clears_a_document_problem_the_whole_draft_check_accepts() {
    use crate::model::token_creator::{DraftError, DraftField, DraftIssue};
    let (dir, context) = context();
    let mut screen = screen(&context);
    let error = DraftError::new(
        Section::Documents,
        DraftField::DocumentTypes,
        DraftIssue::Unsigned,
    );
    let draft = screen.creator_workspace.draft.clone();
    screen
        .creator_workspace
        .problems
        .report(&error, (None, draft), error.to_string(), false);
    let mut creator = creator(dir, screen, egui::vec2(1260.0, 780.0));
    click(&mut creator.harness, "Create");

    let harness = &creator.harness;
    harness.get_by_label(TITLE);
    assert!(
        !harness
            .state()
            .creator_workspace
            .problems
            .marks(Section::Documents)
    );
}

#[test]
fn the_dialog_explains_why_it_cannot_continue_without_an_owner() {
    let (dir, context) = context();
    let mut creator = creator(dir, screen(&context), egui::vec2(1260.0, 780.0));
    click(&mut creator.harness, "Create");

    let harness = &creator.harness;
    harness.get_by_label(TITLE);
    assert!(!enabled(harness, "Continue"));
    harness.get_by_label(CHOOSE_OWNER);
    harness.get_by_label("Load identity");
    assert!(tasks(&creator.actions).is_empty());
}

#[test]
fn continue_checks_the_settings_once() {
    let (dir, context) = context();
    let mut creator = creator(dir, with_owner(&context), egui::vec2(1260.0, 780.0));
    click(&mut creator.harness, "Create");
    click(&mut creator.harness, "Continue");
    assert!(!enabled(&creator.harness, "Continue"));
    assert!(creator.harness.query_all_by_label(WAIT).count() >= 1);
    click(&mut creator.harness, "Continue");

    let tasks = tasks(&creator.actions);
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert!(matches!(
        &tasks[0],
        TokenTask::PrepareTokenCreation { owner, .. } if *owner == Identifier::from([17; 32])
    ));
    assert!(
        !enabled(&creator.harness, "Cancel"),
        "the dialog stays while a request runs"
    );
}

#[test]
fn paying_needs_the_confirmation_and_submits_once() {
    let (dir, context) = context();
    let mut creator = creator(dir, checked(&context), egui::vec2(1260.0, 900.0));
    assert!(!enabled(&creator.harness, PAY));
    creator.harness.get_by_label(CONFIRM);

    creator.harness.get_by_label(REVIEWED).click();
    creator.harness.run_steps(SETTLE);
    assert!(enabled(&creator.harness, PAY));
    // Closing withdraws the confirmation; reopening asks for it again.
    click(&mut creator.harness, "Cancel");
    assert!(creator.harness.query_by_label(TITLE).is_none());
    click(&mut creator.harness, "Create");
    assert!(!enabled(&creator.harness, PAY));
    creator.harness.get_by_label(CONFIRM);
    creator.harness.get_by_label(REVIEWED).click();
    creator.harness.run_steps(SETTLE);
    click(&mut creator.harness, PAY);
    click(&mut creator.harness, PAY);

    let tasks = tasks(&creator.actions);
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert!(matches!(&tasks[0], TokenTask::SubmitTokenCreation { .. }));
    assert!(
        !enabled(&creator.harness, "Cancel"),
        "paying cannot be closed"
    );
}

#[test]
fn a_low_balance_blocks_paying_and_offers_credits() {
    let (dir, context) = context();
    let mut screen = checked(&context);
    if let Some(prepared) = screen.creator_workspace.prepared.as_mut() {
        prepared.registration_cost = 5;
    }
    screen.creator_workspace.acknowledged = true;
    let creator = creator(dir, screen, egui::vec2(1260.0, 900.0));
    assert!(!enabled(&creator.harness, PAY));
    creator.harness.get_by_label(LOW_BALANCE);
    button(&creator.harness, "Add identity credits");
}

#[test]
fn an_invalidated_review_shows_the_owner_step_immediately() {
    let (dir, context) = context();
    let mut creator = creator(dir, checked(&context), egui::vec2(1260.0, 900.0));
    let harness = &mut creator.harness;
    let workspace = &mut harness.state_mut().creator_workspace;
    workspace.acknowledged = true;
    workspace.prepared.as_mut().unwrap().protocol_version = 0;
    harness.step();
    assert!(harness.query_by_label("Back to owner").is_none());
    harness.get_by_value(&crate::ui::helpers::format_key_label(
        harness.state().selected_key.as_ref().unwrap(),
    ));
    assert!(enabled(harness, "Continue"));
    assert!(!harness.state().creator_workspace.acknowledged);
    assert!(tasks(&creator.actions).is_empty());
}

#[test]
fn choosing_a_locked_signing_wallet_blocks_continue_immediately() {
    use crate::context::test_support::{identity_across_two_wallets, lock_with_password};
    use crate::ui::helpers::format_key_label;
    let (dir, context) = context();
    let mut screen = screen(&context);
    let (identity, _, locked) = identity_across_two_wallets();
    lock_with_password(&locked);
    let first = identity.identity.public_keys()[&1].clone();
    let second = identity.identity.public_keys()[&2].clone();
    screen
        .identities
        .insert(identity.identity.id(), identity.clone());
    screen.selected_identity = Some(identity);
    screen.selected_key = Some(first.clone());
    screen.creator_workspace.creating = true;
    let mut creator = creator(dir, screen, egui::vec2(1260.0, 900.0));
    let harness = &mut creator.harness;
    assert!(enabled(harness, "Continue"));
    harness.get_by_value(&format_key_label(&first)).click();
    harness.run_steps(SETTLE);
    harness.get_by_label(&format_key_label(&second)).click();
    harness.step();
    assert_eq!(harness.state().selected_key.as_ref(), Some(&second));
    assert!(!enabled(harness, "Continue"));
    button(harness, "Unlock Wallet");
    assert!(tasks(&creator.actions).is_empty());
}

#[test]
fn idle_escape_closes_the_dialog_and_withdraws_confirmation() {
    let (dir, context) = context();
    let mut screen = checked(&context);
    screen.creator_workspace.acknowledged = true;
    let mut creator = creator(dir, screen, egui::vec2(1260.0, 900.0));
    let harness = &mut creator.harness;
    assert!(enabled(harness, PAY));
    harness.key_press(egui::Key::Escape);
    harness.run_steps(SETTLE);
    assert!(!harness.state().creator_workspace.creating);
    assert!(!harness.state().creator_workspace.acknowledged);
    assert!(harness.query_by_label(TITLE).is_none());
    click(harness, "Create");
    assert!(!enabled(harness, PAY));
    harness.get_by_label(CONFIRM);
    assert!(creator.actions.borrow().is_empty());
}

#[test]
fn escape_during_dispatch_keeps_the_request_dialog_open() {
    for label in ["Continue", PAY] {
        let (dir, context) = context();
        let mut screen = if label == PAY {
            checked(&context)
        } else {
            with_owner(&context)
        };
        screen.creator_workspace.creating = true;
        screen.creator_workspace.acknowledged = label == PAY;
        let mut creator = creator(dir, screen, egui::vec2(1260.0, 900.0));
        let harness = &mut creator.harness;
        let pos = button(harness, label).rect().center();
        let pointer = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        harness
            .input_mut()
            .events
            .extend([egui::Event::PointerMoved(pos), pointer(true)]);
        harness.step();
        // The raw release and the next queued key event share one frame.
        harness.input_mut().events.push(pointer(false));
        harness.key_down(egui::Key::Escape);
        harness.run_steps(SETTLE);
        assert_eq!(tasks(&creator.actions).len(), 1, "{label}");
        assert!(harness.state().creator_workspace.pending.is_some());
        assert!(harness.state().creator_workspace.creating, "{label}");
        assert_eq!(harness.state().creator_workspace.acknowledged, label == PAY);
        assert!(!enabled(harness, "Cancel"));
        assert!(!enabled(harness, label));
    }
}

#[test]
fn create_waits_for_a_readable_registration_record() {
    use crate::wallet_backend::{DetKv, kv_test_support::FailingKv};
    let dir = tempfile::tempdir().unwrap();
    let kv = Arc::new(FailingKv::default());
    let context = crate::context::test_support::test_app_context_with_kv(
        dir.path(),
        Arc::new(DetKv::from_store(kv.clone())),
    );
    let mut screen = with_owner(&context);
    screen.creator_workspace.recovery_loaded = false;
    kv.fail_all_reads(true);
    assert!(context.token_registration_record().is_err());
    let log = crate::test_support::CapturedLog::start();
    let warnings = || {
        log.text()
            .matches("Could not read the token creation record")
            .count()
    };
    let mut creator = creator(dir, screen, egui::vec2(1260.0, 780.0));
    let harness = &mut creator.harness;
    assert!(!enabled(harness, "Create"));
    harness.get_by_label(
        "The app could not read the token creation record. Return to Review later to try again.",
    );
    harness.get_by_label(
        "Creation is unavailable until the record can be read. Try opening Review again.",
    );
    click(harness, "Create");
    assert!(harness.query_by_label(TITLE).is_none());
    assert!(tasks(&creator.actions).is_empty());

    assert_eq!(warnings(), 1);
    assert!(log.text().contains("TokenCreatorJournal"));
    kv.fail_all_reads(false);
    harness.run_steps(SETTLE);
    assert!(enabled(harness, "Create"));

    // A later failure after a successful load gets its own warning.
    harness.state_mut().creator_workspace.recovery_loaded = false;
    kv.fail_all_reads(true);
    harness.run_steps(SETTLE);
    assert_eq!(warnings(), 2);
    assert!(!enabled(harness, "Create"));
    kv.fail_all_reads(false);
    harness.run_steps(SETTLE);
    assert!(enabled(harness, "Create"));
    click(harness, "Create");
    harness.get_by_label(TITLE);
}

#[test]
fn a_running_request_or_a_shown_receipt_disables_create_with_its_reason() {
    let (dir, context) = context();
    let mut screen = screen(&context);
    screen.creator_workspace.pending = Some(BackendTaskContext::for_dispatch_on(
        &BackendTask::None,
        context.network,
    ));
    let mut creator = creator(dir, screen, egui::vec2(1260.0, 780.0));
    assert!(!enabled(&creator.harness, "Create"));
    creator.harness.get_by_label(WAIT);

    const UNCONFIRMED: &str = "A previous creation is not confirmed yet. Check its status above.";
    const REPORTED: &str =
        "The network reported a problem with the previous creation. Check its status above.";
    for (status, saved, reason) in [
        (RegistrationStatus::Submitted, false, UNCONFIRMED),
        (RegistrationStatus::Unknown, false, UNCONFIRMED),
        (
            RegistrationStatus::Conflict,
            false,
            "A contract with this ID already exists with different settings. Check its status above.",
        ),
        (RegistrationStatus::ReportedRejection, false, REPORTED),
        (
            RegistrationStatus::ReportedExistingContract,
            false,
            REPORTED,
        ),
        (
            RegistrationStatus::ReportedMissingGroupMember(Identifier::from([20; 32])),
            false,
            REPORTED,
        ),
        (
            RegistrationStatus::Confirmed,
            false,
            "This token was created, but its local receipt is not saved. Choose Restore local receipt, then Create another token.",
        ),
        (
            RegistrationStatus::Confirmed,
            true,
            "This token was created. Choose Create another token to start a new one.",
        ),
    ] {
        let workspace = &mut creator.harness.state_mut().creator_workspace;
        workspace.pending = None;
        let record = RegistrationRecord {
            attempt_id: [5; 32],
            network: context.network,
            owner: Identifier::from([17; 32]),
            contract_id: Identifier::from([18; 32]),
            token_id: Identifier::from([19; 32]),
            nonce: 3,
            key_id: 1,
            protocol_version: PlatformVersion::latest().protocol_version,
            contract_bytes: Vec::new(),
            alias: "Fixture".into(),
            status,
        };
        workspace.outcome = saved.then(|| RegistrationOutcome {
            record: record.clone(),
            local_cache_saved: true,
            journal_saved: true,
        });
        workspace.recovery = Some(record);
        creator.harness.run_steps(SETTLE);
        assert!(!enabled(&creator.harness, "Create"), "{status:?}");
        creator.harness.get_by_label(reason);
        button(&creator.harness, "Create").click();
        creator.harness.run_steps(SETTLE);
        assert!(
            creator.harness.query_by_label(TITLE).is_none(),
            "{status:?}"
        );
    }
    assert!(tasks(&creator.actions).is_empty());
}

#[test]
fn the_dialog_fits_a_small_window_and_the_unlock_prompt_stays_above_it() {
    let (dir, context) = context();
    let mut screen = checked(&context);
    screen.creator_workspace.acknowledged = true;
    let size = egui::vec2(900.0, 500.0);
    let mut creator = creator(dir, screen, size);
    for label in [PAY, "Cancel"] {
        let rect = button(&creator.harness, label).rect();
        assert!(
            rect.top() >= 0.0 && rect.bottom() <= size.y,
            "{label} is reachable: {rect:?}"
        );
    }

    let screen = creator.harness.state_mut();
    screen.selected_wallet = Some(Arc::new(std::sync::RwLock::new(
        crate::model::wallet::test_support::open_wallet(),
    )));
    screen.wallet_open_attempted = true;
    screen.wallet_unlock_popup.open();
    creator.harness.run_steps(SETTLE);
    let dialog = egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("creator_create"));
    let top = creator
        .harness
        .ctx
        .memory(|memory| memory.top_modal_layer());
    assert!(top.is_some_and(|top| top != dialog), "{top:?}");
    creator.harness.state_mut().wallet_unlock_popup.close();
    creator.harness.run_steps(SETTLE);
    creator.harness.get_by_label(TITLE);
}

/// A checked review belongs to its owner; going back to the owner step drops
/// it.
#[test]
fn a_checked_review_can_change_its_owner() {
    let (dir, context) = context();
    let mut creator = creator(dir, checked(&context), egui::vec2(1260.0, 900.0));
    click(&mut creator.harness, "Back to owner");
    assert!(creator.harness.state().creator_workspace.prepared.is_none());
    assert!(enabled(&creator.harness, "Continue"));
    assert!(creator.harness.query_by_label(PAY).is_none());
}

#[test]
fn back_to_owner_explains_why_it_waits_for_a_request() {
    let (dir, context) = context();
    let mut screen = checked(&context);
    screen.creator_workspace.pending = Some(BackendTaskContext::for_dispatch_on(
        &BackendTask::None,
        context.network,
    ));
    let mut creator = creator(dir, screen, egui::vec2(1260.0, 900.0));
    assert!(!enabled(&creator.harness, "Back to owner"));
    let shown = creator.harness.query_all_by_label(WAIT).count();
    button(&creator.harness, "Back to owner").hover();
    // Tooltips appear after a short delay.
    creator.harness.run_steps(30);
    assert_eq!(creator.harness.query_all_by_label(WAIT).count(), shown + 1);
}

/// A problem only the complete check judges (an oversized private document)
/// stays at its field after Create, whether or not an identity is preselected.
#[test]
fn create_keeps_a_whole_draft_problem_at_its_field_with_a_preselected_identity() {
    use crate::model::token_creator::DraftField;
    for preselected in [false, true] {
        let (dir, context) = context();
        let mut screen = if preselected {
            with_owner(&context)
        } else {
            screen(&context)
        };
        screen.creator_workspace.draft.documents = serde_json::json!({
            "request": {
                "type": "object", "private": {"entrySize": 376},
                "documentsMutable": false, "canBeDeleted": false,
                "properties": {"key": {
                    "type": "array", "byteArray": true, "position": 0, "maxItems": 5000,
                }},
                "required": ["key"],
                "additionalProperties": false,
            }
        })
        .to_string();
        let mut creator = creator(dir, screen, egui::vec2(1260.0, 780.0));
        click(&mut creator.harness, "Create");
        let harness = &creator.harness;
        assert!(harness.query_by_label(TITLE).is_none(), "{preselected}");
        assert_eq!(
            harness.state().creator_workspace.section,
            Section::Documents,
            "{preselected}"
        );
        assert!(
            harness
                .state()
                .creator_workspace
                .problems
                .problem(&[DraftField::DocumentTypes])
                .is_some(),
            "preselected={preselected}: the field lost its problem; banners {:?}",
            global_banner_texts(&harness.ctx)
        );
        assert!(
            harness
                .state()
                .creator_workspace
                .problems
                .marks(Section::Documents),
            "{preselected}"
        );
    }
}
