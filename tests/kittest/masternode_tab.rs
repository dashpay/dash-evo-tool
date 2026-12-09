//! IT-MN-TAB — Masternodes root tab: Expert-Mode nav gate + live de-gating (B2),
//! empty state + card grid (B3).

use crate::support::{mount_app, with_isolated_data_dir};
use dash_evo_tool::app::TaskResult;
use dash_evo_tool::backend_task::{BackendTaskContext, BackendTaskSuccessResult};
use dash_evo_tool::context::AppContext;
use dash_evo_tool::model::dpns_voting::operator::MasternodesSegment;
use dash_evo_tool::model::qualified_identity::encrypted_key_storage::{KeyStorage, PrivateKeyData};
use dash_evo_tool::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
use dash_evo_tool::model::qualified_identity::{
    IdentityStatus, IdentityType, PrivateKeyTarget, QualifiedIdentity,
};
use dash_evo_tool::model::user_role::UserRole;
use dash_evo_tool::ui::{RootScreenType, Screen, ScreenLike};
use dash_sdk::dpp::identity::Identity;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::dpp::version::PlatformVersion;
use dash_sdk::platform::{Identifier, IdentityPublicKey};
use egui::accesskit::{Role, Toggled};
use egui_kittest::kittest::{NodeT, Queryable};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a spawned backend task gets to land its writes before a test gives
/// up on it. Generous on purpose: the suite runs many harnesses in parallel,
/// each with its own multi-worker runtime, so a task that finishes instantly
/// alone can be starved for seconds. Exceeding this means something is wedged,
/// not merely slow.
const BACKEND_TASK_DEADLINE: Duration = Duration::from_secs(30);

/// Step `harness` until `settled` holds, or until [`BACKEND_TASK_DEADLINE`]
/// passes.
///
/// Backend work runs off the frame thread, so a fixed `run_steps(n)` budget
/// asserts on whatever happened to have landed by frame `n` — which on a loaded
/// machine is regularly nothing. Returns quietly on timeout so the caller's own
/// assertion is the one that reports what was still missing.
fn settle_until(
    harness: &mut egui_kittest::Harness<'static, dash_evo_tool::app::AppState>,
    mut settled: impl FnMut(&egui_kittest::Harness<'static, dash_evo_tool::app::AppState>) -> bool,
) {
    let deadline = Instant::now() + BACKEND_TASK_DEADLINE;
    while Instant::now() < deadline {
        harness.step();
        if settled(harness) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Seed one wallet-less masternode/evonode identity into the live per-network
/// identity DB (alias = `alias`, id = `[byte; 32]`, no keys → read-only node).
fn seed_node(app_context: &Arc<AppContext>, byte: u8, alias: &str, node_type: IdentityType) {
    let pv = PlatformVersion::latest();
    let identity =
        Identity::create_basic_identity(Identifier::from([byte; 32]), pv).expect("basic identity");
    let _ = identity.id();
    let qi = QualifiedIdentity {
        identity,
        associated_voter_identity: None,
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: node_type,
        alias: Some(alias.to_string()),
        private_keys: KeyStorage::default(),
        dpns_names: vec![],
        associated_wallets: BTreeMap::new(),
        secret_access: None,
        wallet_index: None,
        top_ups: BTreeMap::new(),
        status: IdentityStatus::PendingCreation,
        network: app_context.network(),
    };
    app_context
        .insert_local_qualified_identity(&qi, &None)
        .expect("seed masternode insert");
}

/// Seed a masternode that has an associated voter identity, inserting BOTH the
/// node and its (separately stored) voter identity into the local DB. Returns
/// the voter identity's id so a test can assert its deletion. The node id is
/// `[byte; 32]`; the voter id is `[byte ^ 0xFF; 32]`.
/// Cache a contest that Platform reports as still running.
fn seed_open_contest(app_context: &Arc<AppContext>, name: &str) {
    app_context
        .insert_name_contests_as_normalized_names(vec![name.to_owned()])
        .expect("list the contest");
    app_context
        .update_contested_name_ending_times([(
            name.to_owned(),
            dash_evo_tool::utils::time::now_ms() + 600_000,
        )])
        .expect("store its end time");
}

fn seed_node_with_voter(app_context: &Arc<AppContext>, byte: u8, alias: &str) -> Identifier {
    let pv = PlatformVersion::latest();
    let voter_id = Identifier::from([byte ^ 0xFF; 32]);
    let voter_identity =
        Identity::create_basic_identity(voter_id, pv).expect("voter basic identity");
    let voter_key = dash_sdk::platform::IdentityPublicKey::random_key(1, Some(1), pv);

    // The voter identity is stored as its own local record so its deletion on
    // node removal is observable.
    let voter_qi = QualifiedIdentity {
        identity: voter_identity.clone(),
        associated_voter_identity: None,
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: IdentityType::User,
        alias: Some(format!("{alias}-voter")),
        private_keys: KeyStorage::default(),
        dpns_names: vec![],
        associated_wallets: BTreeMap::new(),
        secret_access: None,
        wallet_index: None,
        top_ups: BTreeMap::new(),
        status: IdentityStatus::Active,
        network: app_context.network(),
    };
    app_context
        .insert_local_qualified_identity(&voter_qi, &None)
        .expect("seed voter insert");

    let node_identity = Identity::create_basic_identity(Identifier::from([byte; 32]), pv)
        .expect("node basic identity");
    let node_qi = QualifiedIdentity {
        identity: node_identity,
        associated_voter_identity: Some((voter_identity, voter_key)),
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: IdentityType::Masternode,
        alias: Some(alias.to_string()),
        private_keys: KeyStorage::default(),
        dpns_names: vec![],
        associated_wallets: BTreeMap::new(),
        secret_access: None,
        wallet_index: None,
        top_ups: BTreeMap::new(),
        status: IdentityStatus::PendingCreation,
        network: app_context.network(),
    };
    app_context
        .insert_local_qualified_identity(&node_qi, &None)
        .expect("seed node-with-voter insert");
    voter_id
}

/// Seed a masternode whose associated voter identity carries one public key,
/// so the detail view's "Manage keys" list renders a deterministic
/// "Voting key ›" button (voter-target keys are always labelled "Voting").
fn seed_node_with_voter_key(app_context: &Arc<AppContext>, byte: u8, alias: &str) {
    let pv = PlatformVersion::latest();
    let mut voter_identity =
        Identity::create_basic_identity(Identifier::from([byte ^ 0xFF; 32]), pv)
            .expect("voter basic identity");
    let voter_key = dash_sdk::platform::IdentityPublicKey::random_key(1, Some(1), pv);
    voter_identity.add_public_key(voter_key.clone());

    let node_identity = Identity::create_basic_identity(Identifier::from([byte; 32]), pv)
        .expect("node basic identity");
    let node_qi = QualifiedIdentity {
        identity: node_identity,
        associated_voter_identity: Some((voter_identity, voter_key.clone())),
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: IdentityType::Masternode,
        alias: Some(alias.to_string()),
        private_keys: KeyStorage::from(BTreeMap::from([(
            (PrivateKeyTarget::PrivateKeyOnVoterIdentity, voter_key.id()),
            (
                QualifiedIdentityPublicKey::from(voter_key),
                PrivateKeyData::InVault,
            ),
        )])),
        dpns_names: vec![],
        associated_wallets: BTreeMap::new(),
        secret_access: None,
        wallet_index: None,
        top_ups: BTreeMap::new(),
        status: IdentityStatus::PendingCreation,
        network: app_context.network(),
    };
    app_context
        .insert_local_qualified_identity(&node_qi, &None)
        .expect("seed node-with-voter-key insert");
}

/// Seed a masternode with one locally held key. Insertion migrates the clear
/// key into the keyless vault, matching a loaded node with no password.
fn seed_node_with_unprotected_held_key(app_context: &Arc<AppContext>, byte: u8, alias: &str) {
    let pv = PlatformVersion::latest();
    let key = IdentityPublicKey::random_key(1, Some(1), pv);
    let identity = Identity::new_with_id_and_keys(
        Identifier::from([byte; 32]),
        BTreeMap::from([(key.id(), key.clone())]),
        pv,
    )
    .expect("masternode identity with key");
    let private_keys = KeyStorage::from(BTreeMap::from([(
        (PrivateKeyTarget::PrivateKeyOnMainIdentity, key.id()),
        (
            QualifiedIdentityPublicKey::from(key),
            PrivateKeyData::Clear(dash_evo_tool::test_support::keys::secret_bytes()),
        ),
    )]));
    let node_qi = QualifiedIdentity {
        identity,
        associated_voter_identity: None,
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: IdentityType::Masternode,
        alias: Some(alias.to_string()),
        private_keys,
        dpns_names: vec![],
        associated_wallets: BTreeMap::new(),
        secret_access: None,
        wallet_index: None,
        top_ups: BTreeMap::new(),
        status: IdentityStatus::Active,
        network: app_context.network(),
    };
    app_context
        .insert_local_qualified_identity(&node_qi, &None)
        .expect("seed node-with-unprotected-key insert");
}

/// TC-FR1-01…04 — the Masternodes nav entry is absent below the Power role and
/// present at Power or above. Raising the role flips the gate; the nav rail
/// re-evaluates the per-entry `FeatureGate::Masternodes` skip each frame.
/// Counted with `query_all_by_label` because the nav button exposes both a
/// Button and an inner Label node for the same text.
#[test]
fn nav_gated_by_expert_mode() {
    with_isolated_data_dir(|| {
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();

        app_context.set_user_role(UserRole::Everyday);
        harness.run_steps(3);
        assert_eq!(
            harness.query_all_by_label("Masternodes").count(),
            0,
            "the Masternodes nav entry must be absent below the Power role"
        );

        app_context.set_user_role(UserRole::Power);
        harness.run_steps(3);
        assert!(
            harness.query_all_by_label("Masternodes").count() >= 1,
            "the Masternodes nav entry must appear at the Power role"
        );
    });
}

/// TC-EDGE-05/06 (§10.11) — live de-gating: with the Masternodes tab active,
/// flipping Expert Mode off falls the active tab back to the Identities hub
/// (the gated screen is never shown without its gate). Drives the guard in
/// `active_root_screen_mut` directly by selecting the tab, then revoking the
/// gate.
///
/// The fallback must land on a tab the nav still carries. It used to land on
/// the legacy standalone `Identities` screen, which no nav entry points at any
/// more — a de-gated user was stranded there with no highlighted nav entry and
/// no way back, the same dead end the "Just Explore" landing hit.
#[test]
fn de_gating_falls_back_to_identity_hub() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();

        // Power role on, select the Masternodes tab — it stays selected.
        app_context.set_user_role(UserRole::Power);
        harness.state_mut().selected_main_screen = RootScreenType::RootScreenMasternodes;
        harness.run_steps(3);
        assert_eq!(
            harness.state().selected_main_screen,
            RootScreenType::RootScreenMasternodes,
            "the Masternodes tab stays active at the Power role"
        );

        // Drop below Power — the active tab must fall back to the Identities hub.
        app_context.set_user_role(UserRole::Everyday);
        harness.run_steps(3);
        assert_eq!(
            harness.state().selected_main_screen,
            RootScreenType::RootScreenIdentityHub,
            "de-gating must fall the active tab back to the Identities hub, the \
             single identity entry the nav still carries"
        );
    });
}

/// Raise to the Power role, activate the Masternodes tab, and reload its cached
/// list (the direct field-set bypasses `set_main_screen`, so drive the screen's
/// arrival refresh explicitly — the same call `set_main_screen` makes).
fn activate_masternodes_tab(
    harness: &mut egui_kittest::Harness<'static, dash_evo_tool::app::AppState>,
    app_context: &Arc<AppContext>,
) {
    app_context.set_user_role(UserRole::Power);
    harness.state_mut().selected_main_screen = RootScreenType::RootScreenMasternodes;
    harness
        .state_mut()
        .active_root_screen_mut()
        .refresh_on_arrival();
    harness.run_steps(3);
}

/// TC-FR2-01…05 — with zero nodes loaded the Masternodes tab renders the empty
/// state with the exact canonical §7 copy: heading, body, primary CTA, and the
/// reassurance line.
#[test]
fn empty_state_renders_canonical_copy() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        activate_masternodes_tab(&mut harness, &app_context);

        assert!(
            harness.query_by_label("No masternodes loaded").is_some(),
            "empty-state heading must render (TC-FR2-02)"
        );
        assert!(
            harness
                .query_by_label(
                    "Load a masternode or evonode to vote on DPNS name contests and manage its \
                     owner and payout keys."
                )
                .is_some(),
            "empty-state body copy must render verbatim (TC-FR2-03)"
        );
        assert!(
            harness.query_by_label("Load a masternode").is_some(),
            "empty-state primary CTA must render (TC-FR2-04)"
        );
        assert!(
            harness
                .query_by_label(
                    "Have your node's ProTxHash to hand. Keys are optional — a node loads \
                     read-only without them."
                )
                .is_some(),
            "empty-state reassurance line must render verbatim (TC-FR2-05)"
        );
    });
}

/// VOTE-TC-081 — Masternodes carries the `Votes | Nodes` header with Votes
/// listed first; with nothing needing a vote and no history, Nodes opens.
#[test]
fn masternodes_opens_on_nodes_when_nothing_needs_a_vote() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        activate_masternodes_tab(&mut harness, &app_context);

        let votes = harness.get_by_label("Votes");
        let nodes = harness.get_by_label("Nodes");
        assert!(
            votes.rect().left() < nodes.rect().left(),
            "Votes must be listed before Nodes"
        );
        assert!(harness.query_by_label("No masternodes loaded").is_some());
        assert_eq!(masternodes_segment(&mut harness), MasternodesSegment::Nodes);
    });
}

/// The Votes segment keeps its sub-views reachable: Scheduled opens in place.
#[test]
fn votes_scheduled_view_is_clickable() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenMasternodes);
        harness.run_steps(3);
        harness.get_by_label("Votes").click();
        harness.run_steps(3);

        harness.get_by_label("Scheduled").click();
        harness.run_steps(3);

        assert_eq!(
            harness.state().selected_main_screen,
            RootScreenType::RootScreenMasternodes
        );
        assert!(harness.query_by_label("No scheduled votes.").is_some());
    });
}

/// VOTE-TC-082 — a persisted retired DPNS route opens the matching Votes view.
#[test]
fn persisted_scheduled_votes_route_opens_votes_scheduled() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenDPNSScheduledVotes);
        harness.run_steps(3);

        assert_eq!(
            harness.state().selected_main_screen,
            RootScreenType::RootScreenMasternodes
        );
        assert_eq!(masternodes_segment(&mut harness), MasternodesSegment::Votes);
        assert!(harness.query_by_label("No scheduled votes.").is_some());
    });
}

/// VOTE-TC-083 — the retired "My usernames" route opens the Identities hub.
#[test]
fn persisted_owned_names_route_opens_the_identity_hub() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let harness = mount_app(RootScreenType::RootScreenDPNSOwnedNames);
        assert_eq!(
            harness.state().selected_main_screen,
            RootScreenType::RootScreenIdentityHub
        );
    });
}

fn masternodes_segment(
    harness: &mut egui_kittest::Harness<'static, dash_evo_tool::app::AppState>,
) -> MasternodesSegment {
    let Screen::MasternodesScreen(screen) = harness
        .state_mut()
        .main_screens
        .get_mut(&RootScreenType::RootScreenMasternodes)
        .expect("masternodes screen")
    else {
        panic!("the Masternodes root must contain the Masternodes screen");
    };
    screen.segment()
}

/// VOTE-TC-013 — To decide exposes the actionable no-voter-key state; its
/// `Load a masternode` action opens the Nodes load form.
#[test]
fn to_decide_without_a_voting_key_shows_the_load_action() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenDPNSActiveContests);
        let app_context = harness.state().current_app_context().clone();
        seed_open_contest(&app_context, "alice");
        let Screen::MasternodesScreen(masternodes) = harness
            .state_mut()
            .main_screens
            .get_mut(&RootScreenType::RootScreenMasternodes)
            .expect("masternodes screen")
        else {
            panic!("the Masternodes root must contain the Masternodes screen");
        };
        masternodes.votes_mut().refresh();
        harness.run_steps(5);

        assert!(
            harness
                .query_by_label("No masternodes are loaded.")
                .is_some(),
            "the no-voter-key explanation must render in To decide"
        );
        harness.get_by_label("Load a masternode").click();
        harness.run_steps(3);
        assert_eq!(
            harness.state().selected_main_screen,
            RootScreenType::RootScreenMasternodes
        );
        assert_eq!(masternodes_segment(&mut harness), MasternodesSegment::Nodes);
        assert!(
            harness.query_by_label("ProTxHash").is_some(),
            "the load form must open"
        );
    });
}

#[test]
fn blocker_keyless_node_add_voting_key_opens_reimport_form() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenDPNSActiveContests);
        let app_context = harness.state().current_app_context().clone();
        seed_node(&app_context, 93, "keyless", IdentityType::Masternode);
        seed_open_contest(&app_context, "alice");
        let Screen::MasternodesScreen(masternodes) = harness
            .state_mut()
            .main_screens
            .get_mut(&RootScreenType::RootScreenMasternodes)
            .expect("masternodes screen")
        else {
            panic!("the Masternodes root must contain the Masternodes screen");
        };
        masternodes.votes_mut().refresh();
        harness.run_steps(5);

        assert!(
            harness
                .query_by_label("None of your nodes has a voting key on this device.")
                .is_some(),
            "the no-voter-key explanation must render in To decide"
        );
        harness.get_by_label("Add a voting key").click();
        harness.run_steps(3);
        assert_eq!(
            harness.state().selected_main_screen,
            RootScreenType::RootScreenMasternodes
        );
        assert_eq!(masternodes_segment(&mut harness), MasternodesSegment::Nodes);
        assert!(
            harness.query_by_label("ProTxHash").is_some(),
            "the load form must open"
        );
    });
}

/// A full result queue must yield to the window event loop while Voting refreshes a large cache.
#[test]
fn voting_refresh_burst_yields_between_frames() {
    with_isolated_data_dir(|| {
        // Disable backend dispatch before the click; inject equivalent results without network work.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _guard = rt.enter();
        let mut harness = mount_app(RootScreenType::RootScreenMasternodes);
        let context = harness.state().current_app_context().clone();
        rt.block_on(harness.state().subtasks.shutdown_async())
            .unwrap();
        context
            .insert_name_contests_as_normalized_names(
                (0..985).map(|index| format!("cached{index:04}")).collect(),
            )
            .unwrap();
        harness.get_by_label("Votes").click();
        harness.run_steps(3);
        assert_eq!(masternodes_segment(&mut harness), MasternodesSegment::Votes);
        let sender = harness.state().task_result_sender.clone();
        let mut queued = 0;
        while sender
            .try_send(TaskResult::CacheUpdated(
                dash_evo_tool::backend_task::CacheUpdate {
                    network: harness.state().current_app_context().network(),
                    domain: dash_evo_tool::backend_task::CacheDomain::Dpns,
                },
            ))
            .is_ok()
        {
            queued += 1;
        }
        assert!(
            queued >= 192,
            "the synthetic burst must fill most of the channel"
        );
        let started = Instant::now();
        harness.step();
        let elapsed = started.elapsed();
        let remaining = harness.state().task_result_receiver.len();
        eprintln!(
            "Voting985contest refresh burst: frame={elapsed:?}; remaining={remaining}/{queued}"
        );
        // Egui may run multiple update passes during one frame; it must still yield with work queued.
        assert!(
            remaining > 0,
            "A frame must yield instead of processing the entire refresh burst; elapsed={elapsed:?}, remaining={remaining}"
        );
        assert_eq!(
            harness.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay,
            Duration::ZERO,
            "pending results must schedule another frame"
        );
        let mut frames = 1;
        let mut longest = elapsed;
        while !harness.state().task_result_receiver.is_empty() && frames < 512 {
            let started = Instant::now();
            harness.step();
            longest = longest.max(started.elapsed());
            frames += 1;
        }
        eprintln!("Voting refresh burst completed in {frames} frames; longest frame={longest:?}");
        assert!(
            harness.state().task_result_receiver.is_empty(),
            "deferred refreshes must eventually be delivered"
        );
        rt.block_on(context.wallet_backend().unwrap().shutdown());
    });
}

#[test]
fn deferred_backend_results_preserve_success_error_order() {
    use dash_evo_tool::backend_task::error::TaskError;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _guard = rt.enter();
        let mut harness = mount_app(RootScreenType::RootScreenMasternodes);
        rt.block_on(harness.state().subtasks.shutdown_async())
            .unwrap();
        let sender = harness.state().task_result_sender.clone();
        for _ in 0..192 {
            sender.try_send(TaskResult::Repaint).unwrap();
        }
        sender
            .try_send(TaskResult::Success {
                context: BackendTaskContext::Unknown,
                result: Box::new(BackendTaskSuccessResult::Message(
                    "First result delivered.".to_owned(),
                )),
            })
            .unwrap();
        let error = TaskError::DpnsCurrentVoteUnavailable;
        let error_text = error.to_string();
        sender
            .try_send(TaskResult::Error {
                context: BackendTaskContext::Unknown,
                error,
            })
            .unwrap();
        sender
            .try_send(TaskResult::CacheUpdated(
                dash_evo_tool::backend_task::CacheUpdate {
                    network: harness.state().current_app_context().network(),
                    domain: dash_evo_tool::backend_task::CacheDomain::Dpns,
                },
            ))
            .unwrap();
        sender
            .try_send(TaskResult::Success {
                context: BackendTaskContext::Unknown,
                result: Box::new(BackendTaskSuccessResult::Message(
                    "Last result delivered.".to_owned(),
                )),
            })
            .unwrap();
        harness.step();
        assert!(
            harness.query_by_label("Last result delivered.").is_none(),
            "later results must remain queued when a frame yields"
        );
        for _ in 0..64 {
            harness.step();
            if harness.state().task_result_receiver.is_empty() {
                break;
            }
        }
        assert!(harness.state().task_result_receiver.is_empty());
        let first = harness.get_by_label("First result delivered.").rect();
        let error = harness.get_by_label(&error_text).rect();
        let last = harness.get_by_label("Last result delivered.").rect();
        assert!(
            first.top() < error.top() && error.top() < last.top(),
            "typed success/error results must retain their arrival order across frames"
        );
        rt.block_on(
            harness
                .state()
                .current_app_context()
                .wallet_backend()
                .unwrap()
                .shutdown(),
        );
    });
}

/// TC-FR3-01/15, TC-FR7-01, TC-NFR6-01 — with nodes loaded the grid renders one
/// card per node (not the empty state), each card is a single accessible click
/// target labelled `Open {node}`, the status label pairs with its colour, and
/// the top-right Refresh toolbar button is present.
#[test]
fn card_grid_renders_seeded_nodes() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();

        seed_node(&app_context, 0x91, "mn-east-01", IdentityType::Masternode);
        seed_node(&app_context, 0x92, "evo-west-02", IdentityType::Evonode);
        activate_masternodes_tab(&mut harness, &app_context);

        // Empty state is gone; both node headings render (TC-FR3-01/15).
        assert!(
            harness.query_by_label("No masternodes loaded").is_none(),
            "empty state must not render once nodes are loaded (TC-FR2-07)"
        );
        assert!(
            harness.query_by_label("mn-east-01").is_some(),
            "masternode card heading must render"
        );
        assert!(
            harness.query_by_label("evo-west-02").is_some(),
            "evonode card heading must render"
        );

        // Each card is one accessible click target labelled `Open {node}`
        // (TC-NFR6-01).
        assert!(
            harness.query_by_label("Open mn-east-01").is_some(),
            "card must expose a single accessible `Open {{node}}` label"
        );

        // Status label pairs colour with text — never colour-only (TC-NFR6-03) —
        // and names the subject explicitly, so the dot cannot be misread as Core
        // or PoSe health. The tab is Power-gated, so the status always renders here.
        assert!(
            harness
                .query_all_by_label("Platform identity: Pending Creation")
                .count()
                >= 1,
            "identity-status label must render as text alongside its dot, naming Platform identity"
        );

        // Top-right Refresh toolbar button (TC-FR7-01).
        assert!(
            harness.query_all_by_label("Refresh").count() >= 1,
            "Refresh toolbar button must be present on the card list"
        );
    });
}

/// TC-FR4-01/02/04/18/21 — the empty-state CTA opens the load form with the
/// full MN/Evonode field set (ProTxHash, both type segments, key inputs,
/// always-visible Warning note) and no User segment; Cancel returns to the list.
#[test]
fn load_form_opens_from_cta_and_cancels() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        activate_masternodes_tab(&mut harness, &app_context);

        // Open the load form from the empty-state primary CTA.
        harness.get_by_label("Load a masternode").click();
        harness.run_steps(3);

        // Field set present (TC-FR4-01/02): ProTxHash + both type segments + the
        // submit button. The empty-state heading is gone.
        assert!(
            harness.query_by_label("No masternodes loaded").is_none(),
            "empty state must be replaced by the load form"
        );
        assert!(
            harness.query_by_label("ProTxHash").is_some(),
            "ProTxHash field label must render"
        );
        assert!(
            harness.query_all_by_label("Masternode").count() >= 1,
            "Masternode type segment must render"
        );
        assert!(
            harness.query_by_label("Evonode").is_some(),
            "Evonode type segment must render (TC-FR4-04: no User segment)"
        );
        assert!(
            harness.query_by_label("Load masternode").is_some(),
            "the Load submit button must render"
        );

        // Warning-tone key-storage note is always visible (TC-FR4-18).
        assert!(
            harness
                .query_by_label(
                    "Set an optional password to encrypt these keys on this device. Without one, \
                     they are stored unencrypted and you can add protection later from the key \
                     screen."
                )
                .is_some(),
            "the always-visible Warning-tone key-storage note must render verbatim"
        );

        // Cancel returns to the list / empty state (TC-FR4-21). The Cancel
        // button sits at the bottom of the scrollable form; give the harness a
        // taller window so the whole form (back link + fields + actions row)
        // fits and the button is reachable in this headless viewport.
        harness.set_size(egui::vec2(1280.0, 1200.0));
        harness.run_steps(2);
        harness.get_by_label("Cancel").click();
        harness.run_steps(3);
        assert!(
            harness.query_by_label("No masternodes loaded").is_some(),
            "Cancel must return to the list without loading"
        );
    });
}

/// The load form carries the same `‹ All masternodes` back link as the detail
/// view (wireframe C): it renders at the top of the form and returns to the list
/// without loading anything. This is the always-visible navigation affordance,
/// distinct from the bottom Cancel button.
#[test]
fn load_form_back_link_returns_to_list() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        activate_masternodes_tab(&mut harness, &app_context);

        // Open the load form from the empty-state primary CTA.
        harness.get_by_label("Load a masternode").click();
        harness.run_steps(3);
        assert!(
            harness.query_by_label("No masternodes loaded").is_none(),
            "empty state must be replaced by the load form"
        );

        // The back link is present at the top of the form and returns to the
        // list (empty state) without loading.
        assert!(
            harness.query_by_label("‹ All masternodes").is_some(),
            "the load form must render the `‹ All masternodes` back link"
        );
        harness.get_by_label("‹ All masternodes").click();
        harness.run_steps(3);
        assert!(
            harness.query_by_label("No masternodes loaded").is_some(),
            "the back link must return to the list without loading"
        );
    });
}

/// TC-FR5-01/02/07, TC-FR9-01/02, TC-FR11-01/02, TC-FR7-04 — clicking a card
/// opens the detail view with the ordered sections (Actions row present with all
/// three credit actions), the Evonode-only claim cross-link shown for an evonode
/// but absent for a masternode, a detail Refresh button, and the `‹ All
/// masternodes` back row returning to the list.
#[test]
fn detail_view_opens_from_card_with_sections_and_back() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node(&app_context, 0x93, "mn-detail-01", IdentityType::Masternode);
        seed_node(&app_context, 0x94, "evo-detail-02", IdentityType::Evonode);
        activate_masternodes_tab(&mut harness, &app_context);

        // Open the masternode's detail view.
        harness.get_by_label("Open mn-detail-01").click();
        harness.run_steps(3);

        // Section presence + Actions row (TC-FR5-01, TC-FR9-01). The alias shows
        // both in the header and the page-scoped pill, so count ≥ 1.
        assert!(
            harness.query_all_by_label("mn-detail-01").count() >= 1,
            "header alias"
        );
        assert!(
            harness.query_by_label("Actions").is_some(),
            "Actions section"
        );
        assert!(
            harness.query_by_label("Withdraw").is_some(),
            "Withdraw action"
        );
        assert!(
            harness.query_by_label("Top up").is_none(),
            "Top up action was removed from the masternode detail screen"
        );
        assert!(
            harness.query_by_label("Transfer").is_none(),
            "Transfer action was removed from the masternode detail screen"
        );
        assert!(
            harness
                .query_by_role_and_label(Role::DisclosureTriangle, "Keys")
                .is_some(),
            "Keys section"
        );
        assert!(
            harness
                .query_by_role_and_label(Role::DisclosureTriangle, "Danger zone")
                .is_some(),
            "Danger zone section"
        );
        assert!(
            harness.query_all_by_label("Refresh").count() >= 1,
            "detail Refresh button (TC-FR7-04)"
        );
        // Claim cross-link absent for a plain masternode (TC-FR11-02).
        assert!(
            harness.query_by_label("Claim token rewards ›").is_none(),
            "masternode detail must not show the evonode claim cross-link"
        );

        // Back row returns to the card list (TC-FR5-07).
        harness.get_by_label("‹ All masternodes").click();
        harness.run_steps(3);
        assert!(
            harness.query_all_by_label("mn-detail-01").count() >= 1,
            "back row returns to the card grid"
        );

        // The evonode's detail view shows the claim cross-link (TC-FR11-01).
        harness.get_by_label("Open evo-detail-02").click();
        harness.run_steps(3);
        assert!(
            harness.query_by_label("Claim token rewards ›").is_some(),
            "evonode detail must show the claim cross-link"
        );
    });
}

/// VOTE-TC-091: the node detail lists the node's votes and its list status;
/// `Vote with this node` opens Votes ▸ To decide with that node alone and no
/// staged decision. Without a voting key the action is disabled.
#[test]
fn detail_vote_with_this_node_opens_votes_for_that_node() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node(&app_context, 0x95, "mn-vote-01", IdentityType::Masternode);
        seed_node_with_voter_key(&app_context, 0x96, "mn-vote-02");
        activate_masternodes_tab(&mut harness, &app_context);

        harness.get_by_label("Open mn-vote-01").click();
        harness.run_steps(3);
        assert!(harness.query_by_label("This node's votes").is_some());
        assert!(
            harness
                .query_by_label("Masternode list membership unknown.")
                .is_some()
        );
        assert!(harness.query_by_label("DPNS Voting").is_none());
        let keyless = harness.get_by_label("Vote with this node");
        assert!(
            keyless.accesskit_node().is_disabled(),
            "a key-less node cannot vote"
        );

        harness.get_by_label("‹ All masternodes").click();
        harness.run_steps(3);
        harness.get_by_label("Open mn-vote-02").click();
        harness.run_steps(3);

        harness.get_by_label("Vote with this node").scroll_to_me();
        harness.run_steps(3);
        assert!(
            harness
                .ctx
                .content_rect()
                .contains_rect(harness.get_by_label("Vote with this node").rect())
        );
        harness.get_by_label("Vote with this node").click();
        harness.run_steps(3);
        assert_eq!(
            harness.state().selected_main_screen,
            RootScreenType::RootScreenMasternodes
        );
        assert!(harness.query_by_label("To decide").is_some());
        assert!(
            harness
                .query_by_label_contains("Vote with: Custom · 1 node")
                .is_some(),
            "the node-set chip names that single node"
        );
    });
}

/// The open `Add voting key` prompt and the key typed into it belong to the
/// user's session, not to the stored record, so a backend result that merely
/// lands while this page is visible must leave both alone.
///
/// Results reach whichever screen is visible, and several arrive with no user
/// action at all — the auto-started identity-discovery sweep emits one
/// `Progress` per scanned index. Re-opening the detail view on each one rebuilt
/// it from the store and silently discarded a half-entered voting key, which
/// read to the user as the prompt collapsing by itself.
#[test]
fn an_unrelated_task_result_keeps_the_open_voter_key_prompt() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node(&app_context, 0x97, "mn-vote-keep", IdentityType::Masternode);
        activate_masternodes_tab(&mut harness, &app_context);
        harness.get_by_label("Open mn-vote-keep").click();
        harness.run_steps(3);
        toggle_detail_section(&mut harness, "Keys");

        click_detail_button(&mut harness, "Add voting key");
        harness
            .query_all_by_role(Role::PasswordInput)
            .next()
            .expect("the scoped prompt renders a masked voting-key field")
            .focus();
        harness.event(egui::Event::Text("a-half-typed-voting-key".to_string()));
        harness.step();
        assert!(
            !harness.get_by_label("Save").accesskit_node().is_disabled(),
            "the premise: Save arms itself once the prompt holds a key"
        );

        // A result for a task this screen never dispatched, delivered through
        // the same channel the discovery sweep and the SPV event bridge use.
        harness
            .state()
            .task_result_sender
            .try_send(TaskResult::Success {
                context: BackendTaskContext::Unknown,
                result: Box::new(BackendTaskSuccessResult::Progress {
                    message: "Searching wallet identity index 1 of about 21.".to_string(),
                    current: 1,
                    total: 21,
                }),
            })
            .expect("the frame loop's task channel accepts a result");
        harness.run_steps(3);

        assert!(
            harness.query_by_label("Add voting key").is_none(),
            "an unrelated result must not collapse the prompt back to its button"
        );
        assert!(
            harness.query_by_label("Save").is_some(),
            "the open prompt must survive an unrelated backend result"
        );
        assert!(
            !harness.get_by_label("Save").accesskit_node().is_disabled(),
            "the key typed into the prompt must survive with it"
        );
    });
}

/// TC-NAV-12 / TC-FR6-07 (release-blocking) — selecting a masternode on the
/// Masternodes page (opening its detail via a card click) must NEVER write the
/// app-global identity selection. With no User identity loaded, the
/// app-global selection must stay `None` even after a masternode is in view, and
/// stay `None` after navigating away to Identities/Identity Hub.
#[test]
fn masternode_selection_never_leaks_to_app_global_identity() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node(&app_context, 0x96, "mn-leak-01", IdentityType::Masternode);

        // Baseline: no app-global identity selected.
        assert!(
            app_context.selected_identity_id().is_none(),
            "no app-global identity should be selected initially"
        );

        // Open the masternode's detail — this sets the page-scoped selection.
        activate_masternodes_tab(&mut harness, &app_context);
        harness.get_by_label("Open mn-leak-01").click();
        harness.run_steps(3);

        // FR-6 boundary: the masternode must NOT have become the app-global
        // identity, nor resolve as one.
        assert!(
            app_context.selected_identity_id().is_none(),
            "masternode selection must not write the app-global identity id"
        );
        assert!(
            app_context.resolve_selected_identity().is_none(),
            "a masternode must never resolve as the app-global identity"
        );

        // Navigate away to the Identity Hub — still no leak.
        harness.state_mut().selected_main_screen = RootScreenType::RootScreenIdentityHub;
        harness.run_steps(3);
        assert!(
            app_context.resolve_selected_identity().is_none(),
            "the app-global identity stays unset on the Hub after MN selection"
        );
    });
}

/// TC-US4-01/02/06/07 — the detail Remove flow: the danger button opens a
/// confirmation with the `Remove masternode` verb; confirming deletes only the
/// target node (its card disappears) and leaves other nodes intact (isolation).
#[test]
fn remove_flow_deletes_only_target_node() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node(&app_context, 0x97, "mn-remove-me", IdentityType::Masternode);
        seed_node(&app_context, 0x98, "mn-keep-me", IdentityType::Masternode);
        activate_masternodes_tab(&mut harness, &app_context);

        // Two nodes present in the DB.
        assert_eq!(
            app_context
                .load_local_masternode_identities()
                .expect("load")
                .len(),
            2
        );

        // Open the target node's detail and click the danger Remove button
        // (unique before the dialog opens).
        harness.get_by_label("Open mn-remove-me").click();
        harness.run_steps(3);
        toggle_detail_section(&mut harness, "Danger zone");
        click_detail_button(&mut harness, "Remove masternode");

        // The confirmation is open with the `Remove masternode` verb; confirm by
        // clicking the danger button (last node with that label — the section
        // button, dialog title, and confirm button all share the verb).
        let confirm = harness
            .query_all_by_label("Remove masternode")
            .last()
            .expect("confirm button present");
        confirm.click();
        // Removal runs on the backend. Wait for its result to navigate back
        // to the list before checking the cards, not merely for the DB write.
        settle_until(&mut harness, |harness| {
            harness.query_by_label("Open mn-keep-me").is_some()
        });
        assert!(
            harness.query_by_label("Open mn-keep-me").is_some(),
            "removal must return to the masternode list"
        );

        // Only the target node was deleted; the other remains (isolation).
        let remaining = app_context
            .load_local_masternode_identities()
            .expect("load");
        assert_eq!(remaining.len(), 1, "exactly one node removed");
        assert_eq!(
            remaining[0].alias.as_deref(),
            Some("mn-keep-me"),
            "the untargeted node must survive"
        );
        assert!(
            harness.query_by_label("mn-remove-me").is_none(),
            "removed node's card must be gone"
        );
        assert!(
            harness.query_all_by_label("mn-keep-me").count() >= 1,
            "kept node's card must remain"
        );
    });
}

/// TC-US4-05 — removing a node also deletes its associated voter identity from
/// local storage, not just the node record. Seeds a masternode whose voter
/// identity is stored separately, removes the node through the confirm flow,
/// and asserts both the node and the voter identity are gone.
#[test]
fn remove_flow_deletes_associated_voter_identity() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        let voter_id = seed_node_with_voter(&app_context, 0xA1, "mn-with-voter");
        activate_masternodes_tab(&mut harness, &app_context);

        // Precondition: both the node and its voter identity are stored.
        assert_eq!(
            app_context
                .load_local_masternode_identities()
                .expect("load")
                .len(),
            1,
            "the masternode must be seeded"
        );
        assert!(
            app_context
                .get_local_qualified_identity(&voter_id)
                .expect("voter read")
                .is_some(),
            "the voter identity must be seeded"
        );

        // Open the node's detail and confirm removal.
        harness.get_by_label("Open mn-with-voter").click();
        harness.run_steps(3);
        toggle_detail_section(&mut harness, "Danger zone");
        click_detail_button(&mut harness, "Remove masternode");
        let confirm = harness
            .query_all_by_label("Remove masternode")
            .last()
            .expect("confirm button present");
        confirm.click();
        // One spawned task deletes the node and then its voter twin, both off
        // the frame thread. Wait for both writes rather than budgeting frames —
        // a frame budget catches the task mid-way and reports whichever delete
        // had not landed yet as a removal that never happened.
        settle_until(&mut harness, |_| {
            app_context
                .load_local_masternode_identities()
                .expect("load")
                .is_empty()
                && app_context
                    .get_local_qualified_identity(&voter_id)
                    .expect("voter read")
                    .is_none()
        });

        // Both the node and its voter identity are deleted.
        assert_eq!(
            app_context
                .load_local_masternode_identities()
                .expect("load")
                .len(),
            0,
            "the masternode must be removed"
        );
        assert!(
            app_context
                .get_local_qualified_identity(&voter_id)
                .expect("voter read")
                .is_none(),
            "the associated voter identity must be removed too (TC-US4-05)"
        );
    });
}

/// Execution-level: clicking a per-key "Manage keys" button in the masternode
/// detail view opens the interactive `KeyInfoScreen` (not the static read-only
/// `KeysScreen`). Seeds a node whose voter identity carries one key so
/// a deterministic "Voting key ›" button renders, clicks it, and asserts a
/// `KeyInfoScreen` is pushed and its "Key Information" heading renders.
#[test]
fn manage_keys_button_opens_key_info_screen() {
    use dash_evo_tool::ui::Screen;

    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node_with_voter_key(&app_context, 0x71, "mn-keys-01");
        activate_masternodes_tab(&mut harness, &app_context);

        harness.get_by_label("Open mn-keys-01").click();
        harness.run_steps(3);
        toggle_detail_section(&mut harness, "Keys");

        // The per-key "Manage keys" list renders a Voting key button.
        assert!(
            harness.query_by_label("Voting key ›").is_some(),
            "the Keys section must render a per-key 'Voting key ›' button"
        );
        // No KeyInfoScreen is on the stack yet.
        assert!(
            !harness
                .state()
                .screen_stack
                .iter()
                .any(|s| matches!(s, Screen::KeyInfoScreen(_))),
            "no KeyInfoScreen should be open before the click"
        );

        harness.get_by_label("Voting key ›").click();
        harness.run_steps(3);

        // Clicking it pushes the interactive KeyInfoScreen.
        assert!(
            matches!(
                harness.state().screen_stack.last(),
                Some(Screen::KeyInfoScreen(_))
            ),
            "clicking a per-key button must push KeyInfoScreen"
        );
        assert!(
            harness.query_by_label("Key Information").is_some(),
            "the pushed KeyInfoScreen must render its 'Key Information' heading"
        );
    });
}

/// Clicking the aggregate protection CTA opens `KeyInfoScreen` with its
/// confirmation dialog already visible, without a second click in that screen.
#[test]
fn add_password_protection_opens_confirmation_dialog() {
    use dash_evo_tool::ui::Screen;

    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node_with_unprotected_held_key(&app_context, 0x72, "mn-protect-01");
        activate_masternodes_tab(&mut harness, &app_context);

        open_node_card(&mut harness, "Open mn-protect-01");
        toggle_detail_section(&mut harness, "Keys");
        assert!(
            harness.query_by_label("Add password protection…").is_some(),
            "an unprotected vault key must offer the aggregate protection action"
        );

        harness.get_by_label("Add password protection…").click();
        harness.run_steps(3);

        assert!(
            matches!(
                harness.state().screen_stack.last(),
                Some(Screen::KeyInfoScreen(_))
            ),
            "the aggregate protection action must push KeyInfoScreen"
        );
        assert!(
            harness
                .query_by_label("Protect this identity's keys with a password?")
                .is_some(),
            "the protection confirmation dialog must be visible immediately"
        );
        assert!(
            harness.query_by_label("Yes, add protection").is_some(),
            "the visible dialog must expose its confirmation action"
        );
    });
}

/// Open a node from the list. In a short window the card can reach below the
/// list's visible area, so it is first scrolled into view, as a user would.
fn open_node_card(harness: &mut App, label: &str) {
    harness.get_by_label(label).scroll_to_me();
    harness.run_steps(3);
    harness.get_by_label(label).click();
    harness.run_steps(3);
}

/// Click a control of the open node detail. The pinned area scrolls on its own
/// once its content outgrows its share of the window, so the control is first
/// scrolled into view, as a user would.
fn click_detail_control(harness: &mut App, role: Role, label: &str) {
    harness.get_by_role_and_label(role, label).scroll_to_me();
    harness.run_steps(3);
    harness.get_by_role_and_label(role, label).click();
    harness.run_steps(3);
}

fn click_detail_button(harness: &mut App, label: &str) {
    click_detail_control(harness, Role::Button, label);
}

/// Toggle a collapsible section of the open node detail by clicking its header.
fn toggle_detail_section(harness: &mut App, title: &str) {
    click_detail_control(harness, Role::DisclosureTriangle, title);
}

/// Whether the section header `title` reports itself expanded.
fn section_expanded(harness: &App, title: &str) -> Option<bool> {
    harness
        .get_by_role_and_label(Role::DisclosureTriangle, title)
        .accesskit_node()
        .data()
        .is_expanded()
}

fn tab_to_detail_control(harness: &mut App, label: &str) {
    for _ in 0..80 {
        harness.key_press(egui::Key::Tab);
        harness.run_steps(1);
        if harness
            .query_by(|node| node.is_focused())
            .is_some_and(|node| node.accesskit_node().label().as_deref() == Some(label))
        {
            harness.run_steps(6);
            return;
        }
    }
    panic!("Tab must reach {label}");
}

#[test]
fn tab_reveals_pinned_section_headers_and_buttons() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut harness =
            open_detail_with_vote_rows(0xBD, "mn-focus", 30, egui::vec2(800.0, 600.0));
        harness.set_size(egui::vec2(800.0, 480.0));
        harness.run_steps(6);
        assert!(
            harness.get_by_label("Danger zone").rect().bottom()
                > harness.get_by_label("This node's votes").rect().top(),
            "the pinned content must overflow"
        );
        for label in ["Keys", "Add voting key", "Danger zone", "Remove masternode"] {
            tab_to_detail_control(&mut harness, label);
            assert_detail_label_unclipped(&harness, label);
            if matches!(label, "Keys" | "Danger zone") {
                harness.key_press(egui::Key::Enter);
                harness.run_steps(3);
            }
        }
    });
}

fn assert_tab_reveals_pinned_action(label: &str, backwards: bool) {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node(
            &app_context,
            0xC0,
            "evo-action-focus",
            IdentityType::Evonode,
        );
        for index in 0..30 {
            seed_open_contest(&app_context, &format!("row{index:02}"));
        }
        harness.set_size(egui::vec2(800.0, 480.0));
        activate_masternodes_tab(&mut harness, &app_context);
        open_node_card(&mut harness, "Open evo-action-focus");
        if label == "Restore keys" {
            use dash_evo_tool::model::legacy_recovery::{
                RecoveryItem, RecoveryItemDescriptor, RecoveryPlan,
            };
            harness
                .state_mut()
                .main_screens
                .get_mut(&RootScreenType::RootScreenMasternodes)
                .expect("masternodes")
                .display_task_result(BackendTaskSuccessResult::LegacyRecoveryCandidates {
                    identity_id: Identifier::from([0xC0; 32]),
                    plan: RecoveryPlan {
                        items: vec![RecoveryItemDescriptor {
                            item: RecoveryItem::Key {
                                target: PrivateKeyTarget::PrivateKeyOnMainIdentity,
                                key_id: 0,
                            },
                            purpose: Some(dash_sdk::dpp::identity::Purpose::AUTHENTICATION),
                        }],
                        excluded: vec![],
                    },
                });
            harness.run_steps(3);
        }
        for section in ["Keys", "Danger zone"] {
            tab_to_detail_control(&mut harness, section);
            harness.key_press(egui::Key::Enter);
            harness.run_steps(3);
        }
        tab_to_detail_control(&mut harness, "Remove masternode");
        assert_detail_label_unclipped(&harness, "Remove masternode");

        if backwards {
            // Approach the rewards button from below, without first revealing Withdraw.
            for _ in 0..80 {
                harness.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Tab);
                harness.run_steps(6);
                if harness.get_by_label(label).is_focused() {
                    break;
                }
            }
        } else {
            tab_to_detail_control(&mut harness, label);
        }
        assert!(
            harness.get_by_label(label).is_focused(),
            "Tab must reach {label}"
        );
        assert_detail_label_unclipped(&harness, label);
    });
}

#[test]
fn tab_reveals_pinned_header_copy_button() {
    assert_tab_reveals_pinned_action("Copy", true);
}

#[test]
fn tab_reveals_pinned_restore_keys_button() {
    assert_tab_reveals_pinned_action("Restore keys", false);
}

#[test]
fn tab_reveals_pinned_withdraw_button() {
    assert_tab_reveals_pinned_action("Withdraw", false);
}

#[test]
fn tab_reveals_pinned_token_rewards_button() {
    assert_tab_reveals_pinned_action("Claim token rewards ›", true);
}

#[test]
fn segment_round_trip_collapses_danger_zone_and_keeps_node_and_keys() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut harness =
            open_detail_with_vote_rows(0xBE, "mn-round-trip", 0, egui::vec2(1260.0, 900.0));
        toggle_detail_section(&mut harness, "Keys");
        toggle_detail_section(&mut harness, "Danger zone");
        click_detail_button(&mut harness, "Add voting key");
        assert_eq!(section_expanded(&harness, "Danger zone"), Some(true));
        harness.get_by_label("Votes").click();
        harness.run_steps(3);
        harness.get_by_label("Nodes").click();
        harness.run_steps(3);
        assert!(harness.query_all_by_label("mn-round-trip").count() > 0);
        assert_eq!(section_expanded(&harness, "Keys"), Some(true));
        assert!(
            harness.query_by_label("Save").is_some(),
            "keep the open key form"
        );
        assert_eq!(section_expanded(&harness, "Danger zone"), Some(false));
        assert!(!remove_button_present(&harness));
    });
}

fn assert_ineligible_node_summary(seed: impl FnOnce(&Arc<AppContext>)) {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let context = harness.state().current_app_context().clone();
        seed(&context);
        activate_masternodes_tab(&mut harness, &context);
        harness.get_by_label("Open mn-ineligible").click();
        harness.run_steps(3);
        assert_eq!(section_expanded(&harness, "Keys"), Some(false));
        assert!(
            harness
                .get_by_label("Vote with this node")
                .accesskit_node()
                .is_disabled()
        );
        assert!(
            harness
                .query_by_label("This node has no voting key loaded. Open Keys to add it.")
                .is_some()
        );
        assert!(
            harness.query_by_label("V").is_none(),
            "the summary must not claim a voting key is ready"
        );
    });
}

#[test]
fn collapsed_keys_summary_requires_a_private_key_reference_for_voting() {
    assert_ineligible_node_summary(|context| {
        seed_node_with_voter(context, 0xBF, "mn-ineligible");
    });
}

#[test]
fn collapsed_keys_summary_requires_an_associated_voter_identity() {
    assert_ineligible_node_summary(|context| {
        seed_node_with_purpose_filed_voting_key(context, 0xC0, "mn-ineligible");
    });
}

/// Whether a clickable `Remove masternode` button is on screen. The collapsed
/// Danger zone names the action as plain text, which is not a way to reach it.
fn remove_button_present(harness: &App) -> bool {
    harness
        .query_by_role_and_label(Role::Button, "Remove masternode")
        .is_some()
}

/// Open the detail view of a key-less masternode in a window of `size`, with
/// `contests` open name contests listed, so the node has that many vote rows.
fn open_detail_with_vote_rows(byte: u8, alias: &str, contests: usize, size: egui::Vec2) -> App {
    let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
    let app_context = harness.state().current_app_context().clone();
    seed_node(&app_context, byte, alias, IdentityType::Masternode);
    for index in 0..contests {
        seed_open_contest(&app_context, &format!("row{index:02}"));
    }
    harness.set_size(size);
    activate_masternodes_tab(&mut harness, &app_context);
    open_node_card(&mut harness, &format!("Open {alias}"));
    harness
}

/// The node's vote rows on screen, by their name cell.
fn vote_row_rects(harness: &App, contests: usize) -> Vec<egui::Rect> {
    (0..contests)
        .map(|index| harness.get_by_label(&format!("row{index:02}.dash")).rect())
        .collect()
}

/// Both collapsible sections of the node detail start collapsed. Keys shows a
/// one-line summary — the role letters, the protection tier and the missing
/// voting key — and the Danger zone shows only its title, so neither body nor
/// the Remove button is on screen. The sections sit in their fixed order:
/// Keys, then the Danger zone, then the votes heading.
#[test]
fn detail_sections_start_collapsed_with_a_keys_summary() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node(
            &app_context,
            0xB1,
            "mn-collapsed-01",
            IdentityType::Masternode,
        );
        activate_masternodes_tab(&mut harness, &app_context);
        harness.get_by_label("Open mn-collapsed-01").click();
        harness.run_steps(3);

        assert!(
            harness.query_by_label("Roles:").is_some(),
            "the collapsed Keys summary names the key roles"
        );
        assert!(
            harness.query_by_label("Not password protected").is_some(),
            "the collapsed Keys summary shows the protection tier"
        );
        assert!(
            harness
                .query_by_label("This node has no voting key loaded. Open Keys to add it.")
                .is_some(),
            "the collapsed Keys summary warns that the voting key is missing and where to add it"
        );
        assert!(
            harness.query_by_label("Manage keys").is_none(),
            "Manage keys belongs to the expanded Keys section"
        );
        assert!(
            harness.query_by_label("Add voting key").is_none(),
            "the voting-key form belongs to the expanded Keys section"
        );
        assert!(
            harness
                .query_by_label(
                    "This action affects this device only. The masternode stays on the network."
                )
                .is_none(),
            "the Danger zone note belongs to the expanded section"
        );
        assert!(
            !remove_button_present(&harness),
            "the collapsed Danger zone must not offer Remove"
        );

        let keys = harness
            .get_by_role_and_label(Role::DisclosureTriangle, "Keys")
            .rect();
        let danger = harness
            .get_by_role_and_label(Role::DisclosureTriangle, "Danger zone")
            .rect();
        let votes = harness.get_by_label("This node's votes").rect();
        assert!(
            keys.top() < danger.top() && danger.top() < votes.top(),
            "Keys, then the Danger zone, then the votes heading: {keys:?} {danger:?} {votes:?}"
        );
    });
}

/// Expanding Keys shows the key details and the per-key Manage keys buttons;
/// collapsing it again hides them.
#[test]
fn expanding_keys_shows_manage_keys() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node_with_voter_key(&app_context, 0xB2, "mn-keys-open-01");
        activate_masternodes_tab(&mut harness, &app_context);
        harness.get_by_label("Open mn-keys-open-01").click();
        harness.run_steps(3);
        assert!(harness.query_by_label("Voting key ›").is_none());

        toggle_detail_section(&mut harness, "Keys");
        assert!(
            harness.query_by_label("Manage keys").is_some(),
            "the expanded Keys section shows Manage keys"
        );
        assert!(
            harness.query_by_label("Voting key ›").is_some(),
            "the expanded Keys section lists a button per key"
        );

        toggle_detail_section(&mut harness, "Keys");
        assert!(
            harness.query_by_label("Manage keys").is_none(),
            "collapsing Keys hides Manage keys again"
        );
    });
}

/// Expanding the Danger zone shows its note and the Remove button, which still
/// opens the removal confirmation.
#[test]
fn expanding_the_danger_zone_shows_the_note_and_remove() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node(&app_context, 0xB3, "mn-danger-01", IdentityType::Masternode);
        activate_masternodes_tab(&mut harness, &app_context);
        harness.get_by_label("Open mn-danger-01").click();
        harness.run_steps(3);

        toggle_detail_section(&mut harness, "Danger zone");
        assert!(
            harness
                .query_by_label(
                    "This action affects this device only. The masternode stays on the network."
                )
                .is_some(),
            "the expanded Danger zone explains the action's reach"
        );
        assert!(
            !harness
                .get_by_role_and_label(Role::Button, "Remove masternode")
                .accesskit_node()
                .is_disabled()
        );
        click_detail_button(&mut harness, "Remove masternode");
        assert!(
            harness.query_all_by_label("Remove masternode").count() >= 2,
            "Remove opens its confirmation"
        );
    });
}

/// Remove is reachable only through the expanded Danger zone: not before it is
/// opened, and not after it is closed again.
#[test]
fn remove_is_unreachable_while_the_danger_zone_is_collapsed() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node(&app_context, 0xB4, "mn-danger-02", IdentityType::Masternode);
        activate_masternodes_tab(&mut harness, &app_context);
        harness.get_by_label("Open mn-danger-02").click();
        harness.run_steps(3);

        assert!(!remove_button_present(&harness));
        toggle_detail_section(&mut harness, "Danger zone");
        assert!(remove_button_present(&harness));
        toggle_detail_section(&mut harness, "Danger zone");
        assert!(
            !remove_button_present(&harness),
            "closing the Danger zone takes Remove off screen again"
        );
    });
}

fn assert_vote_rows_fill_content_width(size: egui::Vec2) {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();
        let harness = open_detail_with_vote_rows(0xBF, "mn-full-width", 30, size);
        let content_left = harness.get_by_label("‹ All masternodes").rect().left();
        let content_right = harness.get_by_label("Refresh").rect().right();
        let content_width = content_right - content_left;
        let row = harness.get_by_label("row01.dash").rect();
        // Measure the painted row, not the scroll viewport or the name label.
        let stripe = harness
            .output()
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(rect)
                    if rect.rect.contains(row.center()) && rect.rect.height() < 40.0 =>
                {
                    Some(rect.rect.intersect(clipped.clip_rect))
                }
                _ => None,
            })
            .expect("the second vote row has a painted stripe");
        assert!(
            (stripe.left() - content_left).abs() <= 8.0
                && (stripe.width() - content_width).abs() <= 24.0,
            "vote rows must fill the content width, allowing scrollbar and margins: \
             window={size:?}, row_width={}, content_width={content_width}, stripe={stripe:?}",
            stripe.width()
        );
    });
}

#[test]
fn vote_rows_fill_content_width_in_a_large_window() {
    assert_vote_rows_fill_content_width(egui::vec2(1280.0, 800.0));
}

#[test]
fn vote_rows_fill_content_width_in_a_small_window() {
    assert_vote_rows_fill_content_width(egui::vec2(800.0, 520.0));
}

/// Only the vote rows scroll: the wheel over them moves the rows while the
/// back row, the actions and the votes heading stay where they are.
#[test]
fn vote_rows_scroll_under_a_pinned_heading() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();
        const CONTESTS: usize = 30;
        const PINNED: [&str; 3] = ["‹ All masternodes", "Actions", "This node's votes"];
        let window = egui::vec2(800.0, 600.0);
        let mut harness = open_detail_with_vote_rows(0xB5, "mn-rows-01", CONTESTS, window);

        let heading = harness.get_by_label("This node's votes").rect();
        let pinned = PINNED.map(|label| top_of(&harness, label));
        let rows = vote_row_rects(&harness, CONTESTS);
        assert!(
            rows.iter().any(|row| row.top() > window.y),
            "the premise: the rows outgrow the window"
        );

        harness.hover_at(egui::pos2(heading.left() + 40.0, heading.bottom() + 60.0));
        harness.run_steps(3);
        wheel_down(&mut harness);

        let scrolled = vote_row_rects(&harness, CONTESTS);
        assert!(
            rows.iter()
                .zip(&scrolled)
                .all(|(before, after)| after.top() < before.top()),
            "the wheel over the rows must scroll them"
        );
        assert_eq!(
            PINNED.map(|label| top_of(&harness, label)),
            pinned,
            "everything above the vote rows stays pinned"
        );
    });
}

/// Check the painted text's clip as well as the full accessible widget bounds.
fn assert_detail_label_unclipped(harness: &App, label: &str) {
    let rect = harness.get_by_label(label).rect();
    let clip = harness.output().shapes.iter().find_map(|clipped| {
        if let egui::Shape::Text(text) = &clipped.shape
            && text.galley.text() == label
        {
            Some(clipped.clip_rect)
        } else {
            None
        }
    });
    assert!(
        clip.is_some_and(|clip| clip.contains_rect(rect)),
        "{label} must be fully painted: bounds={rect:?}, clip={clip:?}"
    );
}

#[test]
fn last_vote_row_is_fully_visible_at_the_scroll_limit_in_a_short_window() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();
        let mut harness =
            open_detail_with_vote_rows(0xBB, "mn-short-01", 30, egui::vec2(800.0, 600.0));
        harness.set_size(egui::vec2(800.0, 520.0));
        harness.run_steps(6);
        let first = harness.get_by_label("row00.dash").rect();
        let last_before = harness.get_by_label("row29.dash").rect();
        harness.hover_at(first.center());
        harness.run_steps(3);
        for _ in 0..8 {
            wheel_down(&mut harness);
        }
        let last = harness.get_by_label("row29.dash").rect();
        wheel_down(&mut harness);
        assert_eq!(
            last,
            harness.get_by_label("row29.dash").rect(),
            "at the scroll limit"
        );
        assert!(
            last.top() < last_before.top(),
            "the rows scrolled: first={first:?}, last_before={last_before:?}, last={last:?}"
        );
        assert_detail_label_unclipped(&harness, "row29.dash");
    });
}

#[test]
fn votes_heading_and_button_are_unclipped_on_the_first_frame_after_resize() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();
        let mut harness =
            open_detail_with_vote_rows(0xBC, "mn-resize-01", 3, egui::vec2(1260.0, 1000.0));
        toggle_detail_section(&mut harness, "Keys");
        toggle_detail_section(&mut harness, "Danger zone");
        harness.run_steps(6);
        harness.set_size(egui::vec2(800.0, 480.0));
        harness.run_steps(1);
        assert_detail_label_unclipped(&harness, "This node's votes");
        assert_detail_label_unclipped(&harness, "Vote with this node");
    });
}

/// With Keys and the Danger zone open in a small window, the pinned area is
/// capped and scrolls on its own, while the votes heading stays put and the
/// vote rows keep room of their own.
#[test]
fn a_tall_pinned_area_scrolls_on_its_own_and_leaves_room_for_vote_rows() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();
        const CONTESTS: usize = 30;
        let window = egui::vec2(800.0, 480.0);
        let mut harness = open_detail_with_vote_rows(0xB6, "mn-tall-01", CONTESTS, window);
        toggle_detail_section(&mut harness, "Keys");
        toggle_detail_section(&mut harness, "Danger zone");
        // Opening the Danger zone scrolled the pinned area to it; bring the top
        // back so there is content below to scroll to.
        harness.get_by_label("Actions").scroll_to_me();
        harness.run_steps(3);

        let heading = harness.get_by_label("This node's votes").rect();
        assert!(
            vote_row_rects(&harness, CONTESTS)
                .iter()
                .any(|row| row.top() > heading.bottom() && row.bottom() <= window.y),
            "at least one vote row must stay visible below the heading: {heading:?}"
        );

        // Just below the back row: inside the pinned area, whose bottom edge
        // clips what it cannot show.
        let back_row = harness.get_by_label("‹ All masternodes").rect();
        let actions = harness.get_by_label("Actions").rect();
        harness.hover_at(egui::pos2(back_row.left() + 40.0, back_row.bottom() + 40.0));
        harness.run_steps(3);
        wheel_down(&mut harness);
        assert!(
            top_of(&harness, "Actions") < actions.top(),
            "the wheel over the pinned area must scroll it"
        );
        assert_eq!(
            top_of(&harness, "This node's votes"),
            heading.top(),
            "the votes heading must stay put while the pinned area scrolls"
        );
    });
}

/// When a few vote rows need less than the share a tall pinned area leaves
/// them, they get all the room they need, so they show in full and do not
/// scroll — the pinned area scrolls instead.
#[test]
fn few_vote_rows_keep_all_their_room_under_a_tall_pinned_area() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();
        const CONTESTS: usize = 3;
        let window = egui::vec2(800.0, 700.0);
        let mut harness = open_detail_with_vote_rows(0xBA, "mn-few-rows-01", CONTESTS, window);
        toggle_detail_section(&mut harness, "Keys");
        toggle_detail_section(&mut harness, "Danger zone");
        harness.run_steps(6);

        let heading = harness.get_by_label("This node's votes").rect();
        let rows = vote_row_rects(&harness, CONTESTS);
        harness.hover_at(egui::pos2(heading.left() + 40.0, rows[0].center().y));
        harness.run_steps(3);
        wheel_down(&mut harness);
        let scrolled = vote_row_rects(&harness, CONTESTS);
        assert_eq!(
            rows.iter().map(|row| row.top()).collect::<Vec<_>>(),
            scrolled.iter().map(|row| row.top()).collect::<Vec<_>>(),
            "rows that fit their reserve must not scroll"
        );
    });
}

/// Whether the button `label` lies wholly inside the pinned area, which ends
/// above the votes heading, with nothing scrolled out of view at its top.
fn fully_visible_in_pinned_area(harness: &App, label: &str) -> bool {
    let back_row = harness.get_by_label("‹ All masternodes").rect();
    let heading = harness.get_by_label("This node's votes").rect();
    let button = harness.get_by_role_and_label(Role::Button, label).rect();
    top_of(harness, "Actions") >= back_row.bottom()
        && button.top() >= back_row.bottom()
        && button.bottom() <= heading.top()
}

/// When the vote rows need little room, an expanded section takes the height
/// it needs instead of being clipped by a cap that leaves the space below the
/// votes heading empty.
#[test]
fn expanded_sections_fit_when_the_vote_rows_need_little_room() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();
        let mut harness =
            open_detail_with_vote_rows(0xB9, "mn-fit-01", 0, egui::vec2(1260.0, 780.0));

        toggle_detail_section(&mut harness, "Keys");
        assert!(
            fully_visible_in_pinned_area(&harness, "Add voting key"),
            "the expanded Keys section must not be clipped"
        );
        toggle_detail_section(&mut harness, "Keys");

        toggle_detail_section(&mut harness, "Danger zone");
        assert!(
            fully_visible_in_pinned_area(&harness, "Remove masternode"),
            "the expanded Danger zone must not be clipped"
        );
    });
}

/// Each section header is one named control that reports whether it is
/// expanded, and one keyboard stop: Tab from the Keys header lands on the
/// Danger zone header, with no unnamed stop for the arrow between them.
#[test]
fn section_headers_are_single_named_disclosures_with_expanded_state() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node(&app_context, 0xB7, "mn-a11y-01", IdentityType::Masternode);
        activate_masternodes_tab(&mut harness, &app_context);
        harness.get_by_label("Open mn-a11y-01").click();
        harness.run_steps(3);

        for title in ["Keys", "Danger zone"] {
            assert_eq!(
                harness.query_all_by_label(title).count(),
                1,
                "the {title} header is a single named control"
            );
            assert_eq!(section_expanded(&harness, title), Some(false));
        }
        toggle_detail_section(&mut harness, "Keys");
        assert_eq!(section_expanded(&harness, "Keys"), Some(true));
        toggle_detail_section(&mut harness, "Keys");

        harness
            .get_by_role_and_label(Role::DisclosureTriangle, "Keys")
            .focus();
        harness.run_steps(3);
        harness.key_press(egui::Key::Tab);
        harness.run_steps(3);
        let focused = harness
            .query_by(|node| node.is_focused())
            .expect("Tab moves focus to a control");
        assert_eq!(
            focused.accesskit_node().label().as_deref(),
            Some("Danger zone"),
            "Tab from the Keys header must land on the Danger zone header"
        );
    });
}

/// The Danger zone starts collapsed on every visit to a node, so Remove is
/// never left one click away from an earlier visit.
#[test]
fn the_danger_zone_starts_collapsed_on_every_visit() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node(
            &app_context,
            0xB8,
            "mn-revisit-01",
            IdentityType::Masternode,
        );
        activate_masternodes_tab(&mut harness, &app_context);
        harness.get_by_label("Open mn-revisit-01").click();
        harness.run_steps(3);
        toggle_detail_section(&mut harness, "Danger zone");
        assert!(remove_button_present(&harness));

        harness.get_by_label("‹ All masternodes").click();
        harness.run_steps(3);
        harness.get_by_label("Open mn-revisit-01").click();
        harness.run_steps(3);
        assert_eq!(section_expanded(&harness, "Danger zone"), Some(false));
        assert!(
            !remove_button_present(&harness),
            "a new visit must not reopen the Danger zone"
        );
    });
}

#[test]
fn left_nav_return_to_masternodes_resets_detail_to_list() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node(
            &app_context,
            0x72,
            "mn-nav-reset-01",
            IdentityType::Masternode,
        );
        activate_masternodes_tab(&mut harness, &app_context);

        harness.get_by_label("Open mn-nav-reset-01").click();
        harness.run_steps(3);
        assert!(harness.query_by_label("‹ All masternodes").is_some());

        harness
            .get_by_role_and_label(Role::Button, "Wallets")
            .click();
        harness.run_steps(3);
        harness
            .get_by_role_and_label(Role::Button, "Masternodes")
            .click();
        harness.run_steps(3);

        assert!(
            harness.query_by_label("Open mn-nav-reset-01").is_some(),
            "returning through the left nav must show the masternode list"
        );
        assert!(harness.query_by_label("‹ All masternodes").is_none());
    });
}

#[test]
fn active_masternodes_left_nav_resets_detail_to_list() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node(
            &app_context,
            0x74,
            "mn-active-nav-reset-01",
            IdentityType::Masternode,
        );
        activate_masternodes_tab(&mut harness, &app_context);

        harness.get_by_label("Open mn-active-nav-reset-01").click();
        harness.run_steps(3);
        assert!(harness.query_by_label("‹ All masternodes").is_some());

        harness
            .get_by_role_and_label(Role::Button, "Masternodes")
            .click();
        harness.run_steps(3);

        assert!(
            harness
                .query_by_label("Open mn-active-nav-reset-01")
                .is_some(),
            "clicking the already-active Masternodes nav entry must show the list"
        );
        assert!(harness.query_by_label("‹ All masternodes").is_none());
    });
}

#[test]
fn left_nav_return_preserves_pending_masternode_load_form_fields() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .expect("Failed to create tokio runtime");
        let _guard = rt.enter();
        let (blocking_release, blocking_wait) = std::sync::mpsc::channel::<()>();
        let _blocking_task = tokio::task::spawn_blocking(move || blocking_wait.recv());

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        activate_masternodes_tab(&mut harness, &app_context);

        harness.get_by_label("Load a masternode").click();
        harness.set_size(egui::vec2(1280.0, 1200.0));
        harness.run_steps(3);

        harness.get_by_label("Evonode").click();
        harness.run_steps(2);
        assert_eq!(
            harness.get_by_label("Evonode").accesskit_node().toggled(),
            Some(Toggled::True),
            "the non-default node type must be selected before submission"
        );

        let identity_id = Identifier::from([0x75; 32]);
        let pro_tx_hash = identity_id.to_string(Encoding::Hex);
        harness
            .query_all_by_role(Role::TextInput)
            .next()
            .expect("ProTxHash input")
            .focus();
        harness.event(egui::Event::Text(pro_tx_hash.clone()));
        harness.step();

        let alias = "mn-pending-nav-01";
        harness
            .query_all_by_role(Role::TextInput)
            .nth(1)
            .expect("alias input")
            .focus();
        harness.event(egui::Event::Text(alias.to_owned()));
        harness.step();
        assert!(
            harness.query_all_by_value(&pro_tx_hash).count() >= 1,
            "the ProTxHash must be entered before submission"
        );
        assert!(
            harness.query_all_by_value(alias).count() >= 1,
            "the alias must be entered before submission"
        );

        harness.get_by_label("Load masternode").click();
        harness.step();
        assert!(
            app_context
                .mark_identity_load_submitted(identity_id)
                .is_none(),
            "the load must be pending before navigation"
        );

        harness
            .get_by_role_and_label(Role::Button, "Wallets")
            .click();
        harness.run_steps(3);
        harness
            .get_by_role_and_label(Role::Button, "Masternodes")
            .click();
        harness.run_steps(3);

        assert!(
            harness.query_by_label("ProTxHash").is_some(),
            "returning while a load is pending must keep the load form open"
        );
        assert!(
            harness.query_all_by_value(&pro_tx_hash).count() >= 1,
            "the pending load must retain its entered ProTxHash"
        );
        assert!(
            harness.query_all_by_value(alias).count() >= 1,
            "the pending load must retain its entered alias"
        );
        assert_eq!(
            harness.get_by_label("Evonode").accesskit_node().toggled(),
            Some(Toggled::True),
            "the pending load must retain its entered node type"
        );

        drop(blocking_release);
        for _ in 0..10 {
            harness.step();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    });
}

#[test]
fn go_to_main_screen_from_key_info_preserves_masternode_detail() {
    use dash_evo_tool::ui::Screen;

    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node_with_voter_key(&app_context, 0x73, "mn-nav-back-01");
        activate_masternodes_tab(&mut harness, &app_context);

        harness.get_by_label("Open mn-nav-back-01").click();
        harness.run_steps(3);
        toggle_detail_section(&mut harness, "Keys");
        harness.get_by_label("Voting key ›").click();
        harness.run_steps(3);
        assert!(matches!(
            harness.state().screen_stack.last(),
            Some(Screen::KeyInfoScreen(_))
        ));

        harness
            .query_all_by_role_and_label(Role::Button, "Masternodes")
            .filter(|node| node.rect().top() < 120.0)
            .min_by(|left, right| left.rect().top().total_cmp(&right.rect().top()))
            .expect("Key Info breadcrumb")
            .click();
        harness.run_steps(3);

        assert!(harness.state().screen_stack.is_empty());
        assert!(
            harness.query_by_label("‹ All masternodes").is_some(),
            "returning from Key Info must preserve the open detail view"
        );
        assert!(harness.query_by_label("Open mn-nav-back-01").is_none());
    });
}

/// Seed a masternode whose voter identity carries a key whose purpose is **not**
/// `VOTING`, with its private half filed structurally on the voter identity.
///
/// This is the shape where the two target conventions disagree: the structural
/// target is the voter identity, while `impl From<Purpose> for PrivateKeyTarget`
/// sends anything that is not `VOTING` to the main identity. It is the shape
/// `role_label_and_tip`'s voter-identity override exists for — a key on a voter
/// identity is the voting key whatever its purpose field says.
fn seed_node_with_non_voting_purpose_voter_key(
    app_context: &Arc<AppContext>,
    byte: u8,
    alias: &str,
) {
    let pv = PlatformVersion::latest();
    // Purpose::AUTHENTICATION (0), not VOTING.
    let voter_key = IdentityPublicKey::random_key(1, Some(1), pv);
    assert_eq!(
        voter_key.purpose(),
        dash_sdk::dpp::identity::Purpose::AUTHENTICATION,
        "the premise: this key's purpose derives to the MAIN identity, while it \
         actually sits on the voter identity"
    );

    let mut voter_identity =
        Identity::create_basic_identity(Identifier::from([byte ^ 0xFF; 32]), pv)
            .expect("voter basic identity");
    voter_identity.add_public_key(voter_key.clone());

    let node_identity = Identity::create_basic_identity(Identifier::from([byte; 32]), pv)
        .expect("node basic identity");
    let node_qi = QualifiedIdentity {
        identity: node_identity,
        associated_voter_identity: Some((voter_identity, voter_key.clone())),
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: IdentityType::Masternode,
        alias: Some(alias.to_string()),
        private_keys: KeyStorage::from(BTreeMap::from([(
            (PrivateKeyTarget::PrivateKeyOnVoterIdentity, voter_key.id()),
            (
                QualifiedIdentityPublicKey::from(voter_key),
                PrivateKeyData::Clear(dash_evo_tool::test_support::keys::secret_bytes()),
            ),
        )])),
        dpns_names: vec![],
        associated_wallets: BTreeMap::new(),
        secret_access: None,
        wallet_index: None,
        top_ups: BTreeMap::new(),
        status: IdentityStatus::PendingCreation,
        network: app_context.network(),
    };
    app_context
        .insert_local_qualified_identity(&node_qi, &None)
        .expect("seed node-with-non-voting-voter-key insert");
}

/// AC-6 on the masternode path: the detail view's key list and the Key Info page
/// it opens must call the same key the same thing.
///
/// The row knows where the material is because it looked there. The page it
/// opens, left to itself, re-derives that location from the key's purpose — which
/// disagrees for a voter-identity key whose purpose is not `VOTING`. The list
/// says "Voting key" (correct: a key on a voter identity is the voting key) and
/// the page said "Authentication key", one click apart, about one key. The same
/// wrong target also drives the page's own re-read, so it loses the private half
/// of a key the device holds.
#[test]
fn key_info_names_a_voter_key_as_the_masternode_key_list_does() {
    use dash_evo_tool::ui::Screen;

    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node_with_non_voting_purpose_voter_key(&app_context, 0x9a, "mn-voter-label-01");
        activate_masternodes_tab(&mut harness, &app_context);
        harness.get_by_label("Open mn-voter-label-01").click();
        harness.run_steps(3);
        toggle_detail_section(&mut harness, "Keys");

        // What the list calls it: the voter-identity override, from the
        // structural target.
        assert!(
            harness.query_by_label("Voting key \u{203a}").is_some(),
            "a key on the voter identity is the node's voting key, whatever its \
             purpose field says"
        );

        harness.get_by_label("Voting key \u{203a}").click();
        harness.run_steps(3);
        assert!(
            matches!(
                harness.state().screen_stack.last(),
                Some(Screen::KeyInfoScreen(_))
            ),
            "the row must open Key Info"
        );

        // What the page one click later calls it — the same whole caption, with
        // nothing spliced into it.
        assert!(
            harness.query_by_label("Voting key").is_some(),
            "Key Info must name the key as the list that opened it does"
        );
        assert!(
            harness.query_by_label("Authentication key").is_none(),
            "and must not rename it by re-deriving its location from its purpose"
        );
        // The masternode surface is Expert-gated, so the raw purpose shows in a
        // labelled field of its own — which is what keeps the disagreement this
        // test guards against legible: purpose AUTHENTICATION, role Voting.
        assert!(
            harness.query_by_label("Platform purpose:").is_some(),
            "the Expert view must still show the raw purpose it was promised"
        );
        assert!(
            harness.query_by_label("AUTHENTICATION").is_some(),
            "and that field must carry this key's actual purpose"
        );

        // The same wrong target would also lose the held private half on the
        // page's own re-read.
        let Some(Screen::KeyInfoScreen(key_info)) = harness.state().screen_stack.last() else {
            panic!("Key Info must be the open screen");
        };
        assert!(
            key_info.private_key_data.is_some(),
            "Key Info must keep the private half the row found for it"
        );
    });
}

/// Seed a masternode holding a `VOTING`-purpose key on its **main** identity,
/// with the private half filed under the purpose-derived convention
/// (`PrivateKeyOnVoterIdentity`) rather than where the key structurally sits.
///
/// This is what the paste path produces: `impl From<Purpose> for
/// PrivateKeyTarget` sends every voting key to the voter identity regardless of
/// which identity it actually belongs to.
fn seed_node_with_purpose_filed_voting_key(app_context: &Arc<AppContext>, byte: u8, alias: &str) {
    let pv = PlatformVersion::latest();
    let voting_key: IdentityPublicKey = {
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
        use dash_sdk::dpp::identity::{KeyType, Purpose, SecurityLevel};
        let mut key = IdentityPublicKey::default_versioned(pv).expect("identity key structure");
        key.set_purpose(Purpose::VOTING);
        key.set_security_level(SecurityLevel::HIGH);
        key.set_key_type(KeyType::ECDSA_HASH160);
        key.set_data(vec![byte; 20].into());
        key
    };

    let node_identity = Identity::new_with_id_and_keys(
        Identifier::from([byte; 32]),
        BTreeMap::from([(voting_key.id(), voting_key.clone())]),
        pv,
    )
    .expect("node identity with a voting key");

    let node_qi = QualifiedIdentity {
        identity: node_identity,
        associated_voter_identity: None,
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: IdentityType::Masternode,
        alias: Some(alias.to_string()),
        private_keys: KeyStorage::from(BTreeMap::from([(
            // Filed by purpose derivation, not structurally.
            (PrivateKeyTarget::PrivateKeyOnVoterIdentity, voting_key.id()),
            (
                QualifiedIdentityPublicKey::from(voting_key),
                PrivateKeyData::Clear(dash_evo_tool::test_support::keys::secret_bytes()),
            ),
        )])),
        dpns_names: vec![],
        associated_wallets: BTreeMap::new(),
        secret_access: None,
        wallet_index: None,
        top_ups: BTreeMap::new(),
        status: IdentityStatus::PendingCreation,
        network: app_context.network(),
    };
    app_context
        .insert_local_qualified_identity(&node_qi, &None)
        .expect("seed node-with-purpose-filed-voting-key insert");
}

/// The masternode detail view and the identity keys list must agree on whether a
/// key is saved on this device.
///
/// `identity_keys()` is shared between the two surfaces precisely so they cannot
/// disagree about which keys exist and where their material is. Enumeration alone
/// is not enough: resolving *where* the private half sits has to be shared too.
/// The keys list tries both filing conventions; the masternode page used only the
/// structural one, so a voting key held on the main identity but filed by purpose
/// derivation — what entering one by hand produces — read as saved on one screen
/// and missing on the other.
#[test]
fn the_masternode_page_resolves_held_keys_the_way_the_keys_list_does() {
    use dash_evo_tool::ui::Screen;

    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node_with_purpose_filed_voting_key(&app_context, 0x9b, "mn-filed-by-purpose-01");
        activate_masternodes_tab(&mut harness, &app_context);
        harness.get_by_label("Open mn-filed-by-purpose-01").click();
        harness.run_steps(3);
        toggle_detail_section(&mut harness, "Keys");

        harness.get_by_label("Voting key \u{203a}").click();
        harness.run_steps(3);

        let Some(Screen::KeyInfoScreen(key_info)) = harness.state().screen_stack.last() else {
            panic!("the key row must open Key Info");
        };
        assert!(
            key_info.private_key_data.is_some(),
            "the node's page must find the private half wherever it is filed, as \
             the identity keys list does — not only under the structural target"
        );
    });
}

/// The identity a withdrawal form on top of the screen stack is showing.
fn withdrawal_form_alias(
    harness: &egui_kittest::Harness<'static, dash_evo_tool::app::AppState>,
) -> Option<String> {
    let Some(Screen::WithdrawalScreen(form)) = harness.state().screen_stack.last() else {
        panic!("the withdrawal form must stay open");
    };
    form.identity.alias.clone()
}

/// A contest refresh runs for minutes while the user works elsewhere, and
/// reports each step. A screen that shows no contest data must be left alone:
/// here a withdrawal form, whose `refresh()` re-reads its identity from storage.
#[test]
fn contest_notifications_do_not_refresh_a_screen_without_contest_data() {
    use dash_evo_tool::ui::identity::withdraw_screen::WithdrawalScreen;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        seed_node(&app_context, 0x71, "before", IdentityType::User);
        let stored = app_context
            .get_local_qualified_identity(&Identifier::from([0x71; 32]))
            .expect("read the identity")
            .expect("identity stored");
        harness
            .state_mut()
            .screen_stack
            .push(Screen::WithdrawalScreen(WithdrawalScreen::new(
                stored.clone(),
                &app_context,
            )));
        harness.run_steps(3);

        // A write behind the form's back: the form shows it only once refreshed.
        let mut renamed = stored;
        renamed.alias = Some("after".to_owned());
        app_context
            .update_local_qualified_identity(&renamed)
            .expect("rename the stored identity");

        let sender = harness.state().task_result_sender.clone();
        for _ in 0..3 {
            sender
                .try_send(TaskResult::CacheUpdated(
                    dash_evo_tool::backend_task::CacheUpdate {
                        network: harness.state().current_app_context().network(),
                        domain: dash_evo_tool::backend_task::CacheDomain::Dpns,
                    },
                ))
                .expect("queue the contest notification");
            harness.run_steps(2);
        }
        assert_eq!(
            withdrawal_form_alias(&harness).as_deref(),
            Some("before"),
            "a contest notification must not refresh a screen that shows no contest data"
        );

        sender
            .try_send(TaskResult::CacheUpdated(
                dash_evo_tool::backend_task::CacheUpdate {
                    network: harness.state().current_app_context().network(),
                    domain: dash_evo_tool::backend_task::CacheDomain::Identities,
                },
            ))
            .expect("queue the refresh");
        harness.run_steps(2);
        assert_eq!(
            withdrawal_form_alias(&harness).as_deref(),
            Some("after"),
            "the premise: a refresh that reaches this form is visible in it"
        );
    });
}

fn silent_contest_refreshes(harness: &App) -> usize {
    use dash_evo_tool::backend_task::BackendTask;
    use dash_evo_tool::backend_task::contested_names::ContestedResourceTask;

    harness
        .state()
        .test_captured_dispatches()
        .iter()
        .filter(|(task, context)| {
            if matches!(
                task,
                BackendTask::ContestedResourceTask(
                    ContestedResourceTask::RefreshContestsInBackground
                )
            ) {
                assert!(matches!(
                    context,
                    BackendTaskContext::DpnsBackgroundRefresh { .. }
                ));
                true
            } else {
                false
            }
        })
        .count()
}

#[test]
fn contest_arrival_on_nodes_dispatches_one_silent_refresh() {
    check_nodes_arrival(false);
}

#[test]
fn contest_arrival_on_nodes_reuses_the_periodic_refresh() {
    check_nodes_arrival(true);
}

fn check_nodes_arrival(periodic_refresh_due: bool) {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let context = harness.state().current_app_context().clone();
        harness.state_mut().test_capture_dispatches();
        context.set_user_role(UserRole::Power);
        if periodic_refresh_due {
            seed_node_with_voter_key(&context, 0x98, "mn-arrival");
        }
        let expected_before_entry = usize::from(periodic_refresh_due);
        assert_eq!(
            context.recompute_dpns_vote_attention().voting_nodes,
            expected_before_entry
        );
        assert_eq!(context.dpns_contests_refreshed_at_ms(), None);
        harness.run_steps(3);
        assert_eq!(silent_contest_refreshes(&harness), expected_before_entry);

        for _ in 0..2 {
            harness
                .get_by_role_and_label(Role::Button, "Masternodes")
                .click();
            harness.run_steps(3);
            assert_eq!(masternodes_segment(&mut harness), MasternodesSegment::Nodes);
            assert_eq!(silent_contest_refreshes(&harness), 1);
            harness
                .get_by_role_and_label(Role::Button, "Wallets")
                .click();
            harness.run_steps(3);
        }
        rt.block_on(context.wallet_backend().unwrap().shutdown());
    });
}

/// Cache notifications update the open node in place, including its unfinished key prompt.
#[test]
fn contest_notifications_update_the_open_node_detail() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let context = harness.state().current_app_context().clone();
        harness.state_mut().test_capture_dispatches();
        seed_node(&context, 0x99, "mn-contests", IdentityType::Masternode);
        activate_masternodes_tab(&mut harness, &context);
        harness.get_by_label("Open mn-contests").click();
        harness.run_steps(3);
        assert!(
            harness
                .query_by_label("There are no open name contests right now.")
                .is_some()
        );
        if let Some(keys) = harness.query_by_role_and_label(Role::DisclosureTriangle, "Keys") {
            keys.scroll_to_me();
            harness.run_steps(3);
            harness
                .get_by_role_and_label(Role::DisclosureTriangle, "Keys")
                .click();
            harness.run_steps(3);
        }
        harness
            .get_by_role_and_label(Role::Button, "Add voting key")
            .scroll_to_me();
        harness.run_steps(3);
        harness
            .get_by_role_and_label(Role::Button, "Add voting key")
            .click();
        harness.run_steps(3);
        harness
            .query_all_by_role(Role::PasswordInput)
            .next()
            .unwrap()
            .focus();
        harness.event(egui::Event::Text("a-half-typed-voting-key".to_owned()));
        harness.step();
        assert!(!harness.get_by_label("Save").accesskit_node().is_disabled());

        for name in ["alice", "bravo"] {
            seed_open_contest(&context, name);
        }
        harness
            .state()
            .task_result_sender
            .try_send(TaskResult::CacheUpdated(
                dash_evo_tool::backend_task::CacheUpdate {
                    network: context.network(),
                    domain: dash_evo_tool::backend_task::CacheDomain::Dpns,
                },
            ))
            .unwrap();
        harness.run_steps(3);

        for name in ["alice.dash", "bravo.dash"] {
            assert!(
                harness.query_by_label(name).is_some(),
                "the open node must show {name} without re-entry"
            );
        }
        assert!(
            harness
                .query_by_label("There are no open name contests right now.")
                .is_none()
        );
        assert!(
            !harness.get_by_label("Save").accesskit_node().is_disabled(),
            "the unfinished voting-key prompt must survive"
        );
        assert!(harness.query_by_label("‹ All masternodes").is_some());
        rt.block_on(context.wallet_backend().unwrap().shutdown());
    });
}

/// The Votes view in view keeps following a contest refresh: each of its
/// notifications makes the view re-read the contest cache.
#[test]
fn contest_notifications_update_the_open_votes_view() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _guard = rt.enter();
        let mut harness = mount_app(RootScreenType::RootScreenMasternodes);
        let context = harness.state().current_app_context().clone();
        // No network: arriving at Votes would start a real contest refresh.
        rt.block_on(harness.state().subtasks.shutdown_async())
            .unwrap();
        harness.get_by_label("Votes").click();
        harness.run_steps(3);
        assert_eq!(masternodes_segment(&mut harness), MasternodesSegment::Votes);
        assert!(
            harness.query_by_label("alice.dash").is_none(),
            "the premise: the contest is not cached yet"
        );

        seed_open_contest(&context, "alice");
        harness
            .state()
            .task_result_sender
            .try_send(TaskResult::CacheUpdated(
                dash_evo_tool::backend_task::CacheUpdate {
                    network: harness.state().current_app_context().network(),
                    domain: dash_evo_tool::backend_task::CacheDomain::Dpns,
                },
            ))
            .expect("queue the contest notification");
        harness.run_steps(3);

        assert!(
            harness.query_by_label("alice.dash").is_some(),
            "the open Votes view must show a contest the refresh has just cached"
        );
        rt.block_on(context.wallet_backend().unwrap().shutdown());
    });
}

type App = egui_kittest::Harness<'static, dash_evo_tool::app::AppState>;

/// Turn the mouse wheel towards the end of the list under the pointer.
fn wheel_down(harness: &mut App) {
    harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        source: egui::MouseWheelSource::Unknown,
        delta: egui::vec2(0.0, -300.0),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
    });
    harness.run_steps(6);
}

/// Scroll bars painted this frame right of the navigation panel. A bar has no
/// accessibility node, so it is told by its shape: a filled strip no wider
/// than a bar and taller than a row. One that is not shown is fully
/// transparent.
fn painted_scroll_bars(harness: &App) -> Vec<egui::Rect> {
    fn collect(shape: &egui::Shape, bars: &mut Vec<egui::Rect>) {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, bars)),
            egui::Shape::Rect(strip)
                if strip.rect.width() <= 12.0
                    && strip.rect.height() >= 40.0
                    && strip.rect.left() > 150.0
                    && strip.fill.a() > 0 =>
            {
                bars.push(strip.rect);
            }
            _ => {}
        }
    }
    let mut bars = Vec::new();
    for clipped in &harness.output().shapes {
        collect(&clipped.shape, &mut bars);
    }
    bars
}

fn top_of(harness: &App, label: &str) -> f32 {
    harness.get_by_label(label).rect().top()
}

/// Mount the Nodes list with `count` nodes named `node-00`, `node-01`, … in a
/// window of `size`.
fn mount_node_list(count: u8, size: egui::Vec2) -> App {
    let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
    let app_context = harness.state().current_app_context().clone();
    for index in 0..count {
        seed_node(
            &app_context,
            0x40 + index,
            &format!("node-{index:02}"),
            IdentityType::Masternode,
        );
    }
    harness.set_size(size);
    activate_masternodes_tab(&mut harness, &app_context);
    harness
}

/// In a window wider than its cards the node list scrolls, and shows its
/// scroll bar at the edge of the panel, wherever in the panel the pointer is —
/// also in the space beside the cards.
#[test]
fn node_list_scrolls_and_shows_its_bar_from_the_space_beside_the_cards() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();
        let mut harness = mount_node_list(12, egui::vec2(1280.0, 800.0));

        let last_card_right = harness.get_by_label("Open node-11").rect().right();
        let beside_cards = egui::pos2(last_card_right + 100.0, 500.0);
        harness.hover_at(beside_cards);
        harness.run_steps(4);
        let bars = painted_scroll_bars(&harness);
        assert!(
            bars.iter().any(|bar| bar.left() > beside_cards.x),
            "a scroll bar must show at the edge of the panel: {bars:?}"
        );

        let before = top_of(&harness, "Open node-00");
        wheel_down(&mut harness);
        assert!(
            top_of(&harness, "Open node-00") < before,
            "the list must scroll with the pointer beside the cards"
        );
    });
}

/// In the window size the app opens with, every node of a list longer than
/// the window is reached by scrolling, and the scroll bar shows meanwhile.
#[test]
fn every_node_is_reached_by_scrolling_in_the_default_window() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();
        let window = egui::vec2(800.0, 600.0);
        let mut harness = mount_node_list(12, window);
        assert!(
            top_of(&harness, "Open node-11") > window.y,
            "the last node starts below the window"
        );

        harness.hover_at(harness.get_by_label("Open node-00").rect().center());
        harness.run_steps(4);
        assert!(
            !painted_scroll_bars(&harness).is_empty(),
            "a list longer than the window shows a scroll bar"
        );
        for _ in 0..20 {
            wheel_down(&mut harness);
        }
        assert!(
            harness.get_by_label("Open node-11").rect().bottom() <= window.y,
            "the last node must scroll into the window"
        );
    });
}

/// The `Vote with` list names every loaded node. With more nodes than the
/// window is tall it scrolls, and the button below it stays in the window.
#[test]
fn vote_with_list_scrolls_when_it_outgrows_the_window() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let _guard = rt.enter();
        let window = egui::vec2(800.0, 600.0);
        let mut harness = mount_app(RootScreenType::RootScreenDPNSActiveContests);
        let app_context = harness.state().current_app_context().clone();
        seed_open_contest(&app_context, "alice");
        for index in 0..40u8 {
            seed_node_with_voter(&app_context, 0x20 + index, &format!("node-{index:02}"));
        }
        harness.set_size(window);
        let Screen::MasternodesScreen(masternodes) = harness
            .state_mut()
            .main_screens
            .get_mut(&RootScreenType::RootScreenMasternodes)
            .expect("masternodes screen")
        else {
            panic!("the Masternodes root must contain the Masternodes screen");
        };
        masternodes.votes_mut().refresh();
        harness.run_steps(5);

        let chip = harness
            .query_all_by_role(Role::Button)
            .filter_map(|button| button.accesskit_node().label())
            .find(|label| label.starts_with("Vote with:"))
            .expect("the Vote with chip");
        harness.get_by_label(&chip).click();
        harness.run_steps(4);

        let save = harness.get_by_label("Save as my default").rect();
        assert!(
            save.top() >= 0.0 && save.bottom() <= window.y,
            "the button below the list must stay in the window: {save:?}"
        );
        let first = "node-00 · Masternode";
        let last = "node-39 · Masternode";
        assert!(
            harness.get_by_label(last).rect().bottom() > save.top(),
            "the last node starts out of view"
        );

        harness.hover_at(harness.get_by_label(first).rect().center());
        harness.run_steps(3);
        for _ in 0..20 {
            wheel_down(&mut harness);
        }
        let save = harness.get_by_label("Save as my default").rect();
        let last = harness.get_by_label(last).rect();
        assert!(
            last.top() >= 0.0 && last.bottom() <= save.top(),
            "the last node must scroll into view above the button: {last:?}"
        );
    });
}

#[test]
fn evonode_load_inputs_keep_geometry_on_hover() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        activate_masternodes_tab(&mut harness, &app_context);
        harness.set_size(egui::vec2(1280.0, 1200.0));
        harness.get_by_label("Load a masternode").click();
        harness.run_steps(3);
        harness.get_by_label("Evonode").click();
        harness.run_steps(3);
        let fields = [
            ("Voting private key", "Owner private key"),
            ("Owner private key", "Payout address private key"),
            (
                "Payout address private key",
                "Encryption password (optional)",
            ),
            (
                "Encryption password (optional)",
                "Set a password to encrypt these keys on this device. Leave it blank to store them unencrypted and add protection later.",
            ),
        ];
        let mut differences = Vec::new();
        use dash_evo_tool::ui::theme::{ThemeMode, apply_theme};
        for theme in [ThemeMode::Light, ThemeMode::Dark] {
            apply_theme(&harness.ctx, theme);
            for (index, (label, next)) in fields.into_iter().enumerate() {
                harness.hover_at(egui::pos2(1.0, 1.0));
                harness.run_steps(5);
                let before = harness
                    .query_all_by_role(Role::PasswordInput)
                    .nth(index)
                    .expect("password input")
                    .rect();
                let next_before = harness.get_by_label(next).rect().top();
                for (phase, pointer) in [
                    ("hover", before.center()),
                    ("hover-out", egui::pos2(1.0, 1.0)),
                ] {
                    harness.hover_at(pointer);
                    for frame in 1..=5 {
                        harness.step();
                        let after = harness
                            .query_all_by_role(Role::PasswordInput)
                            .nth(index)
                            .expect("password input")
                            .rect();
                        let next_after = harness.get_by_label(next).rect().top();
                        eprintln!(
                            "{theme:?} {label} {phase} frame {frame}: height {} -> {}; next top {next_before} -> {next_after}",
                            before.height(),
                            after.height()
                        );
                        if (before.height(), next_before) != (after.height(), next_after) {
                            differences.push((
                                theme,
                                label,
                                phase,
                                frame,
                                before.height(),
                                after.height(),
                                next_before,
                                next_after,
                            ));
                        }
                    }
                }
            }
        }
        assert!(
            differences.is_empty(),
            "Hover must preserve input height and next widget top: {differences:?}"
        );
    });
}
