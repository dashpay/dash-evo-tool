use crate::backend_task::FeeResult;
use crate::backend_task::error::TaskError;
use crate::context::AppContext;
use crate::model::identity_balance::BalanceProvenance;
use crate::model::qualified_identity::{IdentityType, QualifiedIdentity, drive_payout_script};
use dash_sdk::Sdk;
use dash_sdk::dashcore_rpc::{self, RpcApi, jsonrpc::error::Error as JsonRpcError};
use dash_sdk::dpp::dashcore::address::NetworkUnchecked;
use dash_sdk::dpp::dashcore::transaction::TransactionPayload;
use dash_sdk::dpp::dashcore::{Address, Network, ScriptBuf};
use dash_sdk::dpp::fee::Credits;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::identity::{KeyID, Purpose};
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::platform::transition::withdraw_from_identity::WithdrawFromIdentityWithMetadata;
use dash_sdk::platform::{Fetch, Identifier, Identity};
use serde_json::{Value, json};
use std::sync::Arc;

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
        drive_payout_script(&identity.identity).ok_or(TaskError::OwnerKeyPayoutUnverified)?;
    let core = core_payout
        .await?
        .filter(|script| !script.is_empty())
        .ok_or(TaskError::OwnerKeyPayoutUnverified)?;
    if drive.as_bytes() != core.as_bytes() {
        return Err(TaskError::OwnerKeyPayoutMismatch);
    }
    Ok(())
}

fn core_rpc_payout_script(registration: &Value, network: Network) -> Option<ScriptBuf> {
    let state = registration.get("state")?;
    if state.get("shares").is_some() {
        return None;
    }
    match (state.get("payoutAddress"), state.get("payouts")) {
        (Some(address), None) => {
            let address = address
                .as_str()?
                .parse::<Address<NetworkUnchecked>>()
                .ok()?
                .require_network(network)
                .ok()?;
            Some(address.script_pubkey())
        }
        (None, Some(payouts)) => {
            let [payout] = payouts.as_array()?.as_slice() else {
                return None;
            };
            let script = hex::decode(payout.get("script")?.as_str()?).ok()?;
            Some(ScriptBuf::from_bytes(script))
        }
        _ => None,
    }
}

impl AppContext {
    async fn registered_payout_script(
        self: &Arc<Self>,
        sdk: &Sdk,
        identity_id: Identifier,
    ) -> Result<Option<ScriptBuf>, TaskError> {
        const RPC_METHOD_NOT_FOUND: i32 = -32601;
        const RPC_IN_WARMUP: i32 = -28;

        // A node's identity ID holds its ProTxHash in display byte order.
        let pro_tx_hash = hex::encode(identity_id.to_buffer());
        let local_hash = pro_tx_hash.clone();
        let ctx = Arc::clone(self);
        let rpc_result = tokio::task::spawn_blocking(move || {
            let client = ctx.core_client.read()?;
            // The typed RPC result drops the script type of a legacy payout address.
            Ok::<_, TaskError>(client.call::<Value>("protx", &[json!("info"), json!(local_hash)]))
        })
        .await??;
        match rpc_result {
            Ok(info) => return Ok(core_rpc_payout_script(&info, self.network())),
            Err(dashcore_rpc::Error::JsonRpc(JsonRpcError::Transport(_))) => {}
            Err(dashcore_rpc::Error::JsonRpc(JsonRpcError::Rpc(error)))
                if matches!(error.code, RPC_METHOD_NOT_FOUND | RPC_IN_WARMUP) => {}
            Err(error) => return Err(error.into()),
        }

        // Without Core RPC, the original registration is the independent payout record.
        // A later payout update can make this script differ from Drive's current route.
        let Some(fetched) = sdk.get_transaction(&pro_tx_hash).await.map_err(|source| {
            TaskError::OwnerKeyPayoutRegistrationFetch {
                source: Box::new(source),
            }
        })?
        else {
            return Ok(None);
        };
        let transaction = fetched.transaction;
        if transaction.txid().to_string() != pro_tx_hash {
            return Ok(None);
        }
        let Some(TransactionPayload::ProviderRegistrationPayloadType(registration)) =
            transaction.special_transaction_payload
        else {
            return Ok(None);
        };
        if registration.shared_collateral.is_some() {
            return Ok(None);
        }
        Ok(match registration.payouts.as_deref() {
            None => Some(registration.script_payout),
            Some([payout]) => Some(payout.script_payout.clone()),
            Some(_) => None,
        })
    }

    pub(super) async fn withdraw_from_identity(
        self: &Arc<Self>,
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
            self.registered_payout_script(&sdk, qualified_identity.identity.id()),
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
    use dash_sdk::dpp::identity::KeyType;
    use dash_sdk::dpp::identity::core_script::CoreScript;
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
    use serde_json::json;

    #[tokio::test]
    async fn owner_payout_guard_checks_the_entire_script_and_requires_both_destinations() {
        let p2pkh = CoreScript::new_p2pkh([1; 20]);
        let p2sh = CoreScript::new_p2sh([1; 20]);
        let empty = CoreScript::default();
        for (key_type, core_script, allowed) in [
            (Some(KeyType::ECDSA_HASH160), Some(&p2sh), false),
            (Some(KeyType::ECDSA_HASH160), Some(&p2pkh), true),
            (Some(KeyType::BIP13_SCRIPT_HASH), Some(&p2sh), true),
            (Some(KeyType::ECDSA_HASH160), Some(&empty), false),
            (Some(KeyType::ECDSA_HASH160), None, false),
            (None, Some(&p2pkh), false),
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
            assert_eq!(result.is_ok(), allowed, "{key_type:?} {core_script:?}");
            if core_script == Some(&p2sh) && key_type == Some(KeyType::ECDSA_HASH160) {
                assert!(matches!(result, Err(TaskError::OwnerKeyPayoutMismatch)));
            }
        }
    }

    #[tokio::test]
    async fn owner_payout_guard_skips_transfer_and_user_withdrawals() {
        for (identity_type, purpose) in [
            (IdentityType::Masternode, Purpose::TRANSFER),
            (IdentityType::User, Purpose::OWNER),
        ] {
            let qi = build_identity(identity_type, vec![], vec![]);
            verify_owner_payout(&qi, purpose, async { panic!("Core lookup not needed") })
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn owner_payout_guard_rejects_missing_empty_and_multiple_rpc_payouts() {
        let script = CoreScript::new_p2pkh([1; 20]);
        let address = Address::from_script(&script, Network::Testnet).unwrap();
        let p2sh = Address::from_script(&CoreScript::new_p2sh([1; 20]), Network::Testnet).unwrap();
        let payout = json!({"address": address.to_string(), "script": hex::encode(script.as_bytes()), "reward": 10000});
        let qi = build_identity(IdentityType::Evonode, vec![payout_key(1, [1; 20])], vec![]);
        for (state, allowed) in [
            (json!({"payoutAddress": address.to_string()}), true),
            (json!({"payoutAddress": p2sh.to_string()}), false),
            (json!({"payouts": [payout.clone()]}), true),
            (json!({"operatorPayoutAddress": address.to_string()}), false),
            (json!({"payoutAddress": ""}), false),
            (json!({"payouts": []}), false),
            (json!({"payouts": [{"script": ""}]}), false),
            (json!({"payouts": [payout.clone(), payout]}), false),
        ] {
            let result = verify_owner_payout(&qi, Purpose::OWNER, async {
                Ok(core_rpc_payout_script(
                    &json!({"state": state}),
                    Network::Testnet,
                ))
            })
            .await;
            assert_eq!(result.is_ok(), allowed, "{state}");
        }
    }
}
