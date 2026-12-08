//! A draft problem is shown at its field, its step and in a banner that leads there.

use super::super::{TokensScreen, TokensSubscreen};
use crate::backend_task::error::TaskError;
use crate::backend_task::{BackendTask, BackendTaskContext};
use crate::model::token_creator::{Section, TokenDraft};
use crate::ui::ScreenLike;
use crate::ui::components::MessageBanner;
use crate::ui::components::message_banner::global_banner_texts;
use dash_sdk::dpp::version::PlatformVersion;
use dash_sdk::platform::Identifier;
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

const NAME_FORMAT: &str = "Use 3 to 25 UTF-8 bytes without spaces or control characters.";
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
    let network = screen.app_context.network;
    let request = BackendTaskContext::for_dispatch_on(&BackendTask::None, network);
    screen.creator_workspace.pending = Some(request.clone());
    let source = screen
        .creator_workspace
        .draft
        .parse(
            Identifier::from([7; 32]),
            network,
            PlatformVersion::latest(),
            0,
        )
        .expect_err("a token name with a space is invalid");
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

#[test]
fn a_failed_check_names_the_step_and_leads_to_the_field() {
    let (mut harness, _dir) = creator(Section::Review, 1000.0);
    fail_the_check(&mut harness);

    assert_eq!(harness.state().creator_workspace.section, Section::Basics);
    assert!(
        global_banner_texts(&harness.ctx)
            .iter()
            .any(|text| text == BANNER),
        "{:?}",
        global_banner_texts(&harness.ctx)
    );
    let tab = harness.get_by_label("1  Basics, needs a correction").rect();
    assert!(
        tab.left() >= 0.0 && tab.right() <= 1000.0,
        "the marked step is scrolled into view: {tab:?}"
    );
    assert!(token_name(&harness).is_focused());
    harness.get_by_label(NAME_FORMAT);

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
