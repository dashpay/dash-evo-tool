//! User notifications for token task outcomes.
use crate::backend_task::error::TaskError;
use crate::backend_task::{BackendTaskContext, BackendTaskSuccessResult, CacheUpdate};
use crate::ui::contracts_documents::task_feedback::show_contract_save_warning;
use crate::ui::task_feedback::{DomainFeedback, Feedback};
use crate::ui::{MessageType, components::MessageBanner};

/// The token domain's reactions. A token send whose form is gone is
/// confirmed by a banner, since no form is left to show its success.
pub(crate) struct TokensFeedback;

impl DomainFeedback for TokensFeedback {
    fn on_error(
        &self,
        _feedback: &Feedback<'_>,
        context: &BackendTaskContext,
        error: &TaskError,
    ) -> bool {
        let quiet = *context.operation() == BackendTaskContext::TokenBalanceRefreshAfterOperation;
        if quiet {
            tracing::debug!(
                ?error,
                "Token balance refresh after a token operation failed; the next refresh reads the balances"
            );
        }
        quiet
    }

    fn on_success(
        &self,
        feedback: &Feedback<'_>,
        _context: &BackendTaskContext,
        result: &BackendTaskSuccessResult,
    ) -> Vec<CacheUpdate> {
        if let BackendTaskSuccessResult::TokenCreationOutcome(outcome) = result
            && outcome.record.network == feedback.active_network
        {
            use crate::model::token_creator::registration::RegistrationStatus;
            let (text, kind) = if outcome.record.status == RegistrationStatus::Confirmed {
                (
                    "The token was created. Open Token Creator to view the saved receipt.",
                    MessageType::Success,
                )
            } else {
                (
                    "Token creation is not yet confirmed. Open Token Creator and check its status before making another attempt.",
                    MessageType::Info,
                )
            };
            MessageBanner::set_global(feedback.ctx, text, kind).disable_auto_dismiss();
        }
        if let BackendTaskSuccessResult::RegisteredTokenContract {
            save_warning,
            earlier_version,
        } = result
        {
            match (save_warning, earlier_version) {
                (Some(warning), true) => {
                    let contract_id = warning.contract_id();
                    let banner = MessageBanner::set_global(
                        feedback.ctx,
                        format!(
                            "Your token was created from your earlier attempt, so your latest changes are not in it, and it could not be saved on this device. To see it, open Tokens, choose Import Token and enter contract ID {contract_id}."
                        ),
                        MessageType::Warning,
                    );
                    banner.with_details(warning);
                    banner.disable_auto_dismiss();
                }
                (Some(warning), false) => show_contract_save_warning(feedback.ctx, warning),
                (None, true) => {
                    MessageBanner::set_global(
                        feedback.ctx,
                        "Your token was created from your earlier attempt, so your latest changes are not in it. Open Tokens to see the token as it was created.",
                        MessageType::Info,
                    )
                    .disable_auto_dismiss();
                }
                (None, false) => {}
            }
        }
        if feedback.delivery.sender_gone
            && let BackendTaskSuccessResult::TransferredTokens(_) = result
        {
            MessageBanner::set_global(
                feedback.ctx,
                "Tokens sent successfully.",
                MessageType::Success,
            );
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::components::message_banner::global_banner_texts;
    use crate::ui::task_feedback::ResultDelivery;

    fn react(ctx: &egui::Context, result: &BackendTaskSuccessResult) {
        react_with(ctx, false, result);
    }

    fn react_with(ctx: &egui::Context, sender_gone: bool, result: &BackendTaskSuccessResult) {
        let contexts = std::collections::BTreeMap::new();
        let feedback = Feedback {
            ctx,
            active_network: dash_sdk::dpp::dashcore::Network::Testnet,
            contexts: &contexts,
            delivery: ResultDelivery {
                sender_in_view: !sender_gone,
                sender_gone,
            },
        };
        TokensFeedback.on_success(&feedback, &BackendTaskContext::Other, result);
    }

    /// A token send whose form is gone is confirmed by a banner; one whose
    /// form still takes the result is confirmed by the form alone.
    #[test]
    fn a_closed_forms_token_send_is_confirmed_by_a_banner() {
        let sent =
            BackendTaskSuccessResult::TransferredTokens(crate::backend_task::FeeResult::new(1, 1));
        let ctx = egui::Context::default();
        react_with(&ctx, false, &sent);
        assert!(global_banner_texts(&ctx).is_empty());
        react_with(&ctx, true, &sent);
        let texts = global_banner_texts(&ctx);
        assert_eq!(texts, vec!["Tokens sent successfully.".to_string()]);
    }

    /// A token Platform created but this device could not save is reported
    /// with how to import it, never as a failure to retry.
    #[test]
    fn an_unsaved_token_registration_is_reported_as_a_warning() {
        use crate::backend_task::error::{ContractSaveWarning, TaskError};

        let ctx = egui::Context::default();
        react(
            &ctx,
            &BackendTaskSuccessResult::RegisteredTokenContract {
                save_warning: None,
                earlier_version: false,
            },
        );
        assert!(global_banner_texts(&ctx).is_empty());

        let contract_id = dash_sdk::platform::Identifier::from([0x42; 32]);
        react(
            &ctx,
            &BackendTaskSuccessResult::RegisteredTokenContract {
                save_warning: Some(ContractSaveWarning::Token {
                    contract_id,
                    source: std::sync::Arc::new(TaskError::WalletBackendNotYetWired),
                }),
                earlier_version: false,
            },
        );
        let texts = global_banner_texts(&ctx);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].contains("was created on the network"), "{texts:?}");
        assert!(texts[0].contains("Import Token"), "{texts:?}");
        assert!(texts[0].contains(&format!("{contract_id}")), "{texts:?}");
    }

    /// A token Platform holds as an earlier attempt sent it says so.
    #[test]
    fn an_earlier_token_version_created_is_reported() {
        let ctx = egui::Context::default();
        react(
            &ctx,
            &BackendTaskSuccessResult::RegisteredTokenContract {
                save_warning: None,
                earlier_version: true,
            },
        );
        let texts = global_banner_texts(&ctx);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].contains("earlier attempt"), "{texts:?}");
    }

    /// A token in an earlier version that could not be saved here gets one
    /// banner, saying how to import it.
    #[test]
    fn an_earlier_unsaved_token_version_gets_one_instruction() {
        use crate::backend_task::error::{ContractSaveWarning, TaskError};

        let ctx = egui::Context::default();
        let contract_id = dash_sdk::platform::Identifier::from([0x42; 32]);
        react(
            &ctx,
            &BackendTaskSuccessResult::RegisteredTokenContract {
                save_warning: Some(ContractSaveWarning::Token {
                    contract_id,
                    source: std::sync::Arc::new(TaskError::WalletBackendNotYetWired),
                }),
                earlier_version: true,
            },
        );
        let texts = global_banner_texts(&ctx);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].contains("earlier attempt"), "{texts:?}");
        assert!(texts[0].contains("Import Token"), "{texts:?}");
        assert!(texts[0].contains(&format!("{contract_id}")), "{texts:?}");
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::*;
    use crate::backend_task::BackendTask;
    use crate::backend_task::tokens::TokenTask;
    use crate::ui::task_feedback::ResultDelivery;

    fn quiet(task: TokenTask) -> bool {
        let ctx = egui::Context::default();
        let feedback = Feedback {
            ctx: &ctx,
            active_network: dash_sdk::dpp::dashcore::Network::Testnet,
            contexts: &Default::default(),
            delivery: ResultDelivery {
                sender_in_view: true,
                sender_gone: false,
            },
        };
        let context = BackendTaskContext::from(&BackendTask::TokenTask(Box::new(task)));
        TokensFeedback.on_error(
            &feedback,
            &context,
            &TaskError::TokenBalanceRefreshInProgress,
        )
    }

    #[test]
    fn only_the_refresh_after_an_operation_fails_quietly() {
        assert!(quiet(TokenTask::RefreshBalancesAfterOperation));
        assert!(!quiet(TokenTask::QueryMyTokenBalances));
    }
}
