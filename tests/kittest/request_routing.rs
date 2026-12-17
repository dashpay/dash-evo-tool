//! Kittest coverage for where a backend-task result goes on the real
//! `AppState`: to the screen that dispatched it, even while another screen
//! covers it, and to the screen in view only when no open screen sent it.
//!
//! No task reaches the backend: dispatches are entered through test seams and
//! their results are injected through the channel the app drains each frame.

use crate::support::{mount_app, with_isolated_data_dir};
use dash_evo_tool::app::{AppState, TaskResult};
use dash_evo_tool::backend_task::contract::ContractTask;
use dash_evo_tool::backend_task::dashpay::DashPayTask;
use dash_evo_tool::backend_task::error::TaskError;
use dash_evo_tool::backend_task::{BackendTask, BackendTaskContext, BackendTaskSuccessResult};
use dash_evo_tool::context::AppContext;
use dash_evo_tool::model::wallet::WalletSeedHash;
use dash_evo_tool::ui::identity::register_dpns_name_screen::RegisterDpnsNameSource;
use dash_evo_tool::ui::{RootScreenType, Screen, ScreenType};
use dash_sdk::dpp::dashcore::{Address, Network};
use dash_sdk::platform::Identifier;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use std::sync::{Arc, RwLock};

type App = Harness<'static, AppState>;

fn in_app(test: impl FnOnce()) {
    with_isolated_data_dir(|| {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        test();
    });
}

fn deliver(harness: &mut App, result: TaskResult) {
    assert!(
        harness.state().task_result_sender.try_send(result).is_ok(),
        "the task result channel accepts the result"
    );
    harness.run_steps(3);
}

/// Open a username request page and start its status refresh, recorded as
/// that page's dispatch. Returns the dispatch.
fn refreshing_request_page(harness: &mut App) -> BackendTaskContext {
    let app_context = harness.state().current_app_context().clone();
    let page = ScreenType::UsernameRequestStatus {
        identity_id: Identifier::from([0x61; 32]),
        normalized_label: "alice".into(),
    }
    .create_screen(&app_context);
    harness.state_mut().screen_stack.push(page);
    let dispatch = request_page(harness)
        .begin_refresh_for_test()
        .expect("the page starts its refresh");
    harness.state_mut().test_record_visible_dispatch(&dispatch);
    harness.run_steps(3);
    dispatch
}

fn request_page(
    harness: &mut App,
) -> &mut dash_evo_tool::ui::identity::username_request_screen::UsernameRequestScreen {
    harness
        .state_mut()
        .screen_stack
        .iter_mut()
        .find_map(|screen| match screen {
            Screen::UsernameRequestScreen(page) => Some(page),
            _ => None,
        })
        .expect("the request page is open")
}

/// Cover the request page with the registration form, as "Register another
/// name" does.
fn cover_with_registration(harness: &mut App) {
    let app_context = harness.state().current_app_context().clone();
    let form = ScreenType::RegisterDpnsName(RegisterDpnsNameSource::Identities)
        .create_screen(&app_context);
    harness.state_mut().screen_stack.push(form);
    harness.run_steps(3);
}

/// A request page covered by another screen still settles its own refresh,
/// whether it succeeds or fails, and ignores refreshes it did not send.
#[test]
fn a_covered_request_page_settles_its_own_refresh() {
    for fail in [false, true] {
        in_app(|| {
            let mut harness = mount_app(RootScreenType::RootScreenWalletsBalances);
            let dispatch = refreshing_request_page(&mut harness);
            cover_with_registration(&mut harness);

            deliver(
                &mut harness,
                TaskResult::Success {
                    context: BackendTaskContext::Unknown,
                    result: Box::new(BackendTaskSuccessResult::MyUsernameRequestsRefreshed),
                },
            );
            assert_eq!(
                request_page(&mut harness).begin_refresh_for_test(),
                None,
                "a refresh the page did not send leaves its own running"
            );

            let result = if fail {
                TaskResult::Error {
                    context: dispatch,
                    error: TaskError::DataContractNotFound,
                }
            } else {
                TaskResult::Success {
                    context: dispatch,
                    result: Box::new(BackendTaskSuccessResult::MyUsernameRequestsRefreshed),
                }
            };
            deliver(&mut harness, result);
            assert_eq!(
                harness.state().test_dispatch_owner_count(),
                0,
                "a dispatch reports once, and its sender is forgotten then"
            );

            harness.state_mut().screen_stack.pop();
            harness.run_steps(3);
            assert!(
                request_page(&mut harness)
                    .begin_refresh_for_test()
                    .is_some(),
                "back in view, the page can refresh again"
            );
        });
    }
}

/// The result of a page closed before it arrived goes to the screen in view,
/// and a failure is still reported by the banner.
#[test]
fn a_closed_page_result_still_reports_its_failure() {
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenWalletsBalances);
        let dispatch = refreshing_request_page(&mut harness);
        harness.state_mut().screen_stack.pop();
        harness.run_steps(3);

        let error = TaskError::DataContractNotFound;
        let message = error.to_string();
        deliver(
            &mut harness,
            TaskResult::Error {
                context: dispatch,
                error,
            },
        );
        assert!(
            harness
                .query_all_by_label_contains(&message)
                .next()
                .is_some(),
            "the failure of a closed page is reported"
        );
    });
}

/// Store a username request for `identity_id` so its page has something to
/// show, Refresh button included.
fn store_request(harness: &App, identity_id: Identifier) {
    use dash_evo_tool::model::dpns::ContestDurations;
    use dash_evo_tool::model::dpns_usernames::UsernameRequest;
    let request = UsernameRequest::submitted(
        "ali",
        dash_evo_tool::utils::time::now_ms().saturating_sub(8 * 86_400_000),
        ContestDurations {
            total: std::time::Duration::from_secs(14 * 86_400),
            join: std::time::Duration::from_secs(7 * 86_400),
        },
        None,
    );
    harness
        .state()
        .current_app_context()
        .store_username_requests(&identity_id, vec![request])
        .expect("store the request");
}

/// The frame loop itself records the screen behind a task its `ui()`
/// returns: a real click on Refresh, with the task captured instead of run.
#[test]
fn a_clicked_refresh_reaches_its_page_behind_another_screen() {
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenWalletsBalances);
        let identity_id = Identifier::from([0x62; 32]);
        store_request(&harness, identity_id);
        harness.state_mut().test_capture_dispatches();
        let app_context = harness.state().current_app_context().clone();
        let page = ScreenType::UsernameRequestStatus {
            identity_id,
            normalized_label: dash_evo_tool::model::dpns::normalize_dpns_label("ali"),
        }
        .create_screen(&app_context);
        harness.state_mut().screen_stack.push(page);
        harness.run_steps(3);

        harness.get_by_label("Refresh status").click();
        harness.run_steps(3);
        let dispatches = harness.state().test_captured_dispatches();
        assert_eq!(dispatches.len(), 1, "the click dispatches one refresh");
        let dispatch = dispatches[0].1.clone();
        assert_eq!(
            harness.state().test_dispatch_owner_count(),
            1,
            "the frame loop records the page as the refresh's sender"
        );
        assert!(harness.query_by_label("Refreshing…").is_some());

        cover_with_registration(&mut harness);
        deliver(
            &mut harness,
            TaskResult::Success {
                context: dispatch,
                result: Box::new(BackendTaskSuccessResult::MyUsernameRequestsRefreshed),
            },
        );
        harness.state_mut().screen_stack.pop();
        harness.run_steps(3);
        assert!(
            harness.query_by_label("Refresh status").is_some(),
            "the covered page settled its own refresh"
        );
    });
}

/// A failure that skips the general error path still reaches the covered
/// screen that dispatched the task, so it does not wait for good.
#[test]
fn a_covered_page_is_told_of_a_failure_outside_the_general_error_path() {
    use dash_evo_tool::backend_task::migration::MigrationError;
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenWalletsBalances);
        let dispatch = refreshing_request_page(&mut harness);
        cover_with_registration(&mut harness);

        deliver(
            &mut harness,
            TaskResult::Error {
                context: dispatch,
                error: TaskError::MigrationFailed {
                    source: std::sync::Arc::new(MigrationError::LegacyDataTooOld {
                        found: 1,
                        minimum_supported: 2,
                    }),
                },
            },
        );
        harness.state_mut().screen_stack.pop();
        harness.run_steps(3);
        assert!(
            request_page(&mut harness)
                .begin_refresh_for_test()
                .is_some(),
            "the page's refresh ended with the failure"
        );
    });
}

/// A screen that handles its own error in place keeps the banner away only
/// while it is in view. Out of view, the user would never see how it was
/// handled, so the banner still reports the failure.
#[test]
fn a_hidden_screen_handling_its_error_still_raises_the_banner() {
    use dash_evo_tool::backend_task::BackendTask;
    use dash_evo_tool::backend_task::identity::IdentityTask;
    for hidden in [false, true] {
        in_app(|| {
            let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
            let dispatch = BackendTaskContext::for_dispatch_for_test(&BackendTask::IdentityTask(
                IdentityTask::RefreshMyUsernameRequests,
            ));
            harness.state_mut().test_record_visible_dispatch(&dispatch);
            if hidden {
                harness.state_mut().selected_main_screen =
                    RootScreenType::RootScreenWalletsBalances;
                harness.run_steps(3);
            }

            // The hub handles this one quietly: its refresh retries by itself.
            let error = TaskError::UsernameRequestRefreshFailed {
                source: Box::new(dash_sdk::Error::Generic("timeout".into())),
            };
            let message = error.to_string();
            deliver(
                &mut harness,
                TaskResult::Error {
                    context: dispatch,
                    error,
                },
            );
            assert_eq!(
                harness.query_all_by_label_contains(&message).count(),
                usize::from(hidden),
                "the banner appears only when the hub is out of view"
            );
        });
    }
}

/// A Send form for a fresh wallet.
fn send_form(harness: &App) -> dash_evo_tool::ui::wallets::send_screen::WalletSendScreen {
    use dash_evo_tool::model::wallet::Wallet;
    use std::sync::{Arc, RwLock};
    let seed_57 = dash_evo_tool::test_support::keys::seed();
    let app_context = harness.state().current_app_context().clone();
    let wallet =
        Wallet::new_from_seed(seed_57, app_context.network(), None, None).expect("wallet fixture");
    dash_evo_tool::ui::wallets::send_screen::WalletSendScreen::new(
        &app_context,
        Arc::new(RwLock::new(wallet)),
    )
}

/// A send whose form was closed is not the next form's send. Its outcome is
/// reported by a banner and leaves the form in view as it was.
#[test]
fn a_closed_send_form_result_leaves_a_new_form_alone() {
    use dash_evo_tool::backend_task::BackendTask;
    use dash_evo_tool::backend_task::wallet::WalletTask;
    for fail in [false, true] {
        in_app(|| {
            let mut harness = mount_app(RootScreenType::RootScreenWalletsBalances);
            let form = Screen::WalletSendScreen(send_form(&harness));
            harness.state_mut().screen_stack.push(form);
            harness.run_steps(3);
            let send = BackendTask::WalletTask(WalletTask::GenerateReceiveAddress {
                seed_hash: [0x57; 32],
            });
            let dispatch = match harness.state_mut().screen_stack.last_mut() {
                Some(Screen::WalletSendScreen(form)) => form.confirm_send_for_test(send),
                _ => panic!("the Send form is in view"),
            }
            .expect("the confirmed send is the form's dispatch");
            harness.state_mut().test_record_visible_dispatch(&dispatch);
            harness.run_steps(3);

            // The user closes the form while the send runs and opens a new one.
            harness.state_mut().screen_stack.pop();
            let form = Screen::WalletSendScreen(send_form(&harness));
            harness.state_mut().screen_stack.push(form);
            harness.run_steps(3);

            let (result, message) = if fail {
                let error = TaskError::DataContractNotFound;
                let message = error.to_string();
                (
                    TaskResult::Error {
                        context: dispatch,
                        error,
                    },
                    message,
                )
            } else {
                (
                    TaskResult::Success {
                        context: dispatch,
                        result: Box::new(BackendTaskSuccessResult::WalletPayment {
                            txid: "00".repeat(32),
                            recipients: vec![("yTestRecipient".into(), 100_000)],
                            total_amount: 100_000,
                        }),
                    },
                    format!(
                        "Sent {} to yTestRecipient",
                        dash_evo_tool::model::fee_estimation::format_duffs_as_dash(100_000)
                    ),
                )
            };
            deliver(&mut harness, result);
            // The form shows no outcome (below), so this one is the banner.
            assert_eq!(
                harness.query_all_by_label_contains(&message).count(),
                1,
                "a banner tells how the closed form's send ended"
            );
            assert_eq!(
                harness.query_all_by_label_contains("Send Another").count(),
                0,
                "the new form did not send it and does not claim it"
            );
        });
    }
}

/// The Documents screen in view.
fn documents(
    harness: &mut App,
) -> &mut dash_evo_tool::ui::contracts_documents::contracts_documents_screen::DocumentQueryScreen {
    match harness
        .state_mut()
        .main_screens
        .get_mut(&RootScreenType::RootScreenDocumentQuery)
    {
        Some(Screen::DocumentQueryScreen(screen)) => screen,
        _ => panic!("the Documents screen is open"),
    }
}

/// A send whose form was closed must not disturb the screen in view: a
/// document query running there keeps waiting for its own answer, and takes
/// it when it comes.
#[test]
fn a_closed_send_form_result_leaves_a_running_query_alone() {
    use dash_evo_tool::backend_task::BackendTask;
    use dash_evo_tool::backend_task::wallet::WalletTask;
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenDocumentQuery);
        let form = Screen::WalletSendScreen(send_form(&harness));
        harness.state_mut().screen_stack.push(form);
        harness.run_steps(3);
        let send = BackendTask::WalletTask(WalletTask::GenerateReceiveAddress {
            seed_hash: [0x57; 32],
        });
        let dispatch = match harness.state_mut().screen_stack.last_mut() {
            Some(Screen::WalletSendScreen(form)) => form.confirm_send_for_test(send),
            _ => panic!("the Send form is in view"),
        }
        .expect("the confirmed send is the form's dispatch");
        harness.state_mut().test_record_visible_dispatch(&dispatch);

        // The user closes the form and starts a query on the Documents screen.
        harness.state_mut().screen_stack.pop();
        harness.run_steps(3);
        let query = documents(&mut harness)
            .begin_fetch_for_test()
            .expect("the query is the screen's dispatch");
        harness.state_mut().test_record_visible_dispatch(&query);

        deliver(
            &mut harness,
            TaskResult::Success {
                context: dispatch,
                result: Box::new(BackendTaskSuccessResult::WalletPayment {
                    txid: "00".repeat(32),
                    recipients: vec![("yTestRecipient".into(), 100_000)],
                    total_amount: 100_000,
                }),
            },
        );
        assert!(
            documents(&mut harness).fetch_pending_for_test(),
            "the query still waits for its own answer"
        );

        deliver(
            &mut harness,
            TaskResult::Success {
                context: query,
                result: Box::new(BackendTaskSuccessResult::PageDocuments(
                    Default::default(),
                    None,
                )),
            },
        );
        assert!(
            !documents(&mut harness).fetch_pending_for_test(),
            "the query took its own answer"
        );
    });
}

#[test]
fn a_closed_batch_purchase_does_not_complete_the_next_form() {
    use dash_evo_tool::app::{AppAction, BackendTasksExecutionMode};
    use dash_evo_tool::backend_task::tokens::TokenTask;
    use dash_evo_tool::backend_task::{BackendTask, FeeResult};
    use dash_evo_tool::model::qualified_contract::QualifiedContract;
    use dash_evo_tool::ui::tokens::direct_token_purchase_screen::PurchaseTokenScreen;
    use dash_evo_tool::ui::tokens::tokens_screen::IdentityTokenInfo;
    use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationV0;
    use dash_sdk::dpp::identity::Purpose;
    use std::sync::Arc;
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenMyTokenBalances);
        harness.state_mut().test_capture_dispatches();
        let context = harness.state().current_app_context().clone();
        let key = crate::identity_home::key(0, Purpose::AUTHENTICATION);
        let id = crate::identity_home::seed_identity(&context, vec![key.clone()], vec![]);
        let info = IdentityTokenInfo {
            token_id: Identifier::from([0x23; 32]),
            token_alias: "Test token".into(),
            identity: context.get_identity_by_id(&id).unwrap().unwrap(),
            data_contract: QualifiedContract {
                contract: dash_sdk::dpp::system_data_contracts::load_system_data_contract(
                    dash_sdk::dpp::system_data_contracts::SystemDataContract::DPNS,
                    dash_sdk::dpp::version::PlatformVersion::latest(),
                )
                .unwrap(),
                alias: None,
            },
            token_config: TokenConfigurationV0::default_most_restrictive().into(),
            token_position: 0,
        };
        harness
            .state_mut()
            .screen_stack
            .push(Screen::PurchaseTokenScreen(PurchaseTokenScreen::new(
                info.clone(),
                &context,
            )));
        harness
            .state_mut()
            .test_dispatch_screen_action(AppAction::BackendTasks(
                vec![
                    BackendTask::TokenTask(Box::new(TokenTask::PurchaseTokens {
                        identity: info.identity.clone(),
                        data_contract: Arc::new(info.data_contract.contract.clone()),
                        token_position: 0,
                        signing_key: key,
                        amount: 1,
                        total_agreed_price: 1,
                    })),
                    BackendTask::TokenTask(Box::new(TokenTask::QueryMyTokenBalances)),
                ],
                BackendTasksExecutionMode::Sequential,
            ));
        let dispatch = harness.state().test_captured_dispatches()[0].1.clone();
        harness.state_mut().screen_stack.pop();
        harness
            .state_mut()
            .screen_stack
            .push(Screen::PurchaseTokenScreen(PurchaseTokenScreen::new(
                info, &context,
            )));
        deliver(
            &mut harness,
            TaskResult::Success {
                context: dispatch,
                result: Box::new(BackendTaskSuccessResult::PurchasedTokens(FeeResult::new(
                    1, 1,
                ))),
            },
        );
        assert!(
            harness.query_by_label("Purchase Successful!").is_none(),
            "the newly opened form did not make the previous form's purchase"
        );
    });
}

#[test]
fn a_balance_cache_notification_keeps_a_document_query_pending() {
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenDocumentQuery);
        harness.state_mut().test_capture_dispatches();
        let query = documents(&mut harness).begin_fetch_for_test().unwrap();
        harness.state_mut().test_record_visible_dispatch(&query);
        // The notification emitted when QueryMyTokenBalances updates its cache.
        let network = harness.state().current_app_context().network();
        deliver(
            &mut harness,
            TaskResult::CacheUpdated(dash_evo_tool::backend_task::CacheUpdate {
                network,
                domain: dash_evo_tool::backend_task::CacheDomain::Tokens,
            }),
        );
        assert!(
            documents(&mut harness).fetch_pending_for_test(),
            "a balance cache update must not reset an unrelated query"
        );
        deliver(
            &mut harness,
            TaskResult::Success {
                context: query,
                result: Box::new(BackendTaskSuccessResult::PageDocuments(
                    Default::default(),
                    None,
                )),
            },
        );
        assert!(!documents(&mut harness).fetch_pending_for_test());
    });
}

#[test]
fn rejected_dispatch_settles_its_owner_even_when_the_result_channel_is_full() {
    use dash_evo_tool::app::AppAction;
    use dash_evo_tool::backend_task::{BackendTask, system_task::SystemTask};
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenDocumentQuery);
        tokio::runtime::Handle::current()
            .block_on(harness.state().subtasks.shutdown_async())
            .unwrap();
        while harness
            .state()
            .task_result_sender
            .try_send(TaskResult::Repaint)
            .is_ok()
        {}
        harness
            .state_mut()
            .test_dispatch_screen_action(AppAction::BackendTask(BackendTask::SystemTask(
                SystemTask::WipePlatformData,
            )));
        assert_eq!(harness.state().test_dispatch_owner_count(), 1);
        harness.run_steps(3);
        assert_eq!(harness.state().test_dispatch_owner_count(), 0);
        let message = TaskError::TaskManagerShuttingDown.to_string();
        assert!(
            harness
                .query_all_by_label_contains(&message)
                .next()
                .is_some()
        );
    });
}

/// The contact-list reads Home dispatched while it was in view.
fn home_contact_list_reads(harness: &App) -> Vec<BackendTaskContext> {
    harness
        .state()
        .test_captured_dispatches()
        .iter()
        .filter(|(task, _)| {
            matches!(task, BackendTask::DashPayTask(task)
                if matches!(**task, DashPayTask::LoadContacts { .. }))
        })
        .map(|(_, context)| context.clone())
        .collect()
}

/// Home's contact reads report to the hub even while another screen covers
/// it, so a temporary failure there is retried after a plain Back instead of
/// leaving Home loading for good.
#[test]
fn home_retries_a_contact_read_that_failed_while_covered() {
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        app_context.connection_status().set_masternodes_ready(true);
        harness.state_mut().test_capture_dispatches();
        crate::identity_home::seed_identity(&app_context, vec![], vec![]);
        harness.run_steps(3);
        let reads = home_contact_list_reads(&harness);
        assert_eq!(reads.len(), 1, "Home asks for its contact list once");
        // A reconnect drops readiness while the read is running.
        app_context.connection_status().set_masternodes_ready(false);

        let add_contact = ScreenType::DashPayAddContact.create_screen(&app_context);
        harness.state_mut().screen_stack.push(add_contact);
        harness.run_steps(3);
        deliver(
            &mut harness,
            TaskResult::Error {
                context: reads[0].clone(),
                error: TaskError::MasternodeListNotReady {
                    source_error: Box::new(dash_sdk::Error::Generic("syncing".into())),
                },
            },
        );

        // Back from Add Contact pops the screen without refreshing the hub.
        harness.state_mut().screen_stack.pop();
        app_context.connection_status().set_masternodes_ready(true);
        harness.run_steps(3);
        assert_eq!(
            home_contact_list_reads(&harness).len(),
            2,
            "the hub heard of the failure and retries once the network is ready"
        );
    });
}

/// The tasks dispatched since capture began that satisfy `pick`.
fn captured_contexts(
    harness: &App,
    pick: impl Fn(&BackendTask) -> bool,
) -> Vec<BackendTaskContext> {
    harness
        .state()
        .test_captured_dispatches()
        .iter()
        .filter(|(task, _)| pick(task))
        .map(|(_, context)| context.clone())
        .collect()
}

/// A balance refresh started from My Tokens settles when its own result
/// arrives through the production dispatch, so its progress banner goes away
/// and the next Refresh is sent instead of being taken for a duplicate.
#[test]
fn token_balance_refresh_settles_on_its_dispatched_result() {
    use dash_evo_tool::backend_task::tokens::TokenTask;
    let is_refresh = |task: &BackendTask| {
        matches!(task, BackendTask::TokenTask(task)
            if matches!(**task, TokenTask::QueryMyTokenBalances))
    };
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenMyTokenBalances);
        harness.state_mut().test_capture_dispatches();
        harness.get_by_label("Refresh").click();
        harness.run_steps(3);
        let refreshes = captured_contexts(&harness, is_refresh);
        assert_eq!(refreshes.len(), 1, "Refresh sends one balance query");
        assert!(
            harness
                .query_all_by_label_contains("Refreshing tokens")
                .next()
                .is_some()
        );

        deliver(
            &mut harness,
            TaskResult::Success {
                context: refreshes[0].clone(),
                result: Box::new(BackendTaskSuccessResult::FetchedTokenBalances {
                    read_identities: vec![],
                }),
            },
        );
        assert!(
            harness
                .query_all_by_label_contains("Refreshing tokens")
                .next()
                .is_none(),
            "the refresh's own result ends it"
        );

        harness.get_by_label("Refresh").click();
        harness.run_steps(3);
        assert_eq!(
            captured_contexts(&harness, is_refresh).len(),
            2,
            "a finished refresh does not block the next one"
        );
    });
}

/// A restore from the previous version that fails through the production
/// dispatch frees the Restore button again.
#[test]
fn failed_restore_from_previous_version_frees_its_button() {
    fn chooser(
        harness: &mut App,
    ) -> &mut dash_evo_tool::ui::network_chooser_screen::NetworkChooserScreen {
        match harness
            .state_mut()
            .main_screens
            .get_mut(&RootScreenType::RootScreenNetworkChooser)
        {
            Some(Screen::NetworkChooserScreen(screen)) => screen,
            _ => panic!("the network chooser is open"),
        }
    }
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenNetworkChooser);
        harness.state_mut().test_capture_dispatches();
        let action = chooser(&mut harness).begin_restore_for_test();
        harness.state_mut().test_dispatch_screen_action(action);
        let restores = captured_contexts(&harness, |_| true);
        assert_eq!(restores.len(), 1, "the restore is dispatched once");

        deliver(
            &mut harness,
            TaskResult::Error {
                context: restores[0].clone(),
                error: TaskError::TaskManagerShuttingDown,
            },
        );
        assert!(
            !chooser(&mut harness).restore_in_progress_for_test(),
            "the failed restore releases the button"
        );
    });
}

/// A document query sent on one network whose page arrives after a switch to
/// another reaches none of the new network's screens: the Documents screen,
/// back in view, neither shows the old page nor keeps waiting for it.
#[test]
fn a_result_sent_before_a_network_switch_stays_off_the_new_network() {
    use dash_evo_tool::app::BootPhase;
    use dash_sdk::dpp::dashcore::Network;
    use dash_sdk::platform::proto::get_documents_request::get_documents_request_v0::Start;
    use std::time::{Duration, Instant};
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenDocumentQuery);
        let query = documents(&mut harness).begin_fetch_for_test().unwrap();
        harness.state_mut().test_record_visible_dispatch(&query);

        let first = harness.state().current_app_context().network();
        let second = if first == Network::Testnet {
            Network::Mainnet
        } else {
            Network::Testnet
        };
        harness.state_mut().change_network(second);
        let deadline = Instant::now() + Duration::from_secs(60);
        while harness.state().current_app_context().network() != second
            || harness.state().boot_phase() != BootPhase::Ready
        {
            assert!(
                Instant::now() < deadline,
                "the switch did not finish in time"
            );
            harness.step();
        }
        harness.state_mut().selected_main_screen = RootScreenType::RootScreenDocumentQuery;
        harness.run_steps(3);

        deliver(
            &mut harness,
            TaskResult::Success {
                context: query,
                result: Box::new(BackendTaskSuccessResult::PageDocuments(
                    Default::default(),
                    Some(Start::StartAfter(vec![1])),
                )),
            },
        );
        assert!(
            harness.query_by_label("Next Page").is_none(),
            "the previous network's page is not shown on the new network"
        );
        assert!(
            !documents(&mut harness).fetch_pending_for_test(),
            "the query that ended with the previous network is no longer awaited"
        );
    });
}

fn token_creator(harness: &mut App) -> &mut dash_evo_tool::ui::tokens::tokens_screen::TokensScreen {
    match harness
        .state_mut()
        .main_screens
        .get_mut(&RootScreenType::RootScreenTokenCreator)
    {
        Some(Screen::TokensScreen(screen)) => screen,
        _ => panic!("the Token Creator is open"),
    }
}

/// Switch to the other of Testnet and Mainnet and wait until it is ready.
fn switch_network(harness: &mut App) {
    use dash_evo_tool::app::BootPhase;
    use dash_sdk::dpp::dashcore::Network;
    use std::time::{Duration, Instant};
    let first = harness.state().current_app_context().network();
    let second = if first == Network::Testnet {
        Network::Mainnet
    } else {
        Network::Testnet
    };
    harness.state_mut().change_network(second);
    let deadline = Instant::now() + Duration::from_secs(60);
    while harness.state().current_app_context().network() != second
        || harness.state().boot_phase() != BootPhase::Ready
    {
        assert!(
            Instant::now() < deadline,
            "the switch did not finish in time"
        );
        harness.step();
    }
}

fn confirmed_registration(
    context: BackendTaskContext,
    network: Network,
    saved: bool,
) -> TaskResult {
    use dash_evo_tool::model::token_creator::TokenDraft;
    use dash_evo_tool::model::token_creator::contract::canonical_contract;
    use dash_evo_tool::model::token_creator::registration::{
        RegistrationOutcome, RegistrationRecord, RegistrationStatus,
    };
    use dash_sdk::dpp::data_contract::accessors::{
        v0::DataContractV0Getters, v1::DataContractV1Getters,
    };
    use dash_sdk::dpp::serialization::PlatformSerializableWithPlatformVersion;
    use dash_sdk::dpp::version::PlatformVersion;

    let version = PlatformVersion::latest();
    let owner = Identifier::from([0x61; 32]);
    let params = TokenDraft::example(false)
        .parse(owner, network, version, 0)
        .unwrap();
    let contract = canonical_contract(owner, 7, params, version).unwrap();
    TaskResult::Success {
        context,
        result: Box::new(BackendTaskSuccessResult::TokenCreationOutcome(Box::new(
            RegistrationOutcome {
                record: RegistrationRecord {
                    attempt_id: [0x62; 32],
                    network,
                    owner,
                    contract_id: contract.id(),
                    token_id: contract.token_id(0).unwrap(),
                    nonce: 7,
                    key_id: 1,
                    protocol_version: version.protocol_version,
                    contract_bytes: contract
                        .serialize_to_bytes_with_platform_version(version)
                        .unwrap(),
                    alias: "Fixture".into(),
                    status: RegistrationStatus::Confirmed,
                },
                local_cache_saved: saved,
                journal_saved: saved,
            },
        ))),
    }
}

#[test]
fn contract_breadcrumb_returns_to_the_same_token_receipt() {
    in_app(|| {
        let mut h = mount_app(RootScreenType::RootScreenTokenCreator);
        h.set_size(egui::vec2(1280.0, 1100.0));
        h.get_by_label("7  Review").click();
        h.run_steps(3);
        let network = h.state().current_app_context().network();
        let dispatch = token_creator(&mut h).begin_token_registration_for_test();
        h.state_mut().test_record_visible_dispatch(&dispatch);
        let result = confirmed_registration(dispatch, network, false);
        let TaskResult::Success {
            result: outcome, ..
        } = &result
        else {
            unreachable!()
        };
        let BackendTaskSuccessResult::TokenCreationOutcome(outcome) = outcome.as_ref() else {
            unreachable!()
        };
        let contract_id = outcome.record.contract_id;
        let receipt_id = format!("Contract ID: {contract_id}");
        deliver(&mut h, result);
        h.get_by_label(&receipt_id);

        // The opened screen's contract fetch must not reach the network.
        h.state_mut().test_capture_dispatches();
        h.get_by_label("Open contract").click();
        h.run_steps(3);
        assert_eq!(h.state().screen_stack.len(), 1);
        let fetched = h
            .state()
            .test_captured_dispatches()
            .iter()
            .filter_map(|(task, _)| match task {
                BackendTask::ContractTask(task) => match task.as_ref() {
                    ContractTask::FetchContracts(ids)
                    | ContractTask::FetchContractsWithDescriptions(ids) => Some(ids.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            fetched,
            vec![vec![contract_id]],
            "opening the contract fetches exactly the receipt's contract"
        );
        // Select the button in the same row as the contract breadcrumb, even
        // when the sidebar also offers a Token Creator destination.
        let prefix = receipt_id
            .trim_start_matches("Contract ID: ")
            .chars()
            .take(6)
            .collect::<String>();
        let contract = h.get_by_label(&format!("Contract {prefix}...")).rect();
        let crumb = h
            .get_all_by_label("Token Creator")
            .filter(|node| {
                node.rect().y_range().contains(contract.center().y)
                    && node.rect().right() <= contract.left()
            })
            .collect::<Vec<_>>();
        assert_eq!(crumb.len(), 1, "expected the Token Creator breadcrumb");
        crumb[0].click();
        h.run_steps(3);
        assert!(h.state().screen_stack.is_empty());
        assert_eq!(
            h.state().selected_main_screen,
            RootScreenType::RootScreenTokenCreator
        );
        h.get_by_label(&receipt_id);
        h.get_by_label("Restore local receipt · no payment");
    });
}

/// A token registration sent on one network whose outcome arrives after a
/// switch, while the Token Creator registers another token on the new
/// network, leaves that registration alone: a success neither completes it
/// nor raises a banner, and a failure neither ends its progress nor reaches
/// its screen. The failure is still reported by a banner, as for a closed
/// sender.
#[test]
fn a_registration_result_from_the_previous_network_leaves_the_token_creator_alone() {
    use dash_evo_tool::ui::components::message_banner::MessageBanner;
    use dash_evo_tool::ui::tokens::tokens_screen::TokenCreatorStatus;

    for fails in [false, true] {
        in_app(|| {
            let mut harness = mount_app(RootScreenType::RootScreenTokenCreator);
            let previous_network = harness.state().current_app_context().network();
            let previous = token_creator(&mut harness).begin_token_registration_for_test();
            harness.state_mut().test_record_visible_dispatch(&previous);

            switch_network(&mut harness);
            harness.state_mut().selected_main_screen = RootScreenType::RootScreenTokenCreator;
            harness.run_steps(3);
            let ctx = harness.ctx.clone();
            MessageBanner::clear_all_global(&ctx);
            let current_network = harness.state().current_app_context().network();
            let other_dispatch = token_creator(&mut harness).begin_token_registration_for_test();
            harness
                .state_mut()
                .test_record_visible_dispatch(&other_dispatch);
            let current = token_creator(&mut harness).begin_token_registration_for_test();
            harness.state_mut().test_record_visible_dispatch(&current);
            harness.run_steps(3);

            let late = if fails {
                TaskResult::Error {
                    context: previous,
                    error: TaskError::TaskManagerShuttingDown,
                }
            } else {
                confirmed_registration(previous, previous_network, true)
            };
            deliver(&mut harness, late);

            let creator = token_creator(&mut harness);
            assert_eq!(
                creator.token_creator_status_for_test(),
                TokenCreatorStatus::WaitingForResult,
                "the new network's registration is still waiting (fails: {fails})"
            );
            assert!(
                creator.token_registration_pending_for_test(),
                "its pending request stays (fails: {fails})"
            );
            let failure_reported = harness
                .query_all_by_label_contains(&TaskError::TaskManagerShuttingDown.to_string())
                .next()
                .is_some();
            assert_eq!(
                failure_reported, fails,
                "only the failure raises a banner, as for a closed sender"
            );
            let receipt_prompt = "Open Token Creator to view the saved receipt.";
            assert!(harness.query_by_label_contains(receipt_prompt).is_none());

            deliver(
                &mut harness,
                confirmed_registration(other_dispatch, current_network, true),
            );
            assert!(token_creator(&mut harness).token_registration_pending_for_test());

            MessageBanner::clear_all_global(&ctx);
            deliver(
                &mut harness,
                confirmed_registration(current, current_network, true),
            );
            assert_eq!(
                token_creator(&mut harness).token_creator_status_for_test(),
                TokenCreatorStatus::Complete
            );
            assert!(harness.query_by_label_contains(receipt_prompt).is_some());
        });
    }
}

/// A failed registration reaches the Token Creator that sent it: the creator
/// leaves its wait in the error state and clears its pending request, while the
/// failure itself is reported by a banner.
#[test]
fn a_failed_registration_puts_the_token_creator_in_its_error_state() {
    use dash_evo_tool::ui::components::message_banner::MessageBanner;
    use dash_evo_tool::ui::tokens::tokens_screen::TokenCreatorStatus;
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenTokenCreator);
        harness.run_steps(3);
        let ctx = harness.ctx.clone();
        MessageBanner::clear_all_global(&ctx);
        let registration = token_creator(&mut harness).begin_token_registration_for_test();
        harness
            .state_mut()
            .test_record_visible_dispatch(&registration);
        harness.run_steps(3);

        deliver(
            &mut harness,
            TaskResult::Error {
                context: registration,
                error: TaskError::TaskManagerShuttingDown,
            },
        );

        let creator = token_creator(&mut harness);
        assert_eq!(
            creator.token_creator_status_for_test(),
            TokenCreatorStatus::Error
        );
        assert!(!creator.token_registration_pending_for_test());
        assert!(
            harness
                .query_all_by_label_contains(&TaskError::TaskManagerShuttingDown.to_string())
                .next()
                .is_some(),
            "the failure is reported by a banner"
        );
    });
}

/// A scheduled-vote sweep that ran on the previous network reaches no screen
/// of the new one when it ends after a switch. The Token Creator, in view and
/// registering a token on the new network, keeps its pending request through
/// the sweep's failure and its completion. The failure is still reported by
/// a banner.
#[test]
fn a_scheduled_vote_sweep_from_the_previous_network_stays_off_the_new_network() {
    use dash_evo_tool::ui::components::message_banner::MessageBanner;
    use dash_evo_tool::ui::tokens::tokens_screen::TokenCreatorStatus;
    for fails in [false, true] {
        in_app(|| {
            let mut harness = mount_app(RootScreenType::RootScreenTokenCreator);
            let previous_network = harness.state().current_app_context().network();

            switch_network(&mut harness);
            harness.state_mut().selected_main_screen = RootScreenType::RootScreenTokenCreator;
            harness.run_steps(3);
            let ctx = harness.ctx.clone();
            MessageBanner::clear_all_global(&ctx);
            let current = token_creator(&mut harness).begin_token_registration_for_test();
            harness.state_mut().test_record_visible_dispatch(&current);
            harness.run_steps(3);

            let context = BackendTaskContext::ScheduledVoteSweep {
                network: previous_network,
            };
            let failure = || TaskError::ScheduledVoteSweepFailed {
                network: previous_network,
                source: Box::new(TaskError::TaskManagerShuttingDown),
            };
            let late = if fails {
                TaskResult::Error {
                    context,
                    error: failure(),
                }
            } else {
                TaskResult::Success {
                    context,
                    result: Box::new(BackendTaskSuccessResult::ScheduledVoteSweepCompleted {
                        network: previous_network,
                        preserve_eligibility_since_ms: None,
                    }),
                }
            };
            deliver(&mut harness, late);

            let creator = token_creator(&mut harness);
            assert_eq!(
                creator.token_creator_status_for_test(),
                TokenCreatorStatus::WaitingForResult,
                "the new network's registration is still waiting (fails: {fails})"
            );
            assert!(
                creator.token_registration_pending_for_test(),
                "its pending request stays (fails: {fails})"
            );
            let failure_reported = harness
                .query_all_by_label_contains(&failure().to_string())
                .next()
                .is_some();
            assert_eq!(failure_reported, fails, "only the failure raises a banner");
        });
    }
}

fn votes_panel(
    harness: &mut App,
) -> &mut dash_evo_tool::ui::dpns::dpns_contested_names_screen::DPNSScreen {
    match harness
        .state_mut()
        .main_screens
        .get_mut(&RootScreenType::RootScreenMasternodes)
    {
        Some(Screen::MasternodesScreen(screen)) => screen.votes_mut(),
        _ => panic!("the Masternodes screen is open"),
    }
}

/// A contest refresh the voting panel sent on the previous network ends
/// with that network: when its result arrives after a switch, the panel's
/// own refresh on the new network keeps running, whether the panel is in
/// view or hidden behind another root screen. That refresh still ends on
/// its own failure.
#[test]
fn a_previous_network_contest_refresh_ending_leaves_the_new_refresh_running() {
    for in_view in [true, false] {
        in_app(|| {
            let mut harness = mount_app(RootScreenType::RootScreenMasternodes);
            let previous = votes_panel(&mut harness).begin_contest_refresh_for_test();
            harness.state_mut().test_record_visible_dispatch(&previous);

            switch_network(&mut harness);
            harness.state_mut().selected_main_screen = RootScreenType::RootScreenMasternodes;
            harness.run_steps(3);
            let current = votes_panel(&mut harness).begin_contest_refresh_for_test();
            harness.state_mut().test_record_visible_dispatch(&current);
            if !in_view {
                harness.state_mut().selected_main_screen =
                    RootScreenType::RootScreenWalletsBalances;
            }
            harness.run_steps(3);

            deliver(
                &mut harness,
                TaskResult::Success {
                    context: previous,
                    result: Box::new(BackendTaskSuccessResult::None),
                },
            );
            assert!(
                votes_panel(&mut harness).contest_refresh_in_progress_for_test(),
                "the previous network's refresh leaves the new one running (in view: {in_view})"
            );
            assert!(
                votes_panel(&mut harness).contest_refresh_banner_live_for_test(),
                "the new refresh keeps its progress banner (in view: {in_view})"
            );

            deliver(
                &mut harness,
                TaskResult::Error {
                    context: current,
                    error: TaskError::TaskManagerShuttingDown,
                },
            );
            assert!(
                !votes_panel(&mut harness).contest_refresh_in_progress_for_test(),
                "the new refresh still ends on its own failure (in view: {in_view})"
            );
            assert!(
                !votes_panel(&mut harness).contest_refresh_banner_live_for_test(),
                "its own failure takes its progress banner down (in view: {in_view})"
            );
        });
    }
}

/// A contest refresh the voting panel sent on the previous network reaches
/// no screen of the new one. Neither its mid-task "contests refreshed"
/// result nor its dispatch's final result ends the panel's own refresh on
/// the new network, whether the panel is in view or hidden behind another
/// root screen. The same mid-task result for the active network still ends
/// that refresh.
#[test]
fn a_contest_refresh_from_the_previous_network_leaves_the_voting_panel_alone() {
    for in_view in [true, false] {
        in_app(|| {
            let mut harness = mount_app(RootScreenType::RootScreenMasternodes);
            let previous_network = harness.state().current_app_context().network();
            let previous = votes_panel(&mut harness).begin_contest_refresh_for_test();
            harness.state_mut().test_record_visible_dispatch(&previous);

            switch_network(&mut harness);
            let current_network = harness.state().current_app_context().network();
            harness.state_mut().selected_main_screen = RootScreenType::RootScreenMasternodes;
            harness.run_steps(3);
            let current = votes_panel(&mut harness).begin_contest_refresh_for_test();
            harness.state_mut().test_record_visible_dispatch(&current);
            if !in_view {
                harness.state_mut().selected_main_screen =
                    RootScreenType::RootScreenWalletsBalances;
            }
            harness.run_steps(3);

            let refreshed = |network| TaskResult::Success {
                context: BackendTaskContext::Unknown,
                result: Box::new(BackendTaskSuccessResult::RefreshedDpnsContests { network }),
            };
            // The previous network's refresh ends as a refresh does: the
            // mid-task result first, then the dispatch's final one.
            deliver(&mut harness, refreshed(previous_network));
            deliver(
                &mut harness,
                TaskResult::Success {
                    context: previous,
                    result: Box::new(BackendTaskSuccessResult::None),
                },
            );
            assert!(
                votes_panel(&mut harness).contest_refresh_in_progress_for_test(),
                "the previous network's refresh leaves the new one running (in view: {in_view})"
            );
            assert!(
                votes_panel(&mut harness).contest_refresh_banner_live_for_test(),
                "the new refresh keeps its progress banner (in view: {in_view})"
            );

            // Its mid-task result only reloads the data: this network's older
            // refresh sends the same one, so it cannot end the wait.
            deliver(&mut harness, refreshed(current_network));
            assert!(
                votes_panel(&mut harness).contest_refresh_in_progress_for_test(),
                "a mid-task result ends nothing (in view: {in_view})"
            );

            deliver(
                &mut harness,
                TaskResult::Success {
                    context: current,
                    result: Box::new(BackendTaskSuccessResult::None),
                },
            );
            assert!(
                !votes_panel(&mut harness).contest_refresh_in_progress_for_test(),
                "the refresh's own result ends it (in view: {in_view})"
            );
            assert!(
                !votes_panel(&mut harness).contest_refresh_banner_live_for_test(),
                "and takes its progress banner down (in view: {in_view})"
            );
        });
    }
}

/// Testnet to Mainnet and back, with the first Testnet refresh still running:
/// its late result names the active network, so only the dispatch can tell the
/// two refreshes apart. It must leave the new refresh running.
#[test]
fn a_late_contest_refresh_after_returning_to_a_network_leaves_the_new_refresh_running() {
    for in_view in [true, false] {
        in_app(|| {
            let mut harness = mount_app(RootScreenType::RootScreenMasternodes);
            let network = harness.state().current_app_context().network();
            let old = votes_panel(&mut harness).begin_contest_refresh_for_test();
            harness.state_mut().test_record_visible_dispatch(&old);

            switch_network(&mut harness);
            switch_network(&mut harness);
            assert_eq!(harness.state().current_app_context().network(), network);
            harness.state_mut().selected_main_screen = RootScreenType::RootScreenMasternodes;
            harness.run_steps(3);
            let new = votes_panel(&mut harness).begin_contest_refresh_for_test();
            harness.state_mut().test_record_visible_dispatch(&new);
            if !in_view {
                harness.state_mut().selected_main_screen =
                    RootScreenType::RootScreenWalletsBalances;
            }
            harness.run_steps(3);

            deliver(
                &mut harness,
                TaskResult::Success {
                    context: BackendTaskContext::Unknown,
                    result: Box::new(BackendTaskSuccessResult::RefreshedDpnsContests { network }),
                },
            );
            assert!(
                votes_panel(&mut harness).contest_refresh_in_progress_for_test(),
                "the old refresh's late result leaves the new one running (in view: {in_view})"
            );
            assert!(
                votes_panel(&mut harness).contest_refresh_banner_live_for_test(),
                "and its progress banner (in view: {in_view})"
            );

            deliver(
                &mut harness,
                TaskResult::Success {
                    context: old,
                    result: Box::new(BackendTaskSuccessResult::None),
                },
            );
            assert!(
                votes_panel(&mut harness).contest_refresh_in_progress_for_test(),
                "so does the old refresh's own end (in view: {in_view})"
            );

            deliver(
                &mut harness,
                TaskResult::Success {
                    context: new,
                    result: Box::new(BackendTaskSuccessResult::None),
                },
            );
            assert!(
                !votes_panel(&mut harness).contest_refresh_in_progress_for_test(),
                "the new refresh's own result ends it (in view: {in_view})"
            );
            assert!(
                !votes_panel(&mut harness).contest_refresh_banner_live_for_test(),
                "and takes its progress banner down (in view: {in_view})"
            );
        });
    }
}

/// Load the HD wallet grown from `seed` on `app_context`'s network. The same
/// wallet is loaded on every network it is used on, so a push naming its seed
/// finds a copy on each.
fn insert_wallet(app_context: &AppContext, seed: [u8; 64]) -> WalletSeedHash {
    use dash_evo_tool::model::wallet::Wallet;
    let wallet =
        Wallet::new_from_seed(seed, app_context.network(), None, None).expect("wallet fixture");
    let seed_hash = wallet.seed_hash();
    app_context
        .wallet_context()
        .insert_test_wallet(seed_hash, Arc::new(RwLock::new(wallet)));
    seed_hash
}

/// The platform-address balances cached on the wallet `seed_hash` of
/// `app_context`'s network.
fn platform_balances(app_context: &AppContext, seed_hash: WalletSeedHash) -> Vec<u64> {
    let wallets = app_context.wallet_context().wallets();
    let wallet = wallets
        .get(&seed_hash)
        .expect("the wallet is loaded")
        .read()
        .expect("wallet lock");
    wallet
        .platform_address_info
        .values()
        .map(|info| info.balance)
        .collect()
}

/// A platform-address balance push the previous network's wallet backend
/// sends after a switch lands in that network's wallet and leaves the same
/// wallet on the new network alone.
#[test]
fn a_balance_push_from_the_previous_network_updates_only_that_networks_wallet() {
    use dash_evo_tool::model::wallet::PlatformAddressEntry;
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenWalletsBalances);
        let previous = harness.state().current_app_context().clone();
        let seed = dash_evo_tool::test_support::keys::seed();
        let seed_hash = insert_wallet(&previous, seed);
        switch_network(&mut harness);
        let current = harness.state().current_app_context().clone();
        assert_eq!(
            insert_wallet(&current, seed),
            seed_hash,
            "one wallet, loaded on both networks"
        );

        deliver(
            &mut harness,
            TaskResult::Success {
                context: BackendTaskContext::WalletSync {
                    network: previous.network(),
                },
                result: Box::new(BackendTaskSuccessResult::PlatformAddressSyncPushed {
                    updates: vec![(
                        seed_hash,
                        vec![PlatformAddressEntry {
                            hash: [0x77; 20],
                            balance: 1_234,
                            nonce: 1,
                            account: 0,
                            index: None,
                        }],
                    )],
                }),
            },
        );

        assert_eq!(
            platform_balances(&previous, seed_hash),
            vec![1_234],
            "the push lands in the wallet of the network that synced"
        );
        assert!(
            platform_balances(&current, seed_hash).is_empty(),
            "the same wallet on the new network is left alone"
        );
    });
}

/// A user identity on `network`, enough for Add Funds to open on it.
fn identity_on(network: Network) -> dash_evo_tool::model::qualified_identity::QualifiedIdentity {
    use dash_evo_tool::model::qualified_identity::encrypted_key_storage::KeyStorage;
    use dash_evo_tool::model::qualified_identity::{
        IdentityStatus, IdentityType, QualifiedIdentity,
    };
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::dpp::version::PlatformVersion;
    QualifiedIdentity {
        identity: Identity::create_basic_identity(
            Identifier::from([0x5d; 32]),
            PlatformVersion::latest(),
        )
        .expect("basic identity"),
        associated_voter_identity: None,
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: IdentityType::User,
        alias: Some("Deposit fixture".to_string()),
        private_keys: KeyStorage::default(),
        dpns_names: vec![],
        associated_wallets: std::collections::BTreeMap::new(),
        secret_access: None,
        wallet_index: None,
        top_ups: std::collections::BTreeMap::new(),
        status: IdentityStatus::Active,
        network,
    }
}

fn add_funds(
    harness: &mut App,
) -> &mut dash_evo_tool::ui::identity::top_up_identity_screen::TopUpIdentityScreen {
    match harness.state_mut().screen_stack.last_mut() {
        Some(Screen::TopUpIdentityScreen(screen)) => screen,
        _ => panic!("Add Funds is the visible screen"),
    }
}

/// A payment of one DASH to `address`, as the wallet backend of `network`
/// reports it.
fn deposit_seen_on(network: Network, address: &Address) -> TaskResult {
    use dash_evo_tool::backend_task::core::CoreItem;
    use dash_sdk::dpp::dashcore::{OutPoint, Transaction, TxOut};
    TaskResult::Success {
        context: BackendTaskContext::WalletSync { network },
        result: Box::new(BackendTaskSuccessResult::CoreItem(
            CoreItem::ReceivedAvailableUTXOTransaction(
                Transaction {
                    version: 3,
                    lock_time: 0,
                    input: Vec::new(),
                    output: Vec::new(),
                    special_transaction_payload: None,
                },
                vec![(
                    OutPoint::null(),
                    TxOut {
                        value: 100_000_000,
                        script_pubkey: address.script_pubkey(),
                    },
                    address.clone(),
                )],
            ),
        )),
    }
}

/// A deposit the previous network's wallet backend sees after a switch does
/// not advance an Add Funds form waiting for a deposit on the new network.
/// The new network's own deposit does.
#[test]
fn a_deposit_seen_by_the_previous_network_leaves_the_new_networks_add_funds_waiting() {
    use dash_evo_tool::ui::identity::top_up_identity_screen::TopUpIdentityScreen;
    use dash_sdk::dpp::dashcore::PublicKey;
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let previous_network = harness.state().current_app_context().network();
        switch_network(&mut harness);
        let app_context = harness.state().current_app_context().clone();
        let network = app_context.network();
        let address = Address::p2pkh(
            &PublicKey::from_slice(&[0x02; 33]).expect("public key"),
            network,
        );
        let mut screen = TopUpIdentityScreen::new(identity_on(network), &app_context);
        screen.await_deposit_for_test(address.clone());
        harness
            .state_mut()
            .screen_stack
            .push(Screen::TopUpIdentityScreen(screen));
        harness.run_steps(3);

        deliver(&mut harness, deposit_seen_on(previous_network, &address));
        assert!(
            add_funds(&mut harness).is_waiting_on_funds_for_test(),
            "the previous network's deposit leaves the form waiting"
        );

        deliver(&mut harness, deposit_seen_on(network, &address));
        assert!(
            !add_funds(&mut harness).is_waiting_on_funds_for_test(),
            "the new network's own deposit advances the form"
        );
    });
}

fn add_existing(
    harness: &mut App,
) -> &mut dash_evo_tool::ui::identity::add_existing_identity_screen::AddExistingIdentityScreen {
    harness
        .state_mut()
        .screen_stack
        .iter_mut()
        .find_map(|screen| match screen {
            Screen::AddExistingIdentityScreen(form) => Some(form),
            _ => None,
        })
        .expect("the Load Identity form is open")
}

/// Open the Load Identity form and start its wallet search, recorded as the
/// form's dispatch. Returns the dispatch.
fn searching_form(harness: &mut App) -> BackendTaskContext {
    let (wallet, _) = open_wallet_search(harness);
    start_identity_search(
        harness,
        dash_evo_tool::backend_task::identity::IdentityTask::SearchIdentitiesUpToIndex(wallet, 5),
    )
}

fn open_wallet_search(
    harness: &mut App,
) -> (dash_evo_tool::model::wallet::WalletArcRef, WalletSeedHash) {
    let app_context = harness.state().current_app_context().clone();
    let hash = insert_wallet(&app_context, dash_evo_tool::test_support::keys::seed());
    let wallet = app_context.wallet_context().hd_wallet(&hash).unwrap();
    harness
        .state_mut()
        .screen_stack
        .push(ScreenType::AddExistingIdentity.create_screen(&app_context));
    (wallet.into(), hash)
}

fn start_identity_search(
    harness: &mut App,
    task: dash_evo_tool::backend_task::identity::IdentityTask,
) -> BackendTaskContext {
    let request = add_existing(harness).begin_search_for_test(task);
    harness.state_mut().test_record_visible_dispatch(&request);
    harness.run_steps(3);
    request
}

#[test]
fn superseded_wallet_search_cannot_replace_the_new_search_on_the_same_wallet() {
    use dash_evo_tool::backend_task::identity::IdentityTask;
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let network = harness.state().current_app_context().network();
        let (wallet, hash) = open_wallet_search(&mut harness);
        let index = start_identity_search(
            &mut harness,
            IdentityTask::SearchIdentityFromWallet(wallet.clone(), 4),
        );
        let found = start_identity_search(
            &mut harness,
            IdentityTask::SearchIdentitiesUpToIndex(wallet.clone(), 3),
        );
        let scan = start_identity_search(
            &mut harness,
            IdentityTask::SearchIdentitiesUpToIndex(wallet.clone(), 5),
        );
        let current = start_identity_search(
            &mut harness,
            IdentityTask::SearchIdentityFromWallet(wallet, 9),
        );
        let current_progress = add_existing(&mut harness)
            .search_banner_text_for_test()
            .unwrap();
        let index_error = TaskError::WalletIdentityNotFound {
            identity_index: 4,
            auth_key_count: 5,
            wallet_seed_hash: hash,
        };
        let old_index_message = index_error.to_string();
        for stale in [
            search_progress(&scan, network, 3),
            TaskResult::Error {
                context: scan,
                error: TaskError::NoWalletIdentitiesFound {
                    wallet_seed_hash: hash,
                    max_index: 5,
                },
            },
            TaskResult::Error {
                context: index,
                error: index_error,
            },
            search_found(found),
        ] {
            deliver(&mut harness, stale);
            assert!(
                add_existing(&mut harness).is_searching_for_test(),
                "a superseded result ended the current search"
            );
            assert_eq!(
                add_existing(&mut harness)
                    .search_banner_text_for_test()
                    .as_deref(),
                Some(current_progress.as_str()),
                "the current search must keep its own progress"
            );
        }
        assert!(
            harness
                .query_by_label_contains(&old_index_message)
                .is_none()
        );
        let error = TaskError::WalletIdentityNotFound {
            identity_index: 9,
            auth_key_count: 5,
            wallet_seed_hash: hash,
        };
        let message = error.to_string();
        deliver(
            &mut harness,
            TaskResult::Error {
                context: current,
                error,
            },
        );
        assert!(!add_existing(&mut harness).is_searching_for_test());
        assert!(
            harness.query_by_label_contains(&message).is_none(),
            "an empty index search raised a global error"
        );
    });
}

/// A progress report the search `request` sends from `network` at `step`.
fn search_progress(request: &BackendTaskContext, network: Network, step: u32) -> TaskResult {
    TaskResult::Success {
        context: BackendTaskContext::Interim {
            network,
            request: Box::new(request.clone()),
        },
        result: Box::new(BackendTaskSuccessResult::Progress {
            message: format!("Searching wallet identity index {step} of about 20."),
            current: step,
            total: 20,
        }),
    }
}

/// Whether a banner shows a search progress report. Other banners, such as
/// the connection banner that chain sync raises on its own after a switch,
/// may come and go at any time and say nothing about progress routing.
fn search_progress_banner_shown(harness: &App) -> bool {
    harness
        .query_by_label_contains("Searching wallet identity index")
        .is_some()
}

fn search_found(request: BackendTaskContext) -> TaskResult {
    TaskResult::Success {
        context: request,
        result: Box::new(BackendTaskSuccessResult::IdentitiesLoaded { count: 1 }),
    }
}

/// A progress report of a wallet search reaches the form that started it
/// while another screen covers it, updating its banner, and ends nothing:
/// the form keeps waiting and the search's sender stays on record until the
/// search's own result arrives.
#[test]
fn a_progress_report_reaches_the_covered_form_that_started_the_search_and_ends_nothing() {
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let network = harness.state().current_app_context().network();
        let request = searching_form(&mut harness);
        cover_with_registration(&mut harness);

        deliver(&mut harness, search_progress(&request, network, 2));
        let banner = add_existing(&mut harness).search_banner_text_for_test();
        assert!(
            banner
                .as_deref()
                .is_some_and(|text| text.contains("index 2 of")),
            "the covered form shows the search's progress, got {banner:?}"
        );
        assert!(
            add_existing(&mut harness).is_searching_for_test(),
            "progress leaves the form waiting"
        );
        assert_eq!(
            harness.state().test_dispatch_owner_count(),
            1,
            "progress leaves the search's sender on record"
        );

        deliver(&mut harness, search_found(request));
        assert!(
            !add_existing(&mut harness).is_searching_for_test(),
            "the search's own result ends the wait"
        );
        assert_eq!(harness.state().test_dispatch_owner_count(), 0);
    });
}

/// A progress report of a search whose form was closed reaches no screen and
/// raises no banner, and the search's sender stays on record until its own
/// result arrives.
#[test]
fn a_progress_report_of_a_closed_form_raises_no_banner_and_ends_nothing() {
    use dash_evo_tool::ui::components::MessageBanner;
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let app_context = harness.state().current_app_context().clone();
        let request = searching_form(&mut harness);
        deliver(
            &mut harness,
            search_progress(&request, app_context.network(), 1),
        );
        assert!(
            search_progress_banner_shown(&harness),
            "the open form shows the search's progress"
        );
        harness.state_mut().screen_stack.pop();
        MessageBanner::clear_all_global(app_context.egui_ctx());
        harness.run_steps(3);

        deliver(
            &mut harness,
            search_progress(&request, app_context.network(), 2),
        );
        assert!(
            !search_progress_banner_shown(&harness),
            "a closed form's progress raises no banner"
        );
        assert_eq!(
            harness.state().test_dispatch_owner_count(),
            1,
            "progress leaves the search's sender on record"
        );

        deliver(&mut harness, search_found(request));
        assert_eq!(harness.state().test_dispatch_owner_count(), 0);
    });
}

/// A progress report of a search started on the previous network, arriving
/// after a switch, leaves a Load Identity form opened on the new network
/// alone and raises no banner. The search's sender stays on record until its
/// own result ends it.
#[test]
fn a_progress_report_from_the_previous_network_leaves_the_new_networks_form_alone() {
    use dash_evo_tool::ui::components::MessageBanner;
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenIdentityHub);
        let previous_network = harness.state().current_app_context().network();
        let request = searching_form(&mut harness);
        deliver(&mut harness, search_progress(&request, previous_network, 1));
        assert!(
            search_progress_banner_shown(&harness),
            "before the switch, the form shows the search's progress"
        );

        switch_network(&mut harness);
        let app_context = harness.state().current_app_context().clone();
        harness.state_mut().screen_stack.clear();
        harness
            .state_mut()
            .screen_stack
            .push(ScreenType::AddExistingIdentity.create_screen(&app_context));
        MessageBanner::clear_all_global(app_context.egui_ctx());
        harness.run_steps(3);

        deliver(&mut harness, search_progress(&request, previous_network, 2));
        assert!(
            !add_existing(&mut harness).is_searching_for_test(),
            "the previous network's progress leaves the new form idle"
        );
        assert_eq!(
            add_existing(&mut harness).search_banner_text_for_test(),
            None,
            "the new form shows no progress of the previous network's search"
        );
        assert!(
            !search_progress_banner_shown(&harness),
            "the previous network's progress raises no banner"
        );
        assert_eq!(
            harness.state().test_dispatch_owner_count(),
            1,
            "progress ends nothing: the search's sender stays on record"
        );

        deliver(&mut harness, search_found(request));
        assert_eq!(
            harness.state().test_dispatch_owner_count(),
            0,
            "the search's own result ends it"
        );
        assert!(!add_existing(&mut harness).is_searching_for_test());
    });
}

/// One sub-query of a contest refresh failing reports the failure without
/// ending the refresh: the voting panel keeps its refresh running and its
/// sender stays on record. A failure of the previous network's refresh,
/// arriving after a switch, raises no banner either.
#[test]
fn a_sub_query_failure_of_a_contest_refresh_ends_nothing_and_stays_on_its_network() {
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenMasternodes);
        let previous_network = harness.state().current_app_context().network();
        let previous = votes_panel(&mut harness).begin_contest_refresh_for_test();
        harness.state_mut().test_record_visible_dispatch(&previous);

        switch_network(&mut harness);
        let current_network = harness.state().current_app_context().network();
        harness.state_mut().selected_main_screen = RootScreenType::RootScreenMasternodes;
        harness.run_steps(3);
        let current = votes_panel(&mut harness).begin_contest_refresh_for_test();
        harness.state_mut().test_record_visible_dispatch(&current);
        harness.run_steps(3);
        assert_eq!(harness.state().test_dispatch_owner_count(), 2);

        let failed_step = |network, request: &BackendTaskContext| TaskResult::Error {
            context: BackendTaskContext::Interim {
                network,
                request: Box::new(request.clone()),
            },
            error: TaskError::NoIdentitiesFound,
        };
        let failure_text = TaskError::NoIdentitiesFound.to_string();

        deliver(&mut harness, failed_step(previous_network, &previous));
        assert!(
            harness.query_by_label_contains(&failure_text).is_none(),
            "the previous network's failed step raises no banner"
        );
        assert!(
            votes_panel(&mut harness).contest_refresh_in_progress_for_test(),
            "the new network's refresh keeps running"
        );
        assert_eq!(harness.state().test_dispatch_owner_count(), 2);

        deliver(&mut harness, failed_step(current_network, &current));
        assert!(
            harness.query_by_label_contains(&failure_text).is_some(),
            "the active network's failed step is reported"
        );
        assert!(
            votes_panel(&mut harness).contest_refresh_in_progress_for_test(),
            "a failed step does not end the refresh"
        );
        assert!(
            votes_panel(&mut harness).contest_refresh_banner_live_for_test(),
            "a failed step leaves the refresh's progress banner up"
        );
        assert_eq!(
            harness.state().test_dispatch_owner_count(),
            2,
            "a failed step leaves both refreshes on record"
        );

        deliver(
            &mut harness,
            TaskResult::Error {
                context: current,
                error: TaskError::TaskManagerShuttingDown,
            },
        );
        assert!(
            !votes_panel(&mut harness).contest_refresh_in_progress_for_test(),
            "the refresh's own failure ends it"
        );
        assert_eq!(harness.state().test_dispatch_owner_count(), 1);
    });
}

/// A sub-query failure of an older contest refresh, arriving while a newer
/// refresh on the same network runs, is reported and leaves the newer
/// refresh's wait and progress banner alone. Only the newer refresh's own
/// result takes its banner down.
#[test]
fn an_older_refreshs_failed_step_leaves_the_newer_refreshs_banner_up() {
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenMasternodes);
        let network = harness.state().current_app_context().network();
        let older = votes_panel(&mut harness).begin_contest_refresh_for_test();
        harness.state_mut().test_record_visible_dispatch(&older);
        let newer = votes_panel(&mut harness).begin_contest_refresh_for_test();
        harness.state_mut().test_record_visible_dispatch(&newer);
        harness.run_steps(3);
        assert!(votes_panel(&mut harness).contest_refresh_banner_live_for_test());

        deliver(
            &mut harness,
            TaskResult::Error {
                context: BackendTaskContext::Interim {
                    network,
                    request: Box::new(older),
                },
                error: TaskError::NoIdentitiesFound,
            },
        );
        assert!(
            harness
                .query_by_label_contains(&TaskError::NoIdentitiesFound.to_string())
                .is_some(),
            "the older refresh's failed step is reported"
        );
        assert!(
            votes_panel(&mut harness).contest_refresh_in_progress_for_test(),
            "the newer refresh keeps running"
        );
        assert!(
            votes_panel(&mut harness).contest_refresh_banner_live_for_test(),
            "the newer refresh keeps its progress banner"
        );

        deliver(
            &mut harness,
            TaskResult::Success {
                context: newer,
                result: Box::new(BackendTaskSuccessResult::None),
            },
        );
        assert!(!votes_panel(&mut harness).contest_refresh_in_progress_for_test());
        assert!(
            !votes_panel(&mut harness).contest_refresh_banner_live_for_test(),
            "the newer refresh's own result takes its banner down"
        );
    });
}

/// A wallet identity search refused because the network was not ready keeps
/// its banner while that state lasts, and loses it once readiness moves on,
/// so a refusal for stopped sync does not outlive a reconnect.
#[test]
fn a_wallet_search_refusal_banner_goes_once_readiness_moves_on() {
    use dash_evo_tool::backend_task::identity::IdentityTask;
    use dash_evo_tool::model::spv_status::SpvStatus;
    for (refusal, refused_at, moved_on) in [
        (
            TaskError::WalletIdentityDiscoverySyncStopped,
            SpvStatus::Stopped,
            SpvStatus::Syncing,
        ),
        (
            TaskError::WalletIdentityDiscoveryNotReady,
            SpvStatus::Syncing,
            SpvStatus::Stopped,
        ),
    ] {
        in_app(|| {
            let mut harness = mount_app(RootScreenType::RootScreenWalletsBalances);
            let app_context = harness.state().current_app_context().clone();
            app_context.connection_status().set_spv_status(refused_at);
            harness.run_steps(3);
            let message = refusal.to_string();
            deliver(
                &mut harness,
                TaskResult::Error {
                    context: BackendTaskContext::for_dispatch_for_test(&BackendTask::IdentityTask(
                        IdentityTask::RefreshMyUsernameRequests,
                    )),
                    error: refusal,
                },
            );
            harness.run_steps(3);
            assert!(
                harness.query_by_label_contains(&message).is_some(),
                "the refusal stays reported while the network is {refused_at:?}"
            );

            app_context.connection_status().set_spv_status(moved_on);
            harness.run_steps(3);
            assert!(
                harness.query_by_label_contains(&message).is_none(),
                "the refusal goes once the network is {moved_on:?}"
            );
        });
    }
}

#[test]
fn pending_shield_completion_leaves_an_unsent_form_alone() {
    in_app(|| {
        let mut harness = mount_app(RootScreenType::RootScreenWalletsBalances);
        let dispatch = harness.state_mut().test_pending_shield_dispatch();
        let form = Screen::WalletSendScreen(send_form(&harness));
        harness.state_mut().screen_stack.push(form);
        harness.run_steps(3);
        deliver(
            &mut harness,
            TaskResult::Success {
                context: dispatch,
                result: Box::new(BackendTaskSuccessResult::ShieldedFromAssetLock {
                    seed_hash: [0; 32],
                    amount: None,
                }),
            },
        );
        assert_eq!(
            harness.query_all_by_label_contains("Send Another").count(),
            0
        );
    });
}
