use crate::backend_task::FeeResult;
use crate::backend_task::error::TaskError;
use crate::context::AppContext;
use crate::model::identity_balance::BalanceProvenance;
use crate::model::qualified_identity::{IdentityType, QualifiedIdentity, drive_payout_script};
use dash_sdk::Sdk;
use dash_sdk::dpp::dashcore::transaction::TransactionPayload;
use dash_sdk::dpp::dashcore::{Address, ScriptBuf, Transaction};
use dash_sdk::dpp::fee::Credits;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::identity::{KeyID, Purpose};
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::platform::transition::withdraw_from_identity::WithdrawFromIdentityWithMetadata;
use dash_sdk::platform::{Fetch, Identifier, Identity};

use super::BackendTaskSuccessResult;

async fn verify_owner_payout(
    identity: &QualifiedIdentity,
    signing_purpose: Purpose,
    core_payout: impl Future<Output = Result<Option<ScriptBuf>, TaskError>>,
) -> Result<(), TaskError> {
    // Owner withdrawals have no explicit output. The same hash can represent a public key
    // or a redeem script, so compare the complete scripts before signing.
    if signing_purpose != Purpose::OWNER || identity.identity_type == IdentityType::User {
        return Ok(());
    }
    let drive =
        drive_payout_script(&identity.identity).ok_or(TaskError::OwnerKeyPayoutKeyUnavailable)?;
    let core = core_payout
        .await?
        .filter(|script| !script.is_empty())
        .ok_or(TaskError::OwnerKeyPayoutUnverified)?;
    if drive.as_bytes() != core.as_bytes() {
        return Err(if core.is_p2sh() {
            TaskError::OwnerKeyP2shPayoutMismatch
        } else {
            TaskError::OwnerKeyPayoutMismatch
        });
    }
    Ok(())
}

fn proreg_payout_script(transaction: Transaction, pro_tx_hash: &str) -> Option<ScriptBuf> {
    if transaction.txid().to_string() != pro_tx_hash {
        return None;
    }
    let TransactionPayload::ProviderRegistrationPayloadType(registration) =
        transaction.special_transaction_payload?
    else {
        return None;
    };
    // Extended registrations include a collateral share list even when it is empty.
    if registration
        .shared_collateral
        .is_some_and(|collateral| !collateral.shares.is_empty())
    {
        return None;
    }
    match registration.payouts.as_deref() {
        None => Some(registration.script_payout),
        Some([payout]) => Some(payout.script_payout.clone()),
        Some(_) => None,
    }
}

async fn registered_payout_script(
    sdk: &Sdk,
    identity_id: Identifier,
) -> Result<Option<ScriptBuf>, TaskError> {
    // The node's identity ID is its original ProRegTx ID in display byte order.
    // A later payout update can make the original script differ from Drive's current route.
    let pro_tx_hash = hex::encode(identity_id.to_buffer());
    let fetched = sdk.get_transaction(&pro_tx_hash).await.map_err(|source| {
        TaskError::OwnerKeyPayoutRegistrationFetch {
            source: Box::new(source),
        }
    })?;
    Ok(fetched.and_then(|fetched| proreg_payout_script(fetched.transaction, &pro_tx_hash)))
}

impl AppContext {
    pub(super) async fn withdraw_from_identity(
        &self,
        mut qualified_identity: QualifiedIdentity,
        to_address: Option<Address>,
        credits: Credits,
        id: Option<KeyID>,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        let sdk = self.sdk.load().as_ref().clone();

        tracing::info!(
            identity_id = %qualified_identity.identity.id().to_string(Encoding::Base58),
            local_revision = qualified_identity.identity.revision(),
            "Refreshing identity from Platform before withdrawal"
        );

        let refreshed_identity =
            Identity::fetch_by_identifier(&sdk, qualified_identity.identity.id())
                .await?
                .ok_or(TaskError::IdentityNotFound)?;

        tracing::info!(
            platform_revision = refreshed_identity.revision(),
            platform_balance = refreshed_identity.balance(),
            "Fetched identity from Platform"
        );

        qualified_identity.identity = refreshed_identity;

        tracing::info!(
            identity_id = %qualified_identity.identity.id().to_string(Encoding::Base58),
            to_address = ?to_address,
            credits = credits,
            key_id = ?id,
            identity_balance = qualified_identity.identity.balance(),
            identity_revision = qualified_identity.identity.revision(),
            "Starting withdrawal from identity"
        );

        // Resolve one active TRANSFER-or-OWNER key the local signer can use,
        // against the freshly fetched identity. Passing an explicit key to the
        // SDK below (rather than `None`) stops it from running its own
        // `TransferPreferred` selection, which would accept a disabled key or
        // fall back to an OWNER key and bypass the owner-address policy.
        let signing_key_id = qualified_identity
            .resolve_withdrawal_signing_key(id)
            .map_err(|_| TaskError::no_usable_withdrawal_key(qualified_identity.identity_type))?;
        let signing_key = qualified_identity
            .identity
            .get_public_key_by_id(signing_key_id)
            .ok_or_else(|| TaskError::no_usable_withdrawal_key(qualified_identity.identity_type))?;
        let signing_purpose = signing_key.purpose();
        tracing::info!(
            key_id = signing_key.id(),
            key_purpose = ?signing_purpose,
            key_type = ?signing_key.key_type(),
            key_security_level = ?signing_key.security_level(),
            "Using signing key for withdrawal"
        );

        // Platform rejects an output script when signing with an OWNER key,
        // routing the withdrawal to the registered payout address instead.
        let to_address = qualified_identity
            .resolve_withdrawal_output(Some(signing_purpose), to_address, self.network())
            .map_err(|_| TaskError::OwnerKeyWithdrawalNotAllowed)?;
        verify_owner_payout(
            &qualified_identity,
            signing_purpose,
            registered_payout_script(&sdk, qualified_identity.identity.id()),
        )
        .await?;

        tracing::debug!(
            num_private_keys = qualified_identity.private_keys.len(),
            num_wallets = qualified_identity.associated_wallets.len(),
            "Qualified identity key info"
        );

        let balance_before = qualified_identity.identity.balance();
        let estimated_fee = self.fee_estimator().estimate_credit_withdrawal();

        let (remaining_balance, metadata) = qualified_identity
            .identity
            .clone()
            .withdraw_with_metadata(
                &sdk,
                to_address,
                credits,
                Some(1),
                Some(signing_key),
                qualified_identity.clone(),
                None,
            )
            .await?;

        let actual_fee = balance_before
            .saturating_sub(remaining_balance)
            .saturating_sub(credits);
        tracing::info!(
            "Withdrawal complete: withdrew {} credits, estimated fee {} credits, actual fee {} credits",
            credits,
            estimated_fee,
            actual_fee
        );
        if actual_fee != estimated_fee {
            tracing::warn!(
                "Fee mismatch: estimated {} vs actual {} (diff: {})",
                estimated_fee,
                actual_fee,
                actual_fee as i64 - estimated_fee as i64
            );
        }

        self.store_observed_balance(
            &qualified_identity.identity.id(),
            remaining_balance,
            BalanceProvenance::ObservedAt(metadata.height),
        );

        let fee_result = FeeResult::new(estimated_fee, actual_fee);
        Ok(BackendTaskSuccessResult::WithdrewFromIdentity(fee_result))
    }
}

#[cfg(test)]
mod payout_guard_tests {
    use super::*;
    use crate::model::qualified_identity::withdrawal_key_tests::{build_identity, payout_key};
    use dash_sdk::dpp::dashcore::bls_sig_utils::BLSPublicKey;
    use dash_sdk::dpp::dashcore::consensus::{deserialize, serialize};
    use dash_sdk::dpp::dashcore::hash_types::InputsHash;
    use dash_sdk::dpp::dashcore::sml::masternode_list_entry::MasternodeNetInfo;
    use dash_sdk::dpp::dashcore::sml::masternode_list_entry::net_info::ExtNetInfo;
    use dash_sdk::dpp::dashcore::transaction::special_transaction::provider_registration::{
        MasternodePayoutShare, ProviderMasternodeType, ProviderRegistrationPayload,
        SharedCollateral,
    };
    use dash_sdk::dpp::dashcore::{OutPoint, PubkeyHash, TxIn};
    use dash_sdk::dpp::identity::KeyType;
    use dash_sdk::dpp::identity::core_script::CoreScript;
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;

    #[tokio::test]
    async fn owner_payout_guard_checks_the_entire_script_and_requires_both_destinations() {
        let p2pkh = CoreScript::new_p2pkh([1; 20]);
        let p2sh = CoreScript::new_p2sh([1; 20]);
        let original_p2pkh = CoreScript::new_p2pkh([2; 20]);
        let empty = CoreScript::default();
        let unusable_registration = Some([
            "a single payout address from the original registration",
            "import its payout key, select it, and enter a destination address",
        ]);
        let unusable_platform_key = Some([
            "Platform has no supported payout key",
            "import its payout key, select it, and enter a destination address",
        ]);
        for (key_type, core_script, guidance) in [
            (
                Some(KeyType::ECDSA_HASH160),
                Some(&p2sh),
                Some([
                    "an unspendable P2PKH address",
                    "wait for version 16 to activate",
                ]),
            ),
            (
                Some(KeyType::ECDSA_HASH160),
                Some(&original_p2pkh),
                Some([
                    "This can happen after a payout address change in Dash Core",
                    "import its payout key, select it, and enter a destination address",
                ]),
            ),
            (Some(KeyType::ECDSA_HASH160), Some(&p2pkh), None),
            (Some(KeyType::BIP13_SCRIPT_HASH), Some(&p2sh), None),
            (
                Some(KeyType::ECDSA_HASH160),
                Some(&empty),
                unusable_registration,
            ),
            (Some(KeyType::ECDSA_HASH160), None, unusable_registration),
            (None, Some(&p2pkh), unusable_platform_key),
            (
                Some(KeyType::ECDSA_SECP256K1),
                Some(&p2pkh),
                unusable_platform_key,
            ),
        ] {
            let keys = key_type
                .map(|kind| {
                    let mut key = payout_key(1, [1; 20]);
                    key.set_key_type(kind);
                    key
                })
                .into_iter()
                .collect();
            let identity = build_identity(IdentityType::Masternode, keys, vec![]);
            let result = verify_owner_payout(&identity, Purpose::OWNER, async {
                Ok(core_script.map(|script| ScriptBuf::from_bytes(script.to_bytes())))
            })
            .await;
            if let Some(guidance) = guidance {
                let message = result.unwrap_err().to_string();
                for phrase in guidance {
                    assert!(message.contains(phrase), "{message}");
                }
                if core_script == Some(&p2sh) {
                    assert!(message.contains("ProUpRegTx"), "{message}");
                    assert!(message.contains("import its payout key"), "{message}");
                }
            } else {
                result.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn owner_payout_guard_explains_registration_fetch_or_decode_failure() {
        let qi = build_identity(
            IdentityType::Masternode,
            vec![payout_key(1, [1; 20])],
            vec![],
        );
        let decode_error = deserialize::<Transaction>(&[]).unwrap_err();
        for source in [
            dash_sdk::Error::TimeoutReached(
                std::time::Duration::ZERO,
                "fetching registration".into(),
            ),
            dash_sdk::Error::CoreError(decode_error.into()),
        ] {
            let error = verify_owner_payout(&qi, Purpose::OWNER, async {
                Err(TaskError::OwnerKeyPayoutRegistrationFetch {
                    source: Box::new(source),
                })
            })
            .await
            .unwrap_err();
            assert!(matches!(
                error,
                TaskError::OwnerKeyPayoutRegistrationFetch { .. }
            ));
            let message = error.to_string();
            assert!(
                message.contains("could not load a readable payout registration"),
                "{message}"
            );
            assert!(
                message.contains("when Dash network servers are reachable"),
                "{message}"
            );
            assert!(
                message
                    .contains("import its payout key, select it, and enter a destination address"),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn owner_payout_guard_skips_transfer_and_user_withdrawals() {
        for (identity_type, purpose) in [
            (IdentityType::Masternode, Purpose::TRANSFER),
            (IdentityType::User, Purpose::OWNER),
        ] {
            let qi = build_identity(identity_type, vec![], vec![]);
            verify_owner_payout(&qi, purpose, async { panic!("DAPI lookup not needed") })
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn owner_payout_guard_checks_decoded_registration_payouts() {
        let script = ScriptBuf::from_bytes(CoreScript::new_p2pkh([1; 20]).to_bytes());
        let empty = ScriptBuf::new();
        let qi = build_identity(IdentityType::Evonode, vec![payout_key(1, [1; 20])], vec![]);
        for (legacy_script, extended_scripts, allowed) in [
            (&script, None, true),
            (&empty, None, false),
            (&empty, Some(vec![&script]), true),
            (&empty, Some(vec![]), false),
            (&empty, Some(vec![&empty]), false),
            (&empty, Some(vec![&script, &script]), false),
        ] {
            let mut registration = ProviderRegistrationPayload::new(
                ProviderMasternodeType::Regular,
                0,
                OutPoint::null(),
                ([127, 0, 0, 1], 9999).into(),
                PubkeyHash::from_byte_array([0; 20]),
                BLSPublicKey::from([0; 48]),
                PubkeyHash::from_byte_array([0; 20]),
                0,
                legacy_script.clone(),
                InputsHash::from_byte_array([0; 32]),
                vec![],
                None,
                None,
                None,
            );
            if let Some(scripts) = extended_scripts {
                registration.version = 3;
                registration.service_address = MasternodeNetInfo::Extended(ExtNetInfo {
                    version: 1,
                    purposes: vec![],
                });
                registration.shared_collateral = Some(SharedCollateral::default());
                registration.payouts = Some(
                    scripts
                        .into_iter()
                        .map(|script| MasternodePayoutShare {
                            script_payout: script.clone(),
                            reward: 10000,
                        })
                        .collect(),
                );
            }
            let transaction = Transaction {
                version: 3,
                lock_time: 0,
                input: vec![TxIn::default()],
                output: vec![],
                special_transaction_payload: Some(
                    TransactionPayload::ProviderRegistrationPayloadType(registration),
                ),
            };
            let pro_tx_hash = transaction.txid().to_string();
            let decoded = deserialize(&serialize(&transaction)).expect("ProRegTx decodes");
            let result = verify_owner_payout(&qi, Purpose::OWNER, async {
                Ok(proreg_payout_script(decoded, &pro_tx_hash))
            })
            .await;
            assert_eq!(result.is_ok(), allowed, "{transaction:?}");
        }
    }
}
