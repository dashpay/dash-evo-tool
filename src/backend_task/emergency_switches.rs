//! Emergency switches (protocol version 16): read where every switch stands,
//! read one evonode's own vote on a switch, and cast an evonode's vote.
//!
//! Each read and the vote are the SDK's own: [`Sdk::emergency_switch_snapshot`],
//! the [`EmergencySwitchFlips`] query, [`Sdk::emergency_switch_vote`] and
//! [`PutVote`]. Each first proves the network's protocol version, so on a
//! network below version 16 nothing else is asked and nothing is sent.
//!
//! Who may vote, how often, and when a withdrawal is accepted are the network's
//! rules; the vote is sent as the operator asks and a refusal comes back as an
//! [`EmergencySwitchError`] that says which rule refused it.

use std::sync::Arc;

use dash_sdk::Sdk;
use dash_sdk::dpp::consensus::ConsensusError;
use dash_sdk::dpp::consensus::state::state_error::StateError;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::dpp::version::feature_initial_protocol_versions::EMERGENCY_SWITCHES_INITIAL_PROTOCOL_VERSION;
use dash_sdk::platform::emergency_switches::{EmergencySwitchFlips, EmergencySwitchFlipsQuery};
use dash_sdk::platform::transition::vote::PutVote;
use dash_sdk::platform::{Fetch, Identifier};

use crate::backend_task::BackendTaskSuccessResult;
use crate::backend_task::error::{TaskError, consensus_cause};
use crate::context::AppContext;
use crate::model::datetime::local_date_time_from_unix_millis;
use crate::model::emergency_switch::{EmergencySwitch, EmergencySwitchFlip, EmergencySwitchesRead};
use crate::model::qualified_identity::IdentityType;

/// A task of the Masternodes ▸ Emergency switches segment.
#[derive(Debug, Clone, PartialEq)]
pub enum EmergencySwitchTask {
    /// Where every switch stands at the latest block.
    ReadSwitches,
    /// One loaded evonode's own vote on one switch.
    ReadOwnVote {
        switch: EmergencySwitch,
        evonode_id: Identifier,
    },
    /// Cast a loaded evonode's vote: flip `switch` (`flip` true) or withdraw
    /// the evonode's flip (`flip` false).
    Vote {
        switch: EmergencySwitch,
        evonode_id: Identifier,
        flip: bool,
    },
}

/// Why an emergency switch read or vote did not go through.
#[derive(Debug, thiserror::Error)]
pub enum EmergencySwitchError {
    /// The network runs a protocol version without emergency switches.
    #[error(
        "Emergency switches are not active on this network yet, so nothing was sent. Wait for the network to upgrade, then try again."
    )]
    NotActive { protocol_version: u32 },

    /// The evonode chosen to vote is no longer loaded on this device.
    #[error(
        "This evonode is no longer loaded on this device. Load it again under Masternodes, then try again."
    )]
    EvonodeNotLoaded,

    /// The node chosen to vote is loaded as a regular masternode.
    #[error("Only an evonode can vote on an emergency switch. Choose an evonode, then try again.")]
    NotAnEvonode,

    /// The network does not have the switch at its protocol version.
    #[error(
        "The network does not have this emergency switch at its current version. Refresh the list, then try again."
    )]
    SwitchDoesNotExist {
        #[source]
        source_error: Box<dash_sdk::Error>,
    },

    /// The network does not count the voting node as an evonode.
    #[error(
        "The network does not count this node as an evonode, so it refused the vote. Only evonodes can vote on emergency switches."
    )]
    VoterNotEvonode {
        #[source]
        source_error: Box<dash_sdk::Error>,
    },

    /// The feature is already off for good.
    #[error(
        "This feature is already off for good, so no vote changes it. Refresh the list to see where it stands."
    )]
    AlreadyOff {
        #[source]
        source_error: Box<dash_sdk::Error>,
    },

    /// The evonode's vote already says what this vote says.
    #[error(
        "This evonode's vote on this switch already says that, so nothing changed. Refresh the switch to see its vote."
    )]
    VoteUnchanged {
        #[source]
        source_error: Box<dash_sdk::Error>,
    },

    /// The evonode has changed its vote on this switch as often as allowed.
    #[error(
        "This evonode has changed its vote on this switch {limit} times, the most the network allows. It cannot vote on this switch again."
    )]
    ChangeLimitReached {
        limit: u16,
        #[source]
        source_error: Box<dash_sdk::Error>,
    },

    /// A flip cannot be withdrawn while the feature is paused.
    #[error(
        "The network does not accept withdrawing a flip while the feature is paused. Try again after the pause ends at {}.",
        pause_end(.paused_until_ms)
    )]
    WithdrawalWhilePaused {
        paused_until_ms: u64,
        #[source]
        source_error: Box<dash_sdk::Error>,
    },
}

fn pause_end(paused_until_ms: &u64) -> String {
    local_date_time_from_unix_millis(*paused_until_ms)
}

/// How the network refused a vote on an emergency switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoteRefusal {
    SwitchDoesNotExist,
    VoterNotEvonode,
    AlreadyOff,
    VoteUnchanged,
    ChangeLimitReached { limit: u16 },
    WithdrawalWhilePaused { paused_until_ms: u64 },
}

fn vote_refusal(error: &dash_sdk::Error) -> Option<VoteRefusal> {
    let ConsensusError::StateError(state_error) = consensus_cause(error)? else {
        return None;
    };
    Some(match state_error {
        StateError::EmergencySwitchDoesNotExistError(_) => VoteRefusal::SwitchDoesNotExist,
        StateError::EmergencySwitchVoterNotEvonodeError(_) => VoteRefusal::VoterNotEvonode,
        StateError::EmergencySwitchAlreadyOffError(_) => VoteRefusal::AlreadyOff,
        StateError::EmergencySwitchFlipUnchangedError(_) => VoteRefusal::VoteUnchanged,
        StateError::EmergencySwitchFlipChangeLimitReachedError(refusal) => {
            VoteRefusal::ChangeLimitReached {
                limit: refusal.limit(),
            }
        }
        StateError::EmergencySwitchFlipWithdrawalWhilePausedError(refusal) => {
            VoteRefusal::WithdrawalWhilePaused {
                paused_until_ms: refusal.paused_until_ms(),
            }
        }
        _ => return None,
    })
}

/// The error a failed vote is reported as: the network's refusal when it gave
/// one of the emergency switch refusals, otherwise the SDK error's usual
/// mapping.
fn vote_error(error: dash_sdk::Error) -> TaskError {
    let Some(refusal) = vote_refusal(&error) else {
        return TaskError::from(error);
    };
    let source_error = Box::new(error);
    match refusal {
        VoteRefusal::SwitchDoesNotExist => {
            EmergencySwitchError::SwitchDoesNotExist { source_error }
        }
        VoteRefusal::VoterNotEvonode => EmergencySwitchError::VoterNotEvonode { source_error },
        VoteRefusal::AlreadyOff => EmergencySwitchError::AlreadyOff { source_error },
        VoteRefusal::VoteUnchanged => EmergencySwitchError::VoteUnchanged { source_error },
        VoteRefusal::ChangeLimitReached { limit } => EmergencySwitchError::ChangeLimitReached {
            limit,
            source_error,
        },
        VoteRefusal::WithdrawalWhilePaused { paused_until_ms } => {
            EmergencySwitchError::WithdrawalWhilePaused {
                paused_until_ms,
                source_error,
            }
        }
    }
    .into()
}

/// The protocol version the network proves it runs, or `NotActive` when that
/// version has no emergency switches.
async fn require_switches(sdk: &Sdk) -> Result<(), TaskError> {
    let protocol_version = sdk.network_protocol_version_now().await?;
    if protocol_version < EMERGENCY_SWITCHES_INITIAL_PROTOCOL_VERSION {
        return Err(EmergencySwitchError::NotActive { protocol_version }.into());
    }
    Ok(())
}

/// Where every switch stands. Below protocol version 16 this proves the
/// network's version and asks nothing else.
async fn read_switches(sdk: &Sdk) -> Result<EmergencySwitchesRead, TaskError> {
    let protocol_version = sdk.network_protocol_version_now().await?;
    if protocol_version < EMERGENCY_SWITCHES_INITIAL_PROTOCOL_VERSION {
        return Ok(EmergencySwitchesRead::NotActive { protocol_version });
    }
    let snapshot = sdk.emergency_switch_snapshot().await?;
    Ok(EmergencySwitchesRead::from_snapshot(snapshot))
}

/// The evonode's own stored vote on `switch`: the first flip at or after its
/// ProTxHash, kept only when it is the evonode's own. `None` when it never
/// voted on the switch.
async fn read_own_vote(
    sdk: &Sdk,
    switch: EmergencySwitch,
    evonode_id: Identifier,
) -> Result<Option<EmergencySwitchFlip>, TaskError> {
    let pro_tx_hash = evonode_id.to_buffer();
    let query = EmergencySwitchFlipsQuery {
        switch,
        start_at: Some((pro_tx_hash, true)),
        limit: Some(1),
    };
    let flips = EmergencySwitchFlips::fetch(sdk, query).await?;
    Ok(flips.and_then(|flips| {
        flips
            .0
            .into_iter()
            .find(|(voter, _)| *voter == pro_tx_hash)
            .map(|(_, flip)| flip)
    }))
}

impl AppContext {
    /// Run one emergency switch task.
    pub async fn run_emergency_switch_task(
        self: &Arc<Self>,
        task: EmergencySwitchTask,
        sdk: &Sdk,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        match task {
            EmergencySwitchTask::ReadSwitches => Ok(
                BackendTaskSuccessResult::EmergencySwitchesRead(read_switches(sdk).await?),
            ),
            EmergencySwitchTask::ReadOwnVote { switch, evonode_id } => {
                require_switches(sdk).await?;
                let own = read_own_vote(sdk, switch, evonode_id).await?;
                Ok(BackendTaskSuccessResult::EmergencySwitchOwnVote {
                    switch,
                    evonode_id,
                    own,
                })
            }
            EmergencySwitchTask::Vote {
                switch,
                evonode_id,
                flip,
            } => {
                self.vote_on_emergency_switch(sdk, switch, evonode_id, flip)
                    .await
            }
        }
    }

    /// Cast `evonode_id`'s vote on `switch`, signed with its voting key.
    ///
    /// The voter and its key are checked on this device first, then the
    /// network's protocol version is proved; only then is the vote built and
    /// sent. The vote is free.
    async fn vote_on_emergency_switch(
        self: &Arc<Self>,
        sdk: &Sdk,
        switch: EmergencySwitch,
        evonode_id: Identifier,
        flip: bool,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        let evonode = self
            .load_local_voting_identities()?
            .into_iter()
            .find(|identity| identity.identity.id() == evonode_id)
            .ok_or(EmergencySwitchError::EvonodeNotLoaded)?;
        if evonode.identity_type != IdentityType::Evonode {
            return Err(EmergencySwitchError::NotAnEvonode.into());
        }
        if evonode.associated_voter_identity.is_none() {
            return Err(TaskError::NoVotingIdentity {
                identity_id: evonode_id.to_string(Encoding::Base58),
            });
        }
        let voting_key = evonode
            .active_masternode_voting_key()
            .cloned()
            .ok_or(TaskError::MasternodeVotingKeyNotUsable)?;

        require_switches(sdk).await?;
        let vote = sdk.emergency_switch_vote(switch, flip).await?;
        // A masternode's identity id is its ProTxHash, in the byte order the
        // vote names its voter in (the DPNS vote does the same).
        vote.put_to_platform_and_wait_for_response(evonode_id, &voting_key, sdk, &evonode, None)
            .await
            .map_err(vote_error)?;
        Ok(BackendTaskSuccessResult::EmergencySwitchVoted {
            network: self.network,
            switch,
            evonode_id,
            flip,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::test_support::{bare_user_identity, test_app_context};
    use crate::model::emergency_switch::EmergencySwitchStatus;
    use dash_sdk::SdkBuilder;
    use dash_sdk::dpp::consensus::state::emergency_switch::emergency_switch_already_off_error::EmergencySwitchAlreadyOffError;
    use dash_sdk::dpp::consensus::state::emergency_switch::emergency_switch_does_not_exist_error::EmergencySwitchDoesNotExistError;
    use dash_sdk::dpp::consensus::state::emergency_switch::emergency_switch_flip_unchanged_error::EmergencySwitchFlipUnchangedError;
    use dash_sdk::dpp::consensus::state::emergency_switch::emergency_switch_voter_not_evonode_error::EmergencySwitchVoterNotEvonodeError;
    use dash_sdk::dpp::consensus::state::emergency_switch::emergency_switch_flip_change_limit_reached_error::EmergencySwitchFlipChangeLimitReachedError;
    use dash_sdk::dpp::consensus::state::emergency_switch::emergency_switch_flip_withdrawal_while_paused_error::EmergencySwitchFlipWithdrawalWhilePausedError;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::emergency_switches::{
        EmergencySwitchStatuses, EmergencySwitchStatusesQuery,
    };

    const NOW: u64 = 1_800_000_000_000;

    /// A mock SDK at the latest version, with the network proven at
    /// `network_version`. A mock answers only what a test expects, so a
    /// request a test did not expect fails it.
    fn mock_sdk(network_version: u32) -> Sdk {
        let sdk = SdkBuilder::new_mock()
            .with_version(PlatformVersion::latest())
            .build()
            .expect("mock sdk");
        sdk.mock_verified_protocol_version(network_version)
            .expect("a mock takes a verified version");
        sdk
    }

    fn consensus(error: impl Into<ConsensusError>) -> dash_sdk::Error {
        dash_sdk::Error::Protocol(dash_sdk::dpp::ProtocolError::ConsensusError(Box::new(
            error.into(),
        )))
    }

    #[tokio::test]
    async fn below_protocol_version_16_the_read_asks_nothing_more() {
        let sdk = mock_sdk(EMERGENCY_SWITCHES_INITIAL_PROTOCOL_VERSION - 1);
        // No expectation is set: a statuses query would fail the read.
        let read = read_switches(&sdk)
            .await
            .expect("the version alone answers");
        assert_eq!(
            read,
            EmergencySwitchesRead::NotActive {
                protocol_version: EMERGENCY_SWITCHES_INITIAL_PROTOCOL_VERSION - 1
            }
        );
    }

    #[tokio::test]
    async fn at_protocol_version_16_the_read_lists_every_switch_of_the_sdk() {
        let mut sdk = mock_sdk(PlatformVersion::latest().protocol_version);
        let paused = EmergencySwitchStatus::default()
            .advance(1, 4, NOW, PlatformVersion::latest())
            .expect("advances");
        sdk.mock()
            .set_response_protocol_version(PlatformVersion::latest().protocol_version)
            .set_response_height(77)
            .set_response_time_ms(NOW);
        sdk.mock()
            .expect_fetch(
                EmergencySwitchStatusesQuery,
                Some(EmergencySwitchStatuses(
                    [(EmergencySwitch::ShieldedPools, paused.clone())].into(),
                )),
            )
            .await
            .expect("expectation");

        let EmergencySwitchesRead::Active(snapshot) =
            read_switches(&sdk).await.expect("reads the switches")
        else {
            panic!("the switches are active at the latest version");
        };
        assert_eq!(snapshot.block_height(), 77);
        let listed: Vec<_> = snapshot.switches().iter().map(|e| e.switch()).collect();
        assert_eq!(
            listed,
            EmergencySwitch::existing(PlatformVersion::latest()).expect("known")
        );
        let shielded = snapshot
            .switches()
            .iter()
            .find(|entry| entry.switch() == EmergencySwitch::ShieldedPools)
            .expect("listed");
        assert_eq!(shielded.status(), &paused);
    }

    #[tokio::test]
    async fn the_own_vote_is_the_evonodes_own_flip_or_none() {
        let mut sdk = mock_sdk(PlatformVersion::latest().protocol_version);
        let mine = Identifier::new([0x11; 32]);
        let next = Identifier::new([0x12; 32]);
        let query = |id: Identifier| EmergencySwitchFlipsQuery {
            switch: EmergencySwitch::StopTransfersToCore,
            start_at: Some((id.to_buffer(), true)),
            limit: Some(1),
        };
        sdk.mock()
            .expect_fetch(
                query(mine),
                Some(EmergencySwitchFlips(vec![(
                    mine.to_buffer(),
                    EmergencySwitchFlip::new(true, 1),
                )])),
            )
            .await
            .expect("expectation");
        // The first flip at or after `next` is another evonode's.
        sdk.mock()
            .expect_fetch(
                query(next),
                Some(EmergencySwitchFlips(vec![(
                    [0x13; 32],
                    EmergencySwitchFlip::new(true, 1),
                )])),
            )
            .await
            .expect("expectation");

        assert_eq!(
            read_own_vote(&sdk, EmergencySwitch::StopTransfersToCore, mine)
                .await
                .expect("reads"),
            Some(EmergencySwitchFlip::new(true, 1))
        );
        assert_eq!(
            read_own_vote(&sdk, EmergencySwitch::StopTransfersToCore, next)
                .await
                .expect("reads"),
            None
        );
    }

    /// An offline context whose identity store is open.
    async fn offline_context(dir: &std::path::Path) -> Arc<AppContext> {
        let context = test_app_context(dir);
        let (tx, _rx) = tokio::sync::mpsc::channel::<crate::app::TaskResult>(8);
        let sender = crate::utils::egui_mpsc::SenderAsync::new(tx, context.egui_ctx().clone());
        context
            .ensure_wallet_backend(sender)
            .await
            .expect("wire the wallet backend offline");
        context
    }

    /// Store an identity of `identity_type` with a voter identity and an
    /// enabled voting key, and return its id.
    fn store_node(context: &AppContext, identity_type: IdentityType) -> Identifier {
        use dash_sdk::dpp::identity::{KeyType, Purpose, SecurityLevel};
        let id = Identifier::new([0x31; 32]);
        let mut node = bare_user_identity(id, context.network);
        node.identity_type = identity_type;
        let voter = dash_sdk::platform::Identity::create_basic_identity(
            Identifier::new([0x32; 32]),
            PlatformVersion::latest(),
        )
        .expect("identity");
        let key = crate::context::test_support::identity_public_key(
            0,
            Purpose::VOTING,
            SecurityLevel::HIGH,
            KeyType::ECDSA_HASH160,
            vec![7; 20],
        );
        node.associated_voter_identity = Some((voter, key));
        context
            .insert_local_qualified_identity(&node, &None)
            .expect("store the node");
        id
    }

    #[tokio::test]
    async fn below_protocol_version_16_a_vote_is_not_sent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let context = offline_context(dir.path()).await;
        let evonode_id = store_node(&context, IdentityType::Evonode);
        let sdk = mock_sdk(EMERGENCY_SWITCHES_INITIAL_PROTOCOL_VERSION - 1);

        let result = context
            .run_emergency_switch_task(
                EmergencySwitchTask::Vote {
                    switch: EmergencySwitch::StopTransfersToCore,
                    evonode_id,
                    flip: true,
                },
                &sdk,
            )
            .await;
        assert!(
            matches!(
                result,
                Err(TaskError::EmergencySwitch(EmergencySwitchError::NotActive {
                    protocol_version
                })) if protocol_version == EMERGENCY_SWITCHES_INITIAL_PROTOCOL_VERSION - 1
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_regular_masternode_is_refused_before_anything_is_asked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let context = offline_context(dir.path()).await;
        let masternode_id = store_node(&context, IdentityType::Masternode);
        // No verified version: asking the network anything would fail differently.
        let sdk = SdkBuilder::new_mock().build().expect("mock sdk");

        let result = context
            .run_emergency_switch_task(
                EmergencySwitchTask::Vote {
                    switch: EmergencySwitch::StopTransfersToCore,
                    evonode_id: masternode_id,
                    flip: true,
                },
                &sdk,
            )
            .await;
        assert!(
            matches!(
                result,
                Err(TaskError::EmergencySwitch(
                    EmergencySwitchError::NotAnEvonode
                ))
            ),
            "{result:?}"
        );

        let unknown = context
            .run_emergency_switch_task(
                EmergencySwitchTask::Vote {
                    switch: EmergencySwitch::StopTransfersToCore,
                    evonode_id: Identifier::new([0x99; 32]),
                    flip: true,
                },
                &sdk,
            )
            .await;
        assert!(
            matches!(
                unknown,
                Err(TaskError::EmergencySwitch(
                    EmergencySwitchError::EvonodeNotLoaded
                ))
            ),
            "{unknown:?}"
        );
    }

    #[test]
    fn each_network_refusal_names_its_rule() {
        let off = vote_error(consensus(EmergencySwitchAlreadyOffError::new(
            EmergencySwitch::ShieldedPools,
        )));
        assert!(matches!(
            off,
            TaskError::EmergencySwitch(EmergencySwitchError::AlreadyOff { .. })
        ));

        let limit = vote_error(consensus(EmergencySwitchFlipChangeLimitReachedError::new(
            Identifier::new([1; 32]),
            EmergencySwitch::ShieldedPools,
            4,
        )));
        assert!(matches!(
            limit,
            TaskError::EmergencySwitch(EmergencySwitchError::ChangeLimitReached { limit: 4, .. })
        ));
        assert_eq!(
            limit.to_string(),
            "This evonode has changed its vote on this switch 4 times, the most the network allows. It cannot vote on this switch again."
        );

        let paused = vote_error(consensus(
            EmergencySwitchFlipWithdrawalWhilePausedError::new(EmergencySwitch::ShieldedPools, NOW),
        ));
        assert!(matches!(
            paused,
            TaskError::EmergencySwitch(EmergencySwitchError::WithdrawalWhilePaused {
                paused_until_ms: NOW,
                ..
            })
        ));
        assert!(
            paused
                .to_string()
                .contains(&local_date_time_from_unix_millis(NOW))
        );

        let missing = vote_error(consensus(EmergencySwitchDoesNotExistError::new(
            EmergencySwitch::ShieldedPools,
        )));
        assert!(matches!(
            missing,
            TaskError::EmergencySwitch(EmergencySwitchError::SwitchDoesNotExist { .. })
        ));
        let not_evonode = vote_error(consensus(EmergencySwitchVoterNotEvonodeError::new(
            Identifier::new([1; 32]),
        )));
        assert!(matches!(
            not_evonode,
            TaskError::EmergencySwitch(EmergencySwitchError::VoterNotEvonode { .. })
        ));
        let unchanged = vote_error(consensus(EmergencySwitchFlipUnchangedError::new(
            Identifier::new([1; 32]),
            EmergencySwitch::ShieldedPools,
            true,
        )));
        assert!(matches!(
            unchanged,
            TaskError::EmergencySwitch(EmergencySwitchError::VoteUnchanged { .. })
        ));

        // The same refusal delivered as a broadcast error keeps its meaning.
        let broadcast = vote_error(
            dash_sdk::error::StateTransitionBroadcastError {
                code: 41406,
                message: "already off".to_owned(),
                cause: Some(
                    EmergencySwitchAlreadyOffError::new(EmergencySwitch::ShieldedPools).into(),
                ),
            }
            .into(),
        );
        assert!(matches!(
            broadcast,
            TaskError::EmergencySwitch(EmergencySwitchError::AlreadyOff { .. })
        ));

        // Anything else keeps the usual mapping.
        let other = vote_error(dash_sdk::Error::Generic("connection reset".to_owned()));
        assert!(!matches!(other, TaskError::EmergencySwitch(_)));
    }
}
