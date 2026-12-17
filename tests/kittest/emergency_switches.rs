//! Masternodes ▸ Emergency switches: the list of switches, a switch in detail,
//! and the confirmation before a vote.
//!
//! Every backend task the page sends is captured, not run, and answered here
//! with a result built from the SDK's own types, so nothing reaches a network.

use crate::support::{mount_app, with_isolated_data_dir};
use dash_evo_tool::app::{AppState, TaskResult};
use dash_evo_tool::backend_task::emergency_switches::EmergencySwitchTask;
use dash_evo_tool::backend_task::{BackendTask, BackendTaskContext, BackendTaskSuccessResult};
use dash_evo_tool::context::AppContext;
use dash_evo_tool::model::emergency_switch::{
    EmergencySwitch, EmergencySwitchSnapshot, EmergencySwitchStatus, EmergencySwitchesRead,
};
use dash_evo_tool::model::qualified_identity::encrypted_key_storage::{KeyStorage, PrivateKeyData};
use dash_evo_tool::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
use dash_evo_tool::model::qualified_identity::{
    IdentityStatus, IdentityType, PrivateKeyTarget, QualifiedIdentity,
};
use dash_evo_tool::model::user_role::UserRole;
use dash_evo_tool::ui::{RootScreenType, ScreenLike};
use dash_sdk::dapi_grpc::platform::v0::ResponseMetadata;
use dash_sdk::dpp::identity::Identity;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::version::PlatformVersion;
use dash_sdk::platform::Identifier;
use dash_sdk::platform::emergency_switches::EmergencySwitchStatuses;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use std::collections::BTreeMap;
use std::sync::Arc;

type App = Harness<'static, AppState>;

const NOW: u64 = 1_800_000_000_000;
const EVONODE: [u8; 32] = [0x5E; 32];

fn advanced(flipped: u32, total: u32) -> EmergencySwitchStatus {
    EmergencySwitchStatus::default()
        .advance(flipped, total, NOW, PlatformVersion::latest())
        .expect("advances")
}

fn snapshot(statuses: Vec<(EmergencySwitch, EmergencySwitchStatus)>) -> EmergencySwitchSnapshot {
    EmergencySwitchSnapshot::new(
        Some(EmergencySwitchStatuses(statuses.into_iter().collect())),
        &ResponseMetadata {
            height: 4242,
            time_ms: NOW,
            protocol_version: PlatformVersion::latest().protocol_version,
            ..Default::default()
        },
    )
    .expect("a known protocol version")
}

/// An evonode whose voting key is held on this device.
fn seed_evonode(app_context: &Arc<AppContext>) {
    let pv = PlatformVersion::latest();
    let mut voter =
        Identity::create_basic_identity(Identifier::from([0xA1; 32]), pv).expect("voter identity");
    let voting_key = dash_sdk::platform::IdentityPublicKey::random_key(1, Some(1), pv);
    voter.add_public_key(voting_key.clone());
    let node = QualifiedIdentity {
        identity: Identity::create_basic_identity(Identifier::from(EVONODE), pv)
            .expect("evonode identity"),
        associated_voter_identity: Some((voter, voting_key.clone())),
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: IdentityType::Evonode,
        alias: Some("evo-one".to_owned()),
        private_keys: KeyStorage::from(BTreeMap::from([(
            (PrivateKeyTarget::PrivateKeyOnVoterIdentity, voting_key.id()),
            (
                QualifiedIdentityPublicKey::from(voting_key),
                PrivateKeyData::InVault,
            ),
        )])),
        dpns_names: vec![],
        associated_wallets: BTreeMap::new(),
        secret_access: None,
        wallet_index: None,
        top_ups: BTreeMap::new(),
        status: IdentityStatus::Active,
        network: app_context.network(),
    };
    app_context
        .insert_local_qualified_identity(&node, &None)
        .expect("store the evonode");
}

/// Open Masternodes ▸ Emergency switches with every dispatch captured.
fn open_emergency_switches(harness: &mut App) {
    let app_context = harness.state().current_app_context().clone();
    app_context.set_user_role(UserRole::Power);
    harness.state_mut().test_capture_dispatches();
    harness.state_mut().selected_main_screen = RootScreenType::RootScreenMasternodes;
    harness
        .state_mut()
        .active_root_screen_mut()
        .refresh_on_arrival();
    harness.run_steps(3);
    harness.get_by_label("Emergency switches").click();
    harness.run_steps(3);
}

/// The emergency switch tasks captured so far, with their contexts.
fn switch_tasks(harness: &App) -> Vec<(EmergencySwitchTask, BackendTaskContext)> {
    harness
        .state()
        .test_captured_dispatches()
        .iter()
        .filter_map(|(task, context)| match task {
            BackendTask::EmergencySwitchTask(task) => Some((task.clone(), context.clone())),
            _ => None,
        })
        .collect()
}

fn answer(harness: &mut App, context: BackendTaskContext, result: BackendTaskSuccessResult) {
    harness
        .state()
        .task_result_sender
        .try_send(TaskResult::Success {
            context,
            result: Box::new(result),
        })
        .expect("queue the result");
    harness.run_steps(3);
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime")
}

/// Below protocol version 16 the page says the feature is not active there,
/// and asks nothing beyond the read that found that out.
#[test]
fn below_protocol_version_16_the_page_says_switches_are_not_active() {
    with_isolated_data_dir(|| {
        let rt = runtime();
        let _guard = rt.enter();
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        seed_evonode(&harness.state().current_app_context().clone());
        open_emergency_switches(&mut harness);

        let tasks = switch_tasks(&harness);
        assert_eq!(tasks.len(), 1, "one read on arrival: {tasks:?}");
        let (task, context) = tasks.into_iter().next().expect("the read");
        assert_eq!(task, EmergencySwitchTask::ReadSwitches);
        answer(
            &mut harness,
            context,
            BackendTaskSuccessResult::EmergencySwitchesRead(EmergencySwitchesRead::NotActive {
                protocol_version: 15,
            }),
        );

        assert!(
            harness
                .query_by_label(
                    "Emergency switches are not active on this network. They start with protocol version 16, and this network runs protocol version 15. There is nothing to vote on here."
                )
                .is_some()
        );
        assert!(harness.query_by_label("Flip this switch…").is_none());
        harness.run_steps(5);
        assert_eq!(
            switch_tasks(&harness).len(),
            1,
            "nothing more is asked of a network without switches"
        );
    });
}

/// The list shows each switch's state with the stopped features first; a
/// switch opens in detail with its steps; a flip opens a confirmation that
/// says what it does and at which share, and only the confirmed vote is sent.
#[test]
fn a_flip_is_sent_only_after_its_confirmation() {
    with_isolated_data_dir(|| {
        let rt = runtime();
        let _guard = rt.enter();
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        harness.set_size(egui::vec2(1280.0, 2400.0));
        seed_evonode(&harness.state().current_app_context().clone());
        open_emergency_switches(&mut harness);

        let (_, read) = switch_tasks(&harness)
            .into_iter()
            .next()
            .expect("the read on arrival");
        answer(
            &mut harness,
            read,
            BackendTaskSuccessResult::EmergencySwitchesRead(EmergencySwitchesRead::Active(
                snapshot(vec![
                    (EmergencySwitch::StopTransfersToCore, advanced(10, 100)),
                    (EmergencySwitch::ShieldedPools, advanced(25, 100)),
                    (EmergencySwitch::AssetLockFunding, advanced(75, 100)),
                ]),
            )),
        );

        assert!(
            harness
                .query_by_label("Off for good: Funding from Dash Core. Paused: Shielded pools.")
                .is_some(),
            "the summary names what is stopped"
        );
        assert!(
            harness.query_by_label("Emergency switches (2)").is_some(),
            "the segment counts the stopped features"
        );
        assert!(
            harness
                .query_by_label("Flipped by 10 of 100 evonodes (10%).")
                .is_some()
        );

        // Stopped features come first, so the third row is the first running
        // switch: withdrawals to Dash Core.
        harness
            .get_all_by_label("Details and vote")
            .nth(2)
            .expect("a third switch")
            .click();
        harness.run_steps(3);
        assert!(harness.query_by_label("Withdrawals to Dash Core").is_some());
        assert!(harness.query_by_label("Evonodes needed").is_some());
        assert!(harness.query_by_label("67").is_some(), "two thirds of 100");

        let own_vote = switch_tasks(&harness)
            .into_iter()
            .find(|(task, _)| matches!(task, EmergencySwitchTask::ReadOwnVote { .. }))
            .expect("the evonode's own vote is read");
        assert_eq!(
            own_vote.0,
            EmergencySwitchTask::ReadOwnVote {
                switch: EmergencySwitch::StopTransfersToCore,
                evonode_id: Identifier::from(EVONODE),
            }
        );
        answer(
            &mut harness,
            own_vote.1,
            BackendTaskSuccessResult::EmergencySwitchOwnVote {
                switch: EmergencySwitch::StopTransfersToCore,
                evonode_id: Identifier::from(EVONODE),
                own: None,
            },
        );
        assert!(
            harness
                .query_by_label("This evonode has not voted on this switch.")
                .is_some()
        );
        assert!(
            harness.query_by_label("Withdraw my flip…").is_none(),
            "an evonode that has not flipped has nothing to withdraw"
        );

        harness.get_by_label("Flip this switch…").click();
        harness.run_steps(3);
        assert!(
            harness
                .query_by_label("Flip this emergency switch?")
                .is_some()
        );
        assert!(
            harness
                .query_by_label(
                    "11 of 100 evonodes will have flipped it. Nothing changes yet: 14 more flips are needed to reach 1/4 of the evonodes, where it becomes: paused for 1 hour."
                )
                .is_some(),
            "the confirmation says what the vote does and at which share"
        );
        assert!(
            !switch_tasks(&harness)
                .iter()
                .any(|(task, _)| matches!(task, EmergencySwitchTask::Vote { .. })),
            "nothing is sent before the confirmation"
        );

        harness.get_by_label("Flip switch").click();
        harness.run_steps(3);
        let votes: Vec<_> = switch_tasks(&harness)
            .into_iter()
            .filter(|(task, _)| matches!(task, EmergencySwitchTask::Vote { .. }))
            .collect();
        assert_eq!(
            votes
                .iter()
                .map(|(task, _)| task.clone())
                .collect::<Vec<_>>(),
            vec![EmergencySwitchTask::Vote {
                switch: EmergencySwitch::StopTransfersToCore,
                evonode_id: Identifier::from(EVONODE),
                flip: true,
            }]
        );
    });
}

/// A vote that would turn a feature off for good must be typed out first.
#[test]
fn a_flip_that_turns_a_feature_off_must_be_typed_out() {
    with_isolated_data_dir(|| {
        let rt = runtime();
        let _guard = rt.enter();
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        harness.set_size(egui::vec2(1280.0, 2400.0));
        seed_evonode(&harness.state().current_app_context().clone());
        open_emergency_switches(&mut harness);

        let (_, read) = switch_tasks(&harness).into_iter().next().expect("read");
        answer(
            &mut harness,
            read,
            BackendTaskSuccessResult::EmergencySwitchesRead(EmergencySwitchesRead::Active(
                snapshot(vec![(
                    EmergencySwitch::StopTransfersToCore,
                    advanced(74, 100),
                )]),
            )),
        );
        // Paused for ten days at two thirds: the only stopped feature, first.
        harness
            .get_all_by_label("Details and vote")
            .next()
            .expect("a switch")
            .click();
        harness.run_steps(3);
        let (_, own) = switch_tasks(&harness)
            .into_iter()
            .find(|(task, _)| matches!(task, EmergencySwitchTask::ReadOwnVote { .. }))
            .expect("own vote read");
        answer(
            &mut harness,
            own,
            BackendTaskSuccessResult::EmergencySwitchOwnVote {
                switch: EmergencySwitch::StopTransfersToCore,
                evonode_id: Identifier::from(EVONODE),
                own: None,
            },
        );

        harness.get_by_label("Flip this switch…").click();
        harness.run_steps(3);
        assert!(
            harness
                .query_by_label("Your vote turns this feature off for good. Type OFF to confirm.")
                .is_some()
        );
        harness.get_by_label("Flip switch").click();
        harness.run_steps(3);
        assert!(
            !switch_tasks(&harness)
                .iter()
                .any(|(task, _)| matches!(task, EmergencySwitchTask::Vote { .. })),
            "a vote that turns a feature off is not sent until it is typed out"
        );
    });
}
