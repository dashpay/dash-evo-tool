use crate::support::with_isolated_data_dir;
use dash_evo_tool::SUPPORT_URL;
use dash_evo_tool::backend_task::error::TaskError;
use dash_evo_tool::boot::{BootApp, Startup, StartupOutcome};
use dash_evo_tool::model::error_report::StartupFailure;
use dash_evo_tool::ui::components::startup_error_dialog::{
    STARTUP_ERROR_TITLE, StartupErrorDialog, StartupErrorDialogAction,
};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use std::cell::Cell;
use std::rc::Rc;

fn access_denied_error() -> TaskError {
    TaskError::WalletStorageAccessDenied {
        source: Box::new(platform_wallet_storage::WalletStorageError::Io(
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        )),
    }
}

fn copied_text(harness: &Harness<'_, impl Sized>) -> Option<String> {
    harness
        .output()
        .platform_output
        .commands
        .iter()
        .find_map(|command| match command {
            egui::OutputCommand::CopyText(text) => Some(text.clone()),
            _ => None,
        })
}

/// A boot that fails (here: an unreadable seed vault) opens a window with the
/// typed error's own message, the technical details and both actions, instead of
/// aborting before any window appears.
#[test]
fn failing_boot_renders_startup_error_dialog() {
    with_isolated_data_dir(|| {
        let data_dir = dash_evo_tool::app_dir::app_user_data_dir_path().expect("data dir");
        let secrets = data_dir.join("secrets");
        std::fs::create_dir_all(&secrets).expect("mkdir secrets");
        std::fs::write(secrets.join("det-secrets.pwsvault"), b"not a vault")
            .expect("write garbage vault");

        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let outcome = StartupOutcome::default();
        let shared = outcome.clone();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900.0, 700.0))
            .build_eframe(move |cc| BootApp::new(cc.egui_ctx.clone(), shared));
        harness.run_steps(3);

        assert!(matches!(harness.state(), BootApp::Failed(_)));
        assert!(outcome.failed(), "main must learn that startup failed");
        assert!(harness.query_by_label(STARTUP_ERROR_TITLE).is_some());
        assert!(
            harness
                .query_by_label_contains("Your saved keys could not be opened")
                .is_some(),
            "the vault failure's own message must be shown"
        );
        assert!(harness.query_by_label("Copy details").is_some());
        assert!(harness.query_by_label("Quit").is_some());
    });
}

/// A data folder that is set up but cannot take the `.env` file shows the
/// startup failure dialog instead of panicking before any window appears. A
/// dangling symlink stands in for a full disk: the write itself fails.
#[cfg(unix)]
#[test]
fn unwritable_env_file_renders_startup_error_dialog() {
    with_isolated_data_dir(|| {
        let data_dir = dash_evo_tool::app_dir::app_user_data_dir_path().expect("data dir");
        std::fs::create_dir_all(&data_dir).expect("mkdir data dir");
        std::os::unix::fs::symlink(data_dir.join("missing").join("env"), data_dir.join(".env"))
            .expect("dangling .env symlink");

        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let outcome = StartupOutcome::default();
        let shared = outcome.clone();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900.0, 700.0))
            .build_eframe(move |cc| BootApp::new(cc.egui_ctx.clone(), shared));
        harness.run_steps(3);

        let BootApp::Failed(failure) = harness.state() else {
            panic!("an unwritable .env must be fatal");
        };
        assert!(
            failure
                .report()
                .message()
                .starts_with("Dash Evo Tool could not prepare its data at "),
            "the dialog must give the production advice: {}",
            failure.report().message()
        );
        assert!(
            failure.report().details().contains("WriteSettingsFile"),
            "the details must name the failed step: {}",
            failure.report().details()
        );
        assert!(outcome.failed(), "main must learn that startup failed");
        assert!(harness.query_by_label(STARTUP_ERROR_TITLE).is_some());
    });
}

/// Selecting the technical details of an early startup failure (the data
/// folder could not be prepared) never reaches the PRIMARY selection, while
/// Copy details still copies them.
#[test]
fn early_failure_details_stay_out_of_primary_selection() {
    const MARKER: &str = "details-marker-for-primary-selection";
    let outcome = StartupOutcome::default();
    let shared = outcome.clone();
    let mut startup = Startup::prepare(Err::<std::path::PathBuf, _>(std::io::Error::other(MARKER)));
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 700.0))
        .build_eframe(move |cc| startup.boot(cc.egui_ctx.clone(), &shared));
    harness.run();

    let rect = harness.get_by_label_contains(MARKER).rect();
    let (start, end) = (rect.left_center(), rect.right_center());
    let mut commands = Vec::new();
    for event in [
        egui::Event::PointerMoved(start),
        egui::Event::PointerButton {
            pos: start,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerMoved(end),
        egui::Event::PointerButton {
            pos: end,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ] {
        harness.event(event);
        for _ in 0..2 {
            harness.step();
            commands.extend(harness.output().platform_output.commands.iter().cloned());
        }
    }
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, egui::OutputCommand::TextSelectionSettled(_))),
        "{commands:?}"
    );

    harness.get_by_label("Copy details").click();
    harness.step();
    assert!(copied_text(&harness).is_some_and(|text| text.contains(MARKER)));
    assert!(outcome.failed());
}

/// A typed `TaskError` shows its own `Display`, so every typed startup error gets
/// its own message with no dialog changes.
#[test]
fn startup_error_dialog_shows_typed_error_message_and_details() {
    let error = access_denied_error();
    let expected = error.to_string();
    let failure = StartupFailure::from_error(&error, None);
    assert_eq!(failure.report().message(), expected);

    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 700.0))
        .build_ui(move |ui| {
            StartupErrorDialog::new(&failure).show(ui);
        });
    harness.run();

    assert!(harness.query_by_label(&expected).is_some());
    assert!(harness.query_by_label_contains(SUPPORT_URL).is_some());
    assert!(
        harness
            .query_by_label_contains("The issue page is public")
            .is_some(),
        "the user must be told to review the details before posting them"
    );
    assert!(
        harness
            .query_by_label_contains("WalletStorageAccessDenied")
            .is_some(),
        "technical details must be shown"
    );
}

/// "Copy details" puts the technical details on the clipboard.
#[test]
fn copy_details_copies_technical_details() {
    let failure = StartupFailure::from_error(&access_denied_error(), None);
    let details = failure.report().details().to_owned();
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 700.0))
        .build_ui(move |ui| {
            StartupErrorDialog::new(&failure).show(ui);
        });
    harness.run();
    harness.get_by_label("Copy details").click();
    harness.step();

    let copied = copied_text(&harness).expect("details copied");
    assert!(copied.contains(&details), "{copied}");
    assert!(copied.contains(dash_evo_tool::VERSION), "{copied}");
}

/// The copied details show the home folder as `~`, so a bug report does not
/// carry the user's folder names.
#[test]
fn copy_details_hides_the_home_folder() {
    let home = "/home/det-clipboard-test";
    let environment = dash_evo_tool::model::error_report::QuestionEnvironment {
        home_dir: Some(home.into()),
        user_name: Some("det-clipboard-test".into()),
        ..dash_evo_tool::model::error_report::QuestionEnvironment::current()
    };
    let error = std::io::Error::other(format!("cannot open {home}/.config/det-test"));
    let failure = StartupFailure::from_error(&error, None);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 700.0))
        .build_ui(move |ui| {
            StartupErrorDialog::new(&failure)
                .with_environment(environment.clone())
                .show(ui);
        });
    harness.run();
    harness.get_by_label("Copy details").click();
    harness.step();

    let copied = copied_text(&harness).expect("details copied");
    assert!(copied.contains("~/.config/det-test"), "{copied}");
    assert!(!copied.contains(home), "{copied}");
}

/// In a small window the dialog stays inside it: Quit is visible without
/// scrolling, and Copy details can be scrolled into view and clicked.
#[test]
fn small_window_keeps_both_actions_reachable() {
    let failure = StartupFailure::from_error(&access_denied_error(), None);
    let quit = Rc::new(Cell::new(false));
    let seen = Rc::clone(&quit);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0));
    let mut harness = Harness::builder()
        .with_size(screen.size())
        .build_ui(move |ui| {
            if StartupErrorDialog::new(&failure).show(ui) == StartupErrorDialogAction::Quit {
                seen.set(true);
            }
        });
    harness.run();

    let copy = harness.get_by_label("Copy details");
    copy.scroll_to_me();
    harness.run();
    let copy = harness.get_by_label("Copy details");
    assert!(
        screen.contains_rect(copy.rect()),
        "Copy details at {:?}",
        copy.rect()
    );
    copy.click();
    harness.step();
    assert!(copied_text(&harness).is_some(), "details copied");

    for label in ["Copy question", "Ask AI"] {
        let button = harness.get_by_label(label);
        assert!(
            screen.contains_rect(button.rect()),
            "{label} at {:?}",
            button.rect()
        );
    }

    harness.get_by_label("Ask AI").click();
    harness.run();
    for action in ["Send", "Cancel", "Send", "Confirm"] {
        let dialog = harness.get_by_label("Ask an AI assistant");
        assert!(
            screen.contains_rect(dialog.rect()),
            "dialog: {:?}",
            dialog.rect()
        );
        let button = harness.get_by_label(action);
        assert!(
            screen.contains_rect(button.rect()),
            "{action}: {:?}",
            button.rect()
        );
        assert!(dialog.rect().contains_rect(button.rect()));
        button.click();
        harness.step();
        if action == "Confirm" {
            assert!(open_url(&harness).is_some());
        } else {
            assert!(open_url(&harness).is_none());
        }
        harness.run();
        if action == "Send" {
            assert!(
                harness
                    .query_by_label_contains("Inspect the question")
                    .is_some()
            );
            let warning = harness.get_by_label_contains("Inspect the question").rect();
            let dialog = harness.get_by_label("Ask an AI assistant").rect();
            assert!(
                dialog.contains_rect(warning),
                "warning outside dialog: {warning:?}"
            );
            let painted = harness.output().shapes.iter().any(|clipped| {
                matches!(&clipped.shape, egui::Shape::Text(text)
                    if text.galley.text().contains("Inspect the question")
                    && clipped.clip_rect.contains_rect(text.visual_bounding_rect())
                    && dialog.contains_rect(text.visual_bounding_rect()))
            });
            assert!(
                painted,
                "the whole privacy warning must be painted without clipping"
            );
            for label in ["Confirm", "Cancel"] {
                assert!(screen.contains_rect(harness.get_by_label(label).rect()));
            }
        }
    }

    let quit_button = harness.get_by_label("Quit");
    assert!(
        screen.contains_rect(quit_button.rect()),
        "Quit at {:?}",
        quit_button.rect()
    );
    quit_button.click();
    harness.run();
    assert!(quit.get());
}

/// "Quit" reports the request to the owner, which closes the app.
#[test]
fn quit_button_requests_quit() {
    let failure = StartupFailure::from_error(&access_denied_error(), None);
    let quit = Rc::new(Cell::new(false));
    let seen = Rc::clone(&quit);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 700.0))
        .build_ui(move |ui| {
            if StartupErrorDialog::new(&failure).show(ui) == StartupErrorDialogAction::Quit {
                seen.set(true);
            }
        });
    harness.run();
    assert!(!quit.get());
    harness.get_by_label("Quit").click();
    harness.run();

    assert!(quit.get());
}

fn open_url(harness: &Harness<'_, impl Sized>) -> Option<String> {
    harness
        .output()
        .platform_output
        .commands
        .iter()
        .find_map(|command| match command {
            egui::OutputCommand::OpenUrl(open) => Some(open.url.clone()),
            _ => None,
        })
}

/// The preview matches the copied question, and only confirmation opens a URL.
#[test]
fn ask_ai_buttons_copy_and_open_the_question() {
    let failure = StartupFailure::from_error(&access_denied_error(), None);
    let message = failure.report().message().to_owned();
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 700.0))
        .build_ui(move |ui| {
            StartupErrorDialog::new(&failure).show(ui);
        });
    harness.run();

    harness.get_by_label("Copy question").click();
    harness.step();
    let question = copied_text(&harness).expect("question copied");
    assert!(question.contains(&message), "{question}");
    assert!(question.contains("WalletStorageAccessDenied"), "{question}");

    harness.run();
    harness.get_by_label("Ask AI").click();
    harness.step();
    assert!(open_url(&harness).is_none());
    harness.run();
    assert!(harness.query_by_label(&question).is_some());
    harness.get_by_label("Send").click();
    harness.step();
    assert!(open_url(&harness).is_none());
    harness.run();
    assert!(
        harness
            .query_by_label_contains("Inspect the question")
            .is_some()
    );
    harness.get_by_label("Cancel").click();
    harness.step();
    assert!(open_url(&harness).is_none());
    harness.run();
    assert!(harness.query_by_label(&question).is_some());
    assert!(harness.query_by_label("Confirm").is_none());
    harness.get_by_label("Send").click();
    harness.run();
    harness.get_by_label("Confirm").click();
    harness.step();
    let url = open_url(&harness).expect("assistant opened");
    let encoded = url
        .strip_prefix("https://chatgpt.com/?q=")
        .expect("ChatGPT URL");
    assert_eq!(urlencoding::decode(encoded).unwrap(), question);
    harness.step();
    assert!(open_url(&harness).is_none());
}

/// An app database only an earlier release can upgrade is refused at boot, and
/// the startup dialog shows that error's own message, which names the release.
#[test]
fn pinned_pr_app_database_shows_upgrade_release_message() {
    with_isolated_data_dir(|| {
        let data_dir = dash_evo_tool::app_dir::app_user_data_dir_path().expect("data dir");
        dash_evo_tool::app_dir::ensure_data_dir_exists(&data_dir).expect("data dir");
        let app_db = data_dir.join("det-app.sqlite");
        dash_evo_tool::wallet_backend::platform_compatibility::seed_pinned_pr_history(&app_db)
            .expect("seed pinned-PR history");
        let before = std::fs::read(&app_db).expect("read app database");

        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900.0, 700.0))
            .build_eframe(|cc| BootApp::new(cc.egui_ctx.clone(), StartupOutcome::default()));
        harness.run_steps(3);

        let BootApp::Failed(failure) = harness.state() else {
            panic!("a pinned-PR app database must fail the boot");
        };
        let expected = TaskError::AppDataNeedsUpgradeRelease {
            database: app_db.clone(),
        }
        .to_string();
        assert_eq!(failure.report().message(), expected);
        assert!(harness.query_by_label(&expected).is_some());
        assert_eq!(
            std::fs::read(&app_db).expect("read app database"),
            before,
            "the refused database must be left unchanged"
        );
    });
}

#[test]
fn ask_ai_standalone_confirms_once() {
    use dash_evo_tool::ui::components::ask_ai::AskAi;
    use dash_evo_tool::ui::components::component_trait::Component;
    let sends = Rc::new(Cell::new(0));
    let observed = sends.clone();
    let mut dialog = AskAi::new("Explain this arbitrary help topic.");
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 700.0))
        .build_ui(move |ui| {
            if dialog.show(ui).inner.send.is_some() {
                observed.set(observed.get() + 1);
            }
        });
    harness.run();
    assert!(
        harness
            .query_by_label("Explain this arbitrary help topic.")
            .is_some()
    );
    harness.get_by_label("Send").click();
    harness.run();
    assert_eq!(sends.get(), 0);
    harness.get_by_label("Confirm").click();
    harness.run();
    assert_eq!(sends.get(), 1);
    harness.run_steps(3);
    assert_eq!(sends.get(), 1);
}

#[test]
fn ask_ai_closing_preview_or_confirmation_sends_nothing() {
    use dash_evo_tool::ui::components::ask_ai::AskAi;
    use dash_evo_tool::ui::components::component_trait::Component;
    for confirming in [false, true] {
        let closed = Rc::new(Cell::new(false));
        let observed = closed.clone();
        let mut dialog = AskAi::new("Explain an arbitrary help topic.");
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900.0, 700.0))
            .build_ui(move |ui| {
                let response = dialog.show(ui).inner;
                assert!(response.send.is_none());
                observed.set(response.closed);
            });
        harness.run();
        if confirming {
            harness.get_by_label("Send").click();
            harness.run();
        }
        harness.get_by_label("Close window").click();
        harness.run();
        assert!(closed.get());
        harness.run_steps(3);
    }
}

#[test]
fn pinned_lineage_locked_store_shows_quit_only_startup_failure() {
    with_isolated_data_dir(|| {
        let data_dir = dash_evo_tool::app_dir::app_user_data_dir_path().expect("data dir");
        dash_evo_tool::app_dir::ensure_data_dir_exists(&data_dir).expect("data dir");
        let store = data_dir.join("det-testnet.sqlite");
        let app_db = data_dir.join("det-app.sqlite");
        let writer = rusqlite::Connection::open(&store).expect("open store");
        writer
            .execute_batch(
                "CREATE TABLE sample (id INTEGER);
                 BEGIN EXCLUSIVE;
                 INSERT INTO sample VALUES (1);",
            )
            .expect("hold a write lock and create a rollback journal");
        assert!(store.with_extension("sqlite-journal").exists());

        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let outcome = StartupOutcome::default();
        let shared = outcome.clone();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900.0, 700.0))
            .build_eframe(move |cc| BootApp::new(cc.egui_ctx.clone(), shared));
        harness.run_steps(3);

        assert!(outcome.failed());
        assert!(
            !app_db.exists(),
            "the blocked boot must not open det-app.sqlite"
        );
        assert!(harness.query_by_label(STARTUP_ERROR_TITLE).is_some());
        assert!(harness.query_by_label("Quit").is_some());
        assert!(harness.query_by_label("Copy details").is_some());
        assert!(
            !harness
                .query_all_by_role(egui::accesskit::Role::Button)
                .filter_map(|button| button.accesskit_node().label())
                .any(|label| label.eq_ignore_ascii_case("try again")),
            "startup must offer no retry button"
        );
        let BootApp::Failed(failure) = harness.state() else {
            panic!("a locked store must fail the boot");
        };
        let message = failure.report().message();
        assert!(message.contains(store.to_str().expect("UTF-8 store path")));
        assert!(
            message.contains("Another program is using the file."),
            "{message}"
        );
        assert!(
            message.contains("Close the other program, such as another copy of Dash Evo Tool, then start Dash Evo Tool again."),
            "{message}"
        );
        assert!(harness.query_by_label(message).is_some());
    });
}
