//! Preparation, immutable signing, and read-only recovery for Token Creator.

use super::*;
use crate::context::token_registration::TokenRegistrationJournal;
use crate::model::token_creator::{
    TokenDraft,
    contract::canonical_contract,
    registration::{
        PreparedRegistration, RegistrationOutcome, RegistrationRecord, RegistrationStatus,
    },
};
use dash_sdk::dpp::dashcore::hashes::sha256;
use dash_sdk::dpp::{
    data_contract::{
        accessors::{v0::DataContractV0Getters, v1::DataContractV1Getters},
        group::accessors::v0::GroupV0Getters,
        serialized_version::DataContractInSerializationFormat,
    },
    identity::{
        Identity, PartialIdentity, Purpose, SecurityLevel, accessors::IdentityGettersV0,
        identity_public_key::accessors::v0::IdentityPublicKeyGettersV0, signer::Signer,
    },
    serialization::{PlatformSerializable, PlatformSerializableWithPlatformVersion},
    state_transition::{
        StateTransition,
        data_contract_create_transition::{
            DataContractCreateTransition, accessors::DataContractCreateTransitionAccessorsV0,
            methods::DataContractCreateTransitionMethodsV0,
        },
    },
    version::PlatformVersion,
};
use dash_sdk::platform::transition::{
    broadcast::BroadcastStateTransition, put_settings::PutSettings,
};
use futures::{StreamExt, TryStreamExt, stream};
use std::collections::BTreeSet;

/// Backend-owned verdicts retained when persisting the receipt fails.
#[derive(Debug, Default)]
pub(crate) struct TokenCreationAcceptance {
    accepted: arc_swap::ArcSwapOption<RegistrationRecord>,
    refused: arc_swap::ArcSwapOption<RefusedRegistration>,
}

#[derive(Debug)]
struct RefusedRegistration {
    record: RegistrationRecord,
    rejection: Option<Arc<TaskError>>,
}

impl RefusedRegistration {
    fn error(&self) -> TaskError {
        match &self.rejection {
            Some(source) => TaskError::TokenCreatorRejected {
                network: self.record.network,
                owner: self.record.owner,
                contract_id: self.record.contract_id,
                source: source.clone(),
            },
            None => TaskError::TokenCreatorNotSent {
                source: Box::new(dash_sdk::Error::DapiClientError(
                    dash_sdk::dapi_client::DapiClientError::NoAvailableAddresses,
                )),
            },
        }
    }
}

async fn claim_after_preflight(
    journal: &TokenRegistrationJournal<'_>,
    record: &RegistrationRecord,
    contract: &DataContract,
    preflight: impl std::future::Future<Output = Result<u64, TaskError>>,
    now: impl FnOnce() -> u64,
) -> Result<(), TaskError> {
    preflight.await?;
    crate::model::token_creator::contract::validate_submission_time(contract, now()).map_err(
        |source| TaskError::InvalidTokenDraft {
            source: Box::new(source),
        },
    )?;
    journal.claim(record)
}

fn settings() -> Option<PutSettings> {
    let mut settings = PutSettings {
        identity_nonce_stale_time_s: Some(0),
        wait_timeout: Some(std::time::Duration::from_secs(60)),
        ..Default::default()
    };
    settings.request_settings.retries = Some(0);
    Some(settings)
}
fn protocol(source: impl Into<Box<ProtocolError>>) -> TaskError {
    TaskError::from(dash_sdk::Error::Protocol(*source.into()))
}

pub(super) fn ensure_signed_contract_matches_review(
    transition: &StateTransition,
    reviewed: &DataContract,
    version: &PlatformVersion,
) -> Result<(), TaskError> {
    let StateTransition::DataContractCreate(creation) = transition else {
        return Err(TaskError::TokenCreatorChanged);
    };
    let expected =
        DataContractInSerializationFormat::try_from_data_contract_for_transition(reviewed, version)
            .map_err(protocol)?;
    if creation.data_contract() != &expected {
        return Err(TaskError::TokenCreatorChanged);
    }
    Ok(())
}

async fn reserve_reviewed_nonce(
    sdk: &Sdk,
    owner: Identifier,
    reviewed: u64,
) -> Result<u64, TaskError> {
    sdk.refresh_identity_nonce(&owner).await;
    let current = sdk.get_identity_nonce(owner, false, settings()).await?;
    if current.checked_add(1) != Some(reviewed) {
        return Err(TaskError::TokenCreatorChanged);
    }
    // This is the only reservation. Another identity operation may have reserved in between.
    let reserved = sdk.get_identity_nonce(owner, true, settings()).await?;
    if reserved != reviewed {
        return Err(TaskError::TokenCreatorChanged);
    }
    Ok(reserved)
}

async fn validate_creator_group_members(
    sdk: &Sdk,
    contract: &DataContract,
    owner: &Identity,
    draft: &TokenDraft,
) -> Result<(), TaskError> {
    use crate::model::token_creator::{DraftError, DraftField, DraftIssue, Section};

    let members: BTreeSet<_> = contract
        .groups()
        .values()
        .flat_map(|group| group.members().keys().copied())
        .collect();
    // Platform checks the member's master-key tree. An identity without a
    // master key does not qualify, even if getIdentity returns a record.
    let has_master_key = |identity: &Identity| {
        identity
            .public_keys()
            .values()
            .any(|key| key.security_level() == SecurityLevel::MASTER)
    };
    let checks = stream::iter(members)
        .map(|identity| async move {
            let eligible = if identity == owner.id() {
                has_master_key(owner)
            } else {
                Identity::fetch(sdk, identity)
                    .await?
                    .as_ref()
                    .is_some_and(has_master_key)
            };
            if !eligible {
                let mut source = DraftError::new(
                    Section::Groups,
                    DraftField::GroupMemberIdentity,
                    DraftIssue::GroupMemberNotFound { identity },
                );
                source.input = draft.member_input(identity);
                return Err(TaskError::InvalidTokenDraft {
                    source: Box::new(source),
                });
            }
            Ok::<_, TaskError>(())
        })
        .buffered(8);
    await_network_request_with_timeout(
        NETWORK_REQUEST_TIMEOUT,
        checks.try_for_each(futures::future::ok),
        |source| TaskError::TokenCreatorReadTimeout { source },
    )
    .await?
}

impl AppContext {
    /// Schedule a balance refresh after confirmation and local token caching.
    pub(super) fn finish_token_creation(
        self: &Arc<Self>,
        result: Result<BackendTaskSuccessResult, TaskError>,
        sender: crate::utils::egui_mpsc::SenderAsync<TaskResult>,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        if let Ok(BackendTaskSuccessResult::TokenCreationOutcome(outcome)) = &result
            && outcome.record.status == RegistrationStatus::Confirmed
            && outcome.local_cache_saved
        {
            self.spawn_token_creation_balance_refresh(sender);
        }
        result
    }

    async fn creator_current_owner(
        &self,
        sdk: &Sdk,
        owner: Identifier,
        key: &IdentityPublicKey,
    ) -> Result<QualifiedIdentity, TaskError> {
        let fresh = await_network_request_with_timeout(
            NETWORK_REQUEST_TIMEOUT,
            Identity::fetch(sdk, owner),
            |source| TaskError::TokenCreatorReadTimeout { source },
        )
        .await??
        .ok_or(TaskError::TokenCreatorOwnerNotFound)?;
        let current = fresh
            .get_public_key_by_id(key.id())
            .ok_or(TaskError::TokenCreatorKeyUnavailable)?;
        if current != key
            || key.disabled_at().is_some()
            || key.contract_bounds().is_some()
            || key.purpose() != Purpose::AUTHENTICATION
            || !matches!(
                key.security_level(),
                SecurityLevel::CRITICAL | SecurityLevel::HIGH
            )
        {
            return Err(TaskError::TokenCreatorKeyUnavailable);
        }
        let mut local = self
            .get_local_qualified_identity(&owner)?
            .ok_or(TaskError::TokenCreatorOwnerNotFound)?;
        if local.network != self.network || !local.can_sign_with(key) {
            return Err(TaskError::TokenCreatorKeyUnavailable);
        }
        local.identity = fresh;
        Ok(local)
    }

    pub(super) async fn prepare_token_creation(
        &self,
        sdk: &Sdk,
        draft: TokenDraft,
        owner: Identifier,
        key: IdentityPublicKey,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        let journal = self.token_registration_journal()?;
        if journal
            .read()?
            .is_some_and(|record| record.blocks_registration())
        {
            return Err(TaskError::TokenCreatorBusy);
        }
        let identity = self.creator_current_owner(sdk, owner, &key).await?;
        sdk.refresh_identity_nonce(&owner).await;
        let nonce = sdk
            .get_identity_nonce(owner, false, settings())
            .await?
            .checked_add(1)
            .ok_or(TaskError::TokenCreatorChanged)?;
        let version = sdk.version();
        let params = draft
            .parse(
                owner,
                self.network,
                version,
                chrono::Utc::now().timestamp_millis().max(0) as u64,
            )
            .map_err(|source| TaskError::InvalidTokenDraft {
                source: Box::new(source),
            })?;
        let alias = params
            .token_names
            .first()
            .map(|entry| entry.0.clone())
            .unwrap_or_default();
        let contract = canonical_contract(owner, nonce, params, version).map_err(|source| {
            TaskError::InvalidTokenDraft {
                source: Box::new(source),
            }
        })?;
        validate_creator_group_members(sdk, &contract, &identity.identity, &draft).await?;
        // The transition is built here, not by `PutContract`, so run its preflight.
        dash_sdk::platform::transition::put_contract::ensure_private_document_entries_fit(
            &contract, None,
        )
        .map_err(|error| match error {
            dash_sdk::Error::Protocol(source) => TaskError::InvalidTokenDraft {
                source: Box::new(crate::model::token_creator::DraftError::private_documents(
                    source, version,
                )),
            },
            other => TaskError::from(other),
        })?;
        let registration_cost =
            crate::model::fee_estimation::token_creator_registration_charge(&contract, version)
                .map_err(protocol)?;
        Ok(BackendTaskSuccessResult::TokenCreationPrepared(Box::new(
            PreparedRegistration {
                contract,
                nonce,
                key,
                network: self.network,
                protocol_version: version.protocol_version,
                alias,
                registration_cost,
                owner_balance: identity.identity.balance(),
            },
        )))
    }

    pub(super) async fn submit_token_creation(
        &self,
        sdk: &Sdk,
        prepared: PreparedRegistration,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        let journal = self.token_registration_journal()?;
        if journal
            .read()?
            .is_some_and(|record| record.blocks_registration())
        {
            return Err(TaskError::TokenCreatorBusy);
        }
        if prepared.network != self.network
            || prepared.protocol_version != sdk.version().protocol_version
        {
            return Err(TaskError::TokenCreatorChanged);
        }
        crate::model::token_creator::contract::validate_submission_time(
            &prepared.contract,
            chrono::Utc::now().timestamp_millis().max(0) as u64,
        )
        .map_err(|source| TaskError::InvalidTokenDraft {
            source: Box::new(source),
        })?;
        let owner = prepared.contract.owner_id();
        let identity = self
            .creator_current_owner(sdk, owner, &prepared.key)
            .await?;
        let required = crate::model::fee_estimation::token_creator_registration_charge(
            &prepared.contract,
            sdk.version(),
        )
        .map_err(protocol)?;
        if required != prepared.registration_cost {
            return Err(TaskError::TokenCreatorChanged);
        }
        if identity.identity.balance() < required {
            return Err(TaskError::TokenCreatorInsufficientCredits {
                available: identity.identity.balance(),
                required,
            });
        }
        crate::backend_task::contract::prepare_contract_signing_key(sdk, &identity, &prepared.key)
            .await?;
        let nonce = reserve_reviewed_nonce(sdk, owner, prepared.nonce).await?;
        let version = sdk.version();
        if version.protocol_version != prepared.protocol_version {
            return Err(TaskError::TokenCreatorChanged);
        }
        let partial = PartialIdentity {
            id: owner,
            loaded_public_keys: BTreeMap::from([(prepared.key.id(), prepared.key.clone())]),
            balance: Some(identity.identity.balance()),
            revision: None,
            not_found_public_keys: Default::default(),
        };
        // Default PutContract would choose another nonce and ID. Sign exactly this approved contract.
        let transition = DataContractCreateTransition::new_from_data_contract(
            prepared.contract.clone(),
            nonce,
            &partial,
            prepared.key.id(),
            &identity,
            version,
            None,
        )
        .await
        .map_err(protocol)?;
        ensure_signed_contract_matches_review(&transition, &prepared.contract, version)?;
        let contract_bytes = prepared
            .contract
            .serialize_to_bytes_with_platform_version(version)
            .map_err(protocol)?;
        let mut binding = contract_bytes.clone();
        binding.extend_from_slice(&prepared.key.id().to_be_bytes());
        binding.extend_from_slice(crate::wallet_backend::network_prefix(self.network).as_bytes());
        let record = RegistrationRecord {
            attempt_id: sha256::Hash::hash(&binding).to_byte_array(),
            network: self.network,
            owner,
            contract_id: prepared.contract.id(),
            token_id: prepared
                .contract
                .token_id(0)
                .ok_or(TaskError::TokenCreatorChanged)?,
            nonce,
            key_id: prepared.key.id(),
            protocol_version: version.protocol_version,
            contract_bytes,
            alias: prepared.alias,
            status: RegistrationStatus::Submitted,
        };
        if sdk.version().protocol_version != prepared.protocol_version {
            return Err(TaskError::TokenCreatorChanged);
        }
        // The SDK serializes before dispatch. Do this deterministic check before the durable claim.
        let encoded =
            transition
                .serialize_to_bytes()
                .map_err(|source| TaskError::InvalidTokenDraft {
                    source: Box::new(crate::model::token_creator::DraftError::protocol(
                        crate::model::token_creator::Section::Review,
                        crate::model::token_creator::DraftField::ContractSize,
                        source,
                    )),
                })?;
        crate::model::token_creator::contract::validate_creation_size(encoded.len(), version)
            .map_err(|source| TaskError::InvalidTokenDraft {
                source: Box::new(source),
            })?;
        claim_after_preflight(
            &journal,
            &record,
            &prepared.contract,
            crate::backend_task::contract::prepare_contract_signing_key(
                sdk,
                &identity,
                &prepared.key,
            ),
            || chrono::Utc::now().timestamp_millis().max(0) as u64,
        )
        .await?;
        // A corrected retry may reuse the immutable record. The previous refusal no longer applies.
        self.token_creation_acceptance.refused.store(None);
        if let Err(error) = transition.broadcast(sdk, settings()).await {
            return self.creator_broadcast_error(&journal, record, error);
        }
        match transition
            .wait_for_response::<DataContract>(sdk, settings())
            .await
        {
            Ok(contract) => self.creator_accept(&journal, record, contract),
            Err(error) => self.creator_unknown(&journal, record, error),
        }
    }

    fn creator_broadcast_error(
        &self,
        journal: &TokenRegistrationJournal,
        mut record: RegistrationRecord,
        source: dash_sdk::Error,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        // With retries=0 the bare variant occurs before transport initialization. The
        // NoAvailableAddressesToRetry wrapper can follow a send and is deliberately excluded.
        let rejection = if matches!(
            source,
            dash_sdk::Error::DapiClientError(
                dash_sdk::dapi_client::DapiClientError::NoAvailableAddresses
            )
        ) {
            record.status = RegistrationStatus::NotSubmitted;
            None
        } else if let dash_sdk::Error::Protocol(ProtocolError::ConsensusError(cause)) = &source {
            // A bare CheckTx refusal precedes acceptance. An existing contract still needs a read.
            let report = RegistrationStatus::reported(Some(cause));
            if report == RegistrationStatus::ReportedExistingContract {
                return self.creator_unknown(journal, record, source);
            }
            record.status = RegistrationStatus::Rejected;
            let rejection =
                if let RegistrationStatus::ReportedMissingGroupMember(member_id) = report {
                    TaskError::RegistrationGroupMemberNotFound {
                        member_id,
                        source: Box::new(source),
                    }
                } else {
                    match TaskError::from(source) {
                        TaskError::SdkError { source_error } => {
                            TaskError::PlatformRejected { source_error }
                        }
                        classified => classified,
                    }
                };
            Some(Arc::new(rejection))
        } else {
            return self.creator_unknown(journal, record, source);
        };
        let refused = Arc::new(RefusedRegistration { record, rejection });
        self.token_creation_acceptance
            .refused
            .store(Some(refused.clone()));
        self.settle_creator_refusal(journal, &refused)
    }

    fn settle_creator_refusal(
        &self,
        journal: &TokenRegistrationJournal,
        refused: &RefusedRegistration,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        journal.update(&refused.record)?;
        self.token_creation_acceptance.refused.store(None);
        Err(refused.error())
    }

    fn creator_unknown(
        &self,
        journal: &TokenRegistrationJournal,
        mut record: RegistrationRecord,
        source: dash_sdk::Error,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        record.status = RegistrationStatus::reported(source.consensus_error());
        if let Err(error) = journal.update(&record) {
            tracing::warn!(
                ?error,
                "Could not update unresolved token registration; submitted marker remains"
            );
        }
        Err(TaskError::TokenCreatorUnconfirmed {
            network: record.network,
            contract_id: record.contract_id,
            source: Box::new(source),
        })
    }

    fn creator_accept(
        &self,
        journal: &TokenRegistrationJournal,
        mut record: RegistrationRecord,
        contract: DataContract,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        if !record.matches_contract(&contract).map_err(protocol)? {
            record.status = RegistrationStatus::Conflict;
            journal.update(&record)?;
            return Err(TaskError::TokenCreatorConflict {
                network: record.network,
                contract_id: record.contract_id,
            });
        }
        // Receipt identifiers come from the accepted contract, never the editable draft.
        record.contract_id = contract.id();
        record.token_id = contract.token_id(0).ok_or(TaskError::TokenCreatorChanged)?;
        record.status = RegistrationStatus::Confirmed;
        self.token_creation_acceptance
            .accepted
            .store(Some(Arc::new(record.clone())));
        let journal_saved = journal
            .update(&record)
            .map_err(|error| {
                tracing::warn!(?error, "Token accepted but receipt persistence failed")
            })
            .is_ok();
        let local_cache_saved = self
            .creator_cache_receipt(&contract, &record.alias)
            .map_err(|error| {
                tracing::warn!(?error, "Token accepted but local cache persistence failed")
            })
            .is_ok();
        Ok(BackendTaskSuccessResult::TokenCreationOutcome(Box::new(
            RegistrationOutcome {
                record,
                local_cache_saved,
                journal_saved,
            },
        )))
    }

    /// Repairs local caches before a confirmed receipt can be replaced.
    pub(crate) fn repair_token_creation_receipt(
        &self,
        record: &RegistrationRecord,
    ) -> Result<(), TaskError> {
        let contract = record.contract().map_err(protocol)?;
        self.creator_cache_receipt(&contract, &record.alias)
    }

    /// Saves the accepted contract and its token only where nothing is cached yet: a later
    /// configuration update may have replaced the creation-time settings.
    fn creator_cache_receipt(&self, accepted: &DataContract, alias: &str) -> Result<(), TaskError> {
        let cached = self
            .get_contract_by_id(&accepted.id())?
            .map(|cached| cached.contract);
        let contract = cached.as_ref().unwrap_or(accepted);
        let mut missing = Vec::new();
        for position in accepted.tokens().keys().copied() {
            if let Some(token_id) = contract.token_id(position) {
                if self.has_token_entry(&token_id)? {
                    // Preserve existing bytes, but only report a readable cache as saved.
                    self.get_token_config_for_id(&token_id)?;
                } else {
                    missing.push(position);
                }
            }
        }
        // The contract entry itself is written only when absent.
        self.insert_contract_if_not_exists(
            contract,
            Some(alias),
            crate::model::qualified_contract::InsertTokensToo::SomeTokensShouldBeAdded(missing),
        )
    }

    /// Retries a receipt save using backend acceptance or an already confirmed journal entry.
    pub(super) fn save_confirmed_token_creation(
        &self,
        proven: RegistrationRecord,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        let journal = self.token_registration_journal()?;
        let current = journal.read()?.ok_or(TaskError::TokenCreatorChanged)?;
        if proven.status != RegistrationStatus::Confirmed
            || proven.network != self.network
            || current.attempt_id != proven.attempt_id
            || current.contract_bytes != proven.contract_bytes
        {
            return Err(TaskError::TokenCreatorChanged);
        }
        if current.status != RegistrationStatus::Confirmed
            && !self
                .token_creation_acceptance
                .accepted
                .load_full()
                .is_some_and(|accepted| *accepted == proven)
        {
            return Err(TaskError::TokenCreatorChanged);
        }
        let accepted = proven.contract().map_err(protocol)?;
        self.creator_accept(&journal, current, accepted)
    }

    pub(super) async fn check_token_creation(
        &self,
        sdk: &Sdk,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        let journal = self.token_registration_journal()?;
        let mut record = journal.read()?.ok_or(TaskError::TokenCreatorChanged)?;
        if record.network != self.network {
            return Err(TaskError::TokenCreatorChanged);
        }
        if record.status == RegistrationStatus::Confirmed {
            // Re-saving a proven historical receipt must not depend on the contract's
            // later state (it may have been updated) or downgrade an accepted payment.
            let accepted = record.contract().map_err(protocol)?;
            return self.creator_accept(&journal, record, accepted);
        }
        if let Some(refused) = self.token_creation_acceptance.refused.load_full() {
            let mut expected = record.clone();
            expected.status = refused.record.status;
            if expected == refused.record {
                return self.settle_creator_refusal(&journal, &refused);
            }
        }
        if record.status.can_retry() {
            return Err(TaskError::TokenCreatorChanged);
        }
        match await_network_request_with_timeout(
            NETWORK_REQUEST_TIMEOUT,
            DataContract::fetch(sdk, record.contract_id),
            |source| TaskError::TokenCreatorReadTimeout { source },
        )
        .await??
        {
            Some(contract) => self.creator_accept(&journal, record, contract),
            None => {
                if matches!(
                    record.status,
                    RegistrationStatus::Submitted | RegistrationStatus::Conflict
                ) {
                    record.status = RegistrationStatus::Unknown;
                }
                journal.update(&record)?;
                Ok(BackendTaskSuccessResult::TokenCreationOutcome(Box::new(
                    RegistrationOutcome {
                        record,
                        local_cache_saved: false,
                        journal_saved: true,
                    },
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dash_sdk::dpp::data_contract::accessors::v1::DataContractV1Getters;
    fn fixture(context: &AppContext) -> (RegistrationRecord, DataContract) {
        let version = PlatformVersion::latest();
        let owner = Identifier::from([19; 32]);
        let params = TokenDraft::example(false)
            .parse(owner, context.network, version, 0)
            .unwrap();
        let contract = canonical_contract(owner, 7, params, version).unwrap();
        let record = RegistrationRecord {
            attempt_id: [23; 32],
            network: context.network,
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
            status: RegistrationStatus::Unknown,
        };
        (record, contract)
    }

    #[tokio::test]
    async fn token_contract_recovery_accepts_the_signed_document_definition() {
        use dash_sdk::dpp::data_contract::accessors::v1::DataContractV1Setters;

        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (mut record, _) = fixture(&context);
        let version = PlatformVersion::get(16).unwrap();
        let mut draft = TokenDraft::example(false);
        draft.documents = serde_json::json!({
            "note": {
                "type": "object",
                "properties": {"author": {"type": "identifier", "position": 0}},
                "required": ["author"],
                "additionalProperties": false
            }
        })
        .to_string();
        let params = draft
            .parse(record.owner, context.network, version, 0)
            .unwrap();
        let reviewed = canonical_contract(record.owner, record.nonce, params, version).unwrap();
        record.contract_bytes = reviewed
            .serialize_to_bytes_with_platform_version(version)
            .unwrap();
        let signed = DataContractInSerializationFormat::try_from_data_contract_for_transition(
            &reviewed, version,
        )
        .unwrap();
        let mut accepted =
            DataContract::try_from_platform_versioned(signed, false, &mut vec![], version).unwrap();
        accepted.set_created_at(Some(1234));
        context
            .token_registration_journal()
            .unwrap()
            .claim(&record)
            .unwrap();
        let mut sdk = mock_sdk();
        sdk.mock()
            .expect_fetch(record.contract_id, Some(accepted))
            .await
            .unwrap();
        let result = context.check_token_creation(&sdk).await;
        assert!(
            matches!(result, Ok(BackendTaskSuccessResult::TokenCreationOutcome(ref outcome))
            if outcome.record.status == RegistrationStatus::Confirmed),
            "{result:?}"
        );
        assert_eq!(
            context.token_registration_record().unwrap().unwrap().status,
            RegistrationStatus::Confirmed
        );
    }

    #[tokio::test]
    async fn allocation_expiring_during_preflight_never_claims_or_broadcasts() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (record, _) = fixture(&context);
        let version = PlatformVersion::latest();
        let mut draft = TokenDraft::example(false);
        draft.scheduled_enabled = true;
        draft
            .scheduled
            .push(crate::model::token_creator::ScheduleDraft {
                id: 0,
                timestamp: Some(1000),
                recipient: crate::model::token_creator::Recipient::Owner,
                amount: crate::model::token_creator::amount::TokenAmountInput::tokens("1"),
            });
        let contract = canonical_contract(
            record.owner,
            7,
            draft
                .parse(record.owner, context.network, version, 0)
                .unwrap(),
            version,
        )
        .unwrap();
        let journal = context.token_registration_journal().unwrap();
        let clock = std::cell::Cell::new(999);
        let mut broadcast = false;
        let result = async {
            claim_after_preflight(
                &journal,
                &record,
                &contract,
                async {
                    tokio::task::yield_now().await;
                    clock.set(1001);
                    Ok(0)
                },
                || clock.get(),
            )
            .await?;
            broadcast = true;
            Ok::<_, TaskError>(())
        }
        .await;
        assert!(
            matches!(result, Err(TaskError::InvalidTokenDraft { source })
            if source.section == crate::model::token_creator::Section::Distribution)
        );
        assert!(journal.read().unwrap().is_none());
        assert!(!broadcast);
    }

    async fn dispatch_recovers_payer_balance(local_cache_available: bool) {
        use crate::backend_task::{BackendTask, CacheDomain, CacheUpdate};
        use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
        use dash_sdk::query_types::IdentityBalance;

        let dir = tempfile::tempdir().unwrap();
        let context = if local_cache_available {
            crate::context::test_support::wired_test_app_context(dir.path()).await
        } else {
            let context = crate::context::test_support::test_app_context(dir.path());
            // Identity storage works, but the token cache requires a ready wallet backend.
            context.set_det_kv_override_for_test(crate::wallet_backend::DetKv::from_store(
                Arc::new(crate::wallet_backend::kv_test_support::InMemoryKv::default()),
            ));
            context
        };
        let (record, accepted) = fixture(&context);
        context
            .token_registration_journal()
            .unwrap()
            .claim(&record)
            .unwrap();
        let mut payer =
            crate::context::test_support::bare_user_identity(record.owner, context.network);
        payer.identity.set_balance(10_000_000_000);
        context.update_local_qualified_identity(&payer).unwrap();
        let stored_balance = || {
            context
                .get_local_qualified_identity(&record.owner)
                .unwrap()
                .unwrap()
                .identity
                .balance()
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let sender = crate::utils::egui_mpsc::SenderAsync::new(tx, context.egui_ctx().clone());
        let task = || BackendTask::TokenTask(Box::new(TokenTask::CheckTokenCreation));
        let mut sdk = mock_sdk();
        sdk.mock()
            .expect_fetch::<DataContract, _>(record.contract_id, None)
            .await
            .unwrap();
        context.sdk.store(Arc::new(sdk));

        // A successful status query with no confirmation must not read credits.
        let gate = context.test_fee_payer_refresh_gate.lock().await;
        let result = context
            .run_backend_task(task(), sender.clone())
            .await
            .unwrap();
        let BackendTaskSuccessResult::TokenCreationOutcome(outcome) = result else {
            panic!("expected unresolved receipt");
        };
        assert_eq!(outcome.record.status, RegistrationStatus::Unknown);
        assert!(!context.subtasks.is_active("fee_payer_balance_refresh"));
        assert_eq!(stored_balance(), 10_000_000_000);
        assert!(
            rx.try_recv().is_err(),
            "unresolved outcome announced a cache change"
        );

        let mut sdk = mock_sdk();
        sdk.mock()
            .expect_fetch(record.contract_id, Some(accepted))
            .await
            .unwrap();
        sdk.mock()
            .expect_fetch::<IdentityBalance, _>(record.owner, Some(9_000_000_000))
            .await
            .unwrap();
        context.sdk.store(Arc::new(sdk));
        let result = context.run_backend_task(task(), sender).await.unwrap();
        let BackendTaskSuccessResult::TokenCreationOutcome(outcome) = result else {
            panic!("expected confirmed receipt");
        };
        assert_eq!(outcome.record.status, RegistrationStatus::Confirmed);
        assert_eq!(outcome.local_cache_saved, local_cache_available);
        assert_eq!(
            stored_balance(),
            10_000_000_000,
            "balance read delayed the receipt"
        );
        drop(gate);

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match rx.recv().await {
                    Some(TaskResult::CacheUpdated(update))
                        if update.domain == CacheDomain::Identities =>
                    {
                        assert_eq!(
                            update,
                            CacheUpdate {
                                network: context.network,
                                domain: CacheDomain::Identities
                            }
                        );
                        break;
                    }
                    Some(_) => continue,
                    None => panic!("channel closed before the payer balance was announced"),
                }
            }
        })
        .await
        .expect("recovered confirmation must announce the payer balance refresh");
        assert_eq!(stored_balance(), 9_000_000_000);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn token_creation_recovery_dispatch_refreshes_owner_credits() {
        dispatch_recovers_payer_balance(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn token_creation_recovery_dispatch_refreshes_credits_when_token_cache_fails() {
        dispatch_recovers_payer_balance(false).await;
    }

    #[test]
    fn token_registration_transport_or_retry_exhaustion_remains_unknown() {
        for source in [
            dash_sdk::Error::Generic("fixture transport timeout".into()),
            dash_sdk::Error::NoAvailableAddressesToRetry(Box::new(
                dash_sdk::Error::DapiClientError(
                    dash_sdk::dapi_client::DapiClientError::NoAvailableAddresses,
                ),
            )),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let context = crate::context::test_support::test_app_context(dir.path());
            let (record, _) = fixture(&context);
            let journal = context.token_registration_journal().unwrap();
            journal.claim(&record).unwrap();
            assert!(
                context
                    .creator_broadcast_error(&journal, record, source)
                    .is_err()
            );
            assert_eq!(
                journal.read().unwrap().unwrap().status,
                RegistrationStatus::Unknown
            );
            assert!(
                context
                    .token_creation_acceptance
                    .refused
                    .load_full()
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn token_registration_confirmed_receipt_is_not_downgraded_by_a_later_absent_read() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (mut record, _) = fixture(&context);
        record.status = RegistrationStatus::Confirmed;
        context
            .token_registration_journal()
            .unwrap()
            .claim(&record)
            .unwrap();
        let mut sdk = dash_sdk::SdkBuilder::new_mock()
            .with_version(PlatformVersion::latest())
            .build()
            .unwrap();
        sdk.mock()
            .expect_fetch::<DataContract, _>(record.contract_id, None)
            .await
            .unwrap();
        let result = context.check_token_creation(&sdk).await.unwrap();
        let BackendTaskSuccessResult::TokenCreationOutcome(outcome) = result else {
            panic!("receipt")
        };
        assert_eq!(outcome.record.status, RegistrationStatus::Confirmed);
        assert!(
            !context
                .token_registration_record()
                .unwrap()
                .unwrap()
                .blocks_registration()
        );
    }

    #[tokio::test]
    async fn definite_no_send_survives_failed_journal_update() {
        for changed in 0..3 {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(crate::wallet_backend::kv_test_support::FailingKv::default());
            let context = crate::context::test_support::test_app_context_with_kv(
                dir.path(),
                Arc::new(crate::wallet_backend::DetKv::from_store(store.clone())),
            );
            let (mut record, _) = fixture(&context);
            record.status = RegistrationStatus::Submitted;
            let journal = context.token_registration_journal().unwrap();
            journal.claim(&record).unwrap();
            store.fail_next_puts_containing("token-registration", 1);
            let error = dash_sdk::Error::DapiClientError(
                dash_sdk::dapi_client::DapiClientError::NoAvailableAddresses,
            );
            assert!(matches!(
                context.creator_broadcast_error(&journal, record.clone(), error),
                Err(TaskError::TokenCreatorJournal { .. })
            ));
            assert_eq!(journal.read().unwrap(), Some(record.clone()));
            drop(journal);
            if changed != 0 {
                if changed == 2 {
                    record.attempt_id = [98; 32];
                }
                // Vary the alias independently of the attempt identifier.
                if changed == 1 {
                    record.alias.push_str(" changed");
                }
                context
                    .app_kv()
                    .put(
                        crate::wallet_backend::DetScope::Global,
                        "testnet:token-registration:v1",
                        &record,
                    )
                    .unwrap();
            }
            let mut sdk = dash_sdk::SdkBuilder::new_mock()
                .with_version(PlatformVersion::latest())
                .build()
                .unwrap();
            sdk.mock()
                .expect_fetch::<DataContract, _>(record.contract_id, None)
                .await
                .unwrap();
            if changed == 0 {
                store.fail_next_puts_containing("token-registration", 1);
                assert!(matches!(
                    context.check_token_creation(&sdk).await,
                    Err(TaskError::TokenCreatorJournal { .. })
                ));
                assert_eq!(
                    context.token_registration_record().unwrap(),
                    Some(record.clone())
                );
            }
            let result = context.check_token_creation(&sdk).await;
            let current = context.token_registration_record().unwrap().unwrap();
            if changed != 0 {
                assert!(current.blocks_registration());
                assert_eq!(current.alias, record.alias);
            } else {
                assert!(
                    matches!(result, Err(TaskError::TokenCreatorNotSent { .. })),
                    "{result:?}"
                );
                assert_eq!(current.status, RegistrationStatus::NotSubmitted);
                assert!(
                    context
                        .token_creation_acceptance
                        .refused
                        .load_full()
                        .is_none()
                );
                assert!(!current.blocks_registration());
                let mut next = record;
                next.attempt_id = [99; 32];
                context
                    .token_registration_journal()
                    .unwrap()
                    .claim(&next)
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn creator_review_feedback_rejection_survives_a_transient_journal_failure() {
        use dash_sdk::dpp::consensus::state::group::IdentityMemberOfGroupNotFoundError;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::wallet_backend::kv_test_support::FailingKv::default());
        let context = crate::context::test_support::test_app_context_with_kv(
            dir.path(),
            Arc::new(crate::wallet_backend::DetKv::from_store(store.clone())),
        );
        let (mut record, _) = fixture(&context);
        record.status = RegistrationStatus::Submitted;
        let journal = context.token_registration_journal().unwrap();
        journal.claim(&record).unwrap();
        store.fail_next_puts_containing("token-registration", 1);
        let member = Identifier::from([5; 32]);
        let cause = IdentityMemberOfGroupNotFoundError::new(record.contract_id, 0, member).into();
        let source = dash_sdk::Error::Protocol(ProtocolError::ConsensusError(Box::new(cause)));
        assert!(matches!(
            context.creator_broadcast_error(&journal, record.clone(), source),
            Err(TaskError::TokenCreatorJournal { .. })
        ));
        assert!(matches!(
            journal.claim(&record),
            Err(TaskError::TokenCreatorBusy)
        ));
        drop(journal);
        let mut sdk = mock_sdk();
        sdk.mock()
            .expect_fetch::<DataContract, _>(record.contract_id, None)
            .await
            .unwrap();
        let error = context.check_token_creation(&sdk).await.unwrap_err();
        assert!(error.to_string().contains(&format!("{member}")), "{error}");
        assert_eq!(
            context.token_registration_record().unwrap().unwrap().status,
            RegistrationStatus::Rejected
        );
    }

    #[tokio::test]
    async fn registration_feedback_wait_rejection_retains_safe_cause_across_status_checks() {
        use crate::model::fee_estimation::format_credits_as_dash;
        use dash_sdk::dpp::consensus::{
            ConsensusError,
            basic::data_contract::{
                DecimalsOverLimitError, InvalidTokenBaseSupplyError, InvalidTokenLanguageCodeError,
                InvalidTokenNameCharacterError, InvalidTokenNameLengthError,
            },
            state::identity::IdentityInsufficientBalanceError,
        };
        use dash_sdk::dpp::consensus::basic::{
            contract_moderation::DocumentActionFeesWithoutModerationError,
            data_contract::{NonTransferableTokenTradeableError, PreProgrammedDistributionAmountOverLimitError},
            token::InvalidTokenOncePerIdentityDistributionAmountError,
        };
        use dash_sdk::dpp::consensus::state::document::referenced_document_type_not_deletable_error::ReferencedDocumentTypeNotDeletableError;
        let cases: [(ConsensusError, Vec<String>); 11] = [
            (
                NonTransferableTokenTradeableError::new(0).into(),
                vec!["transfer".into(), "trading".into()],
            ),
            (
                DocumentActionFeesWithoutModerationError::new("opaque".into()).into(),
                vec!["moderator".into(), "fee".into()],
            ),
            (
                InvalidTokenOncePerIdentityDistributionAmountError::new(0, 100).into(),
                vec!["claim".into(), "100".into()],
            ),
            (
                PreProgrammedDistributionAmountOverLimitError::new(0, 1_758_140_722_000).into(),
                vec!["scheduled".into(), "reduce".into()],
            ),
            (
                ReferencedDocumentTypeNotDeletableError::new(
                    Identifier::from([5; 32]),
                    "opaque".into(),
                    "opaque".into(),
                )
                .into(),
                vec!["permanent".into(), "reference".into()],
            ),
            (
                IdentityInsufficientBalanceError::new(
                    Identifier::from([5; 32]),
                    100_000_000_000,
                    300_000_000_000,
                )
                .into(),
                vec![
                    format_credits_as_dash(100_000_000_000),
                    format_credits_as_dash(300_000_000_000),
                    "top up".into(),
                ],
            ),
            (
                DecimalsOverLimitError::new(20, 8).into(),
                vec!["decimal".into(), "8".into()],
            ),
            (
                InvalidTokenBaseSupplyError::new(u64::MAX).into(),
                vec!["supply".into()],
            ),
            (
                InvalidTokenLanguageCodeError::new("opaque".into()).into(),
                vec!["language code".into()],
            ),
            (
                InvalidTokenNameCharacterError::new("singular form".into(), "opaque".into()).into(),
                vec!["name".into(), "character".into()],
            ),
            (
                InvalidTokenNameLengthError::new(30, 3, 24, "singular form").into(),
                vec!["name".into(), "24".into()],
            ),
        ];
        for (cause, expected) in cases {
            let dir = tempfile::tempdir().unwrap();
            let context = crate::context::test_support::test_app_context(dir.path());
            let (mut record, _) = fixture(&context);
            record.status = RegistrationStatus::Submitted;
            let journal = context.token_registration_journal().unwrap();
            journal.claim(&record).unwrap();
            let error = context
                .creator_unknown(
                    &journal,
                    record.clone(),
                    dash_sdk::error::StateTransitionBroadcastError {
                        code: 12345,
                        message: "opaque".into(),
                        cause: Some(cause),
                    }
                    .into(),
                )
                .unwrap_err();
            assert!(format!("{error:?}").contains("opaque"));
            let message = error.to_string();
            for expected in expected {
                assert!(
                    message.to_lowercase().contains(&expected.to_lowercase()),
                    "{message} lacks {expected}"
                );
            }
            assert!(!message.contains("opaque"));
            assert!(message.contains("status"));
            drop(journal);
            let mut sdk = mock_sdk();
            sdk.mock()
                .expect_fetch::<DataContract, _>(record.contract_id, None)
                .await
                .unwrap();
            context.check_token_creation(&sdk).await.unwrap();
            let saved = context.token_registration_record().unwrap().unwrap();
            assert_eq!(
                saved
                    .status
                    .pending_message(saved.network, saved.contract_id),
                message
            );
            assert!(saved.blocks_registration());
            assert!(matches!(
                context.token_registration_journal().unwrap().claim(&record),
                Err(TaskError::TokenCreatorBusy)
            ));
        }
    }

    #[tokio::test]
    async fn creator_feedback_distinguishes_checktx_refusal_from_a_wait_stream_report() {
        use dash_sdk::dpp::consensus::state::group::IdentityMemberOfGroupNotFoundError;
        for checktx in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let context = crate::context::test_support::test_app_context(dir.path());
            let (mut record, _) = fixture(&context);
            record.status = RegistrationStatus::Submitted;
            let journal = context.token_registration_journal().unwrap();
            journal.claim(&record).unwrap();
            let member = Identifier::from([5; 32]);
            let cause =
                IdentityMemberOfGroupNotFoundError::new(record.contract_id, 0, member).into();
            let result = if checktx {
                context.creator_broadcast_error(
                    &journal,
                    record.clone(),
                    dash_sdk::Error::Protocol(ProtocolError::ConsensusError(Box::new(cause))),
                )
            } else {
                context.creator_unknown(
                    &journal,
                    record.clone(),
                    dash_sdk::error::StateTransitionBroadcastError {
                        code: 40007,
                        message: "opaque".into(),
                        cause: Some(cause),
                    }
                    .into(),
                )
            };
            let error = result.unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains(&format!("{member}")) && message.contains("group"),
                "{message}"
            );
            let saved = journal.read().unwrap().unwrap();
            assert!(!message.contains("40007"));
            if checktx {
                assert_eq!(saved.status, RegistrationStatus::Rejected);
                journal
                    .claim(&record)
                    .expect("a new, explicitly approved attempt is allowed");
            } else {
                assert!(format!("{error:?}").contains("40007"));
                assert!(saved.blocks_registration());
                drop(journal);
                let mut sdk = mock_sdk();
                sdk.mock()
                    .expect_fetch::<DataContract, _>(record.contract_id, None)
                    .await
                    .unwrap();
                let BackendTaskSuccessResult::TokenCreationOutcome(checked) =
                    context.check_token_creation(&sdk).await.unwrap()
                else {
                    panic!("expected receipt")
                };
                assert_eq!(
                    checked.record.status,
                    RegistrationStatus::ReportedMissingGroupMember(member)
                );
                assert_eq!(
                    context.token_registration_record().unwrap(),
                    Some(checked.record.clone())
                );
                assert!(checked.record.blocks_registration());
            }
        }
    }

    #[test]
    fn creator_feedback_an_uncertain_broadcast_cannot_be_overruled_by_a_later_rejection() {
        use dash_sdk::dpp::consensus::state::group::IdentityMemberOfGroupNotFoundError;
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (record, _) = fixture(&context);
        let journal = context.token_registration_journal().unwrap();
        journal.claim(&record).unwrap();
        let cause =
            IdentityMemberOfGroupNotFoundError::new(record.contract_id, 0, record.owner).into();
        let source = dash_sdk::Error::Protocol(ProtocolError::ConsensusError(Box::new(cause)));
        let wrapped = dash_sdk::Error::StateTransitionResultUnconfirmed(Box::new(source));
        assert!(matches!(
            context.creator_broadcast_error(&journal, record.clone(), wrapped),
            Err(TaskError::TokenCreatorUnconfirmed { .. })
        ));
        assert_eq!(
            journal.read().unwrap().unwrap().status,
            RegistrationStatus::Unknown
        );
        assert!(matches!(
            journal.claim(&record),
            Err(TaskError::TokenCreatorBusy)
        ));
    }

    #[test]
    fn creator_feedback_an_existing_contract_requires_reconciliation_before_another_payment() {
        use dash_sdk::dpp::consensus::state::data_contract::data_contract_already_present_error::DataContractAlreadyPresentError;
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (record, _) = fixture(&context);
        let journal = context.token_registration_journal().unwrap();
        journal.claim(&record).unwrap();
        let cause = DataContractAlreadyPresentError::new(record.contract_id).into();
        let source = dash_sdk::Error::Protocol(ProtocolError::ConsensusError(Box::new(cause)));
        assert!(
            context
                .creator_broadcast_error(&journal, record.clone(), source)
                .is_err()
        );
        assert!(matches!(
            journal.claim(&record),
            Err(TaskError::TokenCreatorBusy)
        ));
    }

    #[test]
    fn checkpoint_p4_definitely_unsent_failure_allows_corrected_review() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (mut record, _) = fixture(&context);
        record.status = RegistrationStatus::Submitted;
        let journal = context.token_registration_journal().unwrap();
        journal.claim(&record).unwrap();
        let error = dash_sdk::Error::DapiClientError(
            dash_sdk::dapi_client::DapiClientError::NoAvailableAddresses,
        );
        assert!(
            context
                .creator_broadcast_error(&journal, record, error)
                .is_err()
        );
        assert!(!journal.read().unwrap().unwrap().blocks_registration());
    }

    #[tokio::test]
    async fn token_registration_status_query_never_releases_an_absent_unknown_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (record, _) = fixture(&context);
        context
            .token_registration_journal()
            .unwrap()
            .claim(&record)
            .unwrap();
        let mut sdk = dash_sdk::SdkBuilder::new_mock()
            .with_version(PlatformVersion::latest())
            .build()
            .unwrap();
        sdk.mock()
            .expect_fetch::<DataContract, _>(record.contract_id, None)
            .await
            .unwrap();
        let result = context.check_token_creation(&sdk).await.unwrap();
        let BackendTaskSuccessResult::TokenCreationOutcome(outcome) = result else {
            panic!("expected unresolved outcome")
        };
        assert_eq!(outcome.record.status, RegistrationStatus::Unknown);
        assert!(
            context
                .token_registration_record()
                .unwrap()
                .unwrap()
                .blocks_registration()
        );
    }
    #[tokio::test]
    async fn token_creator_confirmed_status_starts_a_separate_balance_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        context
            .wallet_backend()
            .unwrap()
            .mark_quorum_keys_ready_for_test();
        let (record, accepted) = fixture(&context);
        context
            .token_registration_journal()
            .unwrap()
            .claim(&record)
            .unwrap();
        let mut sdk = dash_sdk::SdkBuilder::new_mock()
            .with_version(PlatformVersion::latest())
            .build()
            .unwrap();
        sdk.mock()
            .expect_fetch(record.contract_id, Some(accepted))
            .await
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let sender = crate::utils::egui_mpsc::SenderAsync::new(tx, context.egui_ctx().clone());

        let result = context
            .run_token_task(TokenTask::CheckTokenCreation, &sdk, sender)
            .await
            .unwrap();
        let BackendTaskSuccessResult::TokenCreationOutcome(outcome) = result else {
            panic!("expected a confirmed receipt");
        };
        assert_eq!(outcome.record.status, RegistrationStatus::Confirmed);
        assert!(outcome.local_cache_saved);
        assert!(context.subtasks.is_active("token_creation_balance_refresh"));

        // With no local identities, the refresh fails. Its result is independent of the receipt.
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while context.subtasks.is_active("token_creation_balance_refresh") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("refresh completes");
        assert!(rx.try_recv().is_err());
        assert_eq!(
            context.token_registration_record().unwrap().unwrap().status,
            RegistrationStatus::Confirmed
        );
    }

    #[tokio::test]
    async fn token_creator_confirmed_status_populates_the_local_token_balance() {
        use dash_sdk::platform::tokens::identity_token_balances::{
            IdentityTokenBalances, IdentityTokenBalancesQuery,
        };
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (record, accepted) = fixture(&context);
        let pair = IdentityTokenIdentifier {
            identity_id: record.owner,
            token_id: record.token_id,
        };
        context
            .token_registration_journal()
            .unwrap()
            .claim(&record)
            .unwrap();
        let mut sdk = dash_sdk::SdkBuilder::new_mock()
            .with_version(PlatformVersion::latest())
            .build()
            .unwrap();
        sdk.mock()
            .expect_fetch(record.contract_id, Some(accepted))
            .await
            .unwrap();
        sdk.mock()
            .expect_fetch_many::<Identifier, TokenAmount, _, IdentityTokenBalances>(
                IdentityTokenBalancesQuery {
                    identity_id: pair.identity_id,
                    token_ids: vec![pair.token_id],
                },
                Some([(pair.token_id, Some(1000))].into_iter().collect()),
            )
            .await
            .unwrap();
        context.sdk.store(Arc::new(sdk.clone()));
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let sender = crate::utils::egui_mpsc::SenderAsync::new(tx, context.egui_ctx().clone());
        context.ensure_wallet_backend(sender.clone()).await.unwrap();
        context
            .wallet_backend()
            .unwrap()
            .mark_quorum_keys_ready_for_test();
        let owner =
            crate::context::test_support::bare_user_identity(pair.identity_id, context.network);
        context
            .insert_local_qualified_identity(&owner, &None)
            .unwrap();

        let result = context
            .run_token_task(TokenTask::CheckTokenCreation, &sdk, sender)
            .await
            .unwrap();
        let BackendTaskSuccessResult::TokenCreationOutcome(outcome) = result else {
            panic!("expected a confirmed receipt");
        };
        assert_eq!(outcome.record.status, RegistrationStatus::Confirmed);
        let balances = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Some(balance) = context.identity_token_balances().unwrap().get(&pair) {
                    break balance.balance;
                }
                rx.recv()
                    .await
                    .expect("the context still has an open channel");
            }
        })
        .await
        .expect("the balance refresh publishes the new token balance");
        assert_eq!(balances, 1000);
    }

    #[tokio::test]
    async fn token_registration_status_query_does_not_confirm_a_different_contract() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (record, mut different) = fixture(&context);
        different.keywords_mut().unwrap().push("different".into());
        context
            .token_registration_journal()
            .unwrap()
            .claim(&record)
            .unwrap();
        let mut sdk = dash_sdk::SdkBuilder::new_mock()
            .with_version(PlatformVersion::latest())
            .build()
            .unwrap();
        sdk.mock()
            .expect_fetch(record.contract_id, Some(different))
            .await
            .unwrap();
        assert!(matches!(
            context.check_token_creation(&sdk).await,
            Err(TaskError::TokenCreatorConflict { .. })
        ));
        assert_eq!(
            context.token_registration_record().unwrap().unwrap().status,
            RegistrationStatus::Conflict
        );
    }
    #[tokio::test]
    async fn token_registration_remote_success_survives_unavailable_local_token_cache() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (record, accepted) = fixture(&context);
        context
            .token_registration_journal()
            .unwrap()
            .claim(&record)
            .unwrap();
        let mut sdk = dash_sdk::SdkBuilder::new_mock()
            .with_version(PlatformVersion::latest())
            .build()
            .unwrap();
        sdk.mock()
            .expect_fetch(record.contract_id, Some(accepted.clone()))
            .await
            .unwrap();
        let result = context.check_token_creation(&sdk).await.unwrap();
        let BackendTaskSuccessResult::TokenCreationOutcome(outcome) = result else {
            panic!("expected confirmed receipt")
        };
        assert_eq!(outcome.record.status, RegistrationStatus::Confirmed);
        assert_eq!(outcome.record.contract_id, accepted.id());
        assert_eq!(outcome.record.token_id, accepted.token_id(0).unwrap());
        assert!(
            !outcome.local_cache_saved,
            "fixture deliberately has no ready wallet backend"
        );
        assert!(
            !context
                .token_registration_record()
                .unwrap()
                .unwrap()
                .blocks_registration()
        );
    }
    #[test]
    fn confirmed_claim_preserves_receipt_when_local_repair_fails() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (mut confirmed, _) = fixture(&context);
        confirmed.status = RegistrationStatus::Confirmed;
        let journal = context.token_registration_journal().unwrap();
        journal.claim(&confirmed).unwrap();
        let mut next = confirmed.clone();
        next.attempt_id = [99; 32];
        next.status = RegistrationStatus::Submitted;
        assert!(journal.claim(&next).is_err());
        assert_eq!(journal.read().unwrap(), Some(confirmed));
    }

    #[tokio::test]
    async fn token_registration_expired_review_schedule_returns_to_distribution_before_signing() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let owner = Identifier::from([19; 32]);
        let version = PlatformVersion::latest();
        let mut draft = TokenDraft::example(false);
        draft.scheduled_enabled = true;
        draft
            .scheduled
            .push(crate::model::token_creator::ScheduleDraft {
                id: 0,
                timestamp: Some(1000),
                recipient: crate::model::token_creator::Recipient::Owner,
                amount: crate::model::token_creator::amount::TokenAmountInput::tokens("1"),
            });
        let contract = canonical_contract(
            owner,
            7,
            draft.parse(owner, context.network, version, 0).unwrap(),
            version,
        )
        .unwrap();
        let prepared = PreparedRegistration {
            contract,
            nonce: 7,
            key: IdentityPublicKey::default_versioned(version).unwrap(),
            network: context.network,
            protocol_version: version.protocol_version,
            alias: "Fixture".into(),
            registration_cost: 0,
            owner_balance: 0,
        };
        let sdk = dash_sdk::SdkBuilder::new_mock()
            .with_version(version)
            .build()
            .unwrap();
        let result = context.submit_token_creation(&sdk, prepared).await;
        assert!(
            matches!(result,Err(TaskError::InvalidTokenDraft {source}) if source.section==crate::model::token_creator::Section::Distribution)
        );
        assert!(context.token_registration_record().unwrap().is_none());
    }

    #[tokio::test]
    async fn token_registration_reserves_once_and_requires_new_review_after_nonce_drift() {
        use dash_sdk::query_types::IdentityNonceFetcher;
        let owner = Identifier::from([29; 32]);
        let mut sdk = dash_sdk::SdkBuilder::new_mock()
            .with_version(PlatformVersion::latest())
            .build()
            .unwrap();
        sdk.mock()
            .expect_fetch::<IdentityNonceFetcher, _>(owner, Some(IdentityNonceFetcher(10)))
            .await
            .unwrap();
        assert!(matches!(
            reserve_reviewed_nonce(&sdk, owner, 9).await,
            Err(TaskError::TokenCreatorChanged)
        ));
        assert_eq!(
            sdk.get_identity_nonce(owner, false, settings())
                .await
                .unwrap(),
            10
        );
        assert_eq!(reserve_reviewed_nonce(&sdk, owner, 11).await.unwrap(), 11);
        assert!(matches!(
            reserve_reviewed_nonce(&sdk, owner, 11).await,
            Err(TaskError::TokenCreatorChanged)
        ));
        assert_eq!(
            sdk.get_identity_nonce(owner, false, settings())
                .await
                .unwrap(),
            11
        );
    }

    /// An owner Platform and this device both hold, with one enabled HIGH
    /// authentication key (id 1) changed by `edit` and its private key held.
    fn owner_holding(
        context: &AppContext,
        seed: u8,
        edit: impl FnOnce(&mut IdentityPublicKey),
    ) -> QualifiedIdentity {
        use crate::model::qualified_identity::PrivateKeyTarget;
        use crate::model::qualified_identity::encrypted_key_storage::{KeyStorage, PrivateKeyData};
        use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
        let mut owner = crate::context::test_support::user_identity_with_signing_key(
            Identifier::from([seed; 32]),
            context.network,
            false,
        );
        let mut key = owner.identity.get_public_key_by_id(1).unwrap().clone();
        edit(&mut key);
        owner.identity.add_public_key(key.clone());
        owner.private_keys = KeyStorage::from(std::collections::BTreeMap::from([(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, 1),
            (key.into(), PrivateKeyData::InVault),
        )]));
        context
            .insert_local_qualified_identity(&owner, &None)
            .unwrap();
        owner
    }

    fn mock_sdk() -> Sdk {
        dash_sdk::SdkBuilder::new_mock()
            .with_version(PlatformVersion::latest())
            .build()
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn token_review_checks_group_members_on_platform() {
        use crate::model::token_creator::{
            DraftIssue, Section,
            groups::{GroupDraft, MemberDraft},
        };
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
        use dash_sdk::dpp::platform_value::string_encoding::Encoding;
        use dash_sdk::query_types::IdentityNonceFetcher;

        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let add_master_key = |identity: &mut Identity| {
            let mut master = identity.get_public_key_by_id(1).unwrap().clone();
            master.set_id(2);
            master.set_security_level(SecurityLevel::MASTER);
            identity.add_public_key(master);
        };
        let mut owner = owner_holding(&context, 43, |_| {});
        add_master_key(&mut owner.identity);
        let member = owner_holding(&context, 44, |_| {});
        let mut regular_member = member.identity.clone();
        add_master_key(&mut regular_member);
        let owner_id = owner.identity.id();
        let member_id = member.identity.id();
        let mut group = GroupDraft::new(0);
        group.members = [owner_id, member_id]
            .map(|id| MemberDraft {
                identity: id.to_string(Encoding::Base58),
                weight: "1".into(),
            })
            .into();
        let mut draft = TokenDraft::example(false);
        draft.groups.push(group);
        let key = owner.identity.get_public_key_by_id(1).unwrap().clone();

        for (fetched, eligible) in [
            (None, false),
            (Some(member.identity.clone()), false),
            (Some(regular_member), true),
        ] {
            let mut sdk = mock_sdk();
            sdk.mock()
                .expect_fetch::<Identity, _>(owner_id, Some(owner.identity.clone()))
                .await
                .unwrap();
            sdk.mock()
                .expect_fetch::<Identity, _>(member_id, fetched)
                .await
                .unwrap();
            sdk.mock()
                .expect_fetch::<IdentityNonceFetcher, _>(owner_id, Some(IdentityNonceFetcher(6)))
                .await
                .unwrap();
            let result = context
                .prepare_token_creation(&sdk, draft.clone(), owner_id, key.clone())
                .await;
            if eligible {
                assert!(
                    matches!(
                        result,
                        Ok(BackendTaskSuccessResult::TokenCreationPrepared(_))
                    ),
                    "{result:?}"
                );
            } else {
                assert!(
                    matches!(&result, Err(TaskError::InvalidTokenDraft { source })
                    if source.section == Section::Groups
                        && matches!(source.issue, DraftIssue::GroupMemberNotFound { identity } if identity == member_id)),
                    "{result:?}"
                );
            }
        }
    }

    /// `read_only` only stops the key record from changing; Platform lets such
    /// a key sign. A disabled key still cannot.
    #[tokio::test(flavor = "multi_thread")]
    async fn token_creator_signs_with_a_read_only_key_but_never_a_disabled_one() {
        use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let read_only = owner_holding(&context, 41, |key| key.set_read_only(true));
        let disabled = owner_holding(&context, 42, |key| key.set_disabled_at(1));
        let mut sdk = mock_sdk();
        for owner in [&read_only, &disabled] {
            sdk.mock()
                .expect_fetch::<Identity, _>(owner.identity.id(), Some(owner.identity.clone()))
                .await
                .unwrap();
        }
        let key =
            |owner: &QualifiedIdentity| owner.identity.get_public_key_by_id(1).unwrap().clone();
        assert!(
            context
                .creator_current_owner(&sdk, read_only.identity.id(), &key(&read_only))
                .await
                .is_ok()
        );
        assert!(matches!(
            context
                .creator_current_owner(&sdk, disabled.identity.id(), &key(&disabled))
                .await,
            Err(TaskError::TokenCreatorKeyUnavailable)
        ));
    }

    // TODO: Exercise protocol-14 expiry with verified metadata; SDK mock expectations are unverified.
    #[tokio::test(flavor = "multi_thread")]
    async fn guided_submission_preflights_limited_key_before_claim() {
        use dash_sdk::query_types::{IdentityBalance, IdentityNonceFetcher};
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let mut owner = owner_holding(&context, 44, |key| {
            *key = key.clone().with_limits(None, Some(1000))
        });
        let mut sdk = mock_sdk();
        use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
        owner.identity.set_balance(100_000_000_000);
        sdk.mock().set_response_time_ms(2000);
        sdk.mock()
            .expect_fetch::<Identity, _>(owner.identity.id(), Some(owner.identity.clone()))
            .await
            .unwrap();
        sdk.mock()
            .expect_fetch::<IdentityBalance, _>(owner.identity.id(), Some(owner.identity.balance()))
            .await
            .unwrap();
        sdk.mock()
            .expect_fetch::<IdentityNonceFetcher, _>(
                owner.identity.id(),
                Some(IdentityNonceFetcher(6)),
            )
            .await
            .unwrap();
        let prepared = context
            .prepare_token_creation(
                &sdk,
                TokenDraft::example(false),
                owner.identity.id(),
                owner.identity.get_public_key_by_id(1).unwrap().clone(),
            )
            .await
            .unwrap();
        let BackendTaskSuccessResult::TokenCreationPrepared(prepared) = prepared else {
            panic!("expected preparation")
        };
        let result = context.submit_token_creation(&sdk, *prepared).await;
        assert!(
            matches!(
                result,
                Err(TaskError::ContractSigningKeyUnavailable
                    | TaskError::ContractSigningProtocolUnconfirmed
                    | TaskError::ContractSigningKeyHasLimits)
            ),
            "{result:?}"
        );
        assert!(context.token_registration_record().unwrap().is_none());
    }

    /// The SDK's PutContract preflight refuses private document types whose
    /// entries cannot hold their largest payload; the creator builds the
    /// transition itself, so its review must run the same check and name the
    /// type and the size it needs.
    #[tokio::test(flavor = "multi_thread")]
    async fn token_creator_refuses_private_documents_whose_entries_cannot_hold_them() {
        use crate::model::token_creator::{DraftIssue, Section};
        use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
        use dash_sdk::query_types::IdentityNonceFetcher;
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let owner = owner_holding(&context, 43, |_| {});
        let owner_id = owner.identity.id();
        let prepare = |entry_size: u32| {
            let context = context.clone();
            let owner = owner.clone();
            async move {
                let mut sdk = mock_sdk();
                sdk.mock()
                    .expect_fetch::<Identity, _>(owner_id, Some(owner.identity.clone()))
                    .await
                    .unwrap();
                sdk.mock()
                    .expect_fetch::<IdentityNonceFetcher, _>(
                        owner_id,
                        Some(IdentityNonceFetcher(6)),
                    )
                    .await
                    .unwrap();
                // The SDK's own example: the largest payload needs 376-byte entries.
                let mut draft = TokenDraft::example(false);
                draft.documents = r#"{"request":{"type":"object","private":{"entrySize":ENTRY},"documentsMutable":false,"canBeDeleted":false,"properties":{"reference":{"type":"integer","position":0},"key":{"type":"array","byteArray":true,"minItems":69,"maxItems":69,"position":1}},"required":["reference","key"],"additionalProperties":false}}"#
                    .replace("ENTRY", &entry_size.to_string());
                let key = owner.identity.get_public_key_by_id(1).unwrap().clone();
                context
                    .prepare_token_creation(&sdk, draft, owner_id, key)
                    .await
            }
        };
        let refused = prepare(375).await;
        assert!(
            matches!(&refused, Err(TaskError::InvalidTokenDraft { source })
                if source.section == Section::Documents
                    && matches!(&source.issue, DraftIssue::PrivateEntrySize {
                        document_type,
                        minimum: 376,
                        ..
                    } if document_type == "request")),
            "{refused:?}"
        );
        let accepted = prepare(376).await;
        assert!(
            matches!(
                accepted,
                Ok(BackendTaskSuccessResult::TokenCreationPrepared(_))
            ),
            "{accepted:?}"
        );
    }

    /// Restoring a receipt must not replace token settings a later update
    /// saved, but it still fills a missing token entry.
    #[tokio::test(flavor = "multi_thread")]
    async fn review_regression_restore_keeps_newer_settings_without_tracking_later_tokens() {
        use dash_sdk::dpp::data_contract::associated_token::token_configuration::accessors::v0::TokenConfigurationV0Setters;
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let (mut record, contract) = fixture(&context);
        record.status = RegistrationStatus::Confirmed;
        let journal = context.token_registration_journal().unwrap();
        journal.claim(&record).unwrap();
        context
            .insert_contract_if_not_exists(
                &contract,
                Some("Fixture"),
                crate::model::qualified_contract::InsertTokensToo::AllTokensShouldBeAdded,
            )
            .unwrap();
        let token_id = contract.token_id(0).unwrap();
        let mut updated = contract.expected_token_configuration(0).unwrap().clone();
        updated.set_max_supply(Some(123));
        context
            .insert_token(&token_id, "Fixture", updated.clone(), &contract.id(), 0)
            .unwrap();

        context
            .creator_accept(&journal, record.clone(), contract.clone())
            .unwrap();
        assert_eq!(
            context.get_token_config_for_id(&token_id).unwrap(),
            Some(updated),
            "the later update's settings stay"
        );

        // The cached contract is newer than the accepted one.
        use dash_sdk::dpp::data_contract::accessors::v1::DataContractV1Setters;
        let mut newer = contract.clone();
        let mut newer_config = contract.expected_token_configuration(0).unwrap().clone();
        newer_config.set_max_supply(Some(456));
        newer.add_token(0, newer_config.clone());
        newer.add_token(1, newer_config.clone());
        context.replace_contract(contract.id(), &newer).unwrap();
        context.remove_token(&token_id).unwrap();
        context
            .creator_accept(&journal, record, contract.clone())
            .unwrap();
        assert_eq!(
            context.get_token_config_for_id(&token_id).unwrap(),
            Some(newer_config),
            "a missing entry is filled from the cached contract"
        );
        assert!(
            !context
                .has_token_entry(&newer.token_id(1).unwrap())
                .unwrap()
        );
    }

    /// An unreadable contract must not make healthy tracked tokens disappear.
    #[tokio::test(flavor = "multi_thread")]
    async fn review_regression_restore_preserves_healthy_tokens_beside_unreadable_contract() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let (mut record, contract) = fixture(&context);
        record.status = RegistrationStatus::Confirmed;
        let journal = context.token_registration_journal().unwrap();
        journal.claim(&record).unwrap();
        let token_id = contract.token_id(0).unwrap();
        let version = PlatformVersion::latest();
        let healthy = canonical_contract(
            record.owner,
            8,
            TokenDraft::example(false)
                .parse(record.owner, context.network, version, 0)
                .unwrap(),
            version,
        )
        .unwrap();
        context
            .insert_contract_if_not_exists(
                &healthy,
                Some("Healthy"),
                crate::model::qualified_contract::InsertTokensToo::AllTokensShouldBeAdded,
            )
            .unwrap();

        // An unreadable payload, then an unreadable stored record.
        for envelope in [false, true] {
            context.remove_contract(&contract.id()).unwrap();
            context.put_unreadable_token_entry_for_test(&token_id, &contract.id(), envelope);
            let Ok(BackendTaskSuccessResult::TokenCreationOutcome(outcome)) =
                context.creator_accept(&journal, record.clone(), contract.clone())
            else {
                panic!("the restore is accepted ({envelope})");
            };
            assert!(!outcome.local_cache_saved, "{envelope}");
            assert!(
                context.get_token_config_for_id(&token_id).is_err(),
                "the unreadable entry is left as it was ({envelope})"
            );

            context.remove_token(&token_id).unwrap();
            context.put_unreadable_contract_entry_for_test(&contract.id(), envelope);
            let Ok(BackendTaskSuccessResult::TokenCreationOutcome(outcome)) =
                context.creator_accept(&journal, record.clone(), contract.clone())
            else {
                panic!("the restore is accepted ({envelope})");
            };
            let listed = context
                .get_all_known_tokens_with_data_contract()
                .expect("restoring an unreadable contract must not break the registry");
            assert!(listed.contains_key(&healthy.token_id(0).unwrap()));
            assert!(outcome.journal_saved);
            assert!(!outcome.local_cache_saved, "{envelope}");
            assert!(!context.has_token_entry(&token_id).unwrap());
            assert!(context.get_contract_by_id(&contract.id()).is_err());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn receipt_retry_rejects_a_pending_record_relabeled_confirmed() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let (mut record, _) = fixture(&context);
        record.status = RegistrationStatus::Submitted;
        context
            .token_registration_journal()
            .unwrap()
            .claim(&record)
            .unwrap();
        let mut claimed = record.clone();
        claimed.status = RegistrationStatus::Confirmed;
        assert!(matches!(
            context.save_confirmed_token_creation(claimed),
            Err(TaskError::TokenCreatorChanged)
        ));
        assert_eq!(
            context.token_registration_record().unwrap(),
            Some(record.clone())
        );
        assert!(
            context
                .token_registration_record()
                .unwrap()
                .unwrap()
                .blocks_registration()
        );
        assert!(!context.has_token_entry(&record.token_id).unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn receipt_retry_cannot_reuse_acceptance_for_another_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let (record, contract) = fixture(&context);
        let journal = context.token_registration_journal().unwrap();
        journal.claim(&record).unwrap();
        context
            .creator_accept(&journal, record.clone(), contract)
            .unwrap();
        let mut next = record;
        next.attempt_id = [77; 32];
        next.status = RegistrationStatus::Submitted;
        journal.claim(&next).unwrap();
        drop(journal);
        let mut claimed = next.clone();
        claimed.status = RegistrationStatus::Confirmed;
        assert!(matches!(
            context.save_confirmed_token_creation(claimed),
            Err(TaskError::TokenCreatorChanged)
        ));
        assert_eq!(context.token_registration_record().unwrap(), Some(next));
    }

    #[test]
    fn receipt_retry_restores_a_durable_confirmation_without_memory() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::context::test_support::test_app_context(dir.path());
        let (record, contract) = fixture(&context);
        let journal = context.token_registration_journal().unwrap();
        journal.claim(&record).unwrap();
        let Ok(BackendTaskSuccessResult::TokenCreationOutcome(outcome)) =
            context.creator_accept(&journal, record, contract)
        else {
            panic!("expected acceptance")
        };
        assert!(outcome.journal_saved);
        drop(journal);
        let kv = context.app_kv();
        drop(context);
        let reopened_dir = tempfile::tempdir().unwrap();
        let reopened =
            crate::context::test_support::test_app_context_with_kv(reopened_dir.path(), kv);
        let Ok(BackendTaskSuccessResult::TokenCreationOutcome(restored)) =
            reopened.save_confirmed_token_creation(outcome.record.clone())
        else {
            panic!("expected offline restore")
        };
        assert!(restored.journal_saved);
        assert_eq!(restored.record, outcome.record);
    }

    /// After Platform confirmed a creation whose receipt was not saved, the
    /// retry saves the proven record without reading the network, so a later
    /// configuration update can never turn it into a conflict.
    #[tokio::test(flavor = "multi_thread")]
    async fn receipt_retry_uses_backend_acceptance_after_journal_write_failure() {
        use dash_sdk::dpp::dashcore::Network;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::wallet_backend::kv_test_support::FailingKv::default());
        let context = crate::context::test_support::test_app_context_with_kv(
            dir.path(),
            Arc::new(crate::wallet_backend::DetKv::from_store(store.clone())),
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(32);
        context
            .ensure_wallet_backend(crate::utils::egui_mpsc::SenderAsync::new(
                tx,
                context.egui_ctx().clone(),
            ))
            .await
            .unwrap();
        let (mut record, contract) = fixture(&context);
        let journal = context.token_registration_journal().unwrap();
        journal.claim(&record).unwrap();
        record.status = RegistrationStatus::Submitted;
        journal.update(&record).unwrap();
        store.fail_next_puts_containing("token-registration", 1);
        let Ok(BackendTaskSuccessResult::TokenCreationOutcome(accepted)) =
            context.creator_accept(&journal, record.clone(), contract)
        else {
            panic!("expected verified acceptance")
        };
        assert!(!accepted.journal_saved);
        assert_eq!(
            journal.read().unwrap().unwrap().status,
            RegistrationStatus::Submitted
        );
        drop(journal);
        let status = || {
            let journal = context.token_registration_journal().unwrap();
            journal.read().unwrap().unwrap().status
        };
        let proven = accepted.record;

        let other_network = if context.network == Network::Testnet {
            Network::Devnet
        } else {
            Network::Testnet
        };
        type Change = fn(&mut RegistrationRecord, Network);
        let foreign: [(&str, Change); 4] = [
            ("another attempt", |r, _| r.attempt_id = [99; 32]),
            ("other contract bytes", |r, _| r.contract_bytes.push(0)),
            ("another network", |r, network| r.network = network),
            ("not confirmed", |r, _| {
                r.status = RegistrationStatus::Submitted
            }),
        ];
        for (case, change) in foreign {
            let mut other = proven.clone();
            change(&mut other, other_network);
            assert!(
                matches!(
                    context.save_confirmed_token_creation(other),
                    Err(TaskError::TokenCreatorChanged)
                ),
                "{case}"
            );
            assert_eq!(status(), RegistrationStatus::Submitted, "{case}");
        }

        let Ok(BackendTaskSuccessResult::TokenCreationOutcome(outcome)) =
            context.save_confirmed_token_creation(proven.clone())
        else {
            panic!("the proven receipt is saved");
        };
        assert!(outcome.journal_saved && outcome.local_cache_saved);
        assert_eq!(status(), RegistrationStatus::Confirmed);

        // A journal an earlier network check left at Conflict is repaired.
        {
            let journal = context.token_registration_journal().unwrap();
            let mut conflict = journal.read().unwrap().unwrap();
            conflict.status = RegistrationStatus::Conflict;
            journal.update(&conflict).unwrap();
        }
        assert!(context.save_confirmed_token_creation(proven).is_ok());
        assert_eq!(status(), RegistrationStatus::Confirmed);
    }
}
