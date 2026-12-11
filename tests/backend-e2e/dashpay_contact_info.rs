//! DashPay `contactInfo` publish with DET's default identity keys (TC-084).

use crate::framework::dashpay_helpers;
use crate::framework::fixtures::find_authentication_public_key;
use crate::framework::harness;
use crate::framework::task_runner::{run_task, run_task_with_nonce_retry};
use dash_evo_tool::backend_task::dashpay::DashPayTask;
use dash_evo_tool::backend_task::{BackendTask, BackendTaskSuccessResult};
use dash_evo_tool::model::dashpay::ContactInfoUpdate;
use dash_evo_tool::model::qualified_identity::QualifiedIdentity;
use dash_sdk::dpp::document::DocumentV0Getters;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::identity::{KeyType, Purpose, SecurityLevel};
use dash_sdk::dpp::platform_value::string_encoding::Encoding;

/// Send a contact request from `sender` to `recipient`, addressed by id.
async fn send_request(
    ctx: &harness::BackendTestContext,
    sender: &QualifiedIdentity,
    recipient: &QualifiedIdentity,
) {
    let task = BackendTask::DashPayTask(Box::new(DashPayTask::SendContactRequest {
        identity: sender.clone(),
        signing_key: find_authentication_public_key(sender),
        to_username: recipient.identity.id().to_string(Encoding::Base58),
        account_label: None,
    }));
    let result = run_task_with_nonce_retry(&ctx.app_context, task)
        .await
        .expect("TC-084: SendContactRequest failed");
    assert!(
        matches!(
            result,
            BackendTaskSuccessResult::DashPayContactRequestSent(_)
        ),
        "TC-084: expected DashPayContactRequestSent, got: {result:?}"
    );
}

/// Accept `owner`'s incoming request from `sender`.
async fn accept_request_from(
    ctx: &harness::BackendTestContext,
    owner: &QualifiedIdentity,
    sender: &QualifiedIdentity,
) {
    let load = BackendTask::DashPayTask(Box::new(DashPayTask::LoadContactRequests {
        identity: owner.clone(),
    }));
    let request_id = match run_task(&ctx.app_context, load)
        .await
        .expect("TC-084: LoadContactRequests failed")
    {
        BackendTaskSuccessResult::DashPayContactRequests { incoming, .. } => incoming
            .iter()
            .find(|(_, doc)| doc.owner_id() == sender.identity.id())
            .map(|(id, _)| *id)
            .expect("TC-084: the sender's request is listed"),
        other => panic!("TC-084: expected DashPayContactRequests, got: {other:?}"),
    };
    let accept = BackendTask::DashPayTask(Box::new(DashPayTask::AcceptContactRequest {
        identity: owner.clone(),
        request_id,
    }));
    let result = run_task_with_nonce_retry(&ctx.app_context, accept)
        .await
        .expect("TC-084: AcceptContactRequest failed");
    assert!(
        matches!(
            result,
            BackendTaskSuccessResult::DashPayContactRequestAccepted(_)
        ),
        "TC-084: expected DashPayContactRequestAccepted, got: {result:?}"
    );
}

/// TC-084: an identity registered with DET's default keys, whose HIGH and
/// CRITICAL authentication keys are `ECDSA_HASH160`, publishes contact
/// details once it has two established contacts.
#[ignore]
#[tokio_shared_rt::test(shared, flavor = "multi_thread", worker_threads = 12)]
async fn tc_084_contact_info_publishes_with_default_hash160_keys() {
    let ctx = harness::ctx().await;
    let mut identities = Vec::new();
    for _ in 0..3 {
        let (_, wallet) = ctx.create_funded_test_wallet(30_000_000).await;
        identities.push(dashpay_helpers::create_dashpay_identity(&ctx.app_context, &wallet).await);
    }
    let (owner, first, second) = (&identities[0], &identities[1], &identities[2]);

    let auth_keys: Vec<_> = owner
        .identity
        .public_keys()
        .values()
        .filter(|key| {
            key.purpose() == Purpose::AUTHENTICATION
                && matches!(
                    key.security_level(),
                    SecurityLevel::HIGH | SecurityLevel::CRITICAL
                )
        })
        .collect();
    assert!(
        !auth_keys.is_empty()
            && auth_keys
                .iter()
                .all(|key| key.key_type() == KeyType::ECDSA_HASH160),
        "TC-084: the default identity must sign with ECDSA_HASH160 keys only"
    );

    for peer in [first, second] {
        send_request(ctx, peer, owner).await;
        accept_request_from(ctx, owner, peer).await;
    }

    let contact_id = first.identity.id();
    let update = BackendTask::DashPayTask(Box::new(DashPayTask::UpdateContactInfo {
        identity: owner.clone(),
        contact_id,
        update: ContactInfoUpdate::replace_all(
            Some("TC-084 nickname".into()),
            Some("TC-084 note".into()),
            false,
        ),
    }));
    let result = run_task_with_nonce_retry(&ctx.app_context, update)
        .await
        .expect("TC-084: UpdateContactInfo failed");
    match result {
        BackendTaskSuccessResult::DashPayContactInfoUpdated {
            identity,
            contact_id: updated,
            published,
        } => {
            assert_eq!(identity, owner.identity.id());
            assert_eq!(updated, contact_id);
            assert!(published, "TC-084: two contacts make the save publish");
        }
        other => panic!("TC-084: expected DashPayContactInfoUpdated, got: {other:?}"),
    }

    let load = BackendTask::DashPayTask(Box::new(DashPayTask::LoadContactDetails {
        identity: owner.clone(),
        contact_id,
    }));
    match run_task(&ctx.app_context, load)
        .await
        .expect("TC-084: LoadContactDetails failed")
    {
        BackendTaskSuccessResult::DashPayContactDetails { details, .. } => {
            assert_eq!(details.note.as_deref(), Some("TC-084 note"));
        }
        other => panic!("TC-084: expected DashPayContactDetails, got: {other:?}"),
    }
}
