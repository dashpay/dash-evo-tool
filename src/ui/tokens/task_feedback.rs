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

fn attempt_error_key(network: Network) -> egui::Id {
    egui::Id::unique("token_creator_attempt_error").with(network)
}

/// Retires the generic error banner of the creator's earlier result on `network`.
fn clear_attempt_error(ctx: &egui::Context, network: Network) {
    if let Some(text) = ctx.data_mut(|data| data.remove_temp::<String>(attempt_error_key(network)))
    {
        MessageBanner::clear_global_message(ctx, text);
    }
}

/// Retires the hints of a submission whose draft or issuer has since changed;
/// `scoped` says whether the creator's last error corrected that draft.
pub(crate) fn retire_submission_hints(
    ctx: &egui::Context,
    network: Network,
    owner: Identifier,
    scoped: bool,
) {
    clear_draft_banner(ctx, draft_banner_key(network, owner), None);
    if scoped {
        clear_attempt_error(ctx, network);
    }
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
            clear_attempt_error(feedback.ctx, prepared.network);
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
            clear_attempt_error(feedback.ctx, record.network);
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
        let attempt = match context.operation() {
            BackendTaskContext::TokenCreatorDraft { network, .. }
            | BackendTaskContext::TokenCreatorRegistration { network } => Some(*network),
            _ => None,
        };
        // Each creator result clears the banner of the creator's own previous
        // failure; failures whose text other screens can also show are left alone.
        if let Some(network) = attempt {
            clear_attempt_error(feedback.ctx, network);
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
            // Only the creator's own failures: a shared text may be another screen's too.
            // A closed password prompt counts only as the creator's own attempt (`attempt`).
            TaskError::IdentitySigningPasswordDeclined { .. }
            | TaskError::TokenCreatorReadTimeout { .. }
            | TaskError::TokenCreatorChanged
            | TaskError::TokenCreatorOwnerNotFound
            | TaskError::TokenCreatorKeyUnavailable
            | TaskError::TokenCreatorInsufficientCredits { .. }
            | TaskError::TokenCreatorBusy
            | TaskError::TokenCreatorRepairRequired { .. }
            | TaskError::TokenCreatorJournal { .. }
            | TaskError::TokenCreatorLock { .. }
            | TaskError::TokenCreatorNotSent { .. } => {
                if let Some(network) = attempt {
                    feedback.ctx.data_mut(|data| {
                        data.insert_temp(attempt_error_key(network), error.to_string())
                    });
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

    /// Fails a creator task as AppState does: domain feedback, then the generic banner.
    fn fail(ctx: &egui::Context, context: &BackendTaskContext, error: &TaskError) {
        let contexts = std::collections::BTreeMap::new();
        let feedback = Feedback {
            ctx,
            active_network: Network::Testnet,
            contexts: &contexts,
            delivery: ResultDelivery {
                sender_in_view: true,
                sender_gone: false,
            },
        };
        if !TokensFeedback.on_error(&feedback, context, error) {
            MessageBanner::set_global(ctx, error.to_string(), MessageType::Error);
        }
    }

    fn confirmed(owner: Identifier) -> BackendTaskSuccessResult {
        use crate::model::token_creator::registration::{
            RegistrationOutcome, RegistrationRecord, RegistrationStatus,
        };
        BackendTaskSuccessResult::TokenCreationOutcome(Box::new(RegistrationOutcome {
            record: RegistrationRecord {
                attempt_id: [1; 32],
                network: Network::Testnet,
                owner,
                contract_id: Identifier::from([2; 32]),
                token_id: Identifier::from([3; 32]),
                nonce: 1,
                key_id: 1,
                protocol_version: 1,
                contract_bytes: Vec::new(),
                alias: "Fixture".into(),
                status: RegistrationStatus::Confirmed,
            },
            local_cache_saved: true,
            journal_saved: true,
        }))
    }

    /// The creator's own failures are retired by its later success; other banners stay.
    #[test]
    fn a_token_creation_success_retires_the_creators_earlier_errors() {
        let ctx = egui::Context::default();
        let owner = Identifier::from([9; 32]);
        MessageBanner::set_global(&ctx, "Another screen's error.", MessageType::Error);
        let submit = BackendTaskContext::TokenCreatorDraft {
            network: Network::Testnet,
            owner,
        };
        fail(
            &ctx,
            &submit,
            &TaskError::TokenCreatorInsufficientCredits {
                available: 1,
                required: 2,
            },
        );
        let check = BackendTaskContext::for_dispatch_on(
            &crate::backend_task::BackendTask::TokenTask(Box::new(
                crate::backend_task::tokens::TokenTask::CheckTokenCreation,
            )),
            Network::Testnet,
        );
        fail(&ctx, &check, &TaskError::TokenCreatorChanged);
        assert!(
            global_banner_texts(&ctx)
                .iter()
                .any(|text| text.contains("changed"))
        );

        react_with(&ctx, false, &confirmed(owner));

        let texts = global_banner_texts(&ctx);
        assert!(
            texts.contains(&"Another screen's error.".to_string()),
            "{texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|text| text.contains("credits") || text.contains("changed")),
            "{texts:?}"
        );
    }

    /// A closed password prompt ends the attempt with a banner the next success must not leave.
    #[test]
    fn a_token_creation_success_retires_a_closed_password_prompt_banner() {
        let ctx = egui::Context::default();
        let owner = Identifier::from([9; 32]);
        let declined = TaskError::IdentitySigningPasswordDeclined {
            source_error: Box::new(dash_sdk::Error::Generic("prompt closed".into())),
        };
        let pay = BackendTaskContext::TokenCreatorRegistration {
            network: Network::Testnet,
        };
        fail(&ctx, &pay, &declined);
        assert!(global_banner_texts(&ctx).contains(&declined.to_string()));

        react_with(&ctx, false, &confirmed(owner));

        let texts = global_banner_texts(&ctx);
        assert!(!texts.contains(&declined.to_string()), "{texts:?}");
        assert!(
            texts.iter().any(|text| text.contains("token was created")),
            "{texts:?}"
        );
    }

    /// The same prompt closed in another operation is not the creator's to retire.
    #[test]
    fn a_creator_success_keeps_a_closed_password_prompt_banner_of_another_task() {
        let ctx = egui::Context::default();
        let owner = Identifier::from([9; 32]);
        let declined = TaskError::IdentitySigningPasswordDeclined {
            source_error: Box::new(dash_sdk::Error::Generic("prompt closed".into())),
        };
        fail(&ctx, &BackendTaskContext::Other, &declined);
        react_with(&ctx, false, &confirmed(owner));
        assert!(global_banner_texts(&ctx).contains(&declined.to_string()));
    }

    /// A failure another screen shares, word for word, is not the creator's to retire.
    #[test]
    fn a_creator_success_keeps_another_screens_banner_with_the_same_text() {
        let ctx = egui::Context::default();
        let owner = Identifier::from([9; 32]);
        let shared = TaskError::from(dash_sdk::Error::Generic("connection lost".into()));
        let submit = BackendTaskContext::TokenCreatorDraft {
            network: Network::Testnet,
            owner,
        };
        MessageBanner::set_global(&ctx, shared.to_string(), MessageType::Error);
        fail(&ctx, &submit, &shared);
        react_with(&ctx, false, &confirmed(owner));
        assert!(global_banner_texts(&ctx).contains(&shared.to_string()));

        let ctx = egui::Context::default();
        fail(&ctx, &submit, &shared);
        MessageBanner::set_global(&ctx, shared.to_string(), MessageType::Error);
        react_with(&ctx, false, &confirmed(owner));
        assert!(global_banner_texts(&ctx).contains(&shared.to_string()));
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
