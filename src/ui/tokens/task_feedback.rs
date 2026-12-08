//! User notifications for token task outcomes.
use crate::backend_task::error::TaskError;
use crate::backend_task::{BackendTaskContext, BackendTaskSuccessResult, CacheUpdate};
use crate::ui::task_feedback::{DomainFeedback, Feedback};
use crate::ui::{MessageType, components::MessageBanner};
use dash_sdk::dpp::dashcore::Network;
use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
use dash_sdk::platform::Identifier;

fn registration_banner_key(
    network: dash_sdk::dpp::dashcore::Network,
    contract: dash_sdk::platform::Identifier,
) -> egui::Id {
    egui::Id::unique("token_creation_pending_banner").with((network, contract))
}

fn draft_banner_key(network: Network, owner: Identifier) -> egui::Id {
    egui::Id::unique("token_creator_draft_banner").with((network, owner))
}

/// A new review retires the issuer's last correction. A receipt retires only its own refusal.
fn clear_draft_banner(ctx: &egui::Context, key: egui::Id, contract: Option<Identifier>) {
    let notice = ctx.data_mut(|data| {
        let (previous_contract, text) = data.get_temp::<(Option<Identifier>, String)>(key)?;
        if contract.is_some() && previous_contract != contract {
            return None;
        }
        data.remove::<(Option<Identifier>, String)>(key);
        Some(text)
    });
    if let Some(text) = notice {
        MessageBanner::clear_global_message(ctx, text);
    }
}

fn remember_draft_banner(
    ctx: &egui::Context,
    key: egui::Id,
    contract: Option<Identifier>,
    text: String,
) {
    clear_draft_banner(ctx, key, None);
    ctx.data_mut(|data| data.insert_temp(key, (contract, text)));
}

/// The token domain's reactions. A token send whose form is gone is
/// confirmed by a banner, since no form is left to show its success.
pub(crate) struct TokensFeedback;

impl DomainFeedback for TokensFeedback {
    fn on_success(
        &self,
        feedback: &Feedback<'_>,
        _context: &BackendTaskContext,
        result: &BackendTaskSuccessResult,
    ) -> Vec<CacheUpdate> {
        if let BackendTaskSuccessResult::TokenCreationPrepared(prepared) = result {
            clear_draft_banner(
                feedback.ctx,
                draft_banner_key(prepared.network, prepared.contract.owner_id()),
                None,
            );
        }
        if let BackendTaskSuccessResult::TokenCreationOutcome(outcome) = result
            && outcome.record.network == feedback.active_network
        {
            use crate::model::token_creator::registration::RegistrationStatus;
            let record = &outcome.record;
            let key = registration_banner_key(record.network, record.contract_id);
            let previous = feedback
                .ctx
                .data_mut(|data| data.remove_temp::<String>(key));
            let (text, kind) = if record.status == RegistrationStatus::Confirmed {
                clear_draft_banner(
                    feedback.ctx,
                    draft_banner_key(record.network, record.owner),
                    Some(record.contract_id),
                );
                (
                    "The token was created. Open Token Creator to view the saved receipt."
                        .to_owned(),
                    MessageType::Success,
                )
            } else {
                let text = record
                    .status
                    .pending_message(record.network, record.contract_id);
                feedback
                    .ctx
                    .data_mut(|data| data.insert_temp(key, text.clone()));
                (text, MessageType::Info)
            };
            if let Some(previous) = previous.filter(|previous| previous != &text) {
                MessageBanner::clear_global_message(feedback.ctx, previous);
            }
            MessageBanner::set_global(feedback.ctx, text, kind).disable_auto_dismiss();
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

    fn on_error(
        &self,
        feedback: &Feedback<'_>,
        context: &BackendTaskContext,
        error: &TaskError,
    ) -> bool {
        if *context.operation() == BackendTaskContext::TokenBalanceRefreshAfterOperation {
            tracing::debug!(
                ?error,
                "Token balance refresh after a token operation failed; the next refresh reads the balances"
            );
            return true;
        }
        match error {
            TaskError::TokenCreatorRejected {
                network,
                owner,
                contract_id,
                ..
            } => {
                remember_draft_banner(
                    feedback.ctx,
                    draft_banner_key(*network, *owner),
                    Some(*contract_id),
                    error.to_string(),
                );
            }
            TaskError::TokenCreatorUnconfirmed {
                network,
                contract_id,
                ..
            }
            | TaskError::TokenCreatorConflict {
                network,
                contract_id,
            } => {
                let key = registration_banner_key(*network, *contract_id);
                if let Some(previous) = feedback
                    .ctx
                    .data_mut(|data| data.remove_temp::<String>(key))
                {
                    MessageBanner::clear_global_message(feedback.ctx, previous);
                }
                feedback
                    .ctx
                    .data_mut(|data| data.insert_temp(key, error.to_string()));
            }
            TaskError::InvalidTokenDraft { .. } if feedback.delivery.sender_in_view => return true,
            TaskError::InvalidTokenDraft { .. } => {
                if let BackendTaskContext::TokenCreatorDraft { network, owner } =
                    context.operation()
                {
                    let text = format!(
                        "The token draft for identity {owner} on {network} needs a correction. Open Token Creator and check the settings again."
                    );
                    remember_draft_banner(
                        feedback.ctx,
                        draft_banner_key(*network, *owner),
                        None,
                        text.clone(),
                    );
                    let handle = MessageBanner::set_global(feedback.ctx, text, MessageType::Error);
                    handle.with_details(error);
                    handle.disable_auto_dismiss();
                    return true;
                }
            }
            _ => {}
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::components::message_banner::global_banner_texts;
    use crate::ui::task_feedback::ResultDelivery;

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
