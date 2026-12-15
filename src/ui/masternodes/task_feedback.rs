//! User notifications for Masternodes task outcomes, raised wherever the
//! screen is.
use crate::backend_task::{BackendTaskContext, BackendTaskSuccessResult, CacheUpdate};
use crate::model::emergency_switch::switch_copy;
use crate::ui::task_feedback::{DomainFeedback, Feedback};
use crate::ui::theme::network_label;
use crate::ui::{MessageType, components::MessageBanner};

/// The Masternodes page's reactions.
pub(crate) struct MasternodesFeedback;

impl DomainFeedback for MasternodesFeedback {
    fn on_success(
        &self,
        feedback: &Feedback<'_>,
        _context: &BackendTaskContext,
        result: &BackendTaskSuccessResult,
    ) -> Vec<CacheUpdate> {
        // The vote's own network, not the active one: the operator may have
        // switched networks while the vote was being confirmed.
        if let BackendTaskSuccessResult::EmergencySwitchVoted {
            network,
            switch,
            flip,
            ..
        } = result
        {
            MessageBanner::set_global(
                feedback.ctx,
                vote_recorded_message(*network, *switch, *flip),
                MessageType::Success,
            );
        }
        Vec::new()
    }
}

/// What the operator is told once `network` accepted an evonode's vote.
fn vote_recorded_message(
    network: dash_sdk::dpp::dashcore::Network,
    switch: crate::model::emergency_switch::EmergencySwitch,
    flip: bool,
) -> String {
    let title = switch_copy(switch).title;
    let network = network_label(network);
    if flip {
        format!(
            "Your evonode's flip is recorded on {network} for this switch: {title}. The network counts it at the start of the next block."
        )
    } else {
        format!(
            "Your evonode's flip is withdrawn on {network} for this switch: {title}. The network counts the change at the start of the next block."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::emergency_switch::EmergencySwitch;

    #[test]
    fn the_recorded_vote_names_the_feature_and_when_it_counts() {
        assert_eq!(
            vote_recorded_message(
                dash_sdk::dpp::dashcore::Network::Testnet,
                EmergencySwitch::StopTransfersToCore,
                true
            ),
            "Your evonode's flip is recorded on Testnet for this switch: Withdrawals to Dash Core. The network counts it at the start of the next block."
        );
        assert!(
            vote_recorded_message(
                dash_sdk::dpp::dashcore::Network::Mainnet,
                EmergencySwitch::StopTransfersToCore,
                false
            )
            .starts_with("Your evonode's flip is withdrawn on Mainnet")
        );
    }
}
