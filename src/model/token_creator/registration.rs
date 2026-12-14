//! Public immutable review and registration outcome data. No signer or secret is persisted.

use crate::model::fee_estimation::format_credits_as_dash;
use dash_sdk::dpp::data_contract::{
    accessors::{
        v0::DataContractV0Getters,
        v1::{DataContractV1Getters, DataContractV1Setters},
    },
    serialized_version::DataContractInSerializationFormat,
};
use dash_sdk::dpp::serialization::PlatformDeserializableWithPotentialValidationFromVersionedStructureUntrusted;
use dash_sdk::dpp::{ProtocolError, dashcore::Network, version::PlatformVersion};
use dash_sdk::platform::{DataContract, Identifier, IdentityPublicKey};
use serde::{Deserialize, Serialize};

/// An exact contract and the current owner/key binding approved in Review.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedRegistration {
    pub contract: DataContract,
    pub nonce: u64,
    pub key: IdentityPublicKey,
    pub network: Network,
    pub protocol_version: u32,
    pub alias: String,
    pub registration_cost: u64,
    pub owner_balance: u64,
}

/// Bounded, actionable facts from an unverified registration report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum ReportedContractIssue {
    #[error("The network reports that your identity had {balance} available and registration required {cost}. Top up your identity if needed.", balance = format_credits_as_dash(*available), cost = format_credits_as_dash(*required))]
    InsufficientBalance { available: u64, required: u64 },
    #[error(
        "The network found an invalid character in a token name, its singular or plural form, or a language code. Remove spaces and control characters from the affected entry."
    )]
    NameCharacters,
    #[error(
        "The network rejected the length of a token name, its singular or plural form, or a language code. Edit the affected entry to use {min} to {max} UTF-8 bytes."
    )]
    NameLength { min: usize, max: usize },
    #[error(
        "The network reported an invalid token language code. Use a standard language code such as en or fr."
    )]
    LanguageCode,
    #[error(
        "The network reported too many decimal places for the token. Use at most {max} decimal places."
    )]
    DecimalPlaces { max: u8 },
    #[error(
        "The network reported that the token's starting supply is too large. Choose a smaller supply."
    )]
    BaseSupply,
    #[error(
        "The network reported that trading requires transfers. Allow transfers or turn off trading."
    )]
    TradingWithoutTransfers,
    #[error(
        "The network reported a moderator fee in a contract without moderation. Remove the moderator's share of the fee."
    )]
    ModeratorFee,
    #[error(
        "The network reported an invalid amount for each identity to claim. Choose an amount between 1 and {max} base units."
    )]
    ClaimAmount { max: u64 },
    #[error(
        "The network reported that the scheduled distributions for one time exceed the limit. Reduce the amounts scheduled together."
    )]
    ScheduledTotal,
    #[error(
        "The network reported that a document reference points to records that cannot be deleted. Make it a permanent reference."
    )]
    DocumentReference,
    #[error(
        "The network reported that a permanent document reference points to records that can be removed. Make it a deletable or moderated reference that matches the referenced document type."
    )]
    PermanentReferenceToRemovable,
    #[error(
        "The network reported that a deletable document reference points to records only a moderator can remove. Make it a moderated reference."
    )]
    DeletableReferenceToModerated,
    #[error(
        "The network reported that a moderated document reference points to records without moderation. Make it a permanent or deletable reference that matches the referenced document type."
    )]
    ModeratedReferenceToUnmoderated,
}

/// The durable verdict for a signed creation attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegistrationStatus {
    NotSubmitted,
    Submitted,
    Unknown,
    Confirmed,
    Conflict,
    Rejected,
    ReportedRejection,
    ReportedExistingContract,
    ReportedMissingGroupMember(Identifier),
    ReportedContractIssue(ReportedContractIssue),
}

impl RegistrationStatus {
    pub(crate) fn can_retry(self) -> bool {
        matches!(self, Self::NotSubmitted | Self::Rejected)
    }

    /// A result-stream refusal describes what a node saw, before any proof was verified.
    pub(crate) fn reported(cause: Option<&dash_sdk::dpp::consensus::ConsensusError>) -> Self {
        use dash_sdk::dpp::consensus::{
            ConsensusError, basic::basic_error::BasicError, state::state_error::StateError,
        };
        match cause {
            Some(ConsensusError::StateError(StateError::DataContractAlreadyPresentError(_))) => {
                Self::ReportedExistingContract
            }
            Some(ConsensusError::StateError(StateError::IdentityMemberOfGroupNotFoundError(e))) => {
                Self::ReportedMissingGroupMember(*e.member_id())
            }
            Some(ConsensusError::StateError(StateError::IdentityInsufficientBalanceError(e))) => {
                Self::ReportedContractIssue(ReportedContractIssue::InsufficientBalance {
                    available: e.balance(),
                    required: e.required_balance(),
                })
            }
            Some(ConsensusError::StateError(
                StateError::ReferencedDocumentTypeNotDeletableError(_),
            )) => Self::ReportedContractIssue(ReportedContractIssue::DocumentReference),
            Some(ConsensusError::StateError(StateError::ReferencedDocumentTypeDeletableError(
                _,
            ))) => {
                Self::ReportedContractIssue(ReportedContractIssue::PermanentReferenceToRemovable)
            }
            Some(ConsensusError::StateError(StateError::ReferencedDocumentTypeModeratedError(
                _,
            ))) => {
                Self::ReportedContractIssue(ReportedContractIssue::DeletableReferenceToModerated)
            }
            Some(ConsensusError::StateError(
                StateError::ReferencedDocumentTypeNotModeratedError(_),
            )) => {
                Self::ReportedContractIssue(ReportedContractIssue::ModeratedReferenceToUnmoderated)
            }
            Some(ConsensusError::BasicError(error)) => Self::ReportedContractIssue(match error {
                BasicError::InvalidTokenNameCharacterError(_) => {
                    ReportedContractIssue::NameCharacters
                }
                BasicError::InvalidTokenNameLengthError(e) => ReportedContractIssue::NameLength {
                    min: e.min(),
                    max: e.max(),
                },
                BasicError::InvalidTokenLanguageCodeError(_) => ReportedContractIssue::LanguageCode,
                BasicError::DecimalsOverLimitError(e) => ReportedContractIssue::DecimalPlaces {
                    max: e.max_decimals(),
                },
                BasicError::InvalidTokenBaseSupplyError(_) => ReportedContractIssue::BaseSupply,
                BasicError::NonTransferableTokenTradeableError(_) => {
                    ReportedContractIssue::TradingWithoutTransfers
                }
                BasicError::DocumentActionFeesWithoutModerationError(_) => {
                    ReportedContractIssue::ModeratorFee
                }
                BasicError::InvalidTokenOncePerIdentityDistributionAmountError(e) => {
                    ReportedContractIssue::ClaimAmount {
                        max: e.max_amount(),
                    }
                }
                BasicError::PreProgrammedDistributionAmountOverLimitError(_) => {
                    ReportedContractIssue::ScheduledTotal
                }
                _ => return Self::ReportedRejection,
            }),
            Some(_) => Self::ReportedRejection,
            None => Self::Unknown,
        }
    }

    pub(crate) fn pending_message(self, network: Network, contract_id: Identifier) -> String {
        match self {
            Self::ReportedMissingGroupMember(member) => format!(
                "The network reported that group member {member} could not be found. Check status to see whether contract {contract_id} was created on {network}. While this registration is unresolved, the app does not start another paid creation on {network}."
            ),
            Self::ReportedExistingContract => format!(
                "The network reports that contract {contract_id} already exists on {network}. Check status to see whether contract {contract_id} is your token. While this registration is unresolved, the app does not start another paid creation on {network}."
            ),
            Self::ReportedContractIssue(issue) => format!(
                "{issue} Check status to see whether contract {contract_id} was created on {network}. While this registration is unresolved, the app does not start another paid creation on {network}."
            ),
            Self::ReportedRejection => format!(
                "The network reported that it rejected the registration. Check status to see whether contract {contract_id} was created on {network}. While this registration is unresolved, the app does not start another paid creation on {network}."
            ),
            _ => format!(
                "Token creation is not yet confirmed for contract {contract_id} on {network}. Check its status before making another creation attempt."
            ),
        }
    }
}

/// Versioned public recovery data, retained even if the originating screen closes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistrationRecord {
    pub attempt_id: [u8; 32],
    pub network: Network,
    pub owner: Identifier,
    pub contract_id: Identifier,
    pub token_id: Identifier,
    pub nonce: u64,
    pub key_id: u32,
    pub protocol_version: u32,
    pub contract_bytes: Vec<u8>,
    pub alias: String,
    pub status: RegistrationStatus,
}

impl RegistrationRecord {
    /// Whether another paid attempt remains unsafe.
    pub fn blocks_registration(&self) -> bool {
        !self.status.can_retry() && self.status != RegistrationStatus::Confirmed
    }
    /// Decodes an already validated recovery payload with bounded allocation and its original version.
    pub fn contract(&self) -> Result<DataContract, Box<ProtocolError>> {
        DataContract::versioned_deserialize_untrusted(
            &self.contract_bytes,
            false,
            PlatformVersion::get(self.protocol_version).map_err(ProtocolError::from)?,
        )
        .map_err(Box::new)
    }
    /// Acceptance is about every authored field, not just the deterministic ID.
    pub fn matches_contract(&self, accepted: &DataContract) -> Result<bool, Box<ProtocolError>> {
        let mut expected = self.contract()?;
        let version = PlatformVersion::get(self.protocol_version).map_err(ProtocolError::from)?;
        // Platform assigns these fields after it accepts the signed contract.
        expected.set_created_at(accepted.created_at());
        expected.set_updated_at(accepted.updated_at());
        expected.set_created_at_block_height(accepted.created_at_block_height());
        expected.set_updated_at_block_height(accepted.updated_at_block_height());
        expected.set_created_at_epoch(accepted.created_at_epoch());
        expected.set_updated_at_epoch(accepted.updated_at_epoch());
        Ok(accepted.id() == self.contract_id
            && accepted.owner_id() == self.owner
            && accepted.token_id(0) == Some(self.token_id)
            && DataContractInSerializationFormat::try_from_data_contract_for_transition(
                &expected, version,
            )? == DataContractInSerializationFormat::try_from_data_contract_for_transition(
                accepted, version,
            )?)
    }
}

/// A confirmed receipt remains a success when saving the local token cache fails.
#[derive(Debug, Clone, PartialEq)]
pub struct RegistrationOutcome {
    pub record: RegistrationRecord,
    pub local_cache_saved: bool,
    pub journal_saved: bool,
}

/// Typed serialization failures preserve their original diagnostic cause.
#[derive(Debug, thiserror::Error)]
pub enum ReviewJsonError {
    #[error("The contract preview could not be generated. Prepare the review again.")]
    Protocol(#[source] Box<ProtocolError>),
    #[error("The contract JSON could not be generated. Prepare the review again.")]
    Json(#[source] serde_json::Error),
}

/// The complete contract JSON in the format signed by a create transition at this version.
pub fn review_json(
    contract: &DataContract,
    version: &PlatformVersion,
) -> Result<String, ReviewJsonError> {
    let shape =
        DataContractInSerializationFormat::try_from_data_contract_for_transition(contract, version)
            .map_err(|source| ReviewJsonError::Protocol(Box::new(source)))?;
    serde_json::to_string_pretty(&shape).map_err(ReviewJsonError::Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::token_creator::{TokenDraft, contract::canonical_contract};
    use dash_sdk::dpp::data_contract::accessors::v1::DataContractV1Setters;
    use dash_sdk::dpp::serialization::PlatformSerializableWithPlatformVersion;

    fn fixture() -> (RegistrationRecord, DataContract) {
        let version = PlatformVersion::latest();
        let owner = Identifier::from([9; 32]);
        let params = TokenDraft::example(false)
            .parse(owner, Network::Testnet, version, 0)
            .unwrap();
        let contract = canonical_contract(owner, 8, params, version).unwrap();
        let record = RegistrationRecord {
            attempt_id: [1; 32],
            network: Network::Testnet,
            owner,
            contract_id: contract.id(),
            token_id: contract.token_id(0).unwrap(),
            nonce: 8,
            key_id: 1,
            protocol_version: version.protocol_version,
            contract_bytes: contract
                .serialize_to_bytes_with_platform_version(version)
                .unwrap(),
            alias: "Cloud".into(),
            status: RegistrationStatus::Unknown,
        };
        (record, contract)
    }
    /// A check can only find the contract; it never reopens paid creation.
    #[test]
    fn reported_refusals_do_not_promise_another_payment() {
        let contract = Identifier::from([2; 32]);
        for status in [
            RegistrationStatus::ReportedRejection,
            RegistrationStatus::ReportedMissingGroupMember(Identifier::from([4; 32])),
            RegistrationStatus::ReportedContractIssue(ReportedContractIssue::ModeratorFee),
            RegistrationStatus::ReportedExistingContract,
        ] {
            let message = status.pending_message(Network::Testnet, contract);
            assert!(!message.contains("paying again"), "{message}");
            assert!(
                message.contains("Check status to see whether contract"),
                "{message}"
            );
            assert!(
                message.contains("does not start another paid creation"),
                "{message}"
            );
        }
    }

    #[test]
    fn reported_localization_errors_cover_names_and_language_codes() {
        let length = ReportedContractIssue::NameLength { min: 2, max: 12 }.to_string();
        for message in [&length, &ReportedContractIssue::NameCharacters.to_string()] {
            assert!(
                message.contains("token name")
                    && message.contains("singular or plural form")
                    && message.contains("language code"),
                "{message}"
            );
        }
        assert!(length.contains("2 to 12 UTF-8 bytes"), "{length}");
    }

    #[test]
    fn token_registration_same_id_different_payload_is_a_conflict() {
        let (record, mut other) = fixture();
        other.keywords_mut().unwrap().push("different".into());
        assert!(!record.matches_contract(&other).unwrap());
        assert!(record.blocks_registration());
    }
    #[test]
    fn token_registration_acceptance_allows_only_server_creation_metadata() {
        let (record, mut accepted) = fixture();
        accepted.set_created_at(Some(123));
        accepted.set_created_at_block_height(Some(50));
        accepted.set_created_at_epoch(Some(1));
        assert!(record.matches_contract(&accepted).unwrap());
        assert_eq!(record.contract().unwrap().id(), accepted.id());
        assert_eq!(record.token_id, accepted.token_id(0).unwrap());
    }

    /// The hint a refused document reference gets, in lower case.
    fn reference_hint(cause: dash_sdk::dpp::consensus::ConsensusError) -> String {
        let RegistrationStatus::ReportedContractIssue(issue) =
            RegistrationStatus::reported(Some(&cause))
        else {
            panic!("a reference refusal must name its fix: {cause:?}");
        };
        issue.to_string().to_lowercase()
    }

    #[test]
    fn a_permanent_reference_to_removable_records_names_its_fix() {
        use dash_sdk::dpp::consensus::state::document::referenced_document_type_deletable_error::ReferencedDocumentTypeDeletableError;
        let hint = reference_hint(
            ReferencedDocumentTypeDeletableError::new(
                Identifier::from([5; 32]),
                "t".into(),
                "p".into(),
            )
            .into(),
        );
        assert!(hint.contains("permanent document reference"), "{hint}");
        assert!(hint.contains("deletable or moderated reference"), "{hint}");
    }

    #[test]
    fn a_deletable_reference_to_moderated_records_names_its_fix() {
        use dash_sdk::dpp::consensus::state::document::referenced_document_type_moderated_error::ReferencedDocumentTypeModeratedError;
        let hint = reference_hint(
            ReferencedDocumentTypeModeratedError::new(
                Identifier::from([5; 32]),
                "t".into(),
                "p".into(),
            )
            .into(),
        );
        assert!(hint.contains("deletable document reference"), "{hint}");
        assert!(hint.contains("make it a moderated reference"), "{hint}");
    }

    #[test]
    fn a_moderated_reference_to_unmoderated_records_names_its_fix() {
        use dash_sdk::dpp::consensus::state::document::referenced_document_type_not_moderated_error::ReferencedDocumentTypeNotModeratedError;
        let hint = reference_hint(
            ReferencedDocumentTypeNotModeratedError::new(
                Identifier::from([5; 32]),
                "t".into(),
                "p".into(),
            )
            .into(),
        );
        assert!(hint.contains("moderated document reference"), "{hint}");
        assert!(hint.contains("permanent or deletable reference"), "{hint}");
    }
}
