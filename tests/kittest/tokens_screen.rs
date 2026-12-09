//! W4 kittest — TokensScreen (Token Creator) obeys the app-scoped selected identity.
//!
//! B4 migration: `TokensScreen::new()` when built for `TokenCreator` must seed
//! `selected_identity` from the app-scoped selection (fallback: first loaded).
//!
//! B6 regression lock: the 6 N/A token recipient/target/member selectors (mint,
//! transfer, freeze, unfreeze, destroy-frozen-funds, groups) must NOT carry
//! `syncing_global`. The `default_selector_has_no_sync_target` unit test in
//! `identity_selector.rs` covers any freshly-built `IdentitySelector`; B6 adds
//! a structural note and a spot-check that `TokensScreen` (Token Creator) does
//! NOT accidentally apply syncing_global to the N/A sites when rendering.
//!
//! The workspace's issuer picker also writes the choice back to AppContext.

use crate::support::{mount_app, with_isolated_data_dir};
use dash_evo_tool::context::AppContext;
use dash_evo_tool::model::qualified_contract::QualifiedContract;
use dash_evo_tool::model::qualified_identity::encrypted_key_storage::{KeyStorage, PrivateKeyData};
use dash_evo_tool::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
use dash_evo_tool::model::qualified_identity::{
    IdentityStatus, IdentityType, PrivateKeyTarget, QualifiedIdentity,
};
use dash_evo_tool::model::user_role::UserRole;
use dash_evo_tool::ui::tokens::claim_tokens_screen::ClaimTokensScreen;
use dash_evo_tool::ui::tokens::tokens_screen::{
    IdentityTokenBalance, IdentityTokenBasicInfo, IdentityTokenInfo, TokensScreen, TokensSubscreen,
};
use dash_evo_tool::ui::tokens::view_token_claims_screen::ViewTokenClaimsScreen;
use dash_evo_tool::ui::{RootScreenType, Screen, ScreenLike, ScreenType};
use dash_sdk::dpp::identity::Identity;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::version::PlatformVersion;
use dash_sdk::platform::Identifier;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use std::collections::BTreeMap;
use std::sync::Arc;

#[test]
fn creator_workspace_comparison_prioritizes_changed_authority() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut h = mount_app(RootScreenType::RootScreenTokenCreator);
        h.set_size(egui::vec2(1260.0, 780.0));
        h.run_steps(5);
        h.get_by_label("Compare owner example").scroll_to_me();
        h.run_steps(5);
        h.get_by_label("Compare owner example").click();
        h.run_steps(5);
        h.get_by_label("Changes to your draft");
        let apply = h.get_by_label("Apply these changes").rect();
        for caption in [
            "Mint additional tokens · performer",
            "Burn own tokens · performer",
            "Pause or resume transfers · performer",
        ] {
            let changed = h.get_by_label(caption).rect();
            assert!(
                changed.bottom() < apply.top(),
                "Changed authority must precede the visible Apply action: {changed:?} / {apply:?}"
            );
        }
        h.get_by_label("Full comparison including unchanged settings");
    });
}

#[test]
fn creator_workspace_policy_choices_remain_reachable_with_a_banner() {
    use dash_evo_tool::ui::{MessageType, components::MessageBanner};
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut h = mount_app(RootScreenType::RootScreenTokenCreator);
        h.set_size(egui::vec2(1260.0, 780.0));
        MessageBanner::set_global(
            &h.ctx,
            "Disconnected. Reconnect from the Network screen.",
            MessageType::Warning,
        )
        .disable_auto_dismiss();
        h.run_steps(5);
        // The approved layout scrolls the policy card; every choice must become clickable.
        for (caption, decision) in [
            ("Compare fixed example", "Keep my draft"),
            ("Compare owner example", "Apply these changes"),
        ] {
            h.get_by_label(caption).scroll_to_me();
            h.run_steps(5);
            let footer = h.get_by_label_contains("Continue:").rect();
            let choice = h.get_by_label(caption).rect();
            assert!(
                choice.bottom() <= footer.top() && choice.top() >= 0.0,
                "The scrolled choice {caption} must be visible above the footer: {choice:?} / {footer:?}"
            );
            h.get_by_label(caption).click();
            h.run_steps(5);
            h.get_by_label("Changes to your draft");
            h.get_by_label(decision).click();
            h.run_steps(5);
            assert!(h.query_by_label("Changes to your draft").is_none());
            assert!(h.get_by_label_contains("Continue:").rect().bottom() < 780.0);
        }
        h.get_by_label("Choose custom rules →").scroll_to_me();
        h.run_steps(5);
        let custom = h.get_by_label("Choose custom rules →").rect();
        assert!(custom.bottom() <= h.get_by_label_contains("Continue:").rect().top());
        h.get_by_label("Choose custom rules →").click();
        h.run_steps(5);
        h.get_by_label("Supply & permissions");
        assert!(h.get_by_label_contains("Continue:").rect().bottom() < 780.0);
    });
}

#[test]
fn creator_workspace_exposes_named_fields_and_persistent_navigation() {
    use egui::accesskit::Role;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut h = mount_app(RootScreenType::RootScreenTokenCreator);
        h.set_size(egui::vec2(1260.0, 780.0));
        h.run_steps(5);
        h.get_by_label("Create a token");
        h.get_by_label("Start with its purpose. Decide what can change later.");
        h.get_by_role_and_label(Role::TextInput, "Token name")
            .focus();
        h.event(egui::Event::Text("NamedCoin".into()));
        h.run_steps(2);
        let next = h.get_by_label_contains("Continue:").rect();
        let summary = h.get_by_label("Your token").rect();
        assert!(
            next.bottom() < 780.0,
            "Continue must remain in the viewport: {next:?}"
        );
        assert!(
            summary.left()
                >= h.get_by_role_and_label(Role::TextInput, "Token name")
                    .rect()
                    .right()
                && summary.bottom() < next.top()
                && summary.right() <= 1260.0,
            "Summary must remain visible beside the editor: {summary:?}"
        );
        h.get_by_label_contains("Continue:").click();
        h.run_steps(5);
        assert!(h.get_by_label_contains("Continue:").rect().bottom() < 780.0);
        let summary = h.get_by_label("Your token").rect();
        assert!(
            summary.left()
                >= h.get_by_role_and_label(Role::TextInput, "Initial supply")
                    .rect()
                    .right()
                && summary.bottom() < h.get_by_label_contains("Continue:").rect().top()
                && summary.right() <= 1260.0
        );
        h.get_by_label("← Back").click();
        h.run_steps(3);
        assert_eq!(
            h.get_by_role_and_label(Role::TextInput, "Token name")
                .accesskit_node()
                .value()
                .as_deref(),
            Some("NamedCoin")
        );
    });
}

#[test]
fn creator_workspace_help_has_context_and_restores_keyboard_focus() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut h = mount_app(RootScreenType::RootScreenTokenCreator);
        h.set_size(egui::vec2(1260.0, 780.0));
        h.run_steps(5);
        let help = h.get_by_label("Help: Issuer readiness");
        assert!(help.rect().height() >= 32.0);
        help.focus();
        h.key_press(egui::Key::Enter);
        h.run_steps(3);
        h.get_by_label("Back to the form");
        h.key_press(egui::Key::Tab);
        h.key_press(egui::Key::Tab);
        h.key_press(egui::Key::Escape);
        h.run_steps(3);
        assert!(h.get_by_label("Help: Issuer readiness").is_focused());
    });
}

/// Stores a user identity holding one private key, as the Token Creator offers
/// only identities with keys.
fn seed_token_identity(app_context: &Arc<AppContext>, byte: u8, alias: &str) -> Identifier {
    let pv = PlatformVersion::latest();
    let identity =
        Identity::create_basic_identity(Identifier::from([byte; 32]), pv).expect("basic identity");
    let id = identity.id();
    let key = dash_sdk::platform::IdentityPublicKey::default_versioned(pv)
        .expect("identity key structure");
    let private_keys = KeyStorage::from(BTreeMap::from([(
        (PrivateKeyTarget::PrivateKeyOnMainIdentity, 0),
        (
            QualifiedIdentityPublicKey::from(key),
            PrivateKeyData::Clear(dash_evo_tool::test_support::keys::labelled_secret(
                "token_creator_identity",
                u64::from(byte),
            )),
        ),
    )]));
    let qi = QualifiedIdentity {
        identity,
        associated_voter_identity: None,
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: IdentityType::User,
        alias: Some(alias.to_string()),
        private_keys,
        dpns_names: vec![dash_evo_tool::model::qualified_identity::DPNSNameInfo {
            name: alias.to_string(),
            acquired_at: 0,
        }],
        associated_wallets: BTreeMap::new(),
        secret_access: None,
        wallet_index: None,
        top_ups: BTreeMap::new(),
        status: IdentityStatus::PendingCreation,
        network: app_context.network(),
    };
    app_context
        .insert_local_qualified_identity(&qi, &None)
        .expect("seed token identity");
    id
}

/// W4 B4: `TokensScreen` in `TokenCreator` subscreen must seed `selected_identity`
/// from the app-scoped selection, not always the first loaded identity.
#[test]
fn token_creator_defaults_to_app_scoped_identity() {
    use egui::accesskit::Role;

    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();

        let root = RootScreenType::RootScreenTokenCreator;
        let mut h = mount_app(root);
        let ctx = h.state().current_app_context().clone();

        let first = seed_token_identity(&ctx, 0xA1, "Token Alpha");
        let second = seed_token_identity(&ctx, 0xB2, "Token Beta");

        ctx.set_selected_identity(Some(second));

        let screen = TokensScreen::new(&ctx, TokensSubscreen::TokenCreator);

        assert_eq!(
            screen.selected_identity.as_ref().map(|qi| qi.identity.id()),
            Some(second),
            "TokensScreen (TokenCreator) must default to the app-scoped selected identity"
        );

        h.state_mut()
            .main_screens
            .insert(root, Screen::TokensScreen(Box::new(screen)));
        h.set_size(egui::vec2(1260.0, 900.0));
        h.run_steps(5);
        h.get_by_label("7  Review").scroll_to_me();
        h.run_steps(5);
        h.get_by_label("7  Review").click();
        h.run_steps(5);
        let identity_label = |id| {
            let identity = ctx.get_local_qualified_identity(&id).unwrap().unwrap();
            ctx.identity_display_label(&identity)
        };
        let issuer = h.get_by_role_and_label(Role::ComboBox, "Identity:");
        assert_eq!(
            issuer.value().as_deref(),
            Some(identity_label(second).as_str())
        );
        issuer.click();
        h.run_steps(3);
        h.get_by_label(&identity_label(first)).click();
        h.run_steps(3);
        assert_eq!(
            h.get_by_role_and_label(Role::ComboBox, "Identity:")
                .value()
                .as_deref(),
            Some(identity_label(first).as_str())
        );
        assert_eq!(ctx.selected_identity_id(), Some(first));
    });
}

/// A user identity with one CRITICAL authentication key — enough for the token
/// action scaffold to render its form instead of the "no keys" notice.
fn identity_with_critical_key(app_context: &Arc<AppContext>) -> QualifiedIdentity {
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
    use dash_sdk::dpp::identity::{KeyType, Purpose, SecurityLevel};
    use dash_sdk::platform::IdentityPublicKey;

    let mut identity =
        Identity::create_basic_identity(Identifier::from([0xC3; 32]), PlatformVersion::latest())
            .expect("basic identity");
    let mut key = IdentityPublicKey::default_versioned(PlatformVersion::latest())
        .expect("identity key structure");
    key.set_id(0);
    key.set_purpose(Purpose::AUTHENTICATION);
    key.set_security_level(SecurityLevel::CRITICAL);
    key.set_key_type(KeyType::ECDSA_HASH160);
    key.set_data(vec![1; 20].into());
    identity.add_public_key(key.clone());
    // Placeholder key material: nothing here signs, but screens such as the
    // Token Creator only offer identities that hold a private key.
    let private_keys = KeyStorage::from(BTreeMap::from([(
        (PrivateKeyTarget::PrivateKeyOnMainIdentity, 0),
        (
            QualifiedIdentityPublicKey::from(key),
            PrivateKeyData::Clear(rand::random()),
        ),
    )]));
    QualifiedIdentity {
        identity,
        associated_voter_identity: None,
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: IdentityType::User,
        alias: Some("token-action-layout".to_string()),
        private_keys,
        dpns_names: vec![],
        associated_wallets: BTreeMap::new(),
        secret_access: None,
        wallet_index: None,
        top_ups: BTreeMap::new(),
        status: IdentityStatus::Active,
        network: app_context.network(),
    }
}

/// Token info for a placeholder token; the layout under test does not depend
/// on which contract carries it.
fn layout_token_info(app_context: &Arc<AppContext>) -> IdentityTokenInfo {
    use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationV0;
    use dash_sdk::dpp::system_data_contracts::{SystemDataContract, load_system_data_contract};

    let contract = load_system_data_contract(SystemDataContract::DPNS, PlatformVersion::latest())
        .expect("dpns contract");
    IdentityTokenInfo {
        token_id: Identifier::from([0xD4; 32]),
        token_alias: "layout-token".to_string(),
        identity: identity_with_critical_key(app_context),
        data_contract: QualifiedContract {
            contract,
            alias: None,
        },
        token_config: TokenConfigurationV0::default_most_restrictive().into(),
        token_position: 0,
    }
}

/// Registers a fresh wallet, links `identity` to it at index 0 and waits until
/// the wallet backend has loaded the wallet, so token actions are available
/// for the identity.
fn hold_in_a_loaded_wallet(app_context: &Arc<AppContext>, identity: &QualifiedIdentity) {
    use dash_evo_tool::model::wallet::Wallet;
    use dash_evo_tool::model::wallet::birth_height::WalletOrigin;
    use std::time::{Duration, Instant};
    use zeroize::Zeroize;

    let mut seed: [u8; 64] = rand::random();
    let wallet = Wallet::new_from_seed(seed, app_context.network(), Some("Tokens".into()), None)
        .expect("wallet fixture");
    let (seed_hash, _) = app_context
        .register_wallet(wallet, &seed, WalletOrigin::Imported)
        .expect("register wallet fixture");
    seed.zeroize();
    app_context
        .insert_local_qualified_identity(identity, &Some((seed_hash, 0)))
        .expect("link the identity to the wallet");

    // Upstream registration runs in the background and is slow offline.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !app_context
        .token_action_availability(&identity.identity.id())
        .expect("availability")
        .is_available()
    {
        assert!(
            Instant::now() < deadline,
            "the wallet holding the identity did not load"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Mint, burn, freeze, unfreeze, destroy-frozen-funds, pause and resume share
/// one screen scaffold. Its "Advanced Options" checkbox must sit on the page
/// heading's row and the first form step must follow right below — not be
/// pushed to the bottom of the window by a checkbox centred in the remaining
/// height.
#[test]
fn token_action_forms_start_right_under_the_heading() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenMyTokenBalances);
        let app_context = harness.state().current_app_context().clone();
        // Developer role renders the form for any identity with public keys,
        // so no private key material is needed.
        app_context.set_user_role(UserRole::Developer);
        let info = layout_token_info(&app_context);
        // Token actions go through the wallet holding the identity; without
        // one, the scaffold shows why instead of the form under test.
        hold_in_a_loaded_wallet(&app_context, &info.identity);

        let screens = [
            ("Mint Tokens", ScreenType::MintTokensScreen(info.clone())),
            ("Burn Tokens", ScreenType::BurnTokensScreen(info.clone())),
            (
                "Freeze Identity’s Tokens",
                ScreenType::FreezeTokensScreen(info.clone()),
            ),
            (
                "Unfreeze Identity’s Tokens",
                ScreenType::UnfreezeTokensScreen(info.clone()),
            ),
            (
                "Destroy Frozen Funds",
                ScreenType::DestroyFrozenFundsScreen(info.clone()),
            ),
            (
                "Pause Token Contract",
                ScreenType::PauseTokensScreen(info.clone()),
            ),
            (
                "Resume Token Contract",
                ScreenType::ResumeTokensScreen(info.clone()),
            ),
        ];

        for (heading, screen_type) in screens {
            let screen = screen_type.create_screen(&app_context);
            {
                let state = harness.state_mut();
                state.screen_stack.clear();
                state.screen_stack.push(screen);
            }
            harness.run_steps(5);

            let heading_rect = harness.get_by_label(heading).rect();
            let checkbox_rect = harness.get_by_label("Advanced Options").rect();
            let first_step_rect = harness.get_by_label_contains("1. ").rect();

            assert!(
                checkbox_rect.center().y >= heading_rect.top()
                    && checkbox_rect.center().y <= heading_rect.bottom(),
                "{heading}: the Advanced Options checkbox must sit on the heading row \
                 (heading {heading_rect:?}, checkbox {checkbox_rect:?})"
            );
            let gap = first_step_rect.top() - heading_rect.bottom();
            assert!(
                (0.0..=40.0).contains(&gap),
                "{heading}: the first form step must start right under the heading, \
                 found a {gap}px gap (heading {heading_rect:?}, step {first_step_rect:?})"
            );
        }
    });
}

/// The "My Tokens" top bar offers "Create Token", which opens the Token Creator.
#[test]
fn my_tokens_create_token_button_opens_token_creator() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();

        let mut harness = mount_app(RootScreenType::RootScreenMyTokenBalances);

        harness.get_by_label("Create Token").click();
        harness.run_steps(5);

        assert_eq!(
            harness.state().selected_main_screen,
            RootScreenType::RootScreenTokenCreator,
            "Create Token must switch to the Token Creator"
        );
        assert_eq!(
            harness
                .state()
                .current_app_context()
                .get_app_settings()
                .root_screen_type,
            RootScreenType::RootScreenTokenCreator,
            "the tokens subscreen chooser must highlight Token Creator"
        );
        let Screen::TokensScreen(screen) = harness.state_mut().visible_screen_mut() else {
            panic!("the visible screen must be the tokens screen");
        };
        assert!(
            screen.tokens_subscreen == TokensSubscreen::TokenCreator,
            "the visible tokens screen must show the Token Creator"
        );
    });
}

/// Ordinary transfer policy remains editable while drafting without an identity.
#[test]
fn creator_workspace_transfer_policy_is_available_without_identity() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut h = mount_app(RootScreenType::RootScreenTokenCreator);
        h.set_size(egui::vec2(1260.0, 780.0));
        h.run_steps(3);
        h.get_by_label_contains("Continue:").click();
        h.run_steps(3);
        let option = "Allow transfers between holders";
        h.get_by_label(option).scroll_to_me();
        h.run_steps(3);
        h.get_by_label(option).click();
        h.run_steps(3);
        h.get_by_label("Ordinary transfers cannot be enabled later. Other token actions retain their own rules.");
        h.get_by_label("Transfers: not allowed · permanent choice");
        h.get_by_label_contains("Continue:").click();
        h.run_steps(3);
        h.get_by_label("Enable recurring distribution");
    });
}

/// Name the smoke token carries in every locale-less lookup.
const SMOKE_TOKEN: &str = "Smoketoken";

/// Seeds a locally owned identity, a token contract it owns (so every
/// owner-only action is authorised) and a positive balance, then returns the
/// pieces the token screens are built from.
fn seed_owned_token(
    app_context: &Arc<AppContext>,
) -> (
    QualifiedIdentity,
    dash_sdk::platform::DataContract,
    Identifier,
) {
    use dash_evo_tool::model::qualified_contract::InsertTokensToo;
    use dash_sdk::dpp::data_contract::accessors::v1::DataContractV1Getters;
    use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::{
        TokenConfigurationPreset, TokenConfigurationPresetFeatures,
    };
    use dash_sdk::dpp::data_contract::associated_token::token_configuration_convention::TokenConfigurationConvention;
    use dash_sdk::dpp::data_contract::associated_token::token_configuration_convention::v0::TokenConfigurationConventionV0;
    use dash_sdk::dpp::data_contract::associated_token::token_configuration_localization::{
        TokenConfigurationLocalization, v0::TokenConfigurationLocalizationV0,
    };
    use dash_sdk::dpp::data_contract::change_control_rules::authorized_action_takers::AuthorizedActionTakers;
    use dash_sdk::dpp::data_contract::config::DataContractConfig;
    use dash_sdk::dpp::data_contract::v1::DataContractV1;

    // Token actions go through the wallet holding the identity, so the
    // identity is held in a loaded wallet for the action screens to open.
    let identity = identity_with_critical_key(app_context);
    hold_in_a_loaded_wallet(app_context, &identity);

    let token_config = TokenConfigurationPreset {
        features: TokenConfigurationPresetFeatures::WithExtremeActions,
        action_taker: AuthorizedActionTakers::ContractOwner,
    }
    .token_configuration_v0(
        TokenConfigurationConvention::V0(TokenConfigurationConventionV0 {
            localizations: BTreeMap::from([(
                "en".to_string(),
                TokenConfigurationLocalization::V0(TokenConfigurationLocalizationV0 {
                    should_capitalize: true,
                    singular_form: SMOKE_TOKEN.to_string(),
                    plural_form: format!("{SMOKE_TOKEN}s"),
                }),
            )]),
            decimals: 8,
        }),
        100_000,
        None,
        true,
        true,
    );
    let pv = PlatformVersion::latest();
    let contract = dash_sdk::platform::DataContract::V1(DataContractV1 {
        id: Identifier::from([0xE5; 32]),
        version: 1,
        owner_id: identity.identity.id(),
        document_types: BTreeMap::new(),
        config: DataContractConfig::default_for_version(pv).expect("config"),
        schema_defs: None,
        groups: BTreeMap::new(),
        tokens: BTreeMap::from([(0, token_config.into())]),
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
        .insert_contract_if_not_exists(
            &contract,
            Some("smoke-contract"),
            InsertTokensToo::AllTokensShouldBeAdded,
        )
        .expect("seed contract");
    let token_id = contract.token_id(0).expect("token id");
    app_context
        .insert_token_identity_balance(&token_id, &identity.identity.id(), 1_000_000_000)
        .expect("seed balance");
    (identity, contract, token_id)
}

/// The token screens' fixtures, built once per test on a mounted app.
struct TokenFixture {
    harness: Harness<'static, dash_evo_tool::app::AppState>,
    app_context: Arc<AppContext>,
    info: IdentityTokenInfo,
    balance: IdentityTokenBalance,
}

/// Mounts the app at the user's window size (Developer role, so every action
/// is offered) with an owned, fully permissive token seeded.
fn token_fixture() -> TokenFixture {
    use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
    use dash_sdk::dpp::data_contract::accessors::v1::DataContractV1Getters;

    let mut harness = mount_app(RootScreenType::RootScreenMyTokenBalances);
    harness.set_size(egui::vec2(1050.0, 700.0));
    let app_context = harness.state().current_app_context().clone();
    app_context.set_user_role(UserRole::Developer);
    let (identity, contract, token_id) = seed_owned_token(&app_context);
    let token_config = contract.tokens()[&0].clone();
    let info = IdentityTokenInfo {
        token_id,
        token_alias: SMOKE_TOKEN.to_string(),
        identity: identity.clone(),
        data_contract: QualifiedContract {
            contract: contract.clone(),
            alias: Some("smoke-contract".into()),
        },
        token_config: token_config.clone(),
        token_position: 0,
    };
    let balance = IdentityTokenBalance {
        token_id,
        token_alias: SMOKE_TOKEN.to_string(),
        token_config,
        identity_id: identity.identity.id(),
        balance: 1_000_000_000,
        estimated_unclaimed_rewards: None,
        data_contract_id: contract.id(),
        token_position: 0,
    };
    harness
        .state_mut()
        .active_root_screen_mut()
        .refresh_on_arrival();
    harness.run_steps(5);
    TokenFixture {
        harness,
        app_context,
        info,
        balance,
    }
}

impl TokenFixture {
    /// Shows `screen_type` as the only pushed screen.
    fn open(&mut self, screen_type: ScreenType) {
        let screen = screen_type.create_screen(&self.app_context);
        self.show(screen);
    }

    /// Shows `screen` as the only pushed screen.
    fn show(&mut self, screen: Screen) {
        let state = self.harness.state_mut();
        state.screen_stack.clear();
        state.screen_stack.push(screen);
        self.harness.run_steps(5);
    }

    /// Clicks the screen's primary button (the last button carrying `label`,
    /// so a breadcrumb with the same text is skipped), scrolled into view first
    /// as a user would in a form taller than the window.
    fn click_button(&mut self, label: &str) {
        self.primary_button(label).scroll_to_me();
        self.harness.run_steps(3);
        self.primary_button(label).click();
        self.harness.run_steps(5);
    }

    fn primary_button<'a>(&'a self, label: &'a str) -> egui_kittest::Node<'a> {
        self.harness
            .query_all_by_role_and_label(egui::accesskit::Role::Button, label)
            .last()
            .unwrap_or_else(|| panic!("no {label:?} button"))
    }

    /// Clicks the top panel's breadcrumb `label` (the left navigation repeats
    /// some of these names lower down).
    fn click_breadcrumb(&mut self, label: &str) {
        self.harness
            .query_all_by_role_and_label(egui::accesskit::Role::Button, label)
            .find(|node| node.rect().top() < 60.0)
            .unwrap_or_else(|| panic!("no {label:?} breadcrumb"))
            .click();
        self.harness.run_steps(5);
    }

    /// Types `text` into the `index`-th text field of the central panel,
    /// counted from the top.
    fn fill_text_input(&mut self, index: usize, text: &str) {
        let field = |harness: &Harness<'static, dash_evo_tool::app::AppState>| {
            let mut fields: Vec<_> = harness
                .query_all_by_role(egui::accesskit::Role::TextInput)
                .filter(|node| node.rect().left() >= 360.0)
                .map(|node| node.rect())
                .collect();
            fields.sort_by(|a, b| a.top().total_cmp(&b.top()));
            fields[index]
        };
        let rect = field(&self.harness);
        self.harness
            .query_all_by_role(egui::accesskit::Role::TextInput)
            .find(|node| node.rect() == rect)
            .expect("text field")
            .focus();
        self.harness.run_steps(2);
        self.harness
            .query_all_by_role(egui::accesskit::Role::TextInput)
            .find(|node| node.rect() == rect)
            .expect("text field")
            .type_text(text);
        self.harness.run_steps(5);
    }

    /// Replaces the text of the field named `label` and checks that it took.
    fn set_named_input(&mut self, label: &str, text: &str) {
        let field = |harness: &Harness<'static, dash_evo_tool::app::AppState>| {
            harness
                .query_all_by_role_and_label(egui::accesskit::Role::TextInput, label)
                .next()
                .unwrap_or_else(|| panic!("no {label:?} field"))
                .accesskit_node()
                .value()
        };
        self.harness
            .query_all_by_role_and_label(egui::accesskit::Role::TextInput, label)
            .next()
            .unwrap_or_else(|| panic!("no {label:?} field"))
            .set_text_value_accesskit(text);
        self.harness.run_steps(3);
        assert_eq!(field(&self.harness).as_deref(), Some(text), "{label:?}");
    }

    /// The recipient, raw amount and dispatch context of each captured
    /// token send.
    fn captured_sends(
        &self,
    ) -> Vec<(
        Identifier,
        u64,
        dash_evo_tool::backend_task::BackendTaskContext,
    )> {
        use dash_evo_tool::backend_task::BackendTask;
        use dash_evo_tool::backend_task::tokens::TokenTask;
        self.harness
            .state()
            .test_captured_dispatches()
            .iter()
            .filter_map(|(task, context)| match task {
                BackendTask::TokenTask(task) => match task.as_ref() {
                    TokenTask::TransferTokens {
                        recipient_id,
                        amount,
                        ..
                    } => Some((*recipient_id, *amount, context.clone())),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    fn confirmation_open(&self) -> bool {
        self.harness
            .query_all_by_role(egui::accesskit::Role::Window)
            .any(|window| {
                window
                    .accesskit_node()
                    .label()
                    .is_some_and(|label| label.starts_with("Confirm"))
            })
    }
}

/// Fails when the central panel shows a blank band (content pushed down, as
/// in the Mint bug) or when two controls overlap. `navigation_button` names a
/// button of the navigation panel next to the content.
fn assert_intact_layout(
    harness: &Harness<'static, dash_evo_tool::app::AppState>,
    screen: &str,
    navigation_button: &str,
) {
    use egui::accesskit::Role;
    const MAX_GAP: f32 = 120.0;
    // egui keys a panel's state by its parent's scope id, which the test cannot
    // name, so the panel is the one holding the navigation button.
    let button = harness
        .query_all_by_role_and_label(Role::Button, navigation_button)
        .next()
        .unwrap_or_else(|| panic!("{screen}: no {navigation_button:?} navigation button"))
        .rect();
    let panels: Vec<f32> = harness.ctx.data(|data| {
        data.iter_temp_by_type::<egui::containers::panel::PanelState>()
            .filter(|panel| panel.outer_rect.contains_rect(button))
            .map(|panel| panel.outer_rect.right())
            .collect()
    });
    let [content_left] = panels[..] else {
        panic!("{screen}: expected one navigation panel: {panels:?}");
    };
    let height = harness.ctx.content_rect().height();
    let mut nodes: Vec<(egui::Rect, Role, egui::Rect)> = harness
        .query_all_by_label_contains("")
        .filter(|node| {
            // The creator's seven-step row deliberately scrolls horizontally. Its selected
            // step is checked separately after resize; editor controls must still fit.
            screen != "Token Creator"
                || !dash_evo_tool::model::token_creator::Section::ALL
                    .into_iter()
                    .enumerate()
                    .any(|(index, section)| {
                        node.accesskit_node().label().as_deref()
                            == Some(format!("{}  {}", index + 1, section.label()).as_str())
                    })
        })
        .map(|node| {
            // SAFETY: the value is an egui `Id` that egui itself gave to AccessKit.
            let id =
                unsafe { egui::Id::from_high_entropy_bits(node.accesskit_node().locate().0.0) };
            // The part left after clipping, which a scroll area limits to its view.
            let visible = harness
                .ctx
                .read_response(id)
                .map_or(node.rect(), |response| response.interact_rect);
            (node.rect(), node.accesskit_node().role(), visible)
        })
        .filter(|(rect, _, _)| {
            rect.left() >= content_left && rect.top() >= 100.0 && rect.bottom() <= height
        })
        .collect();
    assert!(!nodes.is_empty(), "{screen}: the central panel is empty");
    nodes.sort_by(|a, b| a.0.top().total_cmp(&b.0.top()));
    let mut bottom = nodes[0].0.bottom();
    for (rect, _, _) in &nodes[1..] {
        let gap = rect.top() - bottom;
        assert!(
            gap <= MAX_GAP,
            "{screen}: {gap}px blank band above the control at {rect:?}"
        );
        bottom = bottom.max(rect.bottom());
    }
    let controls: Vec<(egui::Rect, egui::Rect)> = nodes
        .iter()
        .filter(|(_, role, _)| {
            matches!(
                role,
                Role::Button | Role::CheckBox | Role::RadioButton | Role::ComboBox
            )
        })
        .map(|(rect, _, visible)| (*rect, *visible))
        .collect();
    // The central panel's island ends 30px before the window edge (panel
    // margin plus the island's inner margin); anything further right is clipped.
    let visible_right = harness.ctx.content_rect().width() - 30.0;
    for (control, _) in &controls {
        assert!(
            control.right() <= visible_right + 0.5,
            "{screen}: a control at {control:?} is cut off past x={visible_right}"
        );
    }
    // Compare what is visible: a scroll area clips the controls scrolled out of view.
    for (i, (_, a)) in controls.iter().enumerate() {
        for (_, b) in &controls[i + 1..] {
            let overlap = a.intersect(*b);
            assert!(
                overlap.width() <= 2.0 || overlap.height() <= 2.0,
                "{screen}: controls overlap ({a:?} and {b:?})"
            );
        }
    }
}

/// Every token screen opens without panicking at the user's window size,
/// keeps its form together from the top, and its first breadcrumb leads back.
#[test]
fn token_screens_open_with_an_intact_layout_and_lead_back() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut f = token_fixture();
        let info = f.info.clone();
        let balance = f.balance.clone();

        // (name, screen, first breadcrumb, last navigation panel)
        let pushed = [
            (
                "Import Token",
                ScreenType::AddTokenById,
                "Tokens",
                "My Tokens",
            ),
            (
                "Transfer",
                ScreenType::TransferTokensScreen(balance),
                "Tokens",
                "My Tokens",
            ),
            (
                "Mint",
                ScreenType::MintTokensScreen(info.clone()),
                "Tokens",
                "My Tokens",
            ),
            (
                "Burn",
                ScreenType::BurnTokensScreen(info.clone()),
                "Tokens",
                "My Tokens",
            ),
            (
                "Freeze",
                ScreenType::FreezeTokensScreen(info.clone()),
                "Tokens",
                "My Tokens",
            ),
            (
                "Unfreeze",
                ScreenType::UnfreezeTokensScreen(info.clone()),
                "Tokens",
                "My Tokens",
            ),
            (
                "Destroy",
                ScreenType::DestroyFrozenFundsScreen(info.clone()),
                "Tokens",
                "My Tokens",
            ),
            (
                "Pause",
                ScreenType::PauseTokensScreen(info.clone()),
                "Tokens",
                "My Tokens",
            ),
            (
                "Resume",
                ScreenType::ResumeTokensScreen(info.clone()),
                "Tokens",
                "My Tokens",
            ),
            (
                "Update config",
                ScreenType::UpdateTokenConfigScreen(info.clone()),
                "Tokens",
                "My Tokens",
            ),
            (
                "Purchase",
                ScreenType::PurchaseTokenScreen(info.clone()),
                "Tokens",
                "My Tokens",
            ),
            (
                "Set price",
                ScreenType::SetTokenPriceScreen(info.clone()),
                "Tokens",
                "My Tokens",
            ),
            (
                "Group actions",
                ScreenType::GroupActions,
                "Contracts",
                "Wallets",
            ),
        ];
        for (name, screen_type, back, navigation_panel) in pushed {
            f.open(screen_type);
            assert_intact_layout(&f.harness, name, navigation_panel);
            if name == "Transfer" {
                use dash_evo_tool::ui::tokens::transfer_tokens_screen::SEND_LABEL;
                let transfer = |h: &Harness<'static, dash_evo_tool::app::AppState>| {
                    h.query_all_by_role_and_label(egui::accesskit::Role::Button, SEND_LABEL)
                        .last()
                        .expect("Send form action")
                        .rect()
                };
                f.harness
                    .query_all_by_role_and_label(egui::accesskit::Role::Button, SEND_LABEL)
                    .last()
                    .expect("Send form action")
                    .scroll_to_me();
                f.harness.run_steps(5);
                let visible = f.harness.ctx.content_rect().shrink(30.0);
                assert!(
                    visible.contains_rect(transfer(&f.harness)),
                    "the Send action must be reachable inside the form: {:?}",
                    transfer(&f.harness)
                );
            }
            f.click_breadcrumb(back);
            assert!(
                f.harness.state().screen_stack.is_empty(),
                "{name}: the {back:?} breadcrumb must lead back to the root screen"
            );
        }

        // Claim screens have no `ScreenType` factory; My Tokens builds them.
        let basic = IdentityTokenBasicInfo {
            token_id: info.token_id,
            token_alias: info.token_alias.clone(),
            identity_id: info.identity.identity.id(),
            contract_id: f.balance.data_contract_id,
            token_position: 0,
        };
        let claim_screens = [
            (
                "Claim",
                Screen::ClaimTokensScreen(ClaimTokensScreen::new(
                    basic.clone(),
                    info.data_contract.clone(),
                    info.token_config.clone(),
                    &f.app_context,
                )),
            ),
            (
                "View claims",
                Screen::ViewTokenClaimsScreen(ViewTokenClaimsScreen::new(basic, &f.app_context)),
            ),
        ];
        for (name, screen) in claim_screens {
            f.show(screen);
            assert_intact_layout(&f.harness, name, "My Tokens");
            f.click_breadcrumb("Tokens");
            assert!(
                f.harness.state().screen_stack.is_empty(),
                "{name}: the Tokens breadcrumb must lead back to the root screen"
            );
        }

        // Root views: My Tokens (with the token), its details, the More Info
        // popup, Search and the Token Creator.
        f.harness.state_mut().screen_stack.clear();
        f.harness.run_steps(5);
        assert_intact_layout(&f.harness, "My Tokens", "My Tokens");
        // Known limitation: in Power and Developer modes the details row adds a
        // rewards column and stays wider than a 1050px window (it scrolls
        // sideways), so the fit is checked in the default mode.
        f.app_context.set_user_role(UserRole::Everyday);
        f.harness
            .state_mut()
            .active_root_screen_mut()
            .refresh_on_arrival();
        f.harness.run_steps(5);
        f.harness.get_by_label(SMOKE_TOKEN).click();
        f.harness.run_steps(5);
        assert_intact_layout(&f.harness, "Token details", "My Tokens");
        f.harness.get_by_label("...").click();
        f.harness.run_steps(3);
        f.harness.get_by_label("Remove from DET");
        f.harness.key_press(egui::Key::Escape);
        f.harness.run_steps(3);
        f.app_context.set_user_role(UserRole::Developer);
        f.click_breadcrumb("Tokens");
        f.harness.get_by_label("More Info").click();
        f.harness.run_steps(5);
        f.harness.get_by_label("Close").click();
        f.harness.run_steps(5);
        f.harness.get_by_label(SMOKE_TOKEN);

        // A banner, such as a late error from an earlier screen's request,
        // shortens the panel: the editors must scroll, not overlap.
        dash_evo_tool::ui::components::MessageBanner::set_global(
            f.app_context.egui_ctx(),
            "Could not load token pricing. Check your connection and try again.",
            dash_evo_tool::ui::MessageType::Error,
        );
        for (name, root) in [
            ("Search Tokens", RootScreenType::RootScreenTokenSearch),
            ("Token Creator", RootScreenType::RootScreenTokenCreator),
        ] {
            f.harness.get_by_label(name).click();
            f.harness.run_steps(5);
            assert_eq!(f.harness.state().selected_main_screen, root, "{name}");
            assert_intact_layout(&f.harness, name, "My Tokens");
        }
        assert!(
            f.harness.query_by_label("No Identities Loaded").is_none(),
            "the Token Creator must offer the seeded identity, so its form renders"
        );
    });
}

/// The single-shot token actions only ask for confirmation once their inputs
/// are valid: an empty amount or identity must not open a "mint 0 tokens to ?"
/// dialog.
#[test]
fn token_action_buttons_wait_for_valid_input() {
    use dash_sdk::dpp::platform_value::string_encoding::Encoding;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut f = token_fixture();
        let info = f.info.clone();
        let other = Identifier::from([0x99; 32]).to_string(Encoding::Base58);

        // (screen, primary button, values for its text fields from the top)
        let cases: [(ScreenType, &str, Vec<&str>); 5] = [
            (
                ScreenType::MintTokensScreen(info.clone()),
                "Mint",
                vec!["5", other.as_str()],
            ),
            (
                ScreenType::BurnTokensScreen(info.clone()),
                "Burn",
                vec!["5"],
            ),
            (
                ScreenType::FreezeTokensScreen(info.clone()),
                "Freeze",
                vec![other.as_str()],
            ),
            (
                ScreenType::UnfreezeTokensScreen(info.clone()),
                "Unfreeze",
                vec![other.as_str()],
            ),
            (
                ScreenType::DestroyFrozenFundsScreen(info.clone()),
                "Destroy",
                vec![other.as_str()],
            ),
        ];
        for (screen_type, button, values) in cases {
            f.open(screen_type);
            f.click_button(button);
            assert!(
                !f.confirmation_open(),
                "{button}: an empty form must not ask for confirmation"
            );
            for (index, value) in values.into_iter().enumerate() {
                f.fill_text_input(index, value);
            }
            f.click_button(button);
            assert!(
                f.confirmation_open(),
                "{button}: a filled form must ask for confirmation"
            );
            f.click_button("Cancel");
            assert!(!f.confirmation_open(), "{button}: Cancel closes the dialog");
        }
    });
}

/// Co-signing a group mint approves the proposal as it stands: the proposed
/// recipient is shown but cannot be changed, even when the token lets a new
/// mint choose its recipient.
#[test]
fn group_mint_co_signer_cannot_change_the_proposed_recipient() {
    use dash_evo_tool::model::amount::Amount;
    use dash_evo_tool::ui::tokens::mint_tokens_screen::MintTokensScreen;
    use dash_sdk::dpp::platform_value::string_encoding::Encoding;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut f = token_fixture();
        let proposed = Identifier::from([0x99; 32]).to_string(Encoding::Base58);

        let mut screen = MintTokensScreen::new(f.info.clone(), &f.app_context);
        screen.common.group_action_id = Some(Identifier::from([0x42; 32]));
        screen.action.recipient_identity_id = proposed.clone();
        screen.action.amount = Some(Amount::from_token(&f.info, 5));
        f.show(Screen::MintTokensScreen(screen));

        f.harness.get_by_label(&format!("Recipient: {proposed}"));
        assert!(
            f.harness.query_by_label("Recipient:").is_none(),
            "a co-signer must not get a recipient selector"
        );
        // The app's panels hold no text fields, so any field would be the
        // form's own.
        assert!(
            f.harness
                .query_by_role(egui::accesskit::Role::TextInput)
                .is_none(),
            "a co-signer has nothing to type in"
        );
    });
}

/// A token that forbids choosing the recipient always mints to its
/// configured destination, so no role gets an editable recipient: whatever a
/// Power user typed there would be ignored.
#[test]
fn power_user_gets_no_recipient_field_when_the_token_forbids_choosing() {
    use dash_evo_tool::ui::tokens::mint_tokens_screen::MintTokensScreen;
    use dash_sdk::dpp::data_contract::associated_token::token_configuration::accessors::v0::TokenConfigurationV0Getters;
    use dash_sdk::dpp::data_contract::associated_token::token_distribution_rules::accessors::v0::TokenDistributionRulesV0Setters;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut f = token_fixture();
        f.app_context.set_user_role(UserRole::Power);
        let screen = MintTokensScreen::new(f.info.clone(), &f.app_context);
        f.show(Screen::MintTokensScreen(screen));
        f.harness.get_by_label("Recipient:");

        // The mint follows the contract it is signed with; keep the token
        // registry's copy in step with it.
        let destination = Identifier::from(rand::random::<[u8; 32]>());
        let dash_sdk::platform::DataContract::V1(contract) = &mut f.info.data_contract.contract
        else {
            panic!("a version 1 contract");
        };
        let signed = contract
            .tokens
            .get_mut(&0)
            .expect("the token's configuration");
        for config in [signed, &mut f.info.token_config] {
            let rules = config.distribution_rules_mut();
            rules.set_minting_allow_choosing_destination(false);
            rules.set_new_tokens_destination_identity(Some(destination));
        }

        for role in [UserRole::Power, UserRole::Developer] {
            f.app_context.set_user_role(role);
            let screen = MintTokensScreen::new(f.info.clone(), &f.app_context);
            f.show(Screen::MintTokensScreen(screen));
            assert!(
                f.harness.query_by_label("Recipient:").is_none(),
                "{role:?} must not get a recipient selector"
            );
        }
    });
}

/// A typo in Update Config's Max Supply field must not be sent as "no
/// limit": the field keeps the text, explains the problem and holds back the
/// Update Config button until the value parses.
#[test]
fn update_config_holds_back_a_max_supply_that_does_not_parse() {
    use egui::accesskit::Role;
    const FIELD: &str = "New maximum supply, in the token's smallest units:";
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut f = token_fixture();
        f.open(ScreenType::UpdateTokenConfigScreen(f.info.clone()));
        f.harness.get_by_value("No Change").click();
        f.harness.run_steps(5);
        f.harness.get_by_label("Max Supply").scroll_to_me();
        f.harness.run_steps(5);
        let option = f.harness.get_by_label("Max Supply");
        assert!(
            f.harness.ctx.content_rect().contains_rect(option.rect()),
            "Max Supply must be visible before it is selected: {:?}",
            option.rect()
        );
        option.click();
        f.harness.run_steps(5);

        let type_into_field = |f: &mut TokenFixture, text: &str| {
            f.harness
                .get_by_role_and_label(Role::TextInput, FIELD)
                .focus();
            f.harness.run_steps(2);
            f.harness
                .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
            f.harness
                .get_by_role_and_label(Role::TextInput, FIELD)
                .type_text(text);
            f.harness.run_steps(5);
        };
        let update_button = |f: &TokenFixture| {
            f.harness
                .query_all_by_role_and_label(Role::Button, "Update Config")
                .any(|node| node.rect().top() > 60.0) // not the breadcrumb
        };

        type_into_field(&mut f, "12a");
        assert_eq!(
            f.harness
                .get_by_role_and_label(Role::TextInput, FIELD)
                .accesskit_node()
                .value()
                .as_deref(),
            Some("12a"),
            "the typo stays in the field"
        );
        f.harness.get_by_label(
            "Enter the maximum supply as a whole number, or leave it empty for no limit.",
        );
        assert!(
            !update_button(&f),
            "a typo must not be sent as \"no limit\""
        );

        type_into_field(&mut f, "1000");
        assert!(update_button(&f), "a whole number can be sent");
    });
}

/// Each token form shows one page heading, with Advanced Options on its row,
/// and numbers its steps from 1. Breadcrumbs use plain words.
#[test]
fn token_forms_show_one_heading_and_number_steps_from_one() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut f = token_fixture();
        let info = f.info.clone();
        let transfer_heading = format!("Send {SMOKE_TOKEN}");

        // (screen, page heading, a heading that must no longer repeat it)
        let cases = [
            (
                ScreenType::TransferTokensScreen(f.balance.clone()),
                transfer_heading.as_str(),
                "Send tokens",
            ),
            (
                ScreenType::PurchaseTokenScreen(info.clone()),
                "Purchase Tokens",
                "Purchase Tokens",
            ),
            (
                ScreenType::SetTokenPriceScreen(info.clone()),
                "Set Token Pricing Schedule",
                "Set Token Price",
            ),
            (
                ScreenType::UpdateTokenConfigScreen(info.clone()),
                "Update Token Configuration",
                "Update Token Config",
            ),
        ];
        for (screen_type, heading, repeated) in cases {
            f.open(screen_type);
            assert_eq!(
                f.harness
                    .query_all_by_label(repeated)
                    .filter(|node| node.rect().top() > 60.0) // below the breadcrumbs
                    .count(),
                usize::from(repeated == heading),
                "{heading}: the page heading must not be repeated"
            );
            let heading_rect = f.harness.get_by_label(heading).rect();
            let checkbox = f.harness.get_by_label("Advanced Options").rect();
            assert!(
                heading_rect.y_range().contains(checkbox.center().y),
                "{heading}: Advanced Options must sit on the heading's row"
            );
        }

        f.open(ScreenType::SetTokenPriceScreen(info.clone()));
        f.harness
            .query_all_by_role_and_label(egui::accesskit::Role::Button, "Set Price")
            .find(|node| node.rect().top() < 60.0)
            .expect("the breadcrumb reads \"Set Price\"");

        f.open(ScreenType::UpdateTokenConfigScreen(info));
        f.harness.get_by_label("1. Select the item to update");
        f.harness.get_by_label("2. Public note (optional)");
    });
}

/// Draft inputs survive both navigation routes without needing signing readiness.
#[test]
fn token_creator_form_survives_left_panel_and_tab_navigation() {
    use egui::accesskit::Role;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut h = mount_app(RootScreenType::RootScreenTokenCreator);
        h.set_size(egui::vec2(1260.0, 780.0));
        h.run_steps(3);
        for (label, value) in [("Token name", "KeptCoin"), ("Plural name", "KeptCoins")] {
            h.get_by_role_and_label(Role::TextInput, label).focus();
            h.event(egui::Event::Text(value.into()));
            h.run_steps(2);
        }
        h.get_by_role_and_label(Role::Button, "Identities").click();
        h.run_steps(3);
        // The hub also has a Tokens tab. Use the left navigation button.
        h.get_all_by_role_and_label(Role::Button, "Tokens")
            .min_by(|a, b| a.rect().center().x.total_cmp(&b.rect().center().x))
            .expect("left navigation Tokens button")
            .click();
        h.run_steps(3);
        h.get_by_role_and_label(Role::Button, "Token Creator")
            .click();
        h.run_steps(3);
        assert_eq!(
            h.get_by_role_and_label(Role::TextInput, "Token name")
                .accesskit_node()
                .value()
                .as_deref(),
            Some("KeptCoin")
        );
        h.get_by_role_and_label(Role::Button, "My Tokens").click();
        h.run_steps(3);
        h.get_by_role_and_label(Role::Button, "Token Creator")
            .click();
        h.run_steps(3);
        assert_eq!(
            h.get_by_role_and_label(Role::TextInput, "Token name")
                .accesskit_node()
                .value()
                .as_deref(),
            Some("KeptCoin")
        );
        assert_eq!(
            h.get_by_role_and_label(Role::TextInput, "Plural name")
                .accesskit_node()
                .value()
                .as_deref(),
            Some("KeptCoins")
        );
    });
}

#[test]
fn creator_workspace_review_keeps_drafting_separate_from_readiness() {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut h = mount_app(RootScreenType::RootScreenTokenCreator);
        h.set_size(egui::vec2(1260.0, 780.0));
        h.run_steps(3);
        for _ in 0..6 {
            h.get_by_label_contains("Continue:").click();
            h.run_steps(3);
        }
        h.get_by_label("Load identity");
        assert!(
            h.query_by_label_contains("Continue:").is_none(),
            "Review is last"
        );
        let selected = h.get_by_label("7  Review").rect();
        h.set_size(egui::vec2(1000.0, 780.0));
        h.run_steps(5);
        let narrow = h.get_by_label("7  Review").rect();
        assert!(
            narrow.left() >= 0.0 && narrow.right() <= 1000.0,
            "Selected Review must be revealed after resize: {selected:?} → {narrow:?}"
        );
        h.get_by_label("← Back").click();
        h.run_steps(3);
        h.get_by_label("Document types · JSON");
    });
}

/// The token sub-navigation shows each label on one line at the window sizes
/// users run, and keeps one width across the token screens, also after the
/// window was briefly narrower: the panel takes its width from the previous
/// frame, so labels that wrapped once kept it narrow for good.
#[test]
fn token_subnav_labels_stay_on_one_line() {
    use dash_evo_tool::ui::theme::Typography;
    use egui::accesskit::Role;

    const LABELS: [&str; 3] = ["My Tokens", "Search Tokens", "Token Creator"];

    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut harness = mount_app(RootScreenType::RootScreenTokenSearch);
        let button_padding = harness.ctx.global_style().spacing.button_padding;
        let nav_button = |harness: &Harness<'static, dash_evo_tool::app::AppState>, label: &str| {
            harness
                .query_all_by_label(label)
                .find(|node| node.accesskit_node().role() == Role::Button)
                .unwrap_or_else(|| panic!("no {label:?} navigation button"))
                .rect()
        };

        for window in [egui::vec2(1050.0, 700.0), egui::vec2(1260.0, 780.0)] {
            harness.set_size(egui::vec2(300.0, window.y));
            harness.run_steps(3);
            harness.set_size(window);
            harness.run_steps(5);

            let mut panel_widths = Vec::new();
            for (screen, root) in [
                ("Search Tokens", RootScreenType::RootScreenTokenSearch),
                ("My Tokens", RootScreenType::RootScreenMyTokenBalances),
                ("Token Creator", RootScreenType::RootScreenTokenCreator),
            ] {
                harness
                    .query_all_by_label(screen)
                    .find(|node| node.accesskit_node().role() == Role::Button)
                    .expect("navigation button")
                    .click();
                harness.run_steps(5);
                assert_eq!(harness.state().selected_main_screen, root, "{screen}");
                for label in LABELS {
                    // A wrapped label adds a line; half a line of slack absorbs
                    // rounding without letting a second line through.
                    let line_height = harness.ctx.fonts_mut(|fonts| {
                        fonts
                            .layout_no_wrap(
                                label.to_owned(),
                                egui::FontId::proportional(Typography::SCALE_SM),
                                egui::Color32::WHITE,
                            )
                            .size()
                            .y
                    });
                    let one_line = line_height * 1.5 + 2.0 * button_padding.y;
                    let button = nav_button(&harness, label);
                    assert!(
                        button.height() < one_line,
                        "{window:?} {screen}: the {label:?} button ({button:?}) wraps its \
                         label onto more than one line"
                    );
                }
                // egui keys a panel's state by its parent's scope id, which the
                // test cannot name, so the panel is the one holding a nav button.
                let my_tokens = nav_button(&harness, "My Tokens");
                let panels: Vec<f32> = harness.ctx.data(|data| {
                    data.iter_temp_by_type::<egui::containers::panel::PanelState>()
                        .filter(|panel| panel.outer_rect.contains_rect(my_tokens))
                        .map(|panel| panel.size().x)
                        .collect()
                });
                let [panel_width] = panels[..] else {
                    panic!("{screen}: expected one tokens sub-navigation panel: {panels:?}");
                };
                panel_widths.push(panel_width);
            }
            let narrowest = panel_widths.iter().copied().fold(f32::INFINITY, f32::min);
            let widest = panel_widths.iter().copied().fold(0.0, f32::max);
            assert!(
                widest - narrowest < 1.0,
                "{window:?}: the sub-navigation width changes between token screens: \
                 {panel_widths:?}"
            );
        }
    });
}

/// The send confirmation keeps Tab off the form behind it, and confirming it
/// dispatches the amount and recipient it shows, even if the form behind it
/// is edited while it is open.
#[test]
fn the_send_confirmation_dispatches_what_it_shows() {
    use dash_evo_tool::model::amount::Amount;
    use dash_evo_tool::ui::tokens::transfer_tokens_screen::{SEND_LABEL, send_question};
    use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
    use dash_sdk::dpp::platform_value::string_encoding::Encoding;
    use egui::accesskit::Role;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut f = token_fixture();
        f.harness.state_mut().test_capture_dispatches();
        let mut sender = f.info.identity.clone();
        sender.identity.set_balance(1_000_000_000);
        f.app_context
            .update_local_qualified_identity(&sender)
            .expect("fund the sender");
        let shown = Identifier::from([0x55; 32]);
        let other = Identifier::from([0x66; 32]).to_string(Encoding::Base58);
        f.open(ScreenType::TransferTokensScreen(f.balance.clone()));
        f.set_named_input("Amount:", "1");
        f.set_named_input("Identity ID", &shown.to_string(Encoding::Base58));
        f.click_button(SEND_LABEL);
        let amount = Amount::new(100_000_000, 8).with_unit_name(SMOKE_TOKEN);
        let question = send_question(&amount, &shown.to_string(Encoding::Base58));
        assert!(f.harness.query_by_label(&question).is_some());

        // The dialog has no text field, so any focused one is behind it.
        for _ in 0..60 {
            f.harness.key_press(egui::Key::Tab);
            f.harness.run_steps(1);
            assert!(
                !f.harness
                    .query_all_by_role(Role::TextInput)
                    .any(|node| node.accesskit_node().is_focused()),
                "Tab reaches a field behind the confirmation"
            );
        }
        for (label, text) in [("Amount:", "2"), ("Identity ID", other.as_str())] {
            f.harness
                .query_all_by_role_and_label(Role::TextInput, label)
                .next()
                .unwrap_or_else(|| panic!("no {label:?} field"))
                .set_text_value_accesskit(text);
            f.harness.run_steps(3);
        }
        assert!(
            f.harness.query_by_label(&question).is_some(),
            "the confirmation still shows what it was opened for"
        );
        f.click_button(SEND_LABEL);

        let sent: Vec<_> = f
            .captured_sends()
            .into_iter()
            .map(|(recipient, amount, _)| (recipient, amount))
            .collect();
        assert_eq!(sent, vec![(shown, 100_000_000)]);
    });
}

/// A recipient ID that does not parse is refused before the confirmation
/// opens, with a sentence that names the field and says what to do.
#[test]
fn the_send_screen_explains_an_invalid_recipient() {
    use dash_evo_tool::ui::tokens::transfer_tokens_screen::{CONFIRM_SEND_TITLE, SEND_LABEL};
    use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut f = token_fixture();
        f.harness.state_mut().test_capture_dispatches();
        let mut sender = f.info.identity.clone();
        sender.identity.set_balance(1_000_000_000);
        f.app_context
            .update_local_qualified_identity(&sender)
            .expect("fund the sender");
        f.open(ScreenType::TransferTokensScreen(f.balance.clone()));
        f.set_named_input("Amount:", "1");
        f.set_named_input("Identity ID", "not-an-identity");
        f.click_button(SEND_LABEL);
        assert!(f.harness.query_by_label(CONFIRM_SEND_TITLE).is_none());
        assert!(
            f.harness
                .query_by_label("This recipient ID is not valid. Check it and try again.")
                .is_some(),
            "the banner explains the invalid recipient"
        );
        assert!(f.captured_sends().is_empty());
    });
}

/// The send screen asks in Send wording, and its success line names the
/// amount and recipient that were confirmed, even if the recipient field is
/// edited while the send runs.
#[test]
fn the_send_screen_reports_the_confirmed_recipient() {
    use dash_evo_tool::app::TaskResult;
    use dash_evo_tool::backend_task::{BackendTaskSuccessResult, FeeResult};
    use dash_evo_tool::model::amount::Amount;
    use dash_evo_tool::ui::tokens::transfer_tokens_screen::{
        CONFIRM_SEND_TITLE, SEND_LABEL, send_question, sent_text,
    };
    use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
    use dash_sdk::dpp::platform_value::string_encoding::Encoding;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut f = token_fixture();
        f.harness.state_mut().test_capture_dispatches();
        // The sender pays the fee in credits.
        let mut sender = f.info.identity.clone();
        sender.identity.set_balance(1_000_000_000);
        f.app_context
            .update_local_qualified_identity(&sender)
            .expect("fund the sender");
        let recipient_id = Identifier::from([0x55; 32]);
        let recipient = recipient_id.to_string(Encoding::Base58);
        f.open(ScreenType::TransferTokensScreen(f.balance.clone()));
        f.set_named_input("Amount:", "1");
        f.set_named_input("Identity ID", &recipient);
        f.click_button(SEND_LABEL);
        let amount = Amount::new(100_000_000, 8).with_unit_name(SMOKE_TOKEN);
        assert!(f.harness.query_by_label(CONFIRM_SEND_TITLE).is_some());
        assert!(
            f.harness
                .query_by_label(&send_question(&amount, &recipient))
                .is_some(),
            "the confirmation names the amount and the recipient"
        );
        f.click_button(SEND_LABEL);
        let sends = f.captured_sends();
        let [(sent_to, sent_amount, context)] = &sends[..] else {
            panic!("expected one token send");
        };
        assert_eq!((*sent_to, *sent_amount), (recipient_id, 100_000_000));

        let other = Identifier::from([0x66; 32]).to_string(Encoding::Base58);
        f.set_named_input("Identity ID", &other);
        rt.block_on(
            f.harness
                .state()
                .task_result_sender
                .send(TaskResult::Success {
                    context: context.clone(),
                    result: Box::new(BackendTaskSuccessResult::TransferredTokens(
                        FeeResult::estimated_only(0),
                    )),
                }),
        )
        .expect("deliver the send result");
        f.harness.run_steps(3);
        assert!(
            f.harness
                .query_by_label(&sent_text(&amount, &recipient))
                .is_some(),
            "the success line names the confirmed recipient"
        );
        assert!(f.harness.query_by_label_contains("Transfer").is_none());
    });
}

/// A contract holding one most-restrictive token at position 0, owned by
/// `owner_id`.
fn token_contract(owner_id: Identifier) -> dash_sdk::platform::DataContract {
    use dash_sdk::dpp::data_contract::TokenConfiguration;
    use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationV0;
    use dash_sdk::dpp::data_contract::config::DataContractConfig;
    use dash_sdk::dpp::data_contract::v1::DataContractV1;
    let mut contract = DataContractV1 {
        id: Identifier::from([0x7C; 32]),
        version: 1,
        owner_id,
        document_types: BTreeMap::new(),
        config: DataContractConfig::default_for_version(PlatformVersion::latest())
            .expect("contract config"),
        schema_defs: None,
        groups: BTreeMap::new(),
        tokens: BTreeMap::new(),
        keywords: Vec::new(),
        created_at: None,
        updated_at: None,
        created_at_block_height: None,
        updated_at_block_height: None,
        created_at_epoch: None,
        updated_at_epoch: None,
        description: None,
    };
    contract.tokens.insert(
        0,
        TokenConfiguration::V0(TokenConfigurationV0::default_most_restrictive()),
    );
    dash_sdk::platform::DataContract::V1(contract)
}

/// An identity no wallet holds (a masternode or key-only identity) signs
/// token transactions with its own keys, so its action screen offers the
/// form instead of a reason to wait.
#[test]
fn token_action_screen_of_a_wallet_less_identity_offers_the_form() {
    use dash_evo_tool::model::qualified_contract::QualifiedContract;
    use dash_evo_tool::model::token::TOKEN_ACTIONS_WAIT_FOR_WALLET;
    use dash_evo_tool::ui::tokens::burn_tokens_screen::BurnTokensScreen;
    use dash_evo_tool::ui::tokens::tokens_screen::IdentityTokenInfo;
    use dash_evo_tool::ui::{RootScreenType, Screen};
    use dash_sdk::dpp::data_contract::accessors::v1::DataContractV1Getters;
    use egui_kittest::kittest::Queryable;

    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut harness = crate::support::mount_app(RootScreenType::RootScreenMyTokenBalances);
        let ctx = harness.state().current_app_context().clone();
        // Every burn rule allows a developer through to the form.
        ctx.set_user_role(UserRole::Developer);

        let identity = identity_with_critical_key(&ctx);
        ctx.insert_local_qualified_identity(&identity, &None)
            .expect("store the wallet-less identity");
        let contract = token_contract(identity.identity.id());
        let token_config = contract.tokens()[&0].clone();
        let info = IdentityTokenInfo {
            token_id: Identifier::from([0x7D; 32]),
            token_alias: "Gamma".to_string(),
            identity,
            data_contract: QualifiedContract {
                contract,
                alias: None,
            },
            token_config,
            token_position: 0,
        };
        harness
            .state_mut()
            .screen_stack
            .push(Screen::BurnTokensScreen(BurnTokensScreen::new(info, &ctx)));
        harness.run_steps(3);

        assert_eq!(
            harness
                .query_all_by_label_contains(TOKEN_ACTIONS_WAIT_FOR_WALLET)
                .count(),
            0,
            "a wallet-less identity has no wallet to wait for"
        );
        assert!(
            harness
                .query_all_by_label_contains("Amount to burn")
                .count()
                > 0,
            "the burn form is offered"
        );
    });
}

/// A token action screen opened while the identity's wallet is not open
/// says to wait, and offers the form as soon as there is nothing to wait
/// for, without leaving the screen: here the wallet is removed, so the
/// identity acts without one.
#[test]
fn an_open_token_action_screen_offers_the_form_once_it_need_not_wait() {
    use dash_evo_tool::model::qualified_contract::QualifiedContract;
    use dash_evo_tool::model::token::TOKEN_ACTIONS_WAIT_FOR_WALLET;
    use dash_evo_tool::model::wallet::Wallet;
    use dash_evo_tool::ui::tokens::burn_tokens_screen::BurnTokensScreen;
    use dash_evo_tool::ui::tokens::tokens_screen::IdentityTokenInfo;
    use dash_evo_tool::ui::{RootScreenType, Screen};
    use dash_sdk::dpp::data_contract::accessors::v1::DataContractV1Getters;
    use egui_kittest::kittest::Queryable;
    use std::sync::{Arc, RwLock};

    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut harness = crate::support::mount_app(RootScreenType::RootScreenMyTokenBalances);
        let ctx = harness.state().current_app_context().clone();
        ctx.set_user_role(UserRole::Developer);

        // Link the identity to a wallet the app knows but has not loaded.
        let wallet = Wallet::new_from_seed(rand::random(), ctx.network(), None, None)
            .expect("wallet fixture");
        let seed_hash = wallet.seed_hash();
        ctx.wallet_context()
            .insert_test_wallet(seed_hash, Arc::new(RwLock::new(wallet)));
        let identity = identity_with_critical_key(&ctx);
        ctx.insert_local_qualified_identity(&identity, &Some((seed_hash, 0)))
            .expect("link the identity to the wallet");
        let contract = token_contract(identity.identity.id());
        let token_config = contract.tokens()[&0].clone();
        let info = IdentityTokenInfo {
            token_id: Identifier::from([0x7E; 32]),
            token_alias: "Delta".to_string(),
            identity: identity.clone(),
            data_contract: QualifiedContract {
                contract,
                alias: None,
            },
            token_config,
            token_position: 0,
        };
        harness
            .state_mut()
            .screen_stack
            .push(Screen::BurnTokensScreen(BurnTokensScreen::new(info, &ctx)));
        harness.run_steps(3);
        assert_eq!(
            harness
                .query_all_by_label_contains(TOKEN_ACTIONS_WAIT_FOR_WALLET)
                .count(),
            1,
            "the screen waits for the wallet"
        );

        ctx.remove_wallet(&seed_hash).expect("remove the wallet");
        harness.run_steps(3);

        assert_eq!(
            harness
                .query_all_by_label_contains(TOKEN_ACTIONS_WAIT_FOR_WALLET)
                .count(),
            0,
            "the wait is over"
        );
        assert!(
            harness
                .query_all_by_label_contains("Amount to burn")
                .count()
                > 0,
            "the burn form is offered"
        );
    });
}

/// Burn, Claim and Purchase run a balance refresh after the operation. Once
/// the operation is reported done, an error from that refresh must not turn
/// the screen back into its form, which invites a second, paid operation.
#[test]
fn a_completed_token_operation_stays_done_when_its_refresh_fails() {
    use dash_evo_tool::backend_task::{BackendTaskSuccessResult, FeeResult};
    use dash_evo_tool::ui::MessageType;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut f = token_fixture();
        let info = f.info.clone();
        let basic = IdentityTokenBasicInfo {
            token_id: info.token_id,
            token_alias: info.token_alias.clone(),
            identity_id: info.identity.identity.id(),
            contract_id: f.balance.data_contract_id,
            token_position: 0,
        };
        let fee = FeeResult::estimated_only(0);
        let cases = [
            (
                ScreenType::BurnTokensScreen(info.clone()).create_screen(&f.app_context),
                BackendTaskSuccessResult::BurnedTokens(fee.clone()),
            ),
            (
                Screen::ClaimTokensScreen(ClaimTokensScreen::new(
                    basic,
                    info.data_contract.clone(),
                    info.token_config.clone(),
                    &f.app_context,
                )),
                BackendTaskSuccessResult::ClaimedTokens(fee.clone()),
            ),
            (
                ScreenType::PurchaseTokenScreen(info.clone()).create_screen(&f.app_context),
                BackendTaskSuccessResult::PurchasedTokens(fee.clone()),
            ),
        ];
        for (screen, done) in cases {
            f.show(screen);
            let screen = f
                .harness
                .state_mut()
                .screen_stack
                .last_mut()
                .expect("screen");
            screen.display_task_result(done);
            screen.display_message("The balance refresh failed.", MessageType::Error);
            f.harness.run_steps(3);
            assert!(
                f.harness.query_by_label("Back to Tokens").is_some(),
                "the success screen stays after a failed refresh"
            );
        }
    });
}

/// Importing a token by ID refreshes balances after the import with the
/// explicit balance query, so a failed check is visible to the user.
#[test]
fn importing_a_token_by_id_queries_balances_explicitly() {
    use dash_evo_tool::app::AppAction;
    use dash_evo_tool::backend_task::BackendTask;
    use dash_evo_tool::backend_task::tokens::TokenTask;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let f = token_fixture();
        let Screen::AddTokenById(screen) = ScreenType::AddTokenById.create_screen(&f.app_context)
        else {
            panic!("an import-by-ID screen");
        };
        // The import form's token ID field predates this test and has no
        // accessible name on this base; naming it is not this change.
        let mut import = crate::support::builder_with_app_fonts()
            .with_size(egui::vec2(1280.0, 900.0))
            .with_accessibility_check(false)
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
                f.info.data_contract.contract.clone(),
                0,
            ),
        );
        import.run_steps(3);
        import
            .get_all_by_role_and_label(egui::accesskit::Role::Button, "Import Token")
            .last()
            .expect("import form button")
            .click();
        import.run_steps(2);
        let tasks = import
            .state_mut()
            .1
            .drain(..)
            .find_map(|action| match action {
                AppAction::BackendTasks(tasks, _) => Some(tasks),
                _ => None,
            })
            .expect("the import is dispatched");
        assert!(matches!(
            tasks.last(),
            Some(BackendTask::TokenTask(task))
                if matches!(**task, TokenTask::QueryMyTokenBalances)
        ));
    });
}

/// Keyboard focus on an unselected creator step is visible and does not select it.
#[test]
fn token_creator_step_keyboard_focus_is_visible_without_selecting_it() {
    use egui::accesskit::Role;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut h = mount_app(RootScreenType::RootScreenTokenCreator);
        h.set_size(egui::vec2(1260.0, 780.0));
        h.run_steps(3);
        let ring = dash_evo_tool::ui::theme::ComponentStyles::focus_stroke(
            h.ctx.global_style().visuals.dark_mode,
        )
        .color;
        let outlines = |shape: &egui::Shape, rect: egui::Rect| {
            dash_evo_tool::test_support::shapes::outlines(shape, rect, Some(ring))
        };
        let unfocused = h.get_by_label("2  Supply & permissions").rect();
        assert!(
            !h.output()
                .shapes
                .iter()
                .any(|clipped| outlines(&clipped.shape, unfocused)),
            "precondition: an unfocused, unselected step has no outline"
        );
        h.get_by_label("2  Supply & permissions").focus();
        h.run_steps(2);
        assert!(
            h.query_by_role_and_label(Role::TextInput, "Token name")
                .is_some(),
            "focus alone must not leave Basics"
        );
        let supply = h.get_by_label("2  Supply & permissions").rect();
        assert!(
            h.output()
                .shapes
                .iter()
                .any(|clipped| outlines(&clipped.shape, supply)),
            "the focused Supply step must draw a focus outline"
        );
    });
}

/// A focused draft field keeps receiving typing when the window height moves
/// the header into or out of the editor's scroll area.
#[test]
fn token_creator_field_keeps_focus_across_responsive_layouts() {
    use egui::accesskit::Role;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut h = mount_app(RootScreenType::RootScreenTokenCreator);
        h.set_size(egui::vec2(1260.0, 780.0));
        h.run_steps(3);
        h.get_by_role_and_label(Role::TextInput, "Token name")
            .focus();
        h.run_steps(2);
        h.event(egui::Event::Text("Kept".into()));
        h.run_steps(2);
        for (height, typed) in [(640.0, "Coin"), (780.0, "s")] {
            h.set_size(egui::vec2(1260.0, height));
            h.run_steps(3);
            h.event(egui::Event::Text(typed.into()));
            h.run_steps(2);
        }
        assert_eq!(
            h.get_by_role_and_label(Role::TextInput, "Token name")
                .accesskit_node()
                .value()
                .as_deref(),
            Some("KeptCoins")
        );
    });
}

/// A focused supply field keeps receiving typing while the window width moves
/// the supply fields between side-by-side columns and a stacked layout.
#[test]
fn token_creator_supply_field_keeps_focus_across_width_breakpoints() {
    use egui::accesskit::Role;
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut h = mount_app(RootScreenType::RootScreenTokenCreator);
        h.set_size(egui::vec2(1800.0, 900.0));
        h.run_steps(3);
        h.get_by_label_contains("Continue:").click();
        h.run_steps(3);
        let value = |h: &Harness<'static, dash_evo_tool::app::AppState>| {
            h.get_by_role_and_label(Role::TextInput, "Initial supply")
                .accesskit_node()
                .value()
                .unwrap_or_default()
        };
        let side_by_side = |h: &Harness<'static, dash_evo_tool::app::AppState>| {
            let initial = h
                .get_by_role_and_label(Role::TextInput, "Initial supply")
                .rect();
            let maximum = h
                .get_by_role_and_label(Role::TextInput, "Maximum outstanding supply")
                .rect();
            (initial.top() - maximum.top()).abs() < 1.0
        };
        let before = value(&h);
        h.get_by_role_and_label(Role::TextInput, "Initial supply")
            .focus();
        h.run_steps(2);
        let mut layouts = Vec::new();
        let widths = [1800.0, 1500.0, 1300.0, 1150.0, 1000.0, 900.0, 1800.0];
        for width in widths {
            h.set_size(egui::vec2(width, 900.0));
            h.run_steps(3);
            layouts.push(side_by_side(&h));
            h.event(egui::Event::Text("1".into()));
            h.run_steps(2);
        }
        assert!(
            layouts.contains(&true) && layouts.contains(&false),
            "the widths must cross the supply column breakpoint: {layouts:?}"
        );
        assert_eq!(value(&h), format!("{before}{}", "1".repeat(widths.len())));
    });
}

/// A rejected unit switch explains itself beneath the amount controls, where
/// the message can wrap, instead of past the end of the field's row.
#[test]
fn token_creator_unit_conversion_error_is_shown_beneath_the_amount_controls() {
    use egui::accesskit::Role;
    const ERROR: &str = "Enter a token amount using digits and a decimal point.";
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let _guard = rt.enter();
        let mut h = mount_app(RootScreenType::RootScreenTokenCreator);
        // Wide enough for the units selector to sit on the field's row.
        h.set_size(egui::vec2(1800.0, 780.0));
        h.run_steps(3);
        h.get_by_label_contains("Continue:").click();
        h.run_steps(3);
        let field = h
            .get_by_role_and_label(Role::TextInput, "Initial supply")
            .rect();
        h.get_by_role_and_label(Role::ComboBox, "Initial supply units")
            .click();
        h.run_steps(3);
        h.get_by_label("base units").click();
        let mut error = None;
        for _ in 0..6 {
            h.step();
            if let Some(node) = h.query_by_label(ERROR) {
                error = Some(node.rect());
                break;
            }
        }
        let error = error.expect("the blank amount's rejected unit switch shows an error");
        assert!(
            error.top() >= field.bottom(),
            "the error {error:?} must sit beneath the amount field {field:?}"
        );
    });
}

/// Island screens that do not scroll as a whole keep their primary action
/// reachable in an 800x600 window with the app's control heights: scrolled
/// into view as a user would, it lies fully inside the window.
#[test]
fn island_screens_keep_their_primary_action_reachable_in_a_small_window() {
    use dash_evo_tool::backend_task::BackendTaskSuccessResult;
    use egui::accesskit::Role;

    /// The screen's name when its primary action cannot be scrolled fully into view.
    fn unreachable(
        harness: &mut Harness<'static, dash_evo_tool::app::AppState>,
        screen: &str,
        role: Role,
        label: Option<&str>,
    ) -> Option<String> {
        let find = |harness: &Harness<'static, dash_evo_tool::app::AppState>| {
            harness
                .query_all_by_role(role)
                .rfind(|node| {
                    label
                        .is_none_or(|label| node.accesskit_node().label().as_deref() == Some(label))
                })
                .map(|node| node.rect())
        };
        let rect = find(harness).unwrap_or_else(|| panic!("{screen}: no {label:?} {role:?}"));
        harness
            .query_all_by_role(role)
            .find(|node| node.rect() == rect)
            .expect("primary action")
            .scroll_to_me();
        harness.run_steps(3);
        let rect = find(harness).expect("primary action after scrolling");
        // A control in the top bar would pass without measuring the screen's content.
        assert!(
            rect.top() >= 60.0,
            "{screen}: {label:?} must be in the content, not the top bar"
        );
        (!harness.ctx.content_rect().contains_rect(rect)).then(|| format!("{screen} at {rect:?}"))
    }

    let mut unreachable_screens = Vec::new();

    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut f = token_fixture();
        f.harness.set_size(egui::vec2(800.0, 600.0));
        let info = f.info.clone();
        let basic = IdentityTokenBasicInfo {
            token_id: info.token_id,
            token_alias: info.token_alias.clone(),
            identity_id: info.identity.identity.id(),
            contract_id: f.balance.data_contract_id,
            token_position: 0,
        };

        f.open(ScreenType::AddContracts);
        unreachable_screens.extend(unreachable(
            &mut f.harness,
            "Add Contracts",
            Role::Button,
            Some("Add Contracts"),
        ));

        f.open(ScreenType::ContractFeePots);
        unreachable_screens.extend(unreachable(
            &mut f.harness,
            "Contract Fee Pots",
            Role::ComboBox,
            None,
        ));

        f.open(ScreenType::AddTokenById);
        f.harness
            .state_mut()
            .screen_stack
            .last_mut()
            .expect("screen")
            .display_task_result(BackendTaskSuccessResult::FetchedContractWithTokenPosition(
                info.data_contract.contract.clone(),
                0,
            ));
        f.harness.run_steps(3);
        unreachable_screens.extend(unreachable(
            &mut f.harness,
            "Import Token",
            Role::Button,
            Some("Import Token"),
        ));

        f.show(Screen::ClaimTokensScreen(ClaimTokensScreen::new(
            basic,
            info.data_contract.clone(),
            info.token_config.clone(),
            &f.app_context,
        )));
        unreachable_screens.extend(unreachable(
            &mut f.harness,
            "Claim Tokens",
            Role::Button,
            Some("Claim"),
        ));

        f.open(ScreenType::PurchaseTokenScreen(info.clone()));
        unreachable_screens.extend(unreachable(
            &mut f.harness,
            "Purchase Tokens",
            Role::Button,
            Some("Purchase"),
        ));
    });

    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut hub = mount_app(RootScreenType::RootScreenIdentityHub);
        hub.set_size(egui::vec2(800.0, 600.0));
        hub.run_steps(5);
        unreachable_screens.extend(unreachable(
            &mut hub,
            "Identities onboarding",
            Role::Button,
            Some("I already have an identity — load it"),
        ));
    });

    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let mut dashpay = mount_app(RootScreenType::RootScreenDashpay);
        dashpay.set_size(egui::vec2(800.0, 600.0));
        dashpay.run_steps(5);
        unreachable_screens.extend(unreachable(
            &mut dashpay,
            "DashPay",
            Role::Button,
            Some("Load Identity"),
        ));
    });
    assert!(
        unreachable_screens.is_empty(),
        "primary actions must scroll fully into the 800x600 window: {unreachable_screens:?}"
    );
}
