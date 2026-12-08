//! Kittest coverage for the blocking storage-preparation gate.
//!
//! The gate is the one place boot decides a network's storage is usable: wiring,
//! the schema ladder, hydration and the legacy drain run as one sequence, and
//! nothing — not a screen, not chain sync — is handed to the user until it
//! returns.
//!
//! The load-bearing test here is
//! [`gate_password_prompt_is_focusable_and_typeable`]. Storage preparation waits
//! for a migrated wallet's password, and that password can only arrive from the
//! frame loop the gate blocks: **the gate blocks the loop its own completion
//! depends on.** What breaks the cycle is `AppState::has_blocking_secret_prompt`,
//! which makes the frame loop skip the overlay's input claim and paint no card,
//! dimmer or focus trap while a prompt is up. A gate that raised its own surface
//! instead of going through `ProgressOverlay` would not feed that predicate, and
//! production would deadlock while every test that raises a block *directly*
//! still passed. So these tests raise the **gate**, never
//! `ProgressOverlay::set_global`.

#![cfg(feature = "testing")]

use std::time::{Duration, Instant};

use dash_evo_tool::app::{AppState, BootPhase, STORAGE_PREP_PASSWORD_DESCRIPTION};
use dash_evo_tool::backend_task::error::TaskError;
use dash_evo_tool::context::AppContext;
use dash_evo_tool::context::connection_status::OverallConnectionState;
use dash_evo_tool::context::migration_status::{MigrationState, MigrationStep};
use dash_evo_tool::model::secret::Secret;
use dash_evo_tool::model::spv_status::SpvStatus;
use dash_evo_tool::model::wallet::birth_height::WalletOrigin;
use dash_evo_tool::model::wallet::{Wallet, WalletSeedHash};
use dash_evo_tool::ui::components::ProgressOverlay;
use dash_evo_tool::ui::{RootScreenType, Screen};
use dash_sdk::dpp::dashcore::Network;
use dash_sdk::platform::Identifier;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

/// Frames a gate test will pump before declaring the app wedged. Large enough to
/// absorb suite-wide CPU contention, small enough that a regression fails CI in
/// seconds instead of hanging it.
const MAX_GATE_FRAMES: usize = 600;

/// Mount `AppState` with the storage-preparation gate held up by the test seam,
/// so the real frame loop runs against a gate that never completes.
fn mount_with_raised_gate() -> Harness<'static, AppState> {
    let mut harness = Harness::builder().with_max_steps(100).build_eframe(|ctx| {
        let mut app = AppState::new(ctx.egui_ctx.clone())
            .expect("Failed to create AppState")
            .with_animations(false);
        app.show_welcome_screen = false;
        app.welcome_screen = None;
        app.test_raise_storage_prep_gate();
        app
    });
    harness.set_size(egui::vec2(800.0, 600.0));
    harness.run_steps(3);
    // `AppState::new` still spawns the real preparation behind the test gate,
    // and it publishes on the same migration status the tests drive. Let it
    // finish first, so a late write of its own cannot land mid-test.
    poll_until(
        &mut harness,
        "the real storage preparation to finish",
        |state| {
            let migration = state.current_app_context().migration_status().state();
            !matches!(*migration, MigrationState::Idle) && !migration.is_in_progress()
        },
    );
    harness
}

/// Step until `predicate` holds, giving background work real time to run.
///
/// The frame-count-based [`step_until`] spins too fast to wait on anything that
/// is not frame-driven — building a network's `AppContext` is a backend task, so
/// its test has to wait on the clock instead.
fn poll_until(
    harness: &mut Harness<'static, AppState>,
    what: &str,
    mut predicate: impl FnMut(&AppState) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        harness.step();
        if predicate(harness.state()) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what} did not happen in time (boot phase {:?}, network {:?})",
            harness.state().boot_phase(),
            harness.state().current_app_context().network(),
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Step until `predicate` holds against what is actually painted.
///
/// The rendered surface lags the state that drives it by a frame or more, and
/// under suite contention that lag is not a fixed number of frames — a fixed
/// `run_steps(N)` before a paint assertion is a race, and a green from a race
/// means as little as a green from a test that cannot fail.
fn step_until_painted(
    harness: &mut Harness<'static, AppState>,
    what: &str,
    mut predicate: impl FnMut(&Harness<'static, AppState>) -> bool,
) {
    for _ in 0..MAX_GATE_FRAMES {
        if predicate(harness) {
            return;
        }
        harness.step();
    }
    panic!("{what} did not happen within {MAX_GATE_FRAMES} frames");
}

/// Click `label` on every frame until `done` holds, panicking with `what` after
/// [`MAX_GATE_FRAMES`]. For a click whose effect can be observed: a simulated
/// click does not always land on the frame after the widget first appears.
fn click_until(
    harness: &mut Harness<'static, AppState>,
    label: &str,
    what: &str,
    mut done: impl FnMut(&Harness<'static, AppState>) -> bool,
) {
    for _ in 0..MAX_GATE_FRAMES {
        if done(harness) {
            return;
        }
        if let Some(target) = harness.query_by_label(label) {
            target.click();
        }
        harness.step();
    }
    panic!("{what} did not happen within {MAX_GATE_FRAMES} frames");
}

/// Mount `AppState` and let its boot preparation finish, so the app is on a
/// screen with the gate released — the state every switch test starts from.
fn mount_prepared_app() -> Harness<'static, AppState> {
    let mut harness = Harness::builder().with_max_steps(100).build_eframe(|ctx| {
        let mut app = AppState::new(ctx.egui_ctx.clone())
            .expect("Failed to create AppState")
            .with_animations(false);
        app.show_welcome_screen = false;
        app.welcome_screen = None;
        app
    });
    harness.set_size(egui::vec2(800.0, 600.0));
    crate::support::wait_for_screens(&mut harness);
    harness
}

/// Stage prompt-test data after real startup so wiring cannot request its password.
fn mount_prepared_app_with_locked_wallet() -> (Harness<'static, AppState>, WalletSeedHash) {
    let harness = mount_prepared_app();
    let app_context = harness.state().current_app_context();
    let password = Secret::new("correct password");
    let seed = dash_evo_tool::test_support::keys::seed();
    let wallet = Wallet::new_from_seed(
        seed,
        app_context.network(),
        Some("Savings".to_string()),
        Some(&password),
    )
    .expect("build protected wallet");
    let (seed_hash, wallet) = app_context
        .register_wallet(wallet, &seed, WalletOrigin::Imported)
        .expect("register protected wallet fixture");
    wallet.write().expect("wallet lock").wallet_seed.close();
    (harness, seed_hash)
}

/// Step until `predicate` holds, panicking with `what` after [`MAX_GATE_FRAMES`].
/// Bounded on purpose: an unbounded wait turns a gate regression from a red test
/// into a hung CI job.
fn step_until(
    harness: &mut Harness<'static, AppState>,
    what: &str,
    mut predicate: impl FnMut(&AppState) -> bool,
) {
    for _ in 0..MAX_GATE_FRAMES {
        if predicate(harness.state()) {
            return;
        }
        harness.step();
    }
    panic!("{what} did not happen within {MAX_GATE_FRAMES} frames");
}

// ── The password-prompt contract (the deadlock guard) ────────────────────────

/// The storage update's password prompt renders, holds focus and accepts
/// typing **above the raised gate**, and the gate's own progress copy is not
/// painted over it.
///
/// This is the assertion that goes red if the gate stops feeding
/// `has_blocking_secret_prompt`. It raises the gate rather than the overlay
/// directly, which is the whole point: the previous version of this test raised
/// `ProgressOverlay::set_global`, so it would have passed against a gate that
/// deadlocks production.
#[test]
fn gate_password_prompt_is_focusable_and_typeable() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let (mut harness, seed_hash) = mount_prepared_app_with_locked_wallet();
        let app_context = harness.state().current_app_context().clone();

        // Raise the GATE, then publish the state preparation would publish while
        // waiting on this wallet's password.
        harness.state_mut().test_raise_storage_prep_gate();
        app_context
            .migration_status()
            .set_state(MigrationState::AwaitingWalletPasswords {
                wallets: vec![seed_hash],
            });
        harness.run_steps(5);

        assert!(
            ProgressOverlay::has_global(&harness.ctx),
            "the gate is still up while it waits for the password"
        );
        assert!(
            harness
                .query_by_label("Enter the password for \"Savings\" to update this wallet now.")
                .is_some(),
            "the password prompt renders above the gate",
        );
        assert!(
            harness
                .query_by_label(STORAGE_PREP_PASSWORD_DESCRIPTION)
                .is_none(),
            "the gate stays raised but must not paint ITS OWN card copy over the \
             prompt — this is the exact string the card would show in this state, so \
             a gate that skips the `has_blocking_secret_prompt` suppression fails here",
        );

        harness
            .input_mut()
            .events
            .push(egui::Event::Text("wrong password".to_string()));
        harness.run_steps(2);
        harness.key_press(egui::Key::Enter);
        harness.run_steps(3);
        assert!(
            harness
                .query_by_label_contains("That password did not match")
                .is_some(),
            "the password field is focused and typeable while the gate is raised — \
             without this the gate deadlocks the loop its completion depends on",
        );
    });
}

/// "Skip this wallet" empties the pending list. Skipping is the only escape
/// from the password loop, and `pending_wallet_passwords` filters skipped wallets
/// out of the next batch, so skipping every wallet is what lets preparation
/// finish on an install whose passwords the user cannot supply.
///
/// Also proves the gate's pointer sink does not swallow the prompt's own
/// secondary action.
#[test]
fn skipping_a_wallet_empties_the_pending_list_through_the_gate() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let (mut harness, seed_hash) = mount_prepared_app_with_locked_wallet();
        let app_context = harness.state().current_app_context().clone();

        harness.state_mut().test_raise_storage_prep_gate();
        app_context
            .migration_status()
            .set_state(MigrationState::AwaitingWalletPasswords {
                wallets: vec![seed_hash],
            });
        harness.run_steps(5);

        harness.get_by_label("Skip this wallet").click();
        harness.run_steps(3);
        assert!(
            matches!(
                harness.state().current_app_context().migration_status().state().as_ref(),
                MigrationState::AwaitingWalletPasswords { wallets } if wallets.is_empty()
            ),
            "skipping empties the pending list — the gate's pointer sink must not \
             swallow the prompt's secondary action",
        );
    });
}

/// `has_blocking_secret_prompt` is true for `AwaitingWalletPasswords`, and
/// the gate consults it: the gate is raised, yet its description is not painted.
///
/// Deliberately names no button, so it survives any rewrite of the gate's or the
/// SPV block's action rows.
#[test]
fn gate_defers_its_card_to_a_blocking_password_prompt() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_with_raised_gate();
        let app_context = harness.state().current_app_context().clone();

        // Baseline: with no prompt, the gate's own copy IS painted.
        app_context
            .migration_status()
            .set_state(MigrationState::Running {
                step: MigrationStep::Wiring,
            });
        step_until_painted(
            &mut harness,
            "the gate to paint its progress copy when nothing blocks above it",
            |harness| {
                harness
                    .query_by_label_contains("The app is opening your saved data")
                    .is_some()
            },
        );

        // With a blocking prompt state published, the same gate paints nothing —
        // asserted against the copy this state would put ON the card, so the
        // assertion cannot pass merely because the text changed.
        app_context
            .migration_status()
            .set_state(MigrationState::AwaitingWalletPasswords {
                wallets: vec![[0x11; 32]],
            });
        // Wait for the published state to reach the surface — the gate's own copy
        // going away is the only positive signal that it has, since the prompt
        // paints nothing in its place.
        step_until_painted(
            &mut harness,
            "the gate to hand its surface to the blocking prompt",
            |harness| {
                harness
                    .query_by_label_contains("The app is opening your saved data")
                    .is_none()
            },
        );
        assert!(
            ProgressOverlay::has_global(&harness.ctx),
            "the gate is still raised — it is suppressed, not lowered",
        );
        assert!(
            harness
                .query_by_label(STORAGE_PREP_PASSWORD_DESCRIPTION)
                .is_none(),
            "a blocking password prompt takes the surface from the gate's card",
        );
    });
}

// ── What the gate blocks, and for how long ───────────────────────────────────

/// A raised gate lifts when its preparation completes, and the app it hands
/// back is a working one.
///
/// The bound is part of the assertion: a gate that never lifts has no other
/// symptom, so a regression must fail CI rather than hang it. But the phase alone
/// proves too little — a boot whose preparation finished before the first frame
/// reports `Ready` without the driver having done anything. So the gate is held
/// up first, and the release is asserted through what it must produce: root
/// screens, which exist only once `finish_boot_phase` has built them.
#[test]
fn a_completed_preparation_lifts_the_gate_and_builds_the_screens() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_with_raised_gate();
        assert!(
            matches!(harness.state().boot_phase(), BootPhase::Preparing { .. }),
            "the gate is up, so what follows is a release and not a no-op",
        );
        assert_eq!(
            harness
                .state()
                .main_screens
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![RootScreenType::RootScreenNetworkChooser],
            "the chooser is the only screen that exists while the gate is up",
        );

        let started = Instant::now();
        harness.state_mut().test_complete_storage_prep_gate();
        step_until(
            &mut harness,
            "the storage-preparation gate lifting",
            |app| app.boot_phase() == BootPhase::Ready,
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "a completed preparation must hand the app back promptly",
        );
        assert!(
            harness
                .state()
                .main_screens
                .contains_key(&RootScreenType::RootScreenWalletsBalances),
            "the release builds the root screens the gate was withholding",
        );
    });
}

/// While preparing there is no background escape and no screen underneath:
/// the retired "Continue in the background" affordance is absent, and a click
/// where the screen would be is swallowed by the gate rather than reaching a
/// root screen (there is none built yet).
#[test]
fn preparing_offers_no_background_escape_and_swallows_screen_clicks() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let harness = mount_with_raised_gate();
        assert_eq!(
            harness.state().boot_phase(),
            BootPhase::Preparing {
                network: harness.state().chosen_network
            },
        );
        assert!(ProgressOverlay::has_global(&harness.ctx));
        assert!(
            harness
                .query_by_label("Continue in the background")
                .is_none(),
            "the background escape is gone — preparation has no background",
        );
        assert!(
            harness.query_by_label("Cancel").is_none(),
            "the SPV block's Cancel belongs to sync, which has not started yet",
        );

        // Nothing from a root screen is reachable: none were built.
        assert!(
            harness.query_by_label("Wallets").is_none(),
            "no root screen renders behind the gate",
        );
    });
}

/// Chain sync does not start behind the gate. This is the actual
/// guarantee: SPV starts as a *continuation* of preparation, never alongside it.
///
/// The gate is held up for the whole window and the window is measured in wall
/// time, not frames: a start dispatched from the frame loop lands on a tokio
/// task, so a frame-only loop can outrun it and see `Idle` for reasons that have
/// nothing to do with the guarantee. The closing phase assertion is what keeps
/// the loop honest — every iteration above it happened while the gate was up.
#[test]
fn spv_stays_idle_for_every_frame_of_preparation() {
    use dash_evo_tool::model::spv_status::SpvStatus;
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_with_raised_gate();
        assert!(
            matches!(harness.state().boot_phase(), BootPhase::Preparing { .. }),
            "the gate is up, so the frames below are preparing frames",
        );

        for _ in 0..25 {
            assert_eq!(
                harness
                    .state()
                    .current_app_context()
                    .connection_status()
                    .spv_status(),
                SpvStatus::Idle,
                "chain sync must not start while storage preparation is still running",
            );
            harness.step();
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(
            matches!(harness.state().boot_phase(), BootPhase::Preparing { .. }),
            "the gate never lifted, so no frame above was measured after the lift",
        );
    });
}

/// Task results arriving mid-preparation must be swallowed, not fatal, and the
/// user's persisted route must survive the wait.
///
/// The task-result poll loop calls `visible_screen_mut()` at ~25 sites and runs
/// BEFORE the gate driver on every frame — including the gate's own failure
/// routing. With root screens deferred, every one of those is a lookup into a
/// map holding nothing but the network chooser. Resolving to the chooser
/// *without* rewriting `selected_main_screen` is what keeps both properties:
/// no panic now, and the persisted route still there when screens are built.
#[test]
fn results_arriving_mid_preparation_are_swallowed_and_the_route_survives() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_with_raised_gate();
        // A route that is NOT the chooser, so a fallback that rewrote the
        // selection would be visible rather than coincidentally correct.
        harness.state_mut().selected_main_screen = RootScreenType::RootScreenWalletsBalances;
        harness.run_steps(3);

        // The two accessors every poll-loop site funnels through, called while
        // no root screen exists. A bare `.expect()` on the selected route — the
        // shape before the gate — panics on both.
        harness.state_mut().visible_screen_mut();
        harness.state_mut().active_root_screen_mut();
        harness.run_steps(3);

        assert_eq!(
            harness.state().selected_main_screen,
            RootScreenType::RootScreenWalletsBalances,
            "a result handled mid-preparation must not spend the user's persisted route",
        );

        // Same for the Masternodes live de-gating branch, which rewrites the
        // selection to a fallback that is itself not built yet.
        harness.state_mut().selected_main_screen = RootScreenType::RootScreenMasternodes;
        harness.state_mut().active_root_screen_mut();
        harness.run_steps(2);
        assert_eq!(
            harness.state().selected_main_screen,
            RootScreenType::RootScreenMasternodes,
            "live de-gating must not fire while the gate is up — its fallback screen \
             does not exist yet, so the rewrite would spend the route for nothing",
        );
        harness.state_mut().selected_main_screen = RootScreenType::RootScreenWalletsBalances;

        // Release the gate: the deferred screens are built and the route is honoured.
        harness.state_mut().test_complete_storage_prep_gate();
        step_until(&mut harness, "the gate lifting", |app| {
            app.boot_phase() == BootPhase::Ready
        });
        harness.run_steps(3);
        assert_eq!(
            harness.state().selected_main_screen,
            RootScreenType::RootScreenWalletsBalances,
            "the terminal transition must land on the route the user had saved",
        );
        assert!(
            harness
                .state()
                .main_screens
                .contains_key(&RootScreenType::RootScreenWalletsBalances),
            "the terminal transition builds the deferred root screens",
        );
    });
}

// ── Terminal failure surfaces ────────────────────────────────────────────────

/// A version-window failure is terminal: the surface offers only "Close the
/// app", never "Try again", because a retry cannot turn a newer on-disk layout
/// into a readable one. The copy comes from the `TaskError` variant's
/// `#[error(..)]`, not from a callsite literal.
#[test]
fn saved_data_too_new_is_terminal_with_no_retry() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_with_raised_gate();
        let error = TaskError::SavedDataTooNew {
            source: std::sync::Arc::new(
                dash_evo_tool::backend_task::migration::MigrationError::LegacyDataTooNew {
                    found: 99,
                    maximum_supported: 38,
                },
            ),
        };
        let expected = error.to_string();
        harness.state_mut().test_fail_storage_prep_gate(error);
        harness.run_steps(5);

        assert!(
            harness.query_by_label(expected.as_str()).is_some(),
            "the terminal surface shows the variant's own user-facing copy",
        );
        assert!(
            harness.query_by_label("Try again").is_none(),
            "a newer on-disk layout cannot be retried into a readable one",
        );
        assert!(
            harness.query_by_label("Close the app").is_some(),
            "the one action that exists must be present — the gate has no other exit",
        );

        harness.get_by_label("Close the app").click();
        // The click lands as an event on the next frame; the frame after it is
        // where the gate drains the action.
        let requested = (0..3).any(|_| {
            harness.step();
            close_was_requested(&harness)
        });
        assert!(
            requested,
            "the button must actually ask the app to quit — on this surface it is \
             the only exit, so a wire that does nothing leaves the user stuck",
        );
        assert!(
            harness.state().boot_phase() != BootPhase::Ready,
            "closing must not silently release the app instead",
        );
    });
}

/// A wallet database written by a newer app is just as terminal as a legacy
/// `data.db` outside the supported version window. Retrying cannot change its
/// schema, so the gate must preserve the variant's update guidance and offer
/// only the close action.
#[test]
fn wallet_data_too_new_is_terminal_with_no_retry() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_with_raised_gate();
        let error = TaskError::WalletDataTooNew {
            found: 99,
            max_supported: 1,
        };
        let expected = error.to_string();
        harness.state_mut().test_fail_storage_prep_gate(error);
        harness.run_steps(5);

        assert!(
            harness.query_by_label(expected.as_str()).is_some(),
            "the terminal surface must show the wallet-storage variant's update guidance",
        );
        assert!(
            harness.query_by_label("Try again").is_none(),
            "a newer wallet schema cannot be retried into a readable one",
        );
        assert!(harness.query_by_label("Close the app").is_some());
    });
}

/// Whether the last frame asked the window to close. `send_viewport_cmd` is
/// delivered through the frame's viewport output, which is the only place a test
/// can see it: nothing in `AppState` records that it fired.
fn close_was_requested(harness: &Harness<'static, AppState>) -> bool {
    harness
        .output()
        .viewport_output
        .values()
        .flat_map(|viewport| viewport.commands.iter())
        .any(|command| matches!(command, egui::ViewportCommand::Close))
}

/// A retryable failure offers both actions, and "Try again" re-raises the gate
/// rather than releasing the app — the user's data is unchanged either way, so a
/// retry is safe and a silent release would not be.
#[test]
fn a_retryable_failure_offers_try_again_and_close() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_with_raised_gate();
        harness
            .state_mut()
            .test_fail_storage_prep_gate(TaskError::WalletStorageNotReady);
        harness.run_steps(5);

        assert!(
            harness
                .query_by_label_contains("Your wallets and keys are unchanged")
                .is_some(),
            "a retryable failure reassures the user their data is untouched",
        );
        assert!(harness.query_by_label("Try again").is_some());
        assert!(harness.query_by_label("Close the app").is_some());

        harness.get_by_label("Try again").click();
        harness.run_steps(3);
        assert!(
            harness.query_by_label("Try again").is_none(),
            "retrying replaces the failure surface with a fresh preparation",
        );
    });
}

#[test]
fn pinned_lineage_locked_store_at_storage_prep_offers_try_again() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_with_raised_gate();
        harness
            .state_mut()
            .test_fail_storage_prep_gate(TaskError::WalletDataCheckFailed {
                database: "det-testnet.sqlite".into(),
                source: rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    None,
                )
                .into(),
            });
        harness.run_steps(5);

        assert!(harness.query_by_label("Try again").is_some());
        assert!(harness.query_by_label("Close the app").is_some());
        assert!(
            harness
                .query_by_label_contains("Close the other program, such as another copy of Dash Evo Tool, then choose Try again.")
                .is_some()
        );
    });
}

#[test]
fn shielded_store_startup_failure_shows_recovery_advice_and_both_actions() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();
        let data_dir = std::env::var_os("DASH_EVO_DATA_DIR").expect("the isolated data dir");
        let path = std::path::PathBuf::from(data_dir).join("det-mainnet-shielded.sqlite");
        std::fs::write(&path, b"not a SQLite database").expect("write corrupt shielded store");

        let mut harness = Harness::builder().build_eframe(|ctx| {
            AppState::new(ctx.egui_ctx.clone())
                .expect("Failed to create AppState")
                .with_animations(false)
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        while harness.query_by_label("Try again").is_none() {
            assert!(Instant::now() < deadline, "startup did not offer a retry");
            harness.step();
            std::thread::sleep(Duration::from_millis(20));
        }

        let path = path.display().to_string();
        assert!(harness.query_by_label_contains(path.as_str()).is_some());
        for step in [
            "wait at least 15 minutes after your most recent shielded payment, transfer, unshield or withdrawal",
            "matching files ending in -wal, -shm, or -journal",
            "Delete the file and those matching files manually",
        ] {
            assert!(harness.query_by_label_contains(step).is_some(), "{step}");
        }
        assert!(harness.query_by_label("Close the app").is_some());
    });
}

/// The retry button's *behaviour*, not its label: clicking "Try again" must
/// clear the stale terminal status and dispatch a real preparation.
///
/// Both halves are load-bearing and neither is visible in a surface-swap
/// assertion. Without the status reset the fresh run reads as a second call on
/// an already prepared network and announces nothing, leaving the user watching
/// a silent gate; without the dispatch the failure surface simply disappears and
/// the app never leaves `Preparing`. The gate is held across the click so the
/// spawned run parks on its first line — what the retry published is then
/// observable before the run itself moves it on.
#[test]
fn try_again_reruns_the_preparation_it_advertises() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_with_raised_gate();
        let app_context = harness.state().current_app_context().clone();
        let network = app_context.network();
        // The terminal status a finished run leaves behind: `prepare_storage`
        // announces its own progress only from `Idle`, so a retry that does not
        // clear this one runs silent.
        app_context
            .migration_status()
            .set_state(MigrationState::Ready);

        harness
            .state_mut()
            .test_fail_storage_prep_gate(TaskError::WalletStorageNotReady);
        harness.run_steps(5);

        let gate = rt.block_on(app_context.test_hold_prepare_gate());
        harness.get_by_label("Try again").click();
        harness.run_steps(3);

        assert!(
            matches!(
                app_context.migration_status().state().as_ref(),
                MigrationState::Idle
            ),
            "the retry must clear the finished run's terminal status before \
             dispatching, or its own preparation announces no progress",
        );
        assert_eq!(
            harness.state().boot_phase(),
            BootPhase::Preparing { network },
            "a retry re-raises the gate rather than releasing the app",
        );

        drop(gate);
        step_until(
            &mut harness,
            "the retried preparation to release the app",
            |state| state.boot_phase() == BootPhase::Ready,
        );
        assert!(
            harness.query_by_label("Try again").is_none(),
            "the failure surface is gone because preparation succeeded, not \
             because the button repainted",
        );
    });
}

/// W7 — a network switch must hand the app back. The switch attaches a fresh
/// preparation for the incoming network and then drops the outgoing network's
/// surfaces; if the second step also drops the first step's work, the gate is
/// left `Preparing` with nothing to poll, no screen below it and no button on
/// it, and killing the process is the only way out.
///
/// Drives the real `change_network`, which is how both the network chooser and
/// the MCP switch path reach it — including on first launch, where confirming a
/// network on the chooser is a switch like any other.
#[test]
fn switching_networks_hands_the_app_back() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        // The app builds a context for exactly one network at boot; the switch
        // target's context is created by a backend task, which needs that
        // network configured. The shipped example config has every network.
        let data_dir = std::env::var("DASH_EVO_DATA_DIR").expect("the isolated data dir");
        std::fs::copy(
            concat!(env!("CARGO_MANIFEST_DIR"), "/.env.example"),
            std::path::Path::new(&data_dir).join(".env"),
        )
        .expect("seed the isolated data dir with a full network config");

        let mut harness = mount_prepared_app();
        let first = harness.state().current_app_context().network();
        // Chain sync is not what this test is about, and the switch task awaits
        // its start — offline that never returns.
        harness
            .state()
            .current_app_context()
            .update_auto_start_spv(false)
            .expect("turn chain sync off for the switch");
        let second = if first == Network::Testnet {
            Network::Mainnet
        } else {
            Network::Testnet
        };
        let contract_marker = Identifier::from([0x5a; 32]);
        let Screen::TokensScreen(token_search) = harness
            .state_mut()
            .main_screens
            .get_mut(&RootScreenType::RootScreenTokenSearch)
            .expect("token-search root screen")
        else {
            panic!("token-search root must hold TokensScreen");
        };
        token_search.selected_contract_id = Some(contract_marker);

        harness.state_mut().change_network(second);
        // Deadline rather than a frame count: the incoming network's context is
        // built by a backend task, so this waits on wall-clock work, not on
        // frames.
        poll_until(
            &mut harness,
            "the switched-to network to take over and release the app",
            |state| {
                state.current_app_context().network() == second
                    && state.boot_phase() == BootPhase::Ready
            },
        );
        assert!(
            !ProgressOverlay::has_global(&harness.ctx),
            "a finished switch leaves no blocking overlay behind",
        );
        let Screen::TokensScreen(token_search) = harness
            .state()
            .main_screens
            .get(&RootScreenType::RootScreenTokenSearch)
            .expect("token-search root screen after first switch")
        else {
            panic!("token-search root must hold TokensScreen");
        };
        assert_eq!(
            token_search.selected_contract_id,
            Some(contract_marker),
            "first-time preparation must preserve root-screen state just like a cached switch",
        );

        // Back to a network this process already prepared: the gate must not
        // re-raise over storage that is known good.
        harness.state_mut().change_network(first);
        harness.run_steps(3);
        assert_eq!(
            harness.state().boot_phase(),
            BootPhase::Ready,
            "returning to an already prepared network must not re-raise the gate",
        );

        // Visit B again as a prepared network. Both routes to B must preserve
        // the same screen instance and therefore the same in-progress state.
        harness.state_mut().change_network(second);
        harness.run_steps(3);
        let Screen::TokensScreen(token_search) = harness
            .state()
            .main_screens
            .get(&RootScreenType::RootScreenTokenSearch)
            .expect("token-search root screen after repeated switch")
        else {
            panic!("token-search root must hold TokensScreen");
        };
        assert_eq!(token_search.selected_contract_id, Some(contract_marker));
    });
}

/// Network switching is ambient application work, not a startup/Connect sync
/// episode. The first visit to a network must therefore use the same unarmed
/// SPV behavior as every later visit.
#[test]
fn first_network_switch_does_not_arm_the_startup_spv_block() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let data_dir = std::env::var("DASH_EVO_DATA_DIR").expect("the isolated data dir");
        std::fs::copy(
            concat!(env!("CARGO_MANIFEST_DIR"), "/.env.example"),
            std::path::Path::new(&data_dir).join(".env"),
        )
        .expect("seed the isolated data dir with a full network config");

        let mut harness = mount_prepared_app();
        assert!(
            !harness.state().test_spv_block_armed(),
            "precondition: the prepared test app has no armed sync episode",
        );
        let first = harness.state().current_app_context().network();
        let second = if first == Network::Testnet {
            Network::Mainnet
        } else {
            Network::Testnet
        };
        harness
            .state()
            .current_app_context()
            .update_auto_start_spv(true)
            .expect("enable auto-start for the switch");

        harness.state_mut().change_network(second);
        poll_until(
            &mut harness,
            "the first switch with auto-start to finish preparation",
            |state| {
                state.current_app_context().network() == second
                    && state.boot_phase() == BootPhase::Ready
            },
        );

        assert!(
            !harness.state().test_spv_block_armed(),
            "a first network visit must not arm a startup-only blocking overlay",
        );
    });
}

/// Pump frames for about a second, failing if chain sync starts on the active
/// network. An auto-start is spawned work, so its absence needs a settle window.
fn assert_chain_sync_stays_off(harness: &mut Harness<'static, AppState>, when: &str) {
    for _ in 0..50 {
        harness.step();
        let app_context = harness.state().current_app_context();
        let started = app_context
            .wallet_backend()
            .is_ok_and(|backend| backend.is_started());
        let status = app_context.connection_status().spv_status();
        assert!(
            !started && matches!(status, SpvStatus::Idle | SpvStatus::Stopped),
            "chain sync must stay off {when} (started: {started}, status: {status:?})",
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Mount the app on the network chooser with every network configured and
/// auto-start enabled. Returns the network it booted on and another one to
/// switch to. Call inside an isolated data dir with a tokio runtime entered.
fn mount_on_chooser_with_auto_start() -> (Harness<'static, AppState>, Network, Network) {
    let data_dir = std::env::var("DASH_EVO_DATA_DIR").expect("the isolated data dir");
    std::fs::copy(
        concat!(env!("CARGO_MANIFEST_DIR"), "/.env.example"),
        std::path::Path::new(&data_dir).join(".env"),
    )
    .expect("seed the isolated data dir with a full network config");

    let mut harness = mount_prepared_app();
    harness.set_size(egui::vec2(1280.0, 800.0));
    harness.state_mut().selected_main_screen = RootScreenType::RootScreenNetworkChooser;
    let first_context = harness.state().current_app_context().clone();
    let first = first_context.network();
    let second = if first == Network::Testnet {
        Network::Mainnet
    } else {
        Network::Testnet
    };
    first_context
        .update_auto_start_spv(true)
        .expect("enable auto-start");
    (harness, first, second)
}

/// Stand in for a connection so the chooser offers Disconnect. A failed one,
/// because offline the indicator reads Disconnected for every healthier status —
/// and a failed connection is also the one state that leaves the network
/// selector usable without disconnecting first.
fn offer_disconnect(harness: &mut Harness<'static, AppState>) {
    let app_context = harness.state().current_app_context().clone();
    let connection_status = app_context.connection_status();
    connection_status.set_spv_status(SpvStatus::Error);
    connection_status.refresh_state();
    step_until_painted(harness, "the Disconnect button to appear", |h| {
        h.query_by_label("Disconnect").is_some()
    });
}

/// Disconnect is the user's last word on connectivity for the session. The
/// auto-start setting covers app launch, so a network switch after a manual
/// Disconnect must not bring chain sync back — only Connect does.
///
/// Drives the real Disconnect and Connect buttons: the frame loop's handling of
/// those clicks is what records and lifts the choice.
#[test]
fn a_manual_disconnect_holds_across_network_switches_until_connect() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let (mut harness, first, second) = mount_on_chooser_with_auto_start();

        // The click is what matters here, not what it tears down.
        offer_disconnect(&mut harness);
        harness.get_by_label("Disconnect").click();
        poll_until(&mut harness, "the manual disconnect to finish", |state| {
            state.current_app_context().connection_status().spv_status() == SpvStatus::Stopped
        });

        // First visit: the gate's continuation honors the disconnect.
        harness.state_mut().change_network(second);
        poll_until(
            &mut harness,
            "the switch after a manual disconnect to finish preparation",
            |state| {
                state.current_app_context().network() == second
                    && state.boot_phase() == BootPhase::Ready
            },
        );
        assert_chain_sync_stays_off(&mut harness, "on a first visit after a manual disconnect");

        // Return to an already prepared network: the cached-context path too.
        harness.state_mut().change_network(first);
        assert_chain_sync_stays_off(&mut harness, "on a return after a manual disconnect");

        // Connect lifts the hold, so the next switch auto-starts again. Only the
        // switched-to network's own start latch proves that: the indicator is
        // shared, and the Connect is still starting the network left behind.
        step_until_painted(&mut harness, "the Connect button to appear", |h| {
            h.query_by_label("Connect").is_some()
        });
        harness.get_by_label("Connect").click();
        harness.run_steps(3);
        harness.state_mut().change_network(second);
        poll_until(
            &mut harness,
            "the switch after a manual connect to auto-start chain sync",
            |state| {
                let app_context = state.current_app_context();
                app_context.network() == second
                    && app_context
                        .wallet_backend()
                        .is_ok_and(|backend| backend.is_started())
            },
        );
    });
}

/// A Disconnect handled while a first-visit switch is still building the new
/// network's context is honored: the app arrives on the new network offline.
/// The switch's blocking overlay covers the button, so the action is dispatched
/// directly; what is under test is that the frame loop still takes it.
#[test]
fn a_disconnect_during_a_first_visit_switch_is_honored() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let (mut harness, first, second) = mount_on_chooser_with_auto_start();
        offer_disconnect(&mut harness);

        // Pin the switch before it builds the new network's context, so the
        // click is handled while the outgoing network is still the active one.
        let outgoing_context = harness.state().current_app_context().clone();
        let pending_switch = rt.block_on(outgoing_context.test_hold_network_switch());
        harness.state_mut().change_network(second);
        harness
            .state_mut()
            .test_dispatch_action(dash_evo_tool::app::AppAction::StopSpv);
        poll_until(
            &mut harness,
            "the disconnect to finish while the switch is pending",
            |state| {
                state.current_app_context().connection_status().spv_status() == SpvStatus::Stopped
            },
        );
        assert_eq!(
            harness.state().current_app_context().network(),
            first,
            "the disconnect must be handled while the outgoing network is still active",
        );

        drop(pending_switch);
        poll_until(&mut harness, "the pending switch to finish", |state| {
            state.current_app_context().network() == second
                && state.boot_phase() == BootPhase::Ready
        });
        assert_chain_sync_stays_off(
            &mut harness,
            "on the destination after a disconnect during a pending switch",
        );
    });
}

/// A real pointer press and release at `pos`, as a user's click arrives.
fn pointer_click(harness: &mut Harness<'static, AppState>, pos: egui::Pos2) {
    harness.input_mut().events.extend([
        egui::Event::PointerMoved(pos),
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        },
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        },
    ]);
}

/// While a first-visit switch builds the new network's context, a blocking
/// progress overlay names the destination and takes every click. The overlay
/// goes away once the switch lands.
///
/// The overlay's input claim is checked on its own with the Wallets nav item,
/// which no other guard covers: clicked under the overlay it does nothing, and
/// the same click navigates once the overlay is gone. Connect is also clicked
/// under the overlay; it is refused twice over, by the claim and by the
/// Connect guard (see `a_connect_during_a_pending_switch_is_refused`).
#[test]
fn a_pending_switch_blocks_the_app_behind_a_progress_overlay() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let (mut harness, first, second) = mount_on_chooser_with_auto_start();
        offer_disconnect(&mut harness);
        harness.get_by_label("Disconnect").click();
        poll_until(&mut harness, "the manual disconnect to finish", |state| {
            state.current_app_context().connection_status().spv_status() == SpvStatus::Stopped
        });
        step_until_painted(&mut harness, "the Connect button to appear", |h| {
            h.query_by_label("Connect").is_some()
        });

        let outgoing_context = harness.state().current_app_context().clone();
        let pending_switch = rt.block_on(outgoing_context.test_hold_network_switch());
        harness.state_mut().change_network(second);
        let switching = match second {
            Network::Mainnet => "Switching to Mainnet…",
            _ => "Switching to Testnet…",
        };
        step_until_painted(&mut harness, "the switch's progress overlay", |h| {
            h.query_by_label_contains(switching).is_some()
        });

        let wallets = harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "Wallets")
            .rect()
            .center();
        pointer_click(&mut harness, wallets);
        harness.run_steps(3);
        assert_eq!(
            harness.state().selected_main_screen,
            RootScreenType::RootScreenNetworkChooser,
            "the overlay must take the click: the Wallets nav item stays behind it",
        );

        let connect = harness.get_by_label("Connect").rect().center();
        pointer_click(&mut harness, connect);
        for _ in 0..25 {
            harness.step();
            let started = outgoing_context
                .wallet_backend()
                .is_ok_and(|backend| backend.is_started());
            assert!(
                !harness.state().test_spv_start_in_flight() && !started,
                "Connect must not start chain sync on {first:?} while switching to {second:?}",
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            harness.state().current_app_context().network(),
            first,
            "precondition: the switch is still pending",
        );
        assert!(
            harness.query_by_label_contains(switching).is_some(),
            "the overlay stays up for as long as the switch is pending",
        );

        drop(pending_switch);
        poll_until(&mut harness, "the pending switch to finish", |state| {
            state.current_app_context().network() == second
                && state.boot_phase() == BootPhase::Ready
        });
        step_until_painted(&mut harness, "the switch's overlay to go away", |h| {
            h.query_by_label_contains(switching).is_none()
        });
        assert_chain_sync_stays_off(
            &mut harness,
            "on the destination: the Connect pressed during the switch was not taken",
        );

        // The same click lands once nothing covers the app, so the one under
        // the overlay was stopped by the overlay, not by the click itself.
        let wallets = harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "Wallets")
            .rect()
            .center();
        pointer_click(&mut harness, wallets);
        step_until_painted(&mut harness, "the Wallets click to navigate", |h| {
            h.state().selected_main_screen == RootScreenType::RootScreenWalletsBalances
        });
    });
}

/// A switch whose task stops without a result, as a panic does, must not leave
/// the app blocked: the overlay closes, the failure is shown with its details,
/// and the app stays on the network it was on.
#[test]
fn a_switch_that_stops_without_a_result_releases_the_app() {
    use dash_evo_tool::app::TaskResult;
    use dash_evo_tool::backend_task::{BackendTask, BackendTaskContext};

    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let (mut harness, first, second) = mount_on_chooser_with_auto_start();
        // The switch's own task is captured instead of run, so it never lands:
        // the only way it ends is the failure delivered below.
        harness.state_mut().test_capture_dispatches();
        harness.state_mut().change_network(second);
        let switching = match second {
            Network::Mainnet => "Switching to Mainnet…",
            _ => "Switching to Testnet…",
        };
        step_until_painted(&mut harness, "the switch's progress overlay", |h| {
            h.query_by_label_contains(switching).is_some()
        });
        let switch_context = {
            let switches: Vec<_> = harness
                .state()
                .test_captured_dispatches()
                .iter()
                .filter(|(task, _)| matches!(task, BackendTask::SwitchNetwork { .. }))
                .collect();
            assert_eq!(switches.len(), 1, "the switch dispatched its task once");
            let (task, context) = switches[0];
            assert!(
                matches!(task, BackendTask::SwitchNetwork { network, .. } if *network == second),
                "the captured task switches to the destination: {task:?}"
            );
            assert!(
                matches!(context, BackendTaskContext::NetworkSwitch { .. }),
                "the switch runs under its own context: {context:?}"
            );
            context.clone()
        };

        // What the join watcher reports, under the switch's own context, for
        // a switch task that panicked.
        let panicked = rt
            .block_on(tokio::spawn(async { panic!("the switch task panicked") }))
            .expect_err("the stand-in task panics");
        harness
            .state()
            .task_result_sender
            .try_send(TaskResult::Error {
                context: switch_context,
                error: TaskError::BackendTaskFailed {
                    source: panicked.into(),
                },
            })
            .expect("queue the stopped switch");

        step_until_painted(&mut harness, "the overlay to close", |h| {
            h.query_by_label_contains(switching).is_none()
        });
        assert!(
            harness
                .query_by_label_contains("The requested action stopped before it finished.")
                .is_some(),
            "the failure is shown"
        );
        harness.get_by_label("Show details").click();
        step_until_painted(&mut harness, "the failure's details to open", |h| {
            h.query_by_label_contains("BackendTaskFailed").is_some()
        });

        // The switch is over: the app stays where it was, and no switch lands
        // later.
        for _ in 0..10 {
            harness.step();
        }
        assert_eq!(harness.state().current_app_context().network(), first);
        assert!(
            harness.query_by_label_contains(switching).is_none(),
            "the overlay stays closed"
        );
        assert_eq!(
            harness
                .state()
                .test_captured_dispatches()
                .iter()
                .filter(|(task, _)| matches!(task, BackendTask::SwitchNetwork { .. }))
                .count(),
            1,
            "nothing retried the switch"
        );

        // The stopped switch no longer counts as pending, so the user can try
        // again: a retry dispatches a fresh switch task.
        harness.state_mut().change_network(second);
        assert_eq!(
            harness
                .state()
                .test_captured_dispatches()
                .iter()
                .filter(|(task, _)| {
                    matches!(task, BackendTask::SwitchNetwork { network, .. } if *network == second)
                })
                .count(),
            2,
            "a retry after the stopped switch dispatches a new switch"
        );

        // End the retry too, so nothing is pending at teardown.
        let retry_context = harness
            .state()
            .test_captured_dispatches()
            .iter()
            .rev()
            .find(|(task, _)| matches!(task, BackendTask::SwitchNetwork { .. }))
            .map(|(_, context)| context.clone())
            .expect("the retried switch was captured");
        harness
            .state()
            .task_result_sender
            .try_send(TaskResult::Error {
                context: retry_context,
                error: TaskError::NetworkSwitchedBeforeResult,
            })
            .expect("queue the retry's end");
        // The last painted frame predates the retry, so it has no overlay yet.
        harness.step();
        step_until_painted(&mut harness, "the retry's overlay to close", |h| {
            h.query_by_label_contains(switching).is_none()
        });
        assert!(
            !ProgressOverlay::has_global(&harness.ctx),
            "the retry's end clears the blocking overlay"
        );
        assert_eq!(harness.state().current_app_context().network(), first);
    });
}

/// Connect is refused while a switch is pending, even when it reaches the frame
/// loop without a click. Accepting it would start chain sync on the network the
/// user is leaving and lift their Disconnect, so the destination would then
/// auto-start too.
#[test]
fn a_connect_during_a_pending_switch_is_refused() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let (mut harness, first, second) = mount_on_chooser_with_auto_start();
        offer_disconnect(&mut harness);
        harness.get_by_label("Disconnect").click();
        poll_until(&mut harness, "the manual disconnect to finish", |state| {
            state.current_app_context().connection_status().spv_status() == SpvStatus::Stopped
        });

        let outgoing_context = harness.state().current_app_context().clone();
        let pending_switch = rt.block_on(outgoing_context.test_hold_network_switch());
        harness.state_mut().change_network(second);
        harness
            .state_mut()
            .test_dispatch_action(dash_evo_tool::app::AppAction::StartSpv);
        for _ in 0..25 {
            harness.step();
            let started = outgoing_context
                .wallet_backend()
                .is_ok_and(|backend| backend.is_started());
            assert!(
                !harness.state().test_spv_start_in_flight() && !started,
                "Connect must not start chain sync on {first:?} while switching to {second:?}",
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        drop(pending_switch);
        poll_until(&mut harness, "the pending switch to finish", |state| {
            state.current_app_context().network() == second
                && state.boot_phase() == BootPhase::Ready
        });
        assert_chain_sync_stays_off(
            &mut harness,
            "on the destination: the refused Connect did not lift the Disconnect",
        );
    });
}

/// Closing the app while a first-visit switch is still building the new
/// network's context stops the switch instead of waiting for it. The exit
/// otherwise sat out the whole background-task budget (two 10 s phases)
/// before the window could close.
///
/// Drives the exit through `on_exit`, the blocking fallback; the window-close
/// path drains the same task manager.
#[test]
fn closing_the_app_during_a_pending_switch_does_not_wait_for_it() {
    // Well under one 10 s shutdown phase, so a switch that ignores the exit
    // still fails, with headroom for a slow CI runner.
    const EXIT_BOUND: Duration = Duration::from_secs(5);

    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let (mut harness, first, second) = mount_on_chooser_with_auto_start();

        // Pin the switch before it builds the new network's context: it stays
        // in flight for as long as the guard lives.
        let outgoing_context = harness.state().current_app_context().clone();
        let pending_switch = rt.block_on(outgoing_context.test_hold_network_switch());
        harness.state_mut().change_network(second);
        harness.step();
        assert_eq!(
            harness.state().current_app_context().network(),
            first,
            "precondition: the switch is still pending",
        );

        let started = Instant::now();
        eframe::App::on_exit(harness.state_mut());
        let exit_took = started.elapsed();
        drop(pending_switch);

        assert!(
            exit_took < EXIT_BOUND,
            "closing the app waited {exit_took:?} for the pending switch (bound {EXIT_BOUND:?})",
        );
    });
}

/// Pump frames until every chain-sync start the app dispatched has finished,
/// failing if chain sync comes up on `context` on the way or once they have.
/// For a start that was already dispatched when the user disconnected. Only its
/// finishing proves it stood down: a start that has not run yet looks the same
/// as one that will never connect.
fn assert_overruled_start_stands_down(
    harness: &mut Harness<'static, AppState>,
    context: &AppContext,
    when: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        harness.step();
        let finished = !harness.state().test_spv_start_in_flight();
        let started = context
            .wallet_backend()
            .is_ok_and(|backend| backend.is_started());
        let status = context.connection_status().spv_status();
        assert!(
            !started
                && matches!(
                    status,
                    SpvStatus::Idle | SpvStatus::Stopping | SpvStatus::Stopped
                ),
            "a start overruled by a disconnect must not bring chain sync up {when} \
             (started: {started}, status: {status:?})",
        );
        if finished {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the overruled start did not finish in time {when}",
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Cancelling the startup sync screen is a disconnect, and it holds even when
/// the start it cancels has not brought chain sync up yet. That start is still
/// on its way, and must not finish the job after the user said stop.
#[test]
fn cancelling_the_startup_block_overrules_a_start_still_on_its_way() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let (mut harness, _first, _second) = mount_on_chooser_with_auto_start();
        let app_context = harness.state().current_app_context().clone();

        // Pin the start at storage preparation, its first step, so the cancel
        // lands while the start is provably unfinished.
        let parked_start = rt.block_on(app_context.test_hold_prepare_gate());
        harness.state_mut().test_run_auto_start_spv();
        step_until_painted(&mut harness, "the startup block to offer Cancel", |h| {
            h.query_by_label("Cancel").is_some()
        });
        harness.get_by_label("Cancel").click();
        step_until_painted(&mut harness, "the cancel confirmation to appear", |h| {
            h.query_by_label("Stop syncing").is_some()
        });
        harness.get_by_label("Stop syncing").click();
        step_until(
            &mut harness,
            "the confirmed cancel to reach the frame loop",
            |state| !state.test_spv_block_armed(),
        );

        drop(parked_start);
        assert_overruled_start_stands_down(
            &mut harness,
            &app_context,
            "after cancelling the startup block",
        );
        poll_until(
            &mut harness,
            "the cancel to settle the indicator on disconnected",
            |state| {
                state.current_app_context().connection_status().spv_status() == SpvStatus::Stopped
            },
        );
    });
}

/// A stop with nothing to stop is harmless. Stopping the startup sync screen
/// when no connection is on its way reports no failure and leaves the app
/// disconnected, and the next Connect brings chain sync up as usual.
#[test]
fn stopping_with_nothing_starting_is_harmless_and_connect_still_works() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let (mut harness, _first, _second) = mount_on_chooser_with_auto_start();
        let app_context = harness.state().current_app_context().clone();

        // The startup block is up, but no start was dispatched behind it.
        harness.state_mut().test_arm_spv_block();
        step_until_painted(&mut harness, "the startup block to offer Cancel", |h| {
            h.query_by_label("Cancel").is_some()
        });
        harness.get_by_label("Cancel").click();
        step_until_painted(&mut harness, "the cancel confirmation to appear", |h| {
            h.query_by_label("Stop syncing").is_some()
        });
        harness.get_by_label("Stop syncing").click();
        poll_until(
            &mut harness,
            "the stop to leave the app disconnected",
            |_| {
                let connection_status = app_context.connection_status();
                connection_status.spv_status() == SpvStatus::Stopped
                    && connection_status.overall_state() == OverallConnectionState::Disconnected
            },
        );

        for _ in 0..10 {
            harness.step();
            let connection_status = app_context.connection_status();
            assert_eq!(
                (
                    connection_status.spv_status(),
                    connection_status.spv_last_error()
                ),
                (SpvStatus::Stopped, None),
                "a stop with nothing to stop must not report a failure",
            );
            for failure in ["SPV sync failed", "Could not start network sync"] {
                assert!(
                    harness.query_by_label_contains(failure).is_none(),
                    "a stop with nothing to stop must not raise the banner \"{failure}\"",
                );
            }
        }

        step_until_painted(&mut harness, "the Connect button to appear", |h| {
            h.query_by_label("Connect").is_some()
        });
        harness.get_by_label("Connect").click();
        poll_until(
            &mut harness,
            "Connect to bring chain sync up after the stop",
            |_| {
                app_context
                    .wallet_backend()
                    .is_ok_and(|backend| backend.is_started())
            },
        );
    });
}

/// Connect is the user's last word when it follows a Disconnect, even one that
/// is still tearing down. That teardown takes the networks offline one after
/// another, so it can reach the network on screen after the Connect was
/// pressed — and must not take the new connection down with it.
#[test]
fn a_connect_pressed_while_a_disconnect_is_still_tearing_down_connects() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        // Two networks, both offline: the teardown stops the one left in the
        // background first, then the one on screen.
        let (mut harness, _first, second) = mount_on_chooser_with_auto_start();
        let background_context = harness.state().current_app_context().clone();
        background_context
            .update_auto_start_spv(false)
            .expect("keep both networks offline");
        harness.state_mut().change_network(second);
        poll_until(&mut harness, "the switch to the second network", |state| {
            state.current_app_context().network() == second
                && state.boot_phase() == BootPhase::Ready
        });
        let app_context = harness.state().current_app_context().clone();

        // Pin the teardown on the background network, before it reaches the
        // one on screen.
        let background_backend = background_context
            .wallet_backend()
            .expect("the first network's backend was wired at boot");
        let slow_stop = rt.block_on(background_backend.lock_start_lifecycle_for_test());

        // Disconnect while the indicator reads idle, which leaves Connect on
        // offer for as long as the teardown runs.
        harness.state_mut().test_arm_spv_block();
        click_until(&mut harness, "Cancel", "the cancel confirmation", |h| {
            h.query_by_label("Stop syncing").is_some()
        });
        click_until(
            &mut harness,
            "Stop syncing",
            "the confirmed cancel to reach the frame loop",
            |h| !h.state().test_spv_block_armed() && h.state().test_spv_teardown_running(),
        );
        click_until(
            &mut harness,
            "Connect",
            "the Connect to reach the frame loop",
            |h| h.state().test_spv_block_armed(),
        );
        // Let the Connect get as far as it can while the teardown is pinned:
        // either it has finished, or it is waiting for the teardown.
        poll_until(
            &mut harness,
            "the Connect to finish or to wait for the teardown",
            |state| !state.test_spv_start_in_flight() || state.test_spv_start_awaiting_teardown(),
        );
        assert!(
            harness.state().test_spv_teardown_running(),
            "the teardown must still be pinned when the Connect has gone as far as it can",
        );

        drop(slow_stop);
        poll_until(
            &mut harness,
            "the teardown and the Connect to finish",
            |state| !state.test_spv_teardown_running() && !state.test_spv_start_in_flight(),
        );
        assert!(
            app_context
                .wallet_backend()
                .is_ok_and(|backend| backend.is_started()),
            "a Connect pressed after a Disconnect must leave chain sync running once that \
             Disconnect has finished tearing down",
        );
    });
}

/// Disconnect overrules a start left on its way on a network the user has since
/// switched away from: nothing brings chain sync up there afterwards.
#[test]
fn a_manual_disconnect_overrules_a_start_still_on_its_way_on_another_network() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let (mut harness, _first, second) = mount_on_chooser_with_auto_start();
        let background_context = harness.state().current_app_context().clone();

        // Pin the first network's start at storage preparation, then leave it
        // behind. Auto-start goes off so the destination stays offline and the
        // pinned start is the only one in play.
        let parked_start = rt.block_on(background_context.test_hold_prepare_gate());
        harness.state_mut().test_run_auto_start_spv();
        background_context
            .update_auto_start_spv(false)
            .expect("keep the destination offline");
        harness.state_mut().change_network(second);
        poll_until(
            &mut harness,
            "the switch away from the starting network",
            |state| {
                state.current_app_context().network() == second
                    && state.boot_phase() == BootPhase::Ready
            },
        );

        offer_disconnect(&mut harness);
        harness.get_by_label("Disconnect").click();
        poll_until(&mut harness, "the manual disconnect to finish", |state| {
            state.current_app_context().connection_status().spv_status() == SpvStatus::Stopped
        });

        drop(parked_start);
        assert_overruled_start_stands_down(
            &mut harness,
            &background_context,
            "on a network left in the background",
        );
    });
}

/// Disconnect takes every network offline, not only the one on screen. A
/// network left with chain sync running in the background keeps its connections
/// otherwise, and the user would return to it still connected.
#[test]
fn a_manual_disconnect_stops_chain_sync_left_running_on_another_network() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let (mut harness, first, second) = mount_on_chooser_with_auto_start();

        // Auto-start brings chain sync up on the second network; returning to
        // the first leaves it running in the background.
        harness.state_mut().change_network(second);
        poll_until(
            &mut harness,
            "chain sync to auto-start on the second network",
            |state| {
                let app_context = state.current_app_context();
                app_context.network() == second
                    && app_context
                        .wallet_backend()
                        .is_ok_and(|backend| backend.is_started())
            },
        );
        let background_context = harness.state().current_app_context().clone();
        let background_is_syncing = || {
            background_context
                .wallet_backend()
                .is_ok_and(|backend| backend.is_started())
        };
        harness.state_mut().change_network(first);
        poll_until(&mut harness, "the return to the first network", |state| {
            state.current_app_context().network() == first && state.boot_phase() == BootPhase::Ready
        });
        assert!(
            background_is_syncing(),
            "a switch alone leaves the outgoing network's chain sync running",
        );

        // Live events from both networks rewrite the shared indicator, so
        // re-assert the stand-in connection until a Disconnect click lands and
        // takes effect.
        let connection_status = background_context.connection_status();
        let deadline = Instant::now() + Duration::from_secs(30);
        while background_is_syncing() {
            assert!(
                Instant::now() < deadline,
                "Disconnect must stop chain sync on the network left in the background",
            );
            if !matches!(
                connection_status.spv_status(),
                SpvStatus::Stopping | SpvStatus::Stopped
            ) {
                connection_status.set_spv_status(SpvStatus::Error);
                connection_status.refresh_state();
            }
            harness.step();
            if let Some(disconnect) = harness.query_by_label("Disconnect") {
                disconnect.click();
            }
            harness.step();
            std::thread::sleep(Duration::from_millis(20));
        }
    });
}

/// The stuck-preparation watchdog measures unattended work, not the user.
///
/// `AwaitingWalletPasswords` is the one state designed to wait indefinitely: a
/// migrated wallet's password can only come from the person at the keyboard. A
/// watchdog that counts that wait tells a user whose preparation is progressing
/// perfectly that it is "taking longer than usual" and offers to close the app —
/// and because the flag latches, it keeps saying so for the rest of the run.
#[test]
fn a_password_prompt_does_not_trip_the_stuck_watchdog() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_with_raised_gate();
        let app_context = harness.state().current_app_context().clone();

        app_context
            .migration_status()
            .set_state(MigrationState::AwaitingWalletPasswords {
                wallets: vec![[0x11; 32]],
            });
        // A user who takes longer than the whole budget to find their password
        // manager. The gate paints nothing while the prompt owns the frame, so
        // the damage is only observable after the prompt clears.
        harness
            .state_mut()
            .test_backdate_storage_prep(Duration::from_secs(60));
        harness.run_steps(3);

        app_context
            .migration_status()
            .set_state(MigrationState::Running {
                step: MigrationStep::Wiring,
            });
        harness.run_steps(3);

        assert!(
            harness.query_by_label("Close the app").is_none(),
            "answering a prompt must not leave the gate offering to quit over a \
             preparation that is progressing",
        );
        assert!(
            harness
                .query_by_label_contains("The app is opening your saved data")
                .is_some(),
            "the gate goes back to its progress copy, not the stuck copy",
        );
    });
}

/// Belt and braces for the failure mode with no way out: a gate raised over
/// nothing must still offer an exit.
///
/// No code path may produce this state — every reset of the gate is followed by
/// an attach or by `Ready`. But it is the one gate bug a user cannot work
/// around: no screen renders beneath the overlay, and a wedge that predates this
/// guard left them with a buttonless card and no option but to kill the process.
/// So the invariant is enforced where the user is, not only where the bug was.
#[test]
fn a_gate_raised_over_nothing_still_offers_an_exit() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_with_raised_gate();
        harness.state_mut().test_orphan_storage_prep_gate();
        harness.run_steps(3);

        assert!(
            matches!(harness.state().boot_phase(), BootPhase::Preparing { .. }),
            "the gate is still up — this is the trapped state, not a released one",
        );
        assert!(
            harness.query_by_label("Close the app").is_some(),
            "a gate with nothing to wait for must still let the user out",
        );
    });
}

/// A retry withdraws its network's claim to being prepared.
///
/// "Try again" re-runs the FULL sequence, so the network it targets is no
/// longer known-good storage until that run finishes. Without the withdrawal a
/// later switch back consults a stale claim, skips the gate entirely, and hands
/// the user an app running on storage whose preparation never completed — a
/// silent failure with no surface at all, which is why the line needs a test
/// rather than a comment.
#[test]
fn a_retry_withdraws_the_networks_prepared_claim() {
    crate::support::with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let data_dir = std::env::var("DASH_EVO_DATA_DIR").expect("the isolated data dir");
        std::fs::copy(
            concat!(env!("CARGO_MANIFEST_DIR"), "/.env.example"),
            std::path::Path::new(&data_dir).join(".env"),
        )
        .expect("seed the isolated data dir with a full network config");

        let mut harness = mount_with_raised_gate();
        let app_context = harness.state().current_app_context().clone();
        let first = app_context.network();
        let second = if first == Network::Testnet {
            Network::Mainnet
        } else {
            Network::Testnet
        };
        app_context
            .update_auto_start_spv(false)
            .expect("turn chain sync off for the switch");

        // Prepare `first`, so it holds a claim for the retry to withdraw.
        harness.state_mut().test_complete_storage_prep_gate();
        step_until(&mut harness, "the first preparation to finish", |state| {
            state.boot_phase() == BootPhase::Ready
        });

        // Fail it again, then park the retry's real preparation on the gate: a
        // retry that runs to completion would re-file the claim it just
        // withdrew, and prove nothing.
        harness.state_mut().test_raise_storage_prep_gate();
        harness
            .state_mut()
            .test_fail_storage_prep_gate(TaskError::WalletStorageNotReady);
        harness.run_steps(3);
        let parked = rt.block_on(app_context.test_hold_prepare_gate());
        harness.get_by_label("Try again").click();
        harness.run_steps(3);

        // Leave and come back. The gate must re-raise: this network's storage
        // has an unfinished preparation behind it.
        harness.state_mut().change_network(second);
        poll_until(&mut harness, "the switch away to complete", |state| {
            state.current_app_context().network() == second
                && state.boot_phase() == BootPhase::Ready
        });
        harness.state_mut().change_network(first);
        harness.run_steps(3);

        assert!(
            matches!(harness.state().boot_phase(), BootPhase::Preparing { .. }),
            "returning to a network whose retry never finished must re-raise the \
             gate, not hand back an app running on unprepared storage",
        );

        drop(parked);
        step_until(&mut harness, "the parked preparation to finish", |state| {
            state.boot_phase() == BootPhase::Ready
        });
    });
}
