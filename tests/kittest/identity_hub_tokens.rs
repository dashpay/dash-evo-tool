//! Identity Hub › Tokens tab: rows, actions, controls and states for the
//! selected identity. Design: `docs/ai-design/2026-10-28-identity-tokens/`.

use crate::identity_home::{key, seed_funded_identity_with_id, seed_identity_with_id};
use crate::support::{fresh_app_context, with_isolated_data_dir};
use dash_evo_tool::app::AppAction;
use dash_evo_tool::backend_task::error::TaskError;
use dash_evo_tool::backend_task::tokens::TokenTask;
use dash_evo_tool::backend_task::{BackendTask, BackendTaskContext};
use dash_evo_tool::context::AppContext;
use dash_evo_tool::model::qualified_contract::InsertTokensToo;
use dash_evo_tool::model::token::{
    IdentityTokenIdentifier, distribution_rules_with_once_per_identity,
};
use dash_evo_tool::model::user_role::UserRole;
use dash_evo_tool::ui::identity::{IdentityHubScreen, IdentityHubTab, token_copy};
use dash_evo_tool::ui::tokens::tokens_screen::{TokensScreen, TokensSubscreen};
use dash_evo_tool::ui::tokens::transfer_tokens_screen::{
    CONFIRM_SEND_TITLE, send_question, sending_text, sent_text,
};
use dash_evo_tool::ui::{RootScreenType, Screen, ScreenLike, ScreenType};
use dash_sdk::dpp::data_contract::TokenConfiguration;
use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
use dash_sdk::dpp::data_contract::accessors::v1::DataContractV1Getters;
use dash_sdk::dpp::data_contract::associated_token::token_configuration::accessors::v0::{
    TokenConfigurationV0Getters, TokenConfigurationV0Setters,
};
use dash_sdk::dpp::data_contract::associated_token::token_configuration::accessors::v1::TokenConfigurationV1Setters;
use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::{
    TokenConfigurationPreset, TokenConfigurationPresetFeatures,
};
use dash_sdk::dpp::data_contract::associated_token::token_configuration_convention::TokenConfigurationConvention;
use dash_sdk::dpp::data_contract::associated_token::token_configuration_convention::v0::TokenConfigurationConventionV0;
use dash_sdk::dpp::data_contract::associated_token::token_configuration_localization::TokenConfigurationLocalization;
use dash_sdk::dpp::data_contract::associated_token::token_configuration_localization::v0::TokenConfigurationLocalizationV0;
use dash_sdk::dpp::data_contract::associated_token::token_distribution_rules::TokenDistributionRules;
use dash_sdk::dpp::data_contract::change_control_rules::authorized_action_takers::AuthorizedActionTakers;
use dash_sdk::dpp::data_contract::config::DataContractConfig;
use dash_sdk::dpp::data_contract::v1::DataContractV1;
use dash_sdk::dpp::identity::Purpose;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::dpp::version::PlatformVersion;
use dash_sdk::platform::{DataContract, Identifier};
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::NodeT;
use egui_kittest::kittest::Queryable;
use std::collections::BTreeMap;
use std::sync::Arc;

type HubHarness = Harness<'static, (IdentityHubScreen, Vec<AppAction>)>;

/// A token whose admin actions, if any, belong to the contract owner.
fn token_config(name: &str, admin: bool) -> TokenConfiguration {
    let preset = TokenConfigurationPreset {
        features: if admin {
            TokenConfigurationPresetFeatures::WithExtremeActions
        } else {
            TokenConfigurationPresetFeatures::MostRestrictive
        },
        action_taker: if admin {
            AuthorizedActionTakers::ContractOwner
        } else {
            AuthorizedActionTakers::NoOne
        },
    };
    TokenConfiguration::V0(preset.token_configuration_v0(
        TokenConfigurationConvention::V0(TokenConfigurationConventionV0 {
            localizations: BTreeMap::from([(
                "en".to_string(),
                TokenConfigurationLocalization::V0(TokenConfigurationLocalizationV0 {
                    should_capitalize: true,
                    singular_form: name.to_string(),
                    plural_form: format!("{name}s"),
                }),
            )]),
            decimals: 2,
        }),
        1_000_000,
        None,
        true,
        false,
    ))
}

/// Seeds a contract owned by `owner` carrying `tokens`, registered with every
/// token tracked; returns the token IDs by position.
fn seed_contract(
    app_context: &Arc<AppContext>,
    contract_byte: u8,
    owner: Identifier,
    tokens: Vec<TokenConfiguration>,
) -> Vec<Identifier> {
    let contract = DataContract::V1(DataContractV1 {
        id: Identifier::from([contract_byte; 32]),
        version: 1,
        owner_id: owner,
        document_types: BTreeMap::new(),
        config: DataContractConfig::default_for_version(PlatformVersion::latest())
            .expect("contract config"),
        schema_defs: None,
        groups: BTreeMap::new(),
        tokens: tokens
            .into_iter()
            .enumerate()
            .map(|(position, config)| (position as u16, config))
            .collect(),
        keywords: vec![],
        created_at: None,
        updated_at: None,
        created_at_block_height: None,
        updated_at_block_height: None,
        created_at_epoch: None,
        updated_at_epoch: None,
        description: None,
    });
    app_context
        .insert_contract_if_not_exists(&contract, None, InsertTokensToo::AllTokensShouldBeAdded)
        .expect("seed contract");
    (0..contract.tokens().len() as u16)
        .map(|position| contract.token_id(position).expect("token id"))
        .collect()
}

/// Seeds and selects an identity that can sign on this device.
fn seed_signing_identity(app_context: &Arc<AppContext>, byte: u8) -> Identifier {
    let auth = key(1, Purpose::AUTHENTICATION);
    seed_identity_with_id(app_context, byte, vec![auth.clone()], vec![auth])
}

fn set_balance(
    app_context: &Arc<AppContext>,
    identity: Identifier,
    token: Identifier,
    balance: u64,
) {
    app_context
        .insert_token_identity_balance(&token, &identity, balance)
        .expect("seed balance");
}

fn mount_hub(app_context: &Arc<AppContext>, size: egui::Vec2) -> HubHarness {
    mount_hub_on(app_context, size, IdentityHubTab::Tokens)
}

fn mount_hub_on(
    app_context: &Arc<AppContext>,
    size: egui::Vec2,
    tab: IdentityHubTab,
) -> HubHarness {
    // The hub holds its proof-verifying reads until the masternode list is
    // synced; these tests start on a synced network.
    app_context.connection_status().set_masternodes_ready(true);
    mount_hub_as_is(app_context, size, tab)
}

/// Mounts the hub on whatever sync state the network is in.
fn mount_hub_as_is(
    app_context: &Arc<AppContext>,
    size: egui::Vec2,
    tab: IdentityHubTab,
) -> HubHarness {
    let mut hub = crate::support::builder_with_app_fonts()
        .with_size(size)
        .build_ui_state(
            |ui, state: &mut (IdentityHubScreen, Vec<AppAction>)| {
                let action = state.0.ui(ui);
                if !matches!(action, AppAction::None) {
                    state.1.push(action);
                }
            },
            (IdentityHubScreen::new(app_context), Vec::new()),
        );
    hub.state_mut().0.select_tab(tab);
    hub.run_steps(4);
    hub
}

fn mount_tokens_tab(app_context: &Arc<AppContext>) -> HubHarness {
    mount_hub(app_context, egui::vec2(1280.0, 900.0))
}

/// The DashCoffee (held), Grit (zero) and Tester (unchecked) tokens of `identity`.
fn seed_three_tokens(app_context: &Arc<AppContext>, identity: Identifier) -> Vec<Identifier> {
    let tokens = seed_contract(
        app_context,
        0xC1,
        Identifier::from([0xEE; 32]),
        vec![
            token_config("DashCoffee", false),
            token_config("Grit", false),
            token_config("Tester", false),
        ],
    );
    set_balance(app_context, identity, tokens[0], 125_000);
    set_balance(app_context, identity, tokens[1], 0);
    tokens
}

#[test]
fn the_tokens_tab_sits_between_contacts_and_profile() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        seed_signing_identity(&app_context, 0xA1);
        let mut hub = mount_hub_on(
            &app_context,
            egui::vec2(1280.0, 900.0),
            IdentityHubTab::Home,
        );
        // The left nav also has a Tokens button; the tab strip is the row of
        // buttons level with the Home tab.
        let tab_row_y = hub
            .get_by_role_and_label(Role::Button, "Home")
            .rect()
            .center()
            .y;
        let tab_center = |label: &str| {
            hub.get_all_by_role_and_label(Role::Button, label)
                .map(|node| node.rect().center())
                .find(|center| (center.y - tab_row_y).abs() < 2.0)
                .unwrap_or_else(|| panic!("no {label} tab on the tab row"))
        };
        let xs: Vec<f32> = ["Home", "Contacts", "Tokens", "Profile"]
            .map(|label| tab_center(label).x)
            .to_vec();
        assert!(
            xs.windows(2).all(|pair| pair[0] < pair[1]),
            "tabs must read Home · Contacts · Tokens · Profile, got {xs:?}"
        );
        assert!(hub.query_by_label(token_copy::SUBTITLE).is_none());
        let tokens_tab = tab_center("Tokens");
        hub.get_all_by_role_and_label(Role::Button, "Tokens")
            .find(|node| node.rect().center() == tokens_tab)
            .expect("the Tokens tab")
            .click();
        hub.run_steps(3);
        assert!(
            hub.query_by_label(token_copy::SUBTITLE).is_some(),
            "clicking the tab shows the Tokens tab"
        );
    });
}

#[test]
fn rows_show_balance_zero_and_checking_states_without_send() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xA2);
        seed_three_tokens(&app_context, identity);
        let hub = mount_tokens_tab(&app_context);

        assert!(hub.query_by_label("DashCoffee").is_some());
        assert!(
            hub.query_by_label("1250 DashCoffee").is_some(),
            "the balance uses the token's decimals and name"
        );
        assert!(
            hub.query_by_label("0 Grit").is_some(),
            "a fetched zero is a normal row"
        );
        assert!(hub.query_by_label("Tester").is_some());
        assert!(
            hub.query_by_label(token_copy::STATUS_CHECKING).is_some(),
            "an unsynced balance is never shown as zero"
        );
        assert_eq!(
            hub.query_all_by_label("Send").count(),
            0,
            "the hub does not offer Send"
        );
        assert!(
            hub.query_by_label(token_copy::REFRESH_LABEL).is_some(),
            "the Refresh button is present (disabled while the arrival refresh runs)"
        );
        assert!(
            hub.state().1.iter().any(|action| matches!(
                action,
                AppAction::BackendTaskWithContext {
                    task: BackendTask::TokenTask(task),
                    ..
                } if matches!(**task, TokenTask::QueryMyTokenBalances)
            )),
            "arriving on the tab refreshes balances"
        );
    });
}

#[test]
fn hide_zero_hides_only_fetched_zeros_and_is_remembered() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xA3);
        seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);

        hub.get_by_label(token_copy::HIDE_ZERO_LABEL).click();
        hub.run_steps(3);
        assert!(
            hub.query_by_label("0 Grit").is_none(),
            "a fetched zero is hidden"
        );
        assert!(
            hub.query_by_label(token_copy::STATUS_CHECKING).is_some(),
            "an unknown balance is never hidden"
        );
        assert!(
            hub.query_by_label(&token_copy::hidden_count_text(1))
                .is_some()
        );
        assert!(app_context.identity_tokens_view_prefs().hide_zero_balances);

        let again = mount_tokens_tab(&app_context);
        assert!(
            again.query_by_label("0 Grit").is_none(),
            "the choice is remembered on this device"
        );
    });
}

#[test]
fn an_empty_registry_offers_both_ways_to_add_a_token() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        seed_signing_identity(&app_context, 0xA4);
        let mut hub = mount_tokens_tab(&app_context);
        assert!(hub.query_by_label(token_copy::EMPTY_HEADING).is_some());
        assert!(hub.query_by_label(token_copy::EMPTY_BODY).is_some());
        hub.state_mut().1.clear();
        hub.get_by_label(token_copy::ADD_BY_ID_LABEL).click();
        hub.run_steps(2);
        assert!(
            hub.state()
                .1
                .iter()
                .any(|action| matches!(action, AppAction::AddScreen(Screen::AddTokenById(_)))),
            "Add by ID opens the import screen"
        );
    });
}

#[test]
fn stop_tracking_asks_first_then_dispatches_and_drops_the_row() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xA5);
        let tokens = seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);

        hub.get_by_label("More actions for DashCoffee").click();
        hub.run_steps(2);
        hub.get_by_label(token_copy::STOP_TRACKING_LABEL).click();
        hub.run_steps(2);
        assert!(
            hub.query_by_label_contains("Stop tracking DashCoffee for")
                .is_some(),
            "a confirmation names the token and the identity"
        );
        assert!(
            hub.query_by_label("1250 DashCoffee").is_some(),
            "nothing changes before confirming"
        );
        hub.state_mut().1.clear();
        hub.get_by_label(token_copy::STOP_TRACKING_LABEL).click();
        hub.run_steps(3);

        let pair = IdentityTokenIdentifier {
            identity_id: identity,
            token_id: tokens[0],
        };
        assert!(
            hub.state().1.iter().any(|action| matches!(
                action,
                AppAction::BackendTaskWithContext {
                    task: BackendTask::TokenTask(task),
                    ..
                } if matches!(**task, TokenTask::StopTrackingTokenBalance(p) if p == pair)
            )),
            "confirming dispatches the stop-tracking task"
        );
        assert!(
            hub.query_by_label("1250 DashCoffee").is_none(),
            "the row leaves at once"
        );
        assert!(hub.query_by_label("0 Grit").is_some(), "other rows stay");
    });
}

#[test]
fn a_once_per_identity_claim_is_shown_with_a_claim_action() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xA6);
        let mut airdrop = token_config("AirDrop", false);
        let rules = match airdrop.distribution_rules().clone() {
            TokenDistributionRules::V0(rules) => rules,
            TokenDistributionRules::V1(_) => panic!("presets are version 0"),
        };
        airdrop.set_distribution_rules(distribution_rules_with_once_per_identity(rules, Some(100)));
        let tokens = seed_contract(
            &app_context,
            0xC2,
            Identifier::from([0xEE; 32]),
            vec![airdrop],
        );
        set_balance(&app_context, identity, tokens[0], 0);
        let hub = mount_tokens_tab(&app_context);

        assert!(
            hub.query_by_label("You can claim 1 AirDrop once.")
                .is_some(),
            "the once-per-identity amount is shown in the token's decimals"
        );
        assert!(hub.query_by_label("Send").is_none(), "nothing to send");
        assert!(hub.query_by_label("1").is_none());
        assert!(hub.query_by_label("Claim").is_some());
    });
}

#[test]
fn the_manage_link_needs_a_real_admin_permission_not_a_role() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xA7);
        app_context
            .set_and_persist_user_role(UserRole::Power)
            .expect("role");
        // Somebody else's token with owner-only admin actions, and our own.
        let theirs = seed_contract(
            &app_context,
            0xC3,
            Identifier::from([0xEE; 32]),
            vec![token_config("Theirs", true)],
        );
        let mine = seed_contract(
            &app_context,
            0xC4,
            identity,
            vec![token_config("Mine", true)],
        );
        set_balance(&app_context, identity, theirs[0], 500);
        set_balance(&app_context, identity, mine[0], 500);
        let mut hub = mount_tokens_tab(&app_context);

        assert!(
            hub.query_by_label(token_copy::ISSUED_BY_YOU_BADGE)
                .is_some(),
            "the identity issued one of the tokens"
        );
        hub.get_by_label("More actions for Theirs").click();
        hub.run_steps(2);
        assert!(
            hub.query_by_label(token_copy::MANAGE_LABEL).is_none(),
            "a Power user without permission gets no Manage link"
        );
        hub.get_by_label(token_copy::COPY_ID_LABEL).click();
        hub.run_steps(2);

        hub.get_by_label("More actions for Mine").click();
        hub.run_steps(2);
        assert!(
            hub.query_by_label(token_copy::MANAGE_LABEL).is_some(),
            "the issuer holds admin permissions, so Manage is offered"
        );
        assert!(
            [
                "Mint",
                "Burn",
                "Freeze",
                "Unfreeze",
                "Destroy frozen funds",
                "Pause",
                "Resume",
                "Set price",
                "Purchase",
                "Update configuration",
            ]
            .iter()
            .all(|admin| hub.query_by_label(admin).is_none()),
            "no admin action is rendered in the hub"
        );
    });
}

#[test]
fn a_failed_refresh_shows_inline_and_keeps_the_rows() {
    with_isolated_data_dir(|| {
        let (runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xA8);
        seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);

        let context = hub
            .state()
            .1
            .iter()
            .find_map(|action| match action {
                AppAction::BackendTaskWithContext {
                    task: BackendTask::TokenTask(task),
                    context,
                } if matches!(**task, TokenTask::QueryMyTokenBalances) => Some(context.clone()),
                _ => None,
            })
            .expect("the arrival refresh was dispatched");
        let elapsed = runtime
            .block_on(async {
                tokio::time::timeout(std::time::Duration::ZERO, std::future::pending::<()>()).await
            })
            .expect_err("elapsed");
        let error = TaskError::TokenBalanceRefreshTimeout { source: elapsed };
        hub.state_mut()
            .0
            .display_backend_task_error(&context, &error);
        assert!(
            !hub.state_mut().0.display_task_error(&error),
            "a real failure always reaches the banner, beside the inline notice"
        );
        hub.run_steps(2);
        assert!(hub.query_by_label(token_copy::ERROR_REFRESH_SLOW).is_some());
        assert!(
            hub.query_all_by_label(token_copy::TRY_AGAIN_LABEL).count() >= 1,
            "the notice offers a retry"
        );
        assert!(
            hub.query_by_label("1250 DashCoffee").is_some(),
            "known balances stay"
        );
        assert!(
            hub.query_by_label(token_copy::STATUS_COULD_NOT_CHECK)
                .is_some(),
            "an unknown balance is 'could not check' after a failed refresh, not 'checking'"
        );
        assert!(
            hub.query_by_label(token_copy::FIRST_LOAD).is_none(),
            "the first-load line never shows next to a failure"
        );

        // A refresh already running elsewhere is not a failure to the user.
        let busy = TaskError::TokenBalanceRefreshInProgress;
        let foreign = BackendTaskContext::TokenBalanceRefresh;
        assert!(
            !hub.state()
                .0
                .should_suppress_backend_task_error(&foreign, &busy),
            "an error of another screen's refresh is not this tab's to swallow"
        );
        hub.state_mut()
            .0
            .display_backend_task_error(&foreign, &busy);
    });
}

#[test]
fn the_list_scrolls_under_a_fixed_header_on_a_short_window() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xA9);
        let tokens = seed_contract(
            &app_context,
            0xC5,
            Identifier::from([0xEE; 32]),
            (0..12)
                .map(|i| token_config(&format!("Token{i:02}"), false))
                .collect(),
        );
        for (i, token) in tokens.iter().enumerate() {
            set_balance(&app_context, identity, *token, 100 * (i as u64 + 1));
        }
        let hub = mount_hub(&app_context, egui::vec2(1280.0, 800.0));

        for label in [token_copy::REFRESH_LABEL, token_copy::HIDE_ZERO_LABEL] {
            let rect = hub.get_by_label(label).rect();
            assert!(
                rect.max.y < 800.0,
                "{label} must stay on screen, got {rect:?}"
            );
        }
        let first = hub.get_by_label("Token11").rect();
        assert!(
            first.max.y < 800.0,
            "the first row is visible, got {first:?}"
        );
        assert!(
            hub.query_by_label(&token_copy::tracked_count_text(12))
                .is_some(),
            "a long list shows its count"
        );
    });
}

#[test]
fn the_send_screen_uses_send_wording() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xAA);
        seed_three_tokens(&app_context, identity);
        let balance = app_context
            .identity_token_balances()
            .expect("balances")
            .into_values()
            .find(|balance| balance.token_alias == "DashCoffee")
            .expect("the held token");
        let screen = ScreenType::TransferTokensScreen(balance).create_screen(&app_context);
        let mut harness = crate::support::builder_with_app_fonts()
            .with_size(egui::vec2(1280.0, 900.0))
            .build_ui_state(
                |ui, screen: &mut Screen| {
                    let _ = screen.ui(ui);
                },
                screen,
            );
        harness.run();
        assert!(harness.query_by_label("Send DashCoffee").is_some());
        assert!(
            harness.query_all_by_label("Send").count() >= 1,
            "the breadcrumb and the primary button say Send"
        );
        assert!(
            harness.query_by_label_contains("Transfer").is_none(),
            "holder copy says Send everywhere"
        );
    });
}

#[test]
fn the_home_card_shows_only_with_a_balance_or_a_claim() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xB1);
        let tokens = seed_three_tokens(&app_context, identity);
        let mut hub = mount_hub_on(
            &app_context,
            egui::vec2(1280.0, 900.0),
            IdentityHubTab::Home,
        );
        assert!(
            hub.query_by_label(token_copy::SEE_ALL_TOKENS_LABEL)
                .is_some()
        );
        assert!(
            hub.query_by_label("1250 DashCoffee").is_some(),
            "the card lists what the identity holds"
        );
        assert!(
            hub.query_by_label("0 Grit").is_none(),
            "zero balances are not worth a glance"
        );
        hub.get_by_label(token_copy::SEE_ALL_TOKENS_LABEL).click();
        hub.run_steps(3);
        assert_eq!(hub.state().0.selected_tab(), IdentityHubTab::Tokens);

        // Nothing held and nothing to claim: no card.
        set_balance(&app_context, identity, tokens[0], 0);
        let hub = mount_hub_on(
            &app_context,
            egui::vec2(1280.0, 900.0),
            IdentityHubTab::Home,
        );
        assert!(
            hub.query_by_label(token_copy::SEE_ALL_TOKENS_LABEL)
                .is_none(),
            "an empty card would only advertise a feature"
        );
    });
}

/// Whether the hub asked for the full token balance refresh.
fn asked_for_balances(hub: &HubHarness) -> bool {
    hub.state().1.iter().any(|action| {
        matches!(
            action,
            AppAction::BackendTaskWithContext { task: BackendTask::TokenTask(task), .. }
                if matches!(**task, TokenTask::QueryMyTokenBalances)
        )
    })
}

/// On a fresh launch nothing has registered the identity with the balance
/// sync, so the Home card has no balance to show until Home itself asks.
#[test]
fn home_asks_for_balances_on_a_fresh_launch_and_then_shows_the_card() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xB4);
        let tokens = seed_contract(
            &app_context,
            0xC4,
            Identifier::from([0xEE; 32]),
            vec![token_config("DashCoffee", false)],
        );
        let mut hub = mount_hub_on(
            &app_context,
            egui::vec2(1280.0, 900.0),
            IdentityHubTab::Home,
        );
        hub.run_steps(4);
        assert_eq!(
            hub.state().0.selected_tab(),
            IdentityHubTab::Home,
            "the check runs without leaving Home"
        );
        let refresh = hub
            .state()
            .1
            .iter()
            .filter_map(|action| match action {
                AppAction::BackendTaskWithContext {
                    task: BackendTask::TokenTask(task),
                    context,
                } if matches!(**task, TokenTask::QueryMyTokenBalances) => Some(context.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(refresh.len(), 1, "one refresh per arrival");
        assert!(
            hub.query_by_label(token_copy::SEE_ALL_TOKENS_LABEL)
                .is_none(),
            "no balance known yet: no card"
        );

        set_balance(&app_context, identity, tokens[0], 125_000);
        hub.state_mut().0.display_backend_task_result(
            &refresh[0],
            dash_evo_tool::backend_task::BackendTaskSuccessResult::FetchedTokenBalances,
        );
        hub.run_steps(2);
        assert!(
            hub.query_by_label("1250 DashCoffee").is_some(),
            "the card appears once the refresh brought a balance"
        );
    });
}

/// Every full balance refresh the hub has asked for, oldest first.
fn balance_refreshes(hub: &HubHarness) -> Vec<BackendTaskContext> {
    hub.state()
        .1
        .iter()
        .filter_map(|action| match action {
            AppAction::BackendTaskWithContext {
                task: BackendTask::TokenTask(task),
                context,
            } if matches!(**task, TokenTask::QueryMyTokenBalances) => Some(context.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_failed_refresh_on_home_explains_itself_and_retries_once_per_click() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xB6);
        let tokens = seed_contract(
            &app_context,
            0xC6,
            Identifier::from([0xEE; 32]),
            vec![token_config("DashCoffee", false)],
        );
        let mut hub = mount_hub_on(
            &app_context,
            egui::vec2(1280.0, 900.0),
            IdentityHubTab::Home,
        );
        hub.run_steps(4);
        let arrival = balance_refreshes(&hub);
        assert_eq!(arrival.len(), 1, "one refresh per arrival");

        let error = TaskError::NoIdentitiesFound;
        hub.state_mut()
            .0
            .display_backend_task_error(&arrival[0], &error);
        assert!(
            !hub.state_mut().0.display_task_error(&error),
            "a real failure always reaches the banner, beside Home's notice"
        );
        hub.run_steps(6);
        assert!(
            hub.query_by_label(token_copy::ERROR_REFRESH_FAILED)
                .is_some(),
            "the card cannot appear, so Home must say why"
        );
        assert_eq!(
            balance_refreshes(&hub).len(),
            1,
            "a failure is not retried on its own, frame after frame"
        );

        hub.get_by_label(token_copy::TRY_AGAIN_LABEL).click();
        hub.run_steps(2);
        let retried = balance_refreshes(&hub);
        assert_eq!(retried.len(), 2, "the click sends one retry");
        hub.get_by_label(token_copy::TRY_AGAIN_LABEL).click();
        hub.run_steps(2);
        assert_eq!(
            balance_refreshes(&hub).len(),
            2,
            "a retry still running is not sent again"
        );

        set_balance(&app_context, identity, tokens[0], 125_000);
        hub.state_mut().0.display_backend_task_result(
            &retried[1],
            dash_evo_tool::backend_task::BackendTaskSuccessResult::FetchedTokenBalances,
        );
        hub.run_steps(2);
        assert!(
            hub.query_by_label(token_copy::ERROR_REFRESH_FAILED)
                .is_none(),
            "a success clears the notice"
        );
        assert!(hub.query_by_label("1250 DashCoffee").is_some());
    });
}

#[test]
fn a_failed_refresh_on_home_can_be_dismissed() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        seed_signing_identity(&app_context, 0xB7);
        seed_contract(
            &app_context,
            0xC7,
            Identifier::from([0xEE; 32]),
            vec![token_config("DashCoffee", false)],
        );
        let mut hub = mount_hub_on(
            &app_context,
            egui::vec2(1280.0, 900.0),
            IdentityHubTab::Home,
        );
        hub.run_steps(4);
        let arrival = balance_refreshes(&hub);
        hub.state_mut()
            .0
            .display_backend_task_error(&arrival[0], &TaskError::NoIdentitiesFound);
        hub.run_steps(2);
        hub.get_by_label(token_copy::DISMISS_LABEL).click();
        hub.run_steps(4);
        assert!(
            hub.query_by_label(token_copy::ERROR_REFRESH_FAILED)
                .is_none()
        );
        assert_eq!(balance_refreshes(&hub).len(), 1, "dismissing sends nothing");
    });
}

/// With no token to report on, a failed check tells the user nothing useful.
#[test]
fn a_failed_refresh_on_home_stays_quiet_without_tokens() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        seed_signing_identity(&app_context, 0xB8);
        let mut hub = mount_hub_on(
            &app_context,
            egui::vec2(1280.0, 900.0),
            IdentityHubTab::Home,
        );
        hub.run_steps(4);
        let arrival = balance_refreshes(&hub);
        hub.state_mut()
            .0
            .display_backend_task_error(&arrival[0], &TaskError::NoIdentitiesFound);
        hub.run_steps(2);
        assert!(
            hub.query_by_label(token_copy::ERROR_REFRESH_FAILED)
                .is_none()
        );
    });
}

/// A disconnect marks the connection as stopping before the masternode list
/// is cleared; the retry stays off until that teardown ends.
#[test]
fn a_disconnected_refresh_cannot_be_retried_while_the_connection_stops() {
    use dash_evo_tool::model::spv_status::SpvStatus;

    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        seed_signing_identity(&app_context, 0xB8);
        seed_contract(
            &app_context,
            0xC8,
            Identifier::from([0xEE; 32]),
            vec![token_config("DashCoffee", false)],
        );
        let mut hub = mount_hub_on(
            &app_context,
            egui::vec2(1280.0, 900.0),
            IdentityHubTab::Home,
        );
        hub.run_steps(4);
        let arrival = balance_refreshes(&hub);
        app_context
            .connection_status()
            .set_spv_status(SpvStatus::Stopping);
        hub.state_mut()
            .0
            .display_backend_task_error(&arrival[0], &TaskError::TokenBalanceRefreshDisconnected);
        hub.run_steps(6);
        assert!(
            hub.query_by_label(token_copy::ERROR_REFRESH_DISCONNECTED)
                .is_some()
        );
        hub.get_by_label(token_copy::TRY_AGAIN_LABEL).click();
        hub.run_steps(2);
        assert_eq!(
            balance_refreshes(&hub).len(),
            1,
            "no retry while the disconnect is still tearing down"
        );

        app_context
            .connection_status()
            .set_spv_status(SpvStatus::Running);
        hub.run_steps(2);
        hub.get_by_label(token_copy::TRY_AGAIN_LABEL).click();
        hub.run_steps(2);
        assert_eq!(
            balance_refreshes(&hub).len(),
            2,
            "the retry works once connected"
        );
    });
}

#[test]
fn home_holds_its_balance_refresh_until_the_masternode_list_is_synced() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xB5);
        seed_three_tokens(&app_context, identity);
        app_context.connection_status().set_masternodes_ready(false);
        let mut hub = mount_hub_as_is(
            &app_context,
            egui::vec2(1280.0, 900.0),
            IdentityHubTab::Home,
        );
        assert!(
            !asked_for_balances(&hub),
            "a proof-verifying balance read went out before the masternode list synced"
        );

        app_context.connection_status().set_masternodes_ready(true);
        hub.run_steps(6);
        assert!(
            asked_for_balances(&hub),
            "the arrival stays owed until the network can answer"
        );
    });
}

#[test]
fn the_detail_page_opens_from_the_row_and_goes_back() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xB2);
        let tokens = seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);

        hub.get_by_label("More actions for DashCoffee").click();
        hub.run_steps(2);
        hub.get_by_label(token_copy::DETAILS_LABEL).click();
        hub.run_steps(3);
        assert!(hub.query_by_label(token_copy::BACK_LABEL).is_some());
        assert!(hub.query_by_label_contains("Held by").is_some());
        assert!(hub.query_by_label("1250 DashCoffee").is_some());
        assert!(hub.query_by_label(token_copy::CAN_BE_SENT_YES).is_some());
        assert!(hub.query_by_label(token_copy::REWARDS_NONE).is_some());
        assert!(
            hub.query_by_label(
                &tokens[0]
                    .to_string(dash_sdk::dpp::platform_value::string_encoding::Encoding::Base58)
            )
            .is_some(),
            "the full token ID is shown for copying"
        );
        assert!(hub.query_by_label("Send").is_none());
        assert!(
            hub.query_by_label(token_copy::MANAGE_LABEL).is_none(),
            "no admin permission, no Manage link"
        );
        assert!(
            hub.query_by_label(token_copy::SUBTITLE).is_none(),
            "the list is replaced by the page"
        );

        hub.get_by_label(token_copy::BACK_LABEL).click();
        hub.run_steps(3);
        assert!(hub.query_by_label(token_copy::SUBTITLE).is_some());

        // The row name opens the page too.
        hub.get_by_label("Grit").click();
        hub.run_steps(3);
        assert!(hub.query_by_label(token_copy::BACK_LABEL).is_some());
        assert!(hub.query_by_label("0 Grit").is_some());
    });
}

#[test]
fn check_balance_now_waits_for_the_masternode_list() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xD2);
        seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);
        app_context.connection_status().set_masternodes_ready(false);
        hub.run_steps(2);
        hub.state_mut().1.clear();
        hub.get_by_label("More actions for DashCoffee").click();
        hub.run_steps(2);
        hub.get_by_label(token_copy::CHECK_NOW_LABEL).click();
        hub.run_steps(2);
        let dispatched = hub.state().1.iter().any(|action| {
            matches!(
                action,
                AppAction::BackendTaskWithContext { task: BackendTask::TokenTask(task), .. }
                    if matches!(**task, TokenTask::QueryIdentityTokenBalance(_))
            )
        });
        assert!(
            !dispatched,
            "a proof-verifying balance read went out before the masternode list synced"
        );
        assert!(
            hub.get_by_label(token_copy::REFRESH_LABEL)
                .accesskit_node()
                .is_disabled(),
            "Refresh stays visible, disabled until sync finishes"
        );
    });
}

#[test]
fn check_balance_now_says_why_it_waits_for_a_running_refresh() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xD3);
        seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);
        let arrival = balance_refreshes(&hub)
            .pop()
            .expect("the arrival refresh is running");

        hub.get_by_label("More actions for DashCoffee").click();
        hub.run_steps(2);
        assert!(
            hub.get_by_label(token_copy::CHECK_NOW_LABEL)
                .accesskit_node()
                .is_disabled(),
            "the check cannot run while a refresh does, so it must not look clickable"
        );
        let status_lines = hub
            .query_all_by_label(token_copy::REFRESHING_TOOLTIP)
            .count();
        hub.get_by_label(token_copy::CHECK_NOW_LABEL).hover();
        // Tooltips appear after a short delay; step a few frames past it.
        hub.run_steps(30);
        assert!(
            hub.query_all_by_label(token_copy::REFRESHING_TOOLTIP)
                .count()
                > status_lines,
            "the disabled item explains why it is disabled"
        );

        hub.state_mut().0.display_backend_task_result(
            &arrival,
            dash_evo_tool::backend_task::BackendTaskSuccessResult::FetchedTokenBalances,
        );
        hub.run_steps(2);
        hub.state_mut().1.clear();
        // The completed refresh changes row contents and can close the menu.
        hub.key_press(egui::Key::Escape);
        hub.run_steps(2);
        hub.get_by_label("More actions for DashCoffee").click();
        hub.run_steps(2);
        hub.get_by_label(token_copy::CHECK_NOW_LABEL).click();
        hub.run_steps(2);
        assert!(
            hub.state().1.iter().any(|action| matches!(
                action,
                AppAction::BackendTaskWithContext { task: BackendTask::TokenTask(task), .. }
                    if matches!(**task, TokenTask::QueryIdentityTokenBalance(_))
            )),
            "the check works again once the refresh ended"
        );
    });
}

/// Every `label` control is disabled and its tooltip explains the running refresh.
fn assert_refresh_blocks(hub: &mut HubHarness, label: &str) {
    let status_lines = hub
        .query_all_by_label(token_copy::REFRESHING_TOOLTIP)
        .count();
    assert!(
        hub.query_all_by_label(label)
            .all(|node| node.accesskit_node().is_disabled()),
        "{label} cannot run while a refresh does, so it must not look clickable"
    );
    hub.query_all_by_label(label)
        .next()
        .expect("the control is shown")
        .hover();
    // Tooltips appear after a short delay; step a few frames past it.
    hub.run_steps(30);
    assert!(
        hub.query_all_by_label(token_copy::REFRESHING_TOOLTIP)
            .count()
            > status_lines,
        "the disabled control explains why it is disabled"
    );
}

fn asked_for_a_pair_check(hub: &HubHarness) -> bool {
    hub.state().1.iter().any(|action| {
        matches!(
            action,
            AppAction::BackendTaskWithContext { task: BackendTask::TokenTask(task), .. }
                if matches!(**task, TokenTask::QueryIdentityTokenBalance(_))
        )
    })
}

#[test]
fn check_balance_now_on_the_detail_page_says_why_it_waits_for_a_running_refresh() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xD4);
        seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);
        let arrival = balance_refreshes(&hub)
            .pop()
            .expect("the arrival refresh is running");

        hub.get_by_label("More actions for DashCoffee").click();
        hub.run_steps(2);
        hub.get_by_label(token_copy::DETAILS_LABEL).click();
        hub.run_steps(3);
        assert_refresh_blocks(&mut hub, token_copy::CHECK_NOW_LABEL);

        hub.state_mut().0.display_backend_task_result(
            &arrival,
            dash_evo_tool::backend_task::BackendTaskSuccessResult::FetchedTokenBalances,
        );
        hub.run_steps(2);
        hub.state_mut().1.clear();
        hub.get_by_label(token_copy::CHECK_NOW_LABEL).click();
        hub.run_steps(2);
        assert!(
            asked_for_a_pair_check(&hub),
            "the check works again once the refresh ended"
        );
    });
}

#[test]
fn try_again_on_a_failed_row_says_why_it_waits_for_a_running_refresh() {
    with_isolated_data_dir(|| {
        let (runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xD5);
        seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);
        let arrival = balance_refreshes(&hub)
            .pop()
            .expect("the arrival refresh is running");
        let timed_out = || {
            let source = runtime
                .block_on(async {
                    tokio::time::timeout(std::time::Duration::ZERO, std::future::pending::<()>())
                        .await
                })
                .expect_err("elapsed");
            TaskError::TokenBalanceRefreshTimeout { source }
        };
        hub.state_mut()
            .0
            .display_backend_task_error(&arrival, &timed_out());
        hub.run_steps(2);
        assert!(
            hub.query_by_label(token_copy::STATUS_COULD_NOT_CHECK)
                .is_some(),
            "precondition: a row whose balance could not be checked"
        );

        hub.get_by_label(token_copy::REFRESH_LABEL).click();
        hub.run_steps(2);
        assert_eq!(balance_refreshes(&hub).len(), 2, "a second refresh runs");
        assert!(
            hub.query_by_label(token_copy::STATUS_COULD_NOT_CHECK)
                .is_some(),
            "the row still offers its retry while the refresh runs"
        );
        assert_refresh_blocks(&mut hub, token_copy::TRY_AGAIN_LABEL);

        let running = balance_refreshes(&hub)
            .pop()
            .expect("the second refresh is running");
        hub.state_mut()
            .0
            .display_backend_task_error(&running, &timed_out());
        hub.run_steps(2);
        hub.state_mut().1.clear();
        hub.query_all_by_label(token_copy::TRY_AGAIN_LABEL)
            .last()
            .expect("the row's retry")
            .click();
        hub.run_steps(2);
        assert!(
            asked_for_a_pair_check(&hub),
            "the retry works again once the refresh ended"
        );
    });
}

/// Mount the Tokens tab with its arrival refresh failed and on show, and no
/// actions recorded since.
fn hub_after_a_failed_refresh(
    runtime: &tokio::runtime::Runtime,
    app_context: &Arc<AppContext>,
) -> HubHarness {
    let identity = seed_signing_identity(app_context, 0xD6);
    seed_three_tokens(app_context, identity);
    let mut hub = mount_tokens_tab(app_context);
    let arrival = balance_refreshes(&hub)
        .pop()
        .expect("the arrival refresh is running");
    let source = runtime
        .block_on(async {
            tokio::time::timeout(std::time::Duration::ZERO, std::future::pending::<()>()).await
        })
        .expect_err("elapsed");
    hub.state_mut()
        .0
        .display_backend_task_error(&arrival, &TaskError::TokenBalanceRefreshTimeout { source });
    hub.run_steps(2);
    assert!(hub.query_by_label(token_copy::ERROR_REFRESH_SLOW).is_some());
    hub.state_mut().1.clear();
    hub
}

/// Another screen's pair check answers like a full refresh but read one pair:
/// the failure stands and the next arrival still asks for every balance.
#[test]
fn a_pair_check_elsewhere_is_not_a_full_refresh() {
    with_isolated_data_dir(|| {
        let (runtime, app_context) = fresh_app_context();
        let mut hub = hub_after_a_failed_refresh(&runtime, &app_context);

        hub.state_mut().0.display_backend_task_result(
            &BackendTaskContext::Other,
            dash_evo_tool::backend_task::BackendTaskSuccessResult::FetchedTokenBalances,
        );
        hub.run_steps(2);
        assert!(
            hub.query_by_label(token_copy::ERROR_REFRESH_SLOW).is_some(),
            "one pair's answer says nothing about the failed refresh"
        );

        hub.state_mut().0.refresh_on_arrival();
        hub.run_steps(2);
        assert_eq!(
            balance_refreshes(&hub).len(),
            1,
            "the next arrival still asks for every balance"
        );
    });
}

#[test]
fn a_full_refresh_elsewhere_counts_as_one() {
    with_isolated_data_dir(|| {
        let (runtime, app_context) = fresh_app_context();
        let mut hub = hub_after_a_failed_refresh(&runtime, &app_context);

        hub.state_mut().0.display_backend_task_result(
            &BackendTaskContext::TokenBalanceRefresh,
            dash_evo_tool::backend_task::BackendTaskSuccessResult::FetchedTokenBalances,
        );
        hub.run_steps(2);
        assert!(
            hub.query_by_label(token_copy::ERROR_REFRESH_SLOW).is_none(),
            "a full refresh ends the failure"
        );

        hub.state_mut().0.refresh_on_arrival();
        hub.run_steps(2);
        assert!(
            balance_refreshes(&hub).is_empty(),
            "the balances are fresh, so the arrival asks for nothing"
        );
    });
}

type RoutedApp = Harness<'static, dash_evo_tool::app::AppState>;

fn routed_hub(harness: &mut RoutedApp) -> &mut IdentityHubScreen {
    match harness
        .state_mut()
        .main_screens
        .get_mut(&RootScreenType::RootScreenIdentityHub)
    {
        Some(Screen::IdentityHubScreen(hub)) => hub,
        _ => panic!("the hub is open"),
    }
}

fn deliver_to_app(harness: &mut RoutedApp, result: dash_evo_tool::app::TaskResult) {
    assert!(harness.state().task_result_sender.try_send(result).is_ok());
    harness.run_steps(3);
}

fn routed_balance_refreshes(harness: &RoutedApp) -> Vec<BackendTaskContext> {
    harness
        .state()
        .test_captured_dispatches()
        .iter()
        .filter(|(task, _)| {
            matches!(task, BackendTask::TokenTask(task)
                if matches!(**task, TokenTask::QueryMyTokenBalances))
        })
        .map(|(_, context)| context.clone())
        .collect()
}

/// On the real `AppState`: the hub's own refresh failed, then My Tokens came
/// into view and `task` finished there. Returns the app back on the hub, with
/// how many refreshes were asked for after that arrival began.
fn return_to_the_hub_after_my_tokens_ran(
    runtime: &tokio::runtime::Runtime,
    task: BackendTask,
) -> (RoutedApp, usize) {
    let _guard = runtime.enter();
    let mut harness = crate::support::mount_app(RootScreenType::RootScreenIdentityHub);
    let app_context = harness.state().current_app_context().clone();
    app_context.connection_status().set_masternodes_ready(true);
    let identity = seed_signing_identity(&app_context, 0xD8);
    seed_three_tokens(&app_context, identity);
    harness.state_mut().test_capture_dispatches();
    *routed_hub(&mut harness) = IdentityHubScreen::new(&app_context);
    routed_hub(&mut harness).select_tab(IdentityHubTab::Tokens);
    harness.run_steps(4);

    let arrival = routed_balance_refreshes(&harness)
        .pop()
        .expect("the hub's arrival refresh");
    let source = runtime
        .block_on(async {
            tokio::time::timeout(std::time::Duration::ZERO, std::future::pending::<()>()).await
        })
        .expect_err("elapsed");
    deliver_to_app(
        &mut harness,
        dash_evo_tool::app::TaskResult::Error {
            context: arrival,
            error: TaskError::TokenBalanceRefreshTimeout { source },
        },
    );
    assert!(
        harness
            .query_by_label(token_copy::ERROR_REFRESH_SLOW)
            .is_some(),
        "the hub shows its failed refresh"
    );

    harness.state_mut().selected_main_screen = RootScreenType::RootScreenMyTokenBalances;
    harness.run_steps(3);
    let context = BackendTaskContext::for_dispatch_for_test(&task);
    harness.state_mut().test_record_visible_dispatch(&context);
    deliver_to_app(
        &mut harness,
        dash_evo_tool::app::TaskResult::Success {
            context,
            result: Box::new(
                dash_evo_tool::backend_task::BackendTaskSuccessResult::FetchedTokenBalances,
            ),
        },
    );

    let before = routed_balance_refreshes(&harness).len();
    harness.state_mut().selected_main_screen = RootScreenType::RootScreenIdentityHub;
    routed_hub(&mut harness).refresh_on_arrival();
    harness.run_steps(3);
    let asked = routed_balance_refreshes(&harness).len() - before;
    (harness, asked)
}

/// A full refresh on My Tokens reaches the hidden hub through its observer,
/// so coming back shows no stale failure and asks the network nothing.
#[test]
fn a_full_refresh_on_my_tokens_settles_the_hidden_hub() {
    with_isolated_data_dir(|| {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let task = BackendTask::TokenTask(Box::new(TokenTask::QueryMyTokenBalances));
        let (harness, asked) = return_to_the_hub_after_my_tokens_ran(&runtime, task);
        assert!(
            harness
                .query_by_label(token_copy::ERROR_REFRESH_SLOW)
                .is_none(),
            "the full refresh ended the hub's failure"
        );
        assert_eq!(asked, 0, "the balances are fresh, so no refresh starts");
    });
}

/// A pair check on My Tokens reaches the hidden hub too, but read one pair:
/// the failure stays and the arrival still asks for every balance.
#[test]
fn a_pair_check_on_my_tokens_leaves_the_hidden_hubs_failure() {
    with_isolated_data_dir(|| {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let task = BackendTask::TokenTask(Box::new(TokenTask::QueryIdentityTokenBalance(
            IdentityTokenIdentifier {
                identity_id: Identifier::from([0x01; 32]),
                token_id: Identifier::from([0x02; 32]),
            },
        )));
        let (harness, asked) = return_to_the_hub_after_my_tokens_ran(&runtime, task);
        assert!(
            harness
                .query_by_label(token_copy::ERROR_REFRESH_SLOW)
                .is_some(),
            "one pair's answer says nothing about the failed refresh"
        );
        assert_eq!(asked, 1, "the arrival still asks for every balance");
    });
}

fn pre_programmed_token(
    name: &str,
    admin: bool,
    scheduled_at: u64,
    recipient: Identifier,
) -> TokenConfiguration {
    use dash_sdk::dpp::data_contract::associated_token::token_pre_programmed_distribution::TokenPreProgrammedDistribution;
    use dash_sdk::dpp::data_contract::associated_token::token_pre_programmed_distribution::v0::TokenPreProgrammedDistributionV0;

    let mut token = token_config(name, admin);
    let TokenDistributionRules::V0(mut rules) = token.distribution_rules().clone() else {
        panic!("presets are version 0");
    };
    rules.pre_programmed_distribution = Some(TokenPreProgrammedDistribution::V0(
        TokenPreProgrammedDistributionV0 {
            distributions: BTreeMap::from([(scheduled_at, BTreeMap::from([(recipient, 500)]))]),
        },
    ));
    token.set_distribution_rules(TokenDistributionRules::V0(rules));
    token
}

#[test]
fn hub_token_regression_scheduled_recipients_do_not_promise_home_claims() {
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let identity = seed_signing_identity(&ctx, 0xA2);
        let now = chrono::Utc::now().timestamp_millis() as u64;
        let tokens = seed_contract(
            &ctx,
            0xC9,
            Identifier::from([0xEE; 32]),
            vec![
                pre_programmed_token("Future", false, now + 86_400_000, identity),
                pre_programmed_token("Past", false, 1, identity),
            ],
        );
        for token in &tokens {
            set_balance(&ctx, identity, *token, 0);
        }
        let mut home = mount_hub_on(&ctx, egui::vec2(1280.0, 900.0), IdentityHubTab::Home);
        assert!(
            home.query_by_label(token_copy::SEE_ALL_TOKENS_LABEL)
                .is_none(),
            "membership in a schedule alone does not announce a ready claim"
        );

        set_balance(&ctx, identity, tokens[0], 100);
        home.state_mut()
            .0
            .cached_data_changed(dash_evo_tool::backend_task::CacheUpdate {
                network: ctx.network(),
                domain: dash_evo_tool::backend_task::CacheDomain::Tokens,
            });
        home.run_steps(3);
        assert!(home.query_by_label("1 Future").is_some());
        assert!(
            home.query_by_label(&token_copy::pending_claims_text(2))
                .is_none()
        );

        let mut hub = mount_tokens_tab(&ctx);
        assert_eq!(
            hub.query_all_by_label(token_copy::STATUS_REWARDS).count(),
            2
        );
        hub.get_by_label("Future").click();
        hub.run_steps(3);
        assert!(hub.query_by_label_contains("Claim them whenever").is_none());
    });
}

#[test]
fn hub_token_regression_missing_contract_keeps_balance_and_reloads_details() {
    use dash_evo_tool::backend_task::BackendTaskSuccessResult;
    use dash_evo_tool::backend_task::contract::ContractTask;

    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let identity = seed_signing_identity(&ctx, 0xA2);
        let token = seed_contract(
            &ctx,
            0xC1,
            identity,
            vec![pre_programmed_token("Coffee", true, 1, identity)],
        )[0];
        let other = seed_contract(&ctx, 0xC2, identity, vec![token_config("Tea", false)])[0];
        let contract_id = Identifier::from([0xC1; 32]);
        let contract = ctx
            .get_contract_by_id(&contract_id)
            .expect("read")
            .expect("cached");
        ctx.remove_contract(&contract_id)
            .expect("remove cached contract");
        set_balance(&ctx, identity, token, 125);
        set_balance(&ctx, identity, other, 300);
        set_balance(&ctx, Identifier::from([0xFF; 32]), token, 9_900);

        let home = mount_hub_on(&ctx, egui::vec2(1280.0, 900.0), IdentityHubTab::Home);
        assert!(home.query_by_label("1.25 Coffee").is_some());
        let mut hub = mount_tokens_tab(&ctx);
        assert!(hub.query_by_label("1.25 Coffee").is_some());
        assert!(hub.query_by_label("3 Tea").is_some());
        assert!(hub.query_by_label(token_copy::STATUS_REWARDS).is_some());
        assert!(hub.query_by_label(token_copy::EMPTY_HEADING).is_none());
        assert!(hub.query_by_label(token_copy::DISMISSED_HEADING).is_none());

        hub.get_by_label("Coffee").click();
        hub.run_steps(3);
        assert!(hub.query_by_label("1.25 Coffee").is_some());
        assert!(hub.query_by_label(token_copy::MANAGE_LABEL).is_none());
        assert!(hub.query_by_label(token_copy::ISSUED_BY_LABEL).is_none());
        assert!(hub.query_by_label(token_copy::REWARDS_OVER_TIME).is_some());
        let reload = |hub: &mut HubHarness| {
            hub.state_mut().1.clear();
            hub.get_by_label(token_copy::RELOAD_DETAILS_LABEL).click();
            hub.run_steps(3);
            hub.state()
                .1
                .iter()
                .find_map(|action| match action {
                    AppAction::BackendTaskWithContext {
                        context,
                        task: BackendTask::ContractTask(task),
                    } if **task == ContractTask::FetchContracts(vec![contract_id]) => {
                        Some(context.clone())
                    }
                    _ => None,
                })
                .expect("a correlated contract reload")
        };
        let first = reload(&mut hub);
        hub.state_mut().0.display_backend_task_result(
            &first,
            BackendTaskSuccessResult::FetchedContracts(vec![None]),
        );
        hub.run_steps(3);
        assert!(hub.query_by_label("1.25 Coffee").is_some());
        assert!(
            hub.query_by_label(token_copy::RELOAD_DETAILS_FAILED)
                .is_some()
        );
        let second = reload(&mut hub);
        ctx.insert_contract_if_not_exists(
            &contract.contract,
            None,
            InsertTokensToo::NoTokensShouldBeAdded,
        )
        .expect("persist fetched contract");
        let result = BackendTaskSuccessResult::FetchedContracts(vec![Some(contract.contract)]);
        hub.state_mut()
            .0
            .display_backend_task_result(&first, result.clone());
        hub.run_steps(3);
        assert!(hub.query_by_label(token_copy::ISSUED_BY_LABEL).is_none());
        hub.state_mut()
            .0
            .display_backend_task_result(&second, result);
        hub.run_steps(3);
        assert!(hub.query_by_label(token_copy::ISSUED_BY_YOU).is_some());
        assert!(hub.query_by_label(token_copy::MANAGE_LABEL).is_some());
        assert!(hub.query_by_label("1.25 Coffee").is_some());
    });
}

#[test]
fn hub_token_regression_hidden_hub_retries_only_its_deferred_requests() {
    use dash_evo_tool::app::TaskResult;
    use dash_evo_tool::backend_task::BackendTaskSuccessResult;

    for track_again in [false, true] {
        with_isolated_data_dir(|| {
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            let _guard = runtime.enter();
            let mut app = crate::support::mount_app(RootScreenType::RootScreenIdentityHub);
            let ctx = app.state().current_app_context().clone();
            ctx.connection_status().set_masternodes_ready(true);
            let identity = seed_signing_identity(&ctx, 0xA2);
            let token = seed_contract(&ctx, 0xC1, identity, vec![token_config("Coffee", false)])[0];
            let pair = IdentityTokenIdentifier {
                identity_id: identity,
                token_id: token,
            };
            let task = BackendTask::TokenTask(Box::new(if track_again {
                ctx.mark_token_balance_untracked(pair)
                    .expect("dismiss the token");
                TokenTask::TrackTokenBalancesAgain(vec![pair])
            } else {
                TokenTask::QueryIdentityTokenBalance(pair)
            }));
            app.state_mut().test_capture_dispatches();
            *routed_hub(&mut app) = IdentityHubScreen::new(&ctx);
            routed_hub(&mut app).select_tab(IdentityHubTab::Tokens);
            app.run_steps(4);
            let arrival = routed_balance_refreshes(&app).pop().expect("arrival");
            deliver_to_app(
                &mut app,
                TaskResult::Success {
                    context: arrival,
                    result: Box::new(BackendTaskSuccessResult::FetchedTokenBalances),
                },
            );
            if track_again {
                app.get_by_label(token_copy::TRACK_AGAIN_LABEL).click();
            } else {
                app.get_by_label("More actions for Coffee").click();
                app.run_steps(2);
                app.get_by_label(token_copy::CHECK_NOW_LABEL).click();
            }
            app.run_steps(3);
            let own = app
                .state()
                .test_captured_dispatches()
                .iter()
                .find_map(|(dispatched, context)| (dispatched == &task).then(|| context.clone()))
                .expect("the hub dispatched the request");
            let foreign = BackendTaskContext::for_dispatch_for_test(&task);
            app.state_mut().test_record_visible_dispatch(&foreign);

            app.state_mut().selected_main_screen = RootScreenType::RootScreenWalletsBalances;
            app.run_steps(3);
            let busy = TaskError::TokenBalanceRefreshInProgress;
            let message = busy.to_string();
            deliver_to_app(
                &mut app,
                TaskResult::Error {
                    context: own,
                    error: busy,
                },
            );
            assert!(app.query_by_label_contains(&message).is_none());

            let before = app.state().test_captured_dispatches().len();
            app.state_mut().selected_main_screen = RootScreenType::RootScreenIdentityHub;
            app.run_steps(3);
            let retry = app.state().test_captured_dispatches()[before..]
                .iter()
                .find_map(|(retry, context)| {
                    (if track_again {
                        retry == &task
                    } else {
                        matches!(retry, BackendTask::TokenTask(task)
                        if matches!(**task, TokenTask::QueryMyTokenBalances))
                    })
                    .then(|| context.clone())
                })
                .expect("the hub retries after returning");
            app.state_mut().selected_main_screen = RootScreenType::RootScreenWalletsBalances;
            app.run_steps(3);
            let error = TaskError::NoIdentitiesFound;
            let genuine_message = error.to_string();
            deliver_to_app(
                &mut app,
                TaskResult::Error {
                    context: retry,
                    error,
                },
            );
            assert!(app.query_by_label_contains(&genuine_message).is_some());

            deliver_to_app(
                &mut app,
                TaskResult::Error {
                    context: foreign,
                    error: TaskError::TokenBalanceRefreshInProgress,
                },
            );
            assert!(app.query_by_label_contains(&message).is_some());
        });
    }
}

#[test]
fn a_pre_programmed_distribution_to_someone_else_is_not_a_pending_claim() {
    use dash_sdk::dpp::data_contract::associated_token::token_pre_programmed_distribution::TokenPreProgrammedDistribution;
    use dash_sdk::dpp::data_contract::associated_token::token_pre_programmed_distribution::v0::TokenPreProgrammedDistributionV0;
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xD3);
        let mut vest = token_config("Vest", false);
        let mut rules = match vest.distribution_rules().clone() {
            TokenDistributionRules::V0(rules) => rules,
            TokenDistributionRules::V1(_) => panic!("presets are version 0"),
        };
        // Only somebody else is a recipient.
        rules.pre_programmed_distribution = Some(TokenPreProgrammedDistribution::V0(
            TokenPreProgrammedDistributionV0 {
                distributions: BTreeMap::from([(
                    1_000u64,
                    BTreeMap::from([(Identifier::from([0x77; 32]), 500u64)]),
                )]),
            },
        ));
        vest.set_distribution_rules(TokenDistributionRules::V0(rules));
        let tokens = seed_contract(&app_context, 0xC9, Identifier::from([0xEE; 32]), vec![vest]);
        set_balance(&app_context, identity, tokens[0], 0);
        let hub = mount_hub_on(
            &app_context,
            egui::vec2(1280.0, 900.0),
            IdentityHubTab::Home,
        );
        assert!(
            hub.query_by_label(token_copy::SEE_ALL_TOKENS_LABEL)
                .is_none(),
            "nothing held and nothing to claim: no Home card"
        );
        let hub = mount_tokens_tab(&app_context);
        assert!(hub.query_by_label("Claim").is_none());
        assert!(hub.query_by_label(token_copy::STATUS_REWARDS).is_none());
    });
}

/// Eight tokens named Alpha…Hotel, every balance known.
fn seed_eight_tokens(app_context: &Arc<AppContext>, identity: Identifier) -> Vec<Identifier> {
    let names = [
        "Alpha", "Bravo", "Charlie", "Delta", "Echo", "Foxtrot", "Golf", "Hotel",
    ];
    let tokens = seed_contract(
        app_context,
        0xC8,
        Identifier::from([0xEE; 32]),
        names.iter().map(|name| token_config(name, false)).collect(),
    );
    for (index, token) in tokens.iter().enumerate() {
        set_balance(app_context, identity, *token, (index as u64 + 1) * 100);
    }
    tokens
}

#[test]
fn the_remembered_filter_does_not_hide_rows_while_its_box_is_hidden() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xD1);
        seed_three_tokens(&app_context, identity);
        // A filter typed earlier on a long list is remembered per device.
        app_context
            .save_identity_tokens_view_prefs(
                &dash_evo_tool::model::token::IdentityTokensViewPrefs {
                    filter: "Coffee".into(),
                    ..Default::default()
                },
            )
            .expect("prefs");
        let hub = mount_tokens_tab(&app_context);
        assert!(
            hub.query_by_label("0 Grit").is_some(),
            "a filter the user cannot see or clear hides nothing"
        );
        assert!(hub.query_by_label_contains("hidden.").is_none());
    });
}

#[test]
fn filter_and_sort_appear_from_eight_tokens_and_the_filter_applies() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xD4);
        seed_eight_tokens(&app_context, identity);
        app_context
            .save_identity_tokens_view_prefs(
                &dash_evo_tool::model::token::IdentityTokensViewPrefs {
                    filter: "alpha".into(),
                    ..Default::default()
                },
            )
            .expect("prefs");
        let hub = mount_tokens_tab(&app_context);
        assert!(
            hub.query_by_label(&token_copy::tracked_count_text(8))
                .is_some()
        );
        assert!(
            hub.query_by_label(token_copy::SORT_LABEL).is_some(),
            "the sort control shows for a long list"
        );
        assert!(hub.query_by_label("1 Alpha").is_some());
        assert!(
            hub.query_by_label("2 Bravo").is_none(),
            "the filter applies while its box is shown"
        );
        assert!(
            hub.query_by_label(&token_copy::hidden_count_text(7))
                .is_some()
        );
    });
}

#[test]
fn a_view_only_identity_is_told_to_add_a_key_and_cannot_send() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let auth = key(1, Purpose::AUTHENTICATION);
        let identity = seed_identity_with_id(&app_context, 0xD5, vec![auth], vec![]);
        seed_three_tokens(&app_context, identity);
        let hub = mount_tokens_tab(&app_context);
        assert!(hub.query_by_label(token_copy::STATUS_ADD_KEY).is_some());
        assert!(hub.query_by_label("Send").is_none());
    });
}

#[test]
fn a_token_that_cannot_be_sent_shows_the_badge_without_send() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xD6);
        let mut fixed = token_config("Fixed", false);
        fixed.set_transferable(false);
        let tokens = seed_contract(
            &app_context,
            0xC7,
            Identifier::from([0xEE; 32]),
            vec![fixed],
        );
        set_balance(&app_context, identity, tokens[0], 500);
        let hub = mount_tokens_tab(&app_context);
        assert!(hub.query_by_label(token_copy::CANT_BE_SENT_BADGE).is_some());
        assert!(hub.query_by_label("Send").is_none());
    });
}

#[test]
fn track_tokens_again_sends_one_request_this_tab_waits_on() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xD7);
        let tokens = seed_three_tokens(&app_context, identity);
        let pairs: Vec<IdentityTokenIdentifier> = tokens
            .iter()
            .map(|token| IdentityTokenIdentifier {
                identity_id: identity,
                token_id: *token,
            })
            .collect();
        for pair in &pairs {
            app_context
                .mark_token_balance_untracked(*pair)
                .expect("dismiss");
        }
        let mut hub = mount_tokens_tab(&app_context);
        assert!(hub.query_by_label(token_copy::DISMISSED_HEADING).is_some());

        // The arrival refresh is still running: nothing else may ask the network.
        assert!(
            hub.get_by_label(token_copy::TRACK_AGAIN_LABEL)
                .accesskit_node()
                .is_disabled()
        );
        let arrival = hub
            .state()
            .1
            .iter()
            .find_map(|action| match action {
                AppAction::BackendTaskWithContext {
                    task: BackendTask::TokenTask(task),
                    context,
                    ..
                } if matches!(**task, TokenTask::QueryMyTokenBalances) => Some(context.clone()),
                _ => None,
            })
            .expect("the arrival refresh");
        hub.state_mut().0.display_backend_task_result(
            &arrival,
            dash_evo_tool::backend_task::BackendTaskSuccessResult::FetchedTokenBalances,
        );
        hub.run_steps(2);
        hub.state_mut().1.clear();
        hub.get_by_label(token_copy::TRACK_AGAIN_LABEL).click();
        hub.run_steps(2);
        let tracked = hub.state().1.iter().find_map(|action| match action {
            AppAction::BackendTaskWithContext {
                task: BackendTask::TokenTask(task),
                ..
            } => match &**task {
                TokenTask::TrackTokenBalancesAgain(pairs) => Some(pairs.clone()),
                _ => None,
            },
            _ => None,
        });
        let mut tracked = tracked.expect("one request this tab waits on");
        tracked.sort();
        let mut expected = pairs.clone();
        expected.sort();
        assert_eq!(tracked, expected);

        // And never before the masternode list is synced.
        app_context.connection_status().set_masternodes_ready(false);
        hub.run_steps(2);
        assert!(
            hub.get_by_label(token_copy::TRACK_AGAIN_LABEL)
                .accesskit_node()
                .is_disabled()
        );
    });
}

#[test]
fn the_receive_link_opens_receive_with_the_tokens_hint() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xD8);
        seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);
        hub.get_by_label(token_copy::RECEIVE_LINK).click();
        hub.run_steps(3);
        assert!(
            hub.query_by_label(token_copy::RECEIVE_TOKENS_HINT)
                .is_some()
        );
    });
}

#[test]
fn find_a_token_by_name_opens_token_search() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xD9);
        seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);
        hub.get_by_label(token_copy::ADD_TOKEN_LABEL).click();
        hub.run_steps(2);
        hub.state_mut().1.clear();
        hub.get_by_label(token_copy::FIND_BY_NAME_LABEL).click();
        hub.run_steps(2);
        assert!(hub.state().1.iter().any(|action| matches!(
            action,
            AppAction::SetMainScreen(RootScreenType::RootScreenTokenSearch)
        )));
    });
}

#[test]
fn the_home_card_shows_a_claim_as_information() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xDA);
        let mut airdrop = token_config("AirDrop", false);
        let rules = match airdrop.distribution_rules().clone() {
            TokenDistributionRules::V0(rules) => rules,
            TokenDistributionRules::V1(_) => panic!("presets are version 0"),
        };
        airdrop.set_distribution_rules(distribution_rules_with_once_per_identity(rules, Some(100)));
        let tokens = seed_contract(
            &app_context,
            0xC3,
            Identifier::from([0xEE; 32]),
            vec![airdrop],
        );
        set_balance(&app_context, identity, tokens[0], 0);
        let hub = mount_hub_on(
            &app_context,
            egui::vec2(1280.0, 900.0),
            IdentityHubTab::Home,
        );
        assert!(
            hub.query_by_label(token_copy::SEE_ALL_TOKENS_LABEL)
                .is_some(),
            "a pending claim alone earns the card"
        );
        assert!(
            hub.query_by_label("You can claim 1 AirDrop once.")
                .is_some()
        );
        assert!(hub.query_by_label("Claim").is_none());
        assert_eq!(hub.state().0.selected_tab(), IdentityHubTab::Home);
    });
}

#[test]
fn clicking_anywhere_on_a_row_opens_its_detail_page() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xDB);
        seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);
        hub.get_by_label("1250 DashCoffee").click();
        hub.run_steps(3);
        assert!(hub.query_by_label(token_copy::BACK_LABEL).is_some());
        assert!(hub.query_by_label_contains("Held by").is_some());
    });
}

#[test]
fn manage_opens_my_tokens_on_this_token() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xDC);
        let tokens = seed_contract(
            &app_context,
            0xC6,
            identity,
            vec![token_config("Mine", true)],
        );
        set_balance(&app_context, identity, tokens[0], 10);
        let mut hub = mount_tokens_tab(&app_context);
        hub.get_by_label("More actions for Mine").click();
        hub.run_steps(2);
        hub.state_mut().1.clear();
        hub.get_by_label(token_copy::MANAGE_LABEL).click();
        hub.run_steps(2);
        assert!(hub.state().1.iter().any(|action| matches!(
            action,
            AppAction::SetMainScreen(RootScreenType::RootScreenMyTokenBalances)
        )));
        // What app.rs does on SetMainScreen: the root Tokens screen arrives.
        let mut my_tokens = TokensScreen::new(&app_context, TokensSubscreen::MyTokens);
        my_tokens.refresh_on_arrival();
        assert_eq!(
            my_tokens.selected_token,
            Some(tokens[0]),
            "My Tokens opens on this token"
        );
        assert_eq!(
            app_context.take_pending_token_selection(),
            None,
            "the request is consumed on arrival"
        );
    });
}

#[test]
fn the_send_screen_confirms_sends_and_reports_in_send_wording() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let auth = key(1, Purpose::AUTHENTICATION);
        let identity = seed_funded_identity_with_id(
            &app_context,
            0xDD,
            vec![auth.clone()],
            vec![auth],
            1_000_000_000,
        );
        seed_three_tokens(&app_context, identity);
        let balance = app_context
            .identity_token_balances()
            .expect("balances")
            .into_values()
            .find(|balance| balance.token_alias == "DashCoffee")
            .expect("the held token");
        let screen = ScreenType::TransferTokensScreen(balance).create_screen(&app_context);
        let mut harness = crate::support::builder_with_app_fonts()
            .with_size(egui::vec2(1280.0, 900.0))
            .build_ui_state(
                |ui, screen: &mut Screen| {
                    let _ = screen.ui(ui);
                },
                screen,
            );
        harness.run();
        let recipient = Identifier::from([0x55; 32]).to_string(Encoding::Base58);
        // The amount field comes first, the recipient's free-text field second.
        harness
            .get_all_by_role(Role::TextInput)
            .next()
            .expect("amount")
            .focus();
        harness.run();
        harness
            .get_all_by_role(Role::TextInput)
            .next()
            .expect("amount")
            .type_text("1");
        harness.run();
        harness
            .get_all_by_role(Role::TextInput)
            .nth(1)
            .expect("recipient")
            .focus();
        harness.run();
        harness
            .get_all_by_role(Role::TextInput)
            .nth(1)
            .expect("recipient")
            .type_text(&recipient);
        harness.run_steps(2);
        // The breadcrumb's current item is a "Send" button too; the primary
        // button comes last.
        harness
            .get_all_by_role_and_label(Role::Button, "Send")
            .rfind(|node| !node.accesskit_node().is_disabled())
            .expect("an enabled Send button")
            .click();
        harness.run_steps(2);
        let amount = dash_evo_tool::model::amount::Amount::new(100, 2).with_unit_name("DashCoffee");
        assert!(harness.query_by_label(CONFIRM_SEND_TITLE).is_some());
        assert!(
            harness
                .query_by_label(&send_question(&amount, &recipient))
                .is_some(),
            "the confirmation names the amount and the recipient"
        );
        assert_eq!(sending_text(&amount), "Sending 1 DashCoffee…");
        assert_eq!(
            sent_text(&amount, &recipient),
            format!("Sent 1 DashCoffee to {recipient}.")
        );
        assert!(harness.query_by_label_contains("Transfer").is_none());
    });
}

/// The filter is written to the device when its box loses focus, not on
/// every keystroke; the edit itself is never lost.
#[test]
fn the_filter_is_saved_when_its_box_loses_focus_not_while_typing() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xD6);
        seed_eight_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);
        hub.get_by_role(Role::TextInput).click();
        hub.run_steps(2);
        hub.get_by_role(Role::TextInput).type_text("alp");
        hub.run_steps(4);
        assert!(
            hub.get_by_role(Role::TextInput).is_focused(),
            "the box keeps focus while typing"
        );
        assert_eq!(
            app_context.identity_tokens_view_prefs().filter,
            "",
            "typing must not write the filter to the database"
        );
        assert!(
            hub.query_by_label("2 Bravo").is_none() && hub.query_by_label("1 Alpha").is_some(),
            "the typed filter applies at once"
        );
        hub.key_press(egui::Key::Enter);
        hub.run_steps(4);
        assert_eq!(
            app_context.identity_tokens_view_prefs().filter,
            "alp",
            "leaving the box writes the filter once"
        );
    });
}

#[test]
fn absent_balance_after_success_shows_no_balance_found_and_no_send() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        seed_signing_identity(&app_context, 0xA1);
        seed_contract(
            &app_context,
            0xC1,
            Identifier::from([0xEE; 32]),
            vec![token_config("TKN", false)],
        );
        let mut hub = mount_tokens_tab(&app_context);
        assert!(hub.query_by_label(token_copy::FIRST_LOAD).is_some());
        let arrival = balance_refreshes(&hub).pop().expect("arrival refresh");
        hub.state_mut().0.display_backend_task_result(
            &arrival,
            dash_evo_tool::backend_task::BackendTaskSuccessResult::FetchedTokenBalances,
        );
        hub.run_steps(2);
        assert!(hub.query_by_label("No balance found.").is_some());
        assert!(hub.query_by_label("0 TKN").is_none());
        assert!(hub.query_by_role_and_label(Role::Button, "Send").is_none());
        hub.get_by_label(token_copy::REFRESH_LABEL).click();
        hub.run_steps(2);
        assert!(hub.query_by_label(token_copy::FIRST_LOAD).is_none());
        assert!(hub.query_by_label(token_copy::REFRESHING_TOOLTIP).is_some());
    });
}

fn balance_after_refresh(balance: Option<u64>, checking: bool, hide_zero: bool) {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xA1);
        let tokens = seed_contract(
            &app_context,
            0xC1,
            Identifier::from([0xEE; 32]),
            vec![token_config("TKN", false)],
        );
        if let Some(balance) = balance {
            set_balance(&app_context, identity, tokens[0], balance);
        }
        let mut hub = mount_tokens_tab(&app_context);
        let arrival = balance_refreshes(&hub).pop().expect("arrival refresh");
        hub.state_mut().0.display_backend_task_result(
            &arrival,
            dash_evo_tool::backend_task::BackendTaskSuccessResult::FetchedTokenBalances,
        );
        hub.run_steps(2);
        if checking {
            hub.get_by_label(token_copy::REFRESH_LABEL).click();
            hub.run_steps(2);
        }
        if balance == Some(0) {
            assert!(hub.query_by_label("0 TKN").is_some());
        }
        if hide_zero {
            hub.get_by_label(token_copy::HIDE_ZERO_LABEL).click();
            hub.run_steps(2);
        }
        match balance {
            None => {
                let status = if checking {
                    token_copy::STATUS_CHECKING
                } else {
                    "No balance found."
                };
                assert!(hub.query_by_label(status).is_some());
                assert!(hub.query_by_label("0 TKN").is_none());
                assert!(hub.query_by_role_and_label(Role::Button, "Send").is_none());
            }
            Some(0) => assert_eq!(hub.query_by_label("0 TKN").is_some(), !hide_zero),
            _ => unreachable!(),
        }
    });
}

#[test]
fn absent_balance_during_repeat_refresh_keeps_checking() {
    balance_after_refresh(None, true, false);
}

#[test]
fn absent_balance_after_success_is_kept_by_hide_zero() {
    balance_after_refresh(None, false, true);
}

#[test]
fn reported_zero_is_shown_and_hidden_by_hide_zero() {
    balance_after_refresh(Some(0), false, true);
}

/// A refresh that fails while Contacts is shown has no inline surface there:
/// the default banner reports it.
#[test]
fn a_refresh_failure_on_another_tab_reaches_the_banner() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xE1);
        seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);
        let arrival = balance_refreshes(&hub)
            .pop()
            .expect("the arrival refresh is running");

        hub.state_mut().0.select_tab(IdentityHubTab::Contacts);
        hub.run_steps(2);
        let error = TaskError::NoIdentitiesFound;
        hub.state_mut()
            .0
            .display_backend_task_error(&arrival, &error);
        assert!(
            !hub.state_mut().0.display_task_error(&error),
            "Contacts does not show token failures, so the banner does"
        );
    });
}

/// A pair check that fails while its token's detail page is open has no
/// inline surface there: the default banner reports it.
#[test]
fn a_pair_check_failure_on_the_detail_page_reaches_the_banner() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xE2);
        seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);
        let arrival = balance_refreshes(&hub)
            .pop()
            .expect("the arrival refresh is running");
        hub.state_mut().0.display_backend_task_result(
            &arrival,
            dash_evo_tool::backend_task::BackendTaskSuccessResult::FetchedTokenBalances,
        );
        hub.run_steps(2);

        hub.get_by_label("Tester").click();
        hub.run_steps(3);
        assert!(hub.query_by_label(token_copy::BACK_LABEL).is_some());
        hub.state_mut().1.clear();
        hub.get_by_label(token_copy::CHECK_NOW_LABEL).click();
        hub.run_steps(2);
        let check = hub
            .state()
            .1
            .iter()
            .find_map(|action| match action {
                AppAction::BackendTaskWithContext {
                    task: BackendTask::TokenTask(task),
                    context,
                } if matches!(**task, TokenTask::QueryIdentityTokenBalance(_)) => {
                    Some(context.clone())
                }
                _ => None,
            })
            .expect("the pair check was dispatched");

        let error = TaskError::NoIdentitiesFound;
        hub.state_mut().0.display_backend_task_error(&check, &error);
        assert!(
            !hub.state_mut().0.display_task_error(&error),
            "the detail page does not show the failure, so the banner does"
        );
    });
}

/// A refresh that fails after the Identities breadcrumb opened the picker,
/// with the Tokens tab still selected underneath, reaches the banner: the
/// picker shows no token notice.
#[test]
fn a_refresh_failure_behind_the_picker_reaches_the_banner() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xE3);
        seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);
        let arrival = balance_refreshes(&hub)
            .pop()
            .expect("the arrival refresh is running");

        // The breadcrumb's root segment is the first "Identities" label.
        hub.query_all_by_label("Identities")
            .next()
            .expect("the breadcrumb root")
            .click();
        hub.run_steps(3);
        assert!(
            hub.query_by_label(token_copy::SUBTITLE).is_none(),
            "the picker replaced the Tokens tab"
        );
        assert_eq!(hub.state().0.selected_tab(), IdentityHubTab::Tokens);
        let error = TaskError::NoIdentitiesFound;
        hub.state_mut()
            .0
            .display_backend_task_error(&arrival, &error);
        assert!(
            !hub.state_mut().0.display_task_error(&error),
            "the picker does not show token failures, so the banner does"
        );
    });
}

/// The context of the pair check the last click dispatched.
fn pair_check_context(hub: &HubHarness) -> BackendTaskContext {
    hub.state()
        .1
        .iter()
        .find_map(|action| match action {
            AppAction::BackendTaskWithContext {
                task: BackendTask::TokenTask(task),
                context,
            } if matches!(**task, TokenTask::QueryIdentityTokenBalance(_)) => Some(context.clone()),
            _ => None,
        })
        .expect("the pair check was dispatched")
}

/// Settle the arrival refresh, then check `name`'s balance from its row menu.
fn check_row_now(hub: &mut HubHarness, name: &str) -> BackendTaskContext {
    let arrival = balance_refreshes(hub)
        .pop()
        .expect("the arrival refresh is running");
    hub.state_mut().0.display_backend_task_result(
        &arrival,
        dash_evo_tool::backend_task::BackendTaskSuccessResult::FetchedTokenBalances,
    );
    hub.run_steps(2);
    hub.state_mut().1.clear();
    hub.get_by_label(&format!("More actions for {name}"))
        .click();
    hub.run_steps(2);
    hub.get_by_label(token_copy::CHECK_NOW_LABEL).click();
    hub.run_steps(2);
    pair_check_context(hub)
}

/// A check of the previous identity's token fails after another identity
/// was selected: its row is not on screen, so the banner reports it.
#[test]
fn a_pair_check_failure_after_an_identity_switch_reaches_the_banner() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let first = seed_signing_identity(&app_context, 0xE4);
        let second = seed_signing_identity(&app_context, 0xE5);
        seed_three_tokens(&app_context, first);
        app_context.set_selected_identity(Some(first));
        let mut hub = mount_tokens_tab(&app_context);
        let check = check_row_now(&mut hub, "Tester");

        app_context.set_selected_identity(Some(second));
        hub.run_steps(3);
        let error = TaskError::NoIdentitiesFound;
        hub.state_mut().0.display_backend_task_error(&check, &error);
        assert!(
            !hub.state_mut().0.display_task_error(&error),
            "the other identity's list cannot show this failure"
        );
    });
}

/// A check fails while the list filter hides its row: the banner reports it.
#[test]
fn a_pair_check_failure_of_a_filtered_out_row_reaches_the_banner() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xE6);
        let names = [
            "Alpha", "Bravo", "Charlie", "Delta", "Echo", "Foxtrot", "Golf", "Hotel",
        ];
        let tokens = seed_contract(
            &app_context,
            0xC9,
            Identifier::from([0xEE; 32]),
            names.iter().map(|name| token_config(name, false)).collect(),
        );
        // Hotel's balance is unknown, so a failed check is all its row can say.
        for token in &tokens[..7] {
            set_balance(&app_context, identity, *token, 100);
        }
        // Tall enough that every row is on screen.
        let mut hub = mount_hub(&app_context, egui::vec2(1280.0, 2400.0));
        let check = check_row_now(&mut hub, "Hotel");
        assert!(
            hub.query_by_label(token_copy::STATUS_CHECKING).is_some(),
            "Hotel's balance is unknown and being checked"
        );

        let filter = hub
            .get_all_by_role(Role::TextInput)
            .next()
            .expect("the filter box");
        filter.focus();
        hub.run();
        hub.get_all_by_role(Role::TextInput)
            .next()
            .expect("the filter box")
            .type_text("alpha");
        hub.run_steps(3);
        assert!(
            hub.query_by_label("Hotel").is_none(),
            "the row is filtered out"
        );
        let error = TaskError::NoIdentitiesFound;
        hub.state_mut().0.display_backend_task_error(&check, &error);
        assert!(
            !hub.state_mut().0.display_task_error(&error),
            "a filtered-out row cannot show this failure"
        );
    });
}

/// A check that fails on a row in plain view still reaches the banner; a
/// check refused because a refresh is running stays quiet.
#[test]
fn a_pair_check_failure_on_a_visible_row_reaches_the_banner_but_a_refusal_does_not() {
    with_isolated_data_dir(|| {
        let (_runtime, app_context) = fresh_app_context();
        let identity = seed_signing_identity(&app_context, 0xE8);
        seed_three_tokens(&app_context, identity);
        let mut hub = mount_tokens_tab(&app_context);
        let check = check_row_now(&mut hub, "Tester");
        let error = TaskError::NoIdentitiesFound;
        hub.state_mut().0.display_backend_task_error(&check, &error);
        assert!(
            !hub.state_mut().0.display_task_error(&error),
            "the failure reaches the banner though its row shows it too"
        );

        hub.state_mut().1.clear();
        hub.get_by_label("More actions for Tester").click();
        hub.run_steps(2);
        hub.get_by_label(token_copy::CHECK_NOW_LABEL).click();
        hub.run_steps(2);
        let check = pair_check_context(&hub);
        let busy = TaskError::TokenBalanceRefreshInProgress;
        assert!(
            hub.state()
                .0
                .should_suppress_backend_task_error(&check, &busy),
            "a refusal is no failure: the check is sent again later"
        );
        hub.state_mut().0.display_backend_task_error(&check, &busy);
    });
}

fn regression_claim_hub(app_context: &Arc<AppContext>) -> HubHarness {
    let identity = seed_signing_identity(app_context, 0xA6);
    let mut token = token_config("AirDrop", false);
    let TokenDistributionRules::V0(rules) = token.distribution_rules().clone() else {
        panic!("version 0 preset");
    };
    token.set_distribution_rules(distribution_rules_with_once_per_identity(rules, Some(100)));
    let tokens = seed_contract(app_context, 0xC2, Identifier::from([0xEE; 32]), vec![token]);
    set_balance(app_context, identity, tokens[0], 100);
    mount_tokens_tab(app_context)
}

#[test]
fn regression_tokens_tab_has_no_claim_count_badge() {
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let hub = regression_claim_hub(&ctx);
        assert!(
            hub.query_by_label("You can claim 1 AirDrop once.")
                .is_some()
        );
        assert!(
            hub.query_by_label("1").is_none(),
            "no count badge beside Tokens"
        );
    });
}

#[test]
fn regression_returning_to_tokens_opens_the_list() {
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let identity = seed_signing_identity(&ctx, 0xA2);
        seed_three_tokens(&ctx, identity);
        let mut hub = mount_tokens_tab(&ctx);
        hub.get_by_label("DashCoffee").click();
        hub.run_steps(3);
        assert!(hub.query_by_label(token_copy::BACK_LABEL).is_some());
        hub.get_by_role_and_label(Role::Button, "Home").click();
        hub.run_steps(3);
        let tab_y = hub
            .get_by_role_and_label(Role::Button, "Home")
            .rect()
            .center()
            .y;
        hub.get_all_by_role_and_label(Role::Button, "Tokens")
            .find(|node| (node.rect().center().y - tab_y).abs() < 2.0)
            .expect("Tokens tab")
            .click();
        hub.run_steps(3);
        assert!(hub.query_by_label(token_copy::SUBTITLE).is_some());
        assert!(hub.query_by_label(token_copy::BACK_LABEL).is_none());
    });
}

#[test]
fn regression_token_breadcrumb_links_to_identity_token_list() {
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let identity = seed_signing_identity(&ctx, 0xA2);
        seed_three_tokens(&ctx, identity);
        let mut hub = mount_tokens_tab(&ctx);
        hub.get_by_label("DashCoffee").click();
        hub.run_steps(3);
        let home_y = hub.get_by_role_and_label(Role::Button, "Home").rect().top();
        let token_crumb = hub
            .query_all_by_label("Tokens")
            .find(|node| node.rect().bottom() < home_y)
            .expect("Tokens breadcrumb above the tab bar");
        assert!(
            hub.query_all_by_label("DashCoffee")
                .any(|node| node.rect().bottom() < home_y),
            "token name in breadcrumb"
        );
        token_crumb.click();
        hub.run_steps(3);
        assert!(hub.query_by_label(token_copy::SUBTITLE).is_some());
        assert!(hub.query_by_label(token_copy::BACK_LABEL).is_none());
    });
}

#[test]
fn regression_home_card_does_not_offer_claim() {
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let mut hub = regression_claim_hub(&ctx);
        hub.get_by_label("AirDrop").click();
        hub.run_steps(3);
        hub.get_by_role_and_label(Role::Button, "Home").click();
        hub.run_steps(3);
        assert!(
            hub.query_by_label("Claim").is_none(),
            "Home card has no Claim"
        );
    });
}

#[test]
fn regression_hub_token_list_and_detail_do_not_offer_send() {
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let mut hub = regression_claim_hub(&ctx);
        assert!(hub.query_by_label("Send").is_none(), "list has no Send");
        hub.get_by_label("AirDrop").click();
        hub.run_steps(3);
        assert!(hub.query_by_label("Send").is_none(), "detail has no Send");
    });
}

#[test]
fn regression_import_by_id_restores_a_dismissed_token() {
    with_isolated_data_dir(|| {
        let (runtime, ctx) = fresh_app_context();
        let identity = seed_signing_identity(&ctx, 0xA2);
        let tokens = seed_three_tokens(&ctx, identity);
        let mut hub = mount_tokens_tab(&ctx);
        hub.get_by_label("More actions for DashCoffee").click();
        hub.run_steps(2);
        hub.get_by_label(token_copy::STOP_TRACKING_LABEL).click();
        hub.run_steps(2);
        hub.state_mut().1.clear();
        hub.get_by_label(token_copy::STOP_TRACKING_LABEL).click();
        hub.run_steps(3);
        let pair = hub
            .state()
            .1
            .iter()
            .find_map(|action| match action {
                AppAction::BackendTaskWithContext {
                    task: BackendTask::TokenTask(task),
                    ..
                } => {
                    if let TokenTask::StopTrackingTokenBalance(pair) = **task {
                        Some(pair)
                    } else {
                        None
                    }
                }
                _ => None,
            })
            .expect("stop-tracking request");
        ctx.mark_token_balance_untracked(pair)
            .expect("persist dismissal");
        assert!(
            ctx.get_all_known_tokens()
                .expect("global registry")
                .contains_key(&tokens[0])
        );
        hub.get_by_label(token_copy::ADD_TOKEN_LABEL).click();
        hub.run_steps(2);
        hub.get_by_label(token_copy::ADD_BY_ID_LABEL).click();
        hub.run_steps(2);
        let screen = hub
            .state_mut()
            .1
            .drain(..)
            .find_map(|action| match action {
                AppAction::AddScreen(Screen::AddTokenById(screen)) => Some(screen),
                _ => None,
            })
            .expect("hub opens import-by-ID");
        let contract = ctx.get_contract_by_token_id(&tokens[0]).unwrap().unwrap();
        let mut import = crate::support::builder_with_app_fonts()
            .with_size(egui::vec2(1280.0, 900.0))
            .build_ui_state(
                |ui,
                 state: &mut (
                    dash_evo_tool::ui::tokens::add_token_by_id_screen::AddTokenByIdScreen,
                    Vec<AppAction>,
                )| {
                    let action = state.0.ui(ui);
                    state.1.push(action);
                },
                (screen, Vec::new()),
            );
        import.state_mut().0.display_task_result(
            dash_evo_tool::backend_task::BackendTaskSuccessResult::FetchedContractWithTokenPosition(
                contract.contract,
                0,
            ),
        );
        import.run_steps(3);
        import
            .get_all_by_role_and_label(Role::Button, "Import Token")
            .last()
            .expect("import form button")
            .click();
        import.run_steps(2);
        let task = import
            .state_mut()
            .1
            .drain(..)
            .find_map(|action| match action {
                AppAction::BackendTasks(tasks, _) => {
                    tasks.into_iter().find_map(|task| match task {
                        BackendTask::ContractTask(task) => Some(*task),
                        _ => None,
                    })
                }
                _ => None,
            })
            .expect("import saves contract");
        let (sender, _receiver) = tokio::sync::mpsc::channel(8);
        runtime
            .block_on(ctx.run_contract_task(
                task,
                &ctx.sdk(),
                dash_evo_tool::utils::egui_mpsc::SenderAsync::new(sender, egui::Context::default()),
            ))
            .unwrap();
        hub.state_mut().0.refresh_on_arrival();
        hub.run_steps(3);
        assert!(
            hub.query_by_label("DashCoffee").is_some(),
            "import restores the identity's row"
        );
    });
}

#[test]
fn regression_search_can_reimport_a_dismissed_known_token() {
    with_isolated_data_dir(|| {
        let (runtime, ctx) = fresh_app_context();
        let identity = seed_signing_identity(&ctx, 0xA2);
        let tokens = seed_three_tokens(&ctx, identity);
        let pair = IdentityTokenIdentifier {
            identity_id: identity,
            token_id: tokens[0],
        };
        ctx.mark_token_balance_untracked(pair).unwrap();
        let mut hub = mount_tokens_tab(&ctx);
        hub.get_by_label(token_copy::ADD_TOKEN_LABEL).click();
        hub.run_steps(2);
        hub.get_by_label(token_copy::FIND_BY_NAME_LABEL).click();
        hub.run_steps(2);
        assert!(hub.state().1.iter().any(|action| matches!(
            action,
            AppAction::SetMainScreen(RootScreenType::RootScreenTokenSearch)
        )));
        let contract = ctx.get_contract_by_token_id(&tokens[0]).unwrap().unwrap();
        let contract_id = contract.contract.id();
        let token = dash_evo_tool::ui::tokens::tokens_screen::TokenInfo {
            token_id: tokens[0],
            token_name: "DashCoffee".into(),
            data_contract_id: contract_id,
            token_position: 0,
            token_configuration: contract.contract.tokens()[&0].clone(),
            description: None,
        };
        let mut screen = TokensScreen::new(&ctx, TokensSubscreen::SearchTokens);
        screen.selected_contract_id = Some(contract_id);
        screen.display_backend_task_result(
            &BackendTaskContext::Other,
            dash_evo_tool::backend_task::BackendTaskSuccessResult::ContractsWithDescriptions(
                BTreeMap::from([(contract_id, (None, vec![token]))]),
            ),
        );
        let mut search = crate::support::builder_with_app_fonts()
            .with_size(egui::vec2(1280.0, 900.0))
            .build_ui_state(
                |ui, state: &mut (TokensScreen, Vec<AppAction>)| {
                    let action = state.0.ui(ui);
                    state.1.push(action);
                },
                (screen, Vec::new()),
            );
        search.run_steps(3);
        search.get_by_label("Add to My Tokens").click();
        search.run_steps(2);
        let task = search
            .state_mut()
            .1
            .drain(..)
            .find_map(|action| match action {
                AppAction::BackendTasks(tasks, _) => {
                    tasks.into_iter().find_map(|task| match task {
                        BackendTask::TokenTask(task)
                            if matches!(*task, TokenTask::SaveTokenLocally(_)) =>
                        {
                            Some(*task)
                        }
                        _ => None,
                    })
                }
                _ => None,
            })
            .expect("a dismissed known token can be imported again");
        let (sender, _receiver) = tokio::sync::mpsc::channel(8);
        runtime
            .block_on(ctx.run_token_task(
                task,
                &ctx.sdk(),
                dash_evo_tool::utils::egui_mpsc::SenderAsync::new(sender, egui::Context::default()),
            ))
            .unwrap();
        hub.state_mut().0.refresh_on_arrival();
        hub.run_steps(3);
        assert!(hub.query_by_label("DashCoffee").is_some());
    });
}

#[test]
fn regression_token_breadcrumb_does_not_reload_the_identity_roster() {
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let identity = seed_signing_identity(&ctx, 0xA2);
        seed_three_tokens(&ctx, identity);
        let mut hub = mount_hub_on(&ctx, egui::vec2(1280.0, 900.0), IdentityHubTab::Home);
        let reads = |hub: &mut HubHarness| {
            let before = AppContext::roster_loads_on_this_thread();
            hub.step();
            AppContext::roster_loads_on_this_thread() - before
        };
        let home_reads = reads(&mut hub);
        hub.state_mut().0.select_tab(IdentityHubTab::Tokens);
        hub.run_steps(4);
        assert_eq!(
            reads(&mut hub),
            home_reads,
            "the token list reuses the hub roster"
        );
        hub.get_by_label("DashCoffee").click();
        hub.run_steps(3);
        assert_eq!(
            reads(&mut hub),
            home_reads,
            "the detail breadcrumb uses cached rows"
        );
    });
}

#[test]
fn regression_token_breadcrumb_is_hidden_on_the_identity_picker() {
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let identity = seed_signing_identity(&ctx, 0xA2);
        seed_three_tokens(&ctx, identity);
        let mut hub = mount_tokens_tab(&ctx);
        hub.get_by_label("DashCoffee").click();
        hub.run_steps(3);
        assert!(hub.query_by_label(token_copy::BACK_LABEL).is_some());
        // Returning from Wallets with a wallet that has no identities opens the picker.
        ctx.set_selected_hd_wallet(Some([0xEE; 32]));
        assert_eq!(ctx.selected_identity_id(), None);
        hub.state_mut().0.refresh_on_arrival();
        hub.run_steps(3);
        assert!(hub.query_by_label(token_copy::BACK_LABEL).is_none());
        assert!(
            hub.query_by_label("DashCoffee").is_none(),
            "the picker has no stale token crumb"
        );
        assert!(hub.query_by_role_and_label(Role::Link, "Tokens").is_none());
    });
}

#[test]
fn token_claim_opens_from_list_and_detail_in_both_themes() {
    for dark in [false, true] {
        for detail in [false, true] {
            with_isolated_data_dir(|| {
                let (_runtime, ctx) = fresh_app_context();
                let mut hub = regression_claim_hub(&ctx);
                hub.ctx.set_visuals(if dark {
                    egui::Visuals::dark()
                } else {
                    egui::Visuals::light()
                });
                if detail {
                    hub.get_by_label("AirDrop").click();
                    hub.run_steps(3);
                }
                hub.state_mut().1.clear();
                hub.get_by_role_and_label(Role::Button, "Claim").click();
                hub.run_steps(3);
                assert!(hub.query_by_label("Claim token rewards").is_some());
                assert!(hub.query_by_label("Once per identity").is_some());
                assert!(
                    hub.query_all_by_label("You can claim 1 AirDrop once.")
                        .count()
                        >= 1
                );
                assert!(
                    hub.state().1.iter().all(|a| !matches!(
                        a,
                        AppAction::AddScreen(_) | AppAction::SetMainScreen(_)
                    ))
                );
                hub.get_by_role_and_label(Role::Button, "Cancel").click();
                hub.run_steps(3);
                assert!(hub.query_by_label("Claim token rewards").is_none());
            });
        }
    }
}

#[test]
fn token_claim_absent_without_distribution_or_after_once_claim() {
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let identity = seed_signing_identity(&ctx, 0xA6);
        seed_three_tokens(&ctx, identity);
        let mut hub = mount_tokens_tab(&ctx);
        assert!(hub.query_by_label("Claim").is_none());
        hub.get_by_label("DashCoffee").click();
        hub.run_steps(3);
        assert!(hub.query_by_label("Claim").is_none());
    });
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let hub = regression_claim_hub(&ctx);
        drop(hub);
        let contract = ctx
            .get_contract_by_id(&Identifier::from([0xC2; 32]))
            .unwrap()
            .unwrap();
        ctx.record_once_per_identity_claim(
            &contract.contract.token_id(0).unwrap(),
            &Identifier::from([0xA6; 32]),
            1,
        )
        .unwrap();
        let hub = mount_tokens_tab(&ctx);
        assert!(hub.query_by_label("Claim").is_none());
    });
}

fn submit_hub_claim(hub: &mut HubHarness, ctx: &Arc<AppContext>) -> BackendTaskContext {
    submit_hub_claim_for(hub, ctx, dash_sdk::dpp::data_contract::associated_token::token_distribution_key::TokenDistributionType::OncePerIdentity)
}

fn submit_hub_claim_for(
    hub: &mut HubHarness,
    ctx: &Arc<AppContext>,
    expected: dash_sdk::dpp::data_contract::associated_token::token_distribution_key::TokenDistributionType,
) -> BackendTaskContext {
    hub.get_by_role_and_label(Role::Button, "Claim").click();
    hub.run_steps(3);
    hub.get_by_value("Select Key…").click();
    hub.run_steps(2);
    let identity = ctx.load_local_qualified_identities().unwrap().remove(0);
    let key = identity.identity.get_public_key_by_id(1).unwrap();
    let label = dash_evo_tool::ui::helpers::format_key_label(key);
    hub.get_by_label(&label).click();
    hub.run_steps(2);
    hub.get_by_role_and_label(Role::Button, "Review claim")
        .click();
    hub.run_steps(3);
    assert!(
        hub.query_by_role_and_label(Role::Button, "Confirm claim")
            .is_some()
    );
    hub.state_mut().1.clear();
    hub.get_by_role_and_label(Role::Button, "Confirm claim")
        .click();
    hub.run_steps(3);
    let (task, context) = hub
        .state()
        .1
        .iter()
        .find_map(|a| match a {
            AppAction::BackendTaskWithContext {
                task: BackendTask::TokenTask(task),
                context,
            } if matches!(task.as_ref(), TokenTask::ClaimTokens { .. }) => Some((task, context)),
            _ => None,
        })
        .expect("claim dispatch");
    let TokenTask::ClaimTokens {
        data_contract,
        token_position,
        actor_identity,
        distribution_type,
        signing_key,
        public_note,
    } = task.as_ref()
    else {
        unreachable!()
    };
    assert_eq!(data_contract.id(), Identifier::from([0xC2; 32]));
    assert_eq!(*token_position, 0);
    assert_eq!(actor_identity.identity.id(), Identifier::from([0xA6; 32]));
    assert_eq!(*distribution_type, expected);
    assert_eq!(signing_key.id(), 1);
    assert_eq!(*public_note, None);
    context.clone()
}

#[test]
fn token_claim_dispatches_selected_parameters_and_refreshes_only_after_own_success() {
    use dash_evo_tool::backend_task::{BackendTaskSuccessResult, FeeResult};
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let mut hub = regression_claim_hub(&ctx);
        // Settle the automatic arrival request before the claim.
        let arrival = balance_refreshes(&hub).remove(0);
        hub.state_mut()
            .0
            .display_backend_task_result(&arrival, BackendTaskSuccessResult::FetchedTokenBalances);
        hub.run_steps(3);
        let claim = submit_hub_claim(&mut hub, &ctx);
        assert!(hub.query_by_role_and_label(Role::Button, "Claim").is_none());
        hub.state_mut().1.clear();
        hub.state_mut().0.display_backend_task_result(
            &arrival,
            BackendTaskSuccessResult::ClaimedTokens(FeeResult::estimated_only(1)),
        );
        hub.run_steps(3);
        assert!(
            hub.state().1.is_empty(),
            "foreign result cannot refresh or settle the claim"
        );
        hub.state_mut().0.display_backend_task_result(
            &claim,
            BackendTaskSuccessResult::ClaimedTokens(FeeResult::estimated_only(1)),
        );
        hub.run_steps(3);
        assert!(hub.state().1.iter().any(|a| matches!(a, AppAction::BackendTaskWithContext { task: BackendTask::TokenTask(t), .. } if matches!(t.as_ref(), TokenTask::QueryMyTokenBalances))));
        let token = ctx
            .get_contract_by_id(&Identifier::from([0xC2; 32]))
            .unwrap()
            .unwrap()
            .contract
            .token_id(0)
            .unwrap();
        set_balance(&ctx, Identifier::from([0xA6; 32]), token, 200);
        let refresh = hub
            .state()
            .1
            .iter()
            .find_map(|a| match a {
                AppAction::BackendTaskWithContext { context, .. } => Some(context.clone()),
                _ => None,
            })
            .unwrap();
        hub.state_mut()
            .0
            .display_backend_task_result(&refresh, BackendTaskSuccessResult::FetchedTokenBalances);
        hub.run_steps(3);
        assert!(hub.query_by_label("2 AirDrop").is_some());
    });
}

#[test]
fn token_claim_failure_allows_explicit_retry_without_refresh() {
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let mut hub = regression_claim_hub(&ctx);
        let claim = submit_hub_claim(&mut hub, &ctx);
        hub.state_mut().1.clear();
        let error = TaskError::MasterKeyNotFound;
        hub.state_mut().0.display_backend_task_error(&claim, &error);
        assert!(
            !hub.state_mut().0.display_task_error(&error),
            "generic banner presents the typed error"
        );
        hub.run_steps(3);
        assert!(hub.query_by_role_and_label(Role::Button, "Claim").is_some());
        assert!(hub.state().1.is_empty(), "no automatic paid retry");
    });
}

#[test]
fn token_claim_requires_a_key_and_cancel_never_dispatches() {
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let mut hub = regression_claim_hub(&ctx);
        hub.get_by_role_and_label(Role::Button, "Claim").click();
        hub.run_steps(3);
        hub.get_by_role_and_label(Role::Button, "Review claim")
            .click();
        hub.run_steps(3);
        assert!(
            hub.query_by_role_and_label(Role::Button, "Confirm claim")
                .is_none()
        );
        hub.state_mut().1.clear();
        hub.get_by_role_and_label(Role::Button, "Cancel").click();
        hub.run_steps(3);
        assert!(hub.state().1.is_empty());
    });
}

fn perpetual_config(recipient: Identifier) -> TokenConfiguration {
    use dash_sdk::dpp::data_contract::associated_token::token_perpetual_distribution::{
        TokenPerpetualDistribution, distribution_function::DistributionFunction,
        distribution_recipient::TokenDistributionRecipient,
        reward_distribution_type::RewardDistributionType, v0::TokenPerpetualDistributionV0,
    };
    let mut token = token_config("Rewards", false);
    let TokenDistributionRules::V0(mut rules) = token.distribution_rules().clone() else {
        unreachable!()
    };
    rules.perpetual_distribution = Some(TokenPerpetualDistribution::V0(
        TokenPerpetualDistributionV0 {
            distribution_type: RewardDistributionType::BlockBasedDistribution {
                interval: 1,
                function: DistributionFunction::FixedAmount { amount: 100 },
            },
            distribution_recipient: TokenDistributionRecipient::Identity(recipient),
        },
    ));
    token.set_distribution_rules(TokenDistributionRules::V0(rules));
    token
}

fn estimated_rewards(
    pair: IdentityTokenIdentifier,
    amount: u64,
) -> dash_evo_tool::backend_task::BackendTaskSuccessResult {
    use dash_sdk::dpp::data_contract::associated_token::token_perpetual_distribution::{
        distribution_function::{
            DistributionFunction, evaluate_interval::IntervalEvaluationExplanation,
        },
        reward_distribution_moment::RewardDistributionMoment,
    };
    dash_evo_tool::backend_task::BackendTaskSuccessResult::TokenEstimatedNonClaimedPerpetualDistributionAmountWithExplanation(pair, amount, IntervalEvaluationExplanation {
        distribution_function: DistributionFunction::FixedAmount { amount: 100 },
        interval_start_excluded: RewardDistributionMoment::BlockBasedMoment(1),
        interval_end_included: RewardDistributionMoment::BlockBasedMoment(2),
        step: RewardDistributionMoment::BlockBasedMoment(1),
        distribution_start: RewardDistributionMoment::BlockBasedMoment(1),
        total_amount: amount, evaluation_steps: vec![], reward_ratios_applied: None,
        steps_count: 1, is_first_claim: true, optimization_notes: vec![],
    })
}

#[test]
fn token_claim_reuses_reward_estimate_and_hides_known_zero() {
    for amount in [0, 250] {
        with_isolated_data_dir(|| {
            let (_runtime, ctx) = fresh_app_context();
            let identity = seed_signing_identity(&ctx, 0xA6);
            let tokens = seed_contract(
                &ctx,
                0xC2,
                Identifier::from([0xEE; 32]),
                vec![perpetual_config(identity)],
            );
            set_balance(&ctx, identity, tokens[0], 100);
            let mut hub = mount_tokens_tab(&ctx);
            hub.state_mut().1.clear();
            hub.get_by_role_and_label(Role::Button, "Claim").click();
            hub.run_steps(3);
            assert!(hub.query_by_label("Checking available rewards…").is_some());
            let estimate = hub.state().1.iter().find_map(|a| match a {
                AppAction::BackendTaskWithContext { task: BackendTask::TokenTask(task), context }
                    if matches!(task.as_ref(), TokenTask::EstimatePerpetualTokenRewardsWithExplanation { identity_id, token_id } if *identity_id == identity && *token_id == tokens[0]) => Some(context.clone()),
                _ => None,
            }).expect("existing estimate task with selected pair");
            hub.state_mut().0.display_backend_task_result(
                &estimate,
                estimated_rewards(
                    IdentityTokenIdentifier {
                        identity_id: identity,
                        token_id: tokens[0],
                    },
                    amount,
                ),
            );
            hub.run_steps(3);
            if amount == 0 {
                assert!(
                    hub.query_by_label("No rewards are available yet. Check again later.")
                        .is_some()
                );
                hub.get_by_role_and_label(Role::Button, "Review claim")
                    .click();
                hub.run_steps(3);
                assert!(
                    hub.query_by_role_and_label(Role::Button, "Confirm claim")
                        .is_none()
                );
            } else {
                assert!(
                    hub.query_by_label(
                        "Estimated rewards: 2.5 Rewards. The amount received may differ."
                    )
                    .is_some()
                );
            }
            hub.get_by_role_and_label(Role::Button, "Cancel").click();
            hub.run_steps(3);
            assert_eq!(
                hub.query_by_role_and_label(Role::Button, "Claim").is_some(),
                amount > 0
            );
        });
    }
}

#[test]
fn token_claim_scheduled_future_or_another_recipient_has_no_action() {
    use dash_sdk::dpp::data_contract::associated_token::token_pre_programmed_distribution::{
        TokenPreProgrammedDistribution, v0::TokenPreProgrammedDistributionV0,
    };
    for (future, other) in [(true, false), (false, true), (false, false)] {
        with_isolated_data_dir(|| {
            let (_runtime, ctx) = fresh_app_context();
            let identity = seed_signing_identity(&ctx, 0xA6);
            let recipient = if other {
                Identifier::from([0x77; 32])
            } else {
                identity
            };
            let mut token = token_config("Scheduled", false);
            let TokenDistributionRules::V0(mut rules) = token.distribution_rules().clone() else {
                unreachable!()
            };
            rules.pre_programmed_distribution = Some(TokenPreProgrammedDistribution::V0(
                TokenPreProgrammedDistributionV0 {
                    distributions: BTreeMap::from([(
                        if future { u64::MAX } else { 1_000 },
                        BTreeMap::from([(recipient, 100)]),
                    )]),
                },
            ));
            token.set_distribution_rules(TokenDistributionRules::V0(rules));
            let tokens = seed_contract(&ctx, 0xC2, Identifier::from([0xEE; 32]), vec![token]);
            set_balance(&ctx, identity, tokens[0], 100);
            let mut hub = mount_tokens_tab(&ctx);
            assert_eq!(
                hub.query_by_role_and_label(Role::Button, "Claim").is_some(),
                !future && !other
            );
            if !future && !other {
                hub.get_by_role_and_label(Role::Button, "Claim").click();
                hub.run_steps(3);
                assert!(hub.query_by_label("Pre-programmed").is_some());
                assert!(hub.query_by_label("The network will check which scheduled rewards are still available. An amount estimate is unavailable.").is_some());
            }
        });
    }
}

#[test]
fn token_claim_success_waits_for_old_refresh_then_fetches_again() {
    use dash_evo_tool::backend_task::{BackendTaskSuccessResult, FeeResult};
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let mut hub = regression_claim_hub(&ctx);
        let arrival = balance_refreshes(&hub).remove(0);
        let claim = submit_hub_claim(&mut hub, &ctx);
        hub.state_mut().1.clear();
        hub.state_mut().0.display_backend_task_result(
            &claim,
            BackendTaskSuccessResult::ClaimedTokens(FeeResult::estimated_only(1)),
        );
        hub.run_steps(3);
        assert!(
            balance_refreshes(&hub).is_empty(),
            "wait for the older read"
        );
        hub.state_mut()
            .0
            .display_backend_task_result(&arrival, BackendTaskSuccessResult::FetchedTokenBalances);
        hub.run_steps(3);
        assert_eq!(
            balance_refreshes(&hub).len(),
            1,
            "a read started before the claim cannot provide its new balance"
        );
        assert!(
            hub.query_by_role_and_label(Role::Button, "Claim").is_none(),
            "do not offer the once-only claim again"
        );
    });
}

#[test]
fn token_claim_review_recreated_hub_cannot_duplicate_in_flight_claim() {
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let mut hub = regression_claim_hub(&ctx);
        let _claim = submit_hub_claim(&mut hub, &ctx);
        drop(hub);
        let hub = mount_tokens_tab(&ctx);
        assert!(
            hub.query_by_role_and_label(Role::Button, "Claim").is_none(),
            "pending payment must outlive the screen and a network round trip"
        );
    });
}

#[test]
fn token_claim_review_scheduled_success_exhausts_one_due_tranche() {
    use dash_evo_tool::backend_task::{BackendTaskSuccessResult, FeeResult};
    use dash_sdk::dpp::data_contract::associated_token::token_distribution_key::TokenDistributionType;
    use dash_sdk::dpp::data_contract::associated_token::token_pre_programmed_distribution::{
        TokenPreProgrammedDistribution, v0::TokenPreProgrammedDistributionV0,
    };
    for (count, first_zero) in [(1, false), (2, false), (2, true)] {
        with_isolated_data_dir(|| {
            let (_runtime, ctx) = fresh_app_context();
            let identity = seed_signing_identity(&ctx, 0xA6);
            let mut token = token_config("Scheduled", false);
            let TokenDistributionRules::V0(mut rules) = token.distribution_rules().clone() else {
                unreachable!()
            };
            rules.pre_programmed_distribution = Some(TokenPreProgrammedDistribution::V0(
                TokenPreProgrammedDistributionV0 {
                    distributions: (1..=count)
                        .map(|at| {
                            (
                                at,
                                BTreeMap::from([(
                                    identity,
                                    if first_zero && at == 1 { 0 } else { 100 },
                                )]),
                            )
                        })
                        .collect(),
                },
            ));
            token.set_distribution_rules(TokenDistributionRules::V0(rules));
            let tokens = seed_contract(&ctx, 0xC2, Identifier::from([0xEE; 32]), vec![token]);
            set_balance(&ctx, identity, tokens[0], 100);
            let mut hub = mount_tokens_tab(&ctx);
            for remaining in (0..count).rev() {
                let claim =
                    submit_hub_claim_for(&mut hub, &ctx, TokenDistributionType::PreProgrammed);
                hub.state_mut().0.display_backend_task_result(
                    &claim,
                    BackendTaskSuccessResult::ClaimedTokens(FeeResult::estimated_only(1)),
                );
                hub.run_steps(3);
                assert_eq!(
                    hub.query_by_role_and_label(Role::Button, "Claim").is_some(),
                    remaining > 0,
                    "consume only one scheduled tranche per success"
                );
            }
        });
    }
}

#[test]
fn token_claim_review_closed_estimate_errors_are_suppressed() {
    with_isolated_data_dir(|| {
        let (_runtime, ctx) = fresh_app_context();
        let identity = seed_signing_identity(&ctx, 0xA6);
        let tokens = seed_contract(
            &ctx,
            0xC2,
            Identifier::from([0xEE; 32]),
            vec![perpetual_config(identity)],
        );
        set_balance(&ctx, identity, tokens[0], 100);
        let mut hub = mount_tokens_tab(&ctx);
        hub.state_mut().1.clear();
        hub.get_by_role_and_label(Role::Button, "Claim").click();
        hub.run_steps(3);
        let estimate = hub
            .state()
            .1
            .iter()
            .find_map(|a| match a {
                AppAction::BackendTaskWithContext {
                    task: BackendTask::TokenTask(task),
                    context,
                } if matches!(
                    task.as_ref(),
                    TokenTask::EstimatePerpetualTokenRewardsWithExplanation { .. }
                ) =>
                {
                    Some(context.clone())
                }
                _ => None,
            })
            .unwrap();
        assert!(
            !hub.state()
                .0
                .should_suppress_backend_task_error(&estimate, &TaskError::NoIdentitiesFound)
        );
        hub.get_by_role_and_label(Role::Button, "Cancel").click();
        hub.run_steps(3);
        assert!(
            hub.state()
                .0
                .should_suppress_backend_task_error(&estimate, &TaskError::NoIdentitiesFound)
        );
    });
}
