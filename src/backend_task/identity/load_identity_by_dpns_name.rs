use super::BackendTaskSuccessResult;
use crate::backend_task::error::TaskError;
use crate::context::AppContext;
use crate::model::identity_balance::BalanceProvenance;
use crate::model::qualified_identity::{IdentityStatus, IdentityType, QualifiedIdentity};
use crate::model::wallet::WalletSeedHash;
use dash_sdk::Sdk;
use dash_sdk::platform::{Fetch, Identity};

impl AppContext {
    /// Load an identity by its DPNS name
    pub(super) async fn load_identity_by_dpns_name(
        &self,
        sdk: &Sdk,
        dpns_name: String,
        selected_wallet_seed_hash: Option<WalletSeedHash>,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        // The name's own record names its identity, which after a transfer is
        // not the document's owner.
        let identity_id = sdk
            .resolve_dpns_name(dpns_name.trim())
            .await
            .map_err(TaskError::from)?
            .ok_or(TaskError::IdentityNotFound)?;

        self.ensure_generic_identity_import(identity_id).await?;

        // Fetch the identity
        let (identity, fetched) = match Identity::fetch_with_metadata(sdk, identity_id, None).await
        {
            Ok((Some(identity), metadata)) => (identity, metadata),
            Ok((None, _)) => return Err(TaskError::IdentityNotFound),
            Err(e) => return Err(TaskError::from(e)),
        };

        let owned_dpns_names = self.fetch_owned_dpns_names(sdk, identity_id).await?;

        let wallets = self.wallet_context().wallets();

        // Try to derive keys from wallets if requested
        let mut encrypted_private_keys = std::collections::BTreeMap::new();

        if let Some((_, _, wallet_private_keys)) = self
            .match_user_identity_keys_with_wallet(&identity, &wallets, selected_wallet_seed_hash)
            .await?
        {
            encrypted_private_keys.extend(wallet_private_keys);
        }

        let mut qualified_identity = QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::User,
            alias: None,
            private_keys: encrypted_private_keys.into(),
            dpns_names: owned_dpns_names,
            associated_wallets: wallets
                .values()
                .map(|wallet| {
                    let w = wallet.read()?;
                    Ok::<_, TaskError>((w.seed_hash(), wallet.clone()))
                })
                .collect::<Result<_, _>>()?,
            secret_access: self.wallet_backend().ok().map(|b| b.secret_access()),
            wallet_index: None,
            top_ups: Default::default(),
            status: IdentityStatus::Active,
            network: self.network,
        };
        let wallet_info = qualified_identity
            .determine_wallet_info()
            .map_err(|e| TaskError::WalletInfoDeterminationFailed { detail: e })?;

        // Insert qualified identity into the database
        self.insert_local_qualified_identity_observed(
            &mut qualified_identity,
            &wallet_info,
            BalanceProvenance::ObservedAt(fetched.height),
        )?;

        // The save above already told the user about a warning.
        Ok(BackendTaskSuccessResult::LoadedIdentity {
            identity: qualified_identity,
            warning: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dash_sdk::dpp::document::DocumentV0Getters;
    use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
    use dash_sdk::dpp::platform_value::Value;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::{Document, Identifier};
    use dash_sdk::query_types::Documents;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn confirmed_node_name_import_persists_nothing() {
        let staged = crate::context::test_staging::stage_identity_with_vaulted_keys(
            crate::test_support::keys::secret_bytes(),
            crate::test_support::keys::secret_bytes(),
        )
        .await;
        let ctx = &staged.ctx;
        let target = Identifier::from(std::array::from_fn::<_, 32, _>(|i| i as u8));
        ctx.wallet_backend()
            .unwrap()
            .set_node_import_fixture(true, target);
        let mut sdk = crate::context::test_support::mock_sdk_for(ctx);
        let name = crate::context::test_support::dpns_name_document(
            Identifier::from([0x5E; 32]),
            "Alice",
            Value::Bytes32(target.to_buffer()),
        );
        sdk.mock()
            .expect_fetch_many::<Identifier, Document, _, Documents>(
                ctx.dpns_domain_query("a11ce"),
                Some(documents(name)),
            )
            .await
            .unwrap();
        let result = ctx
            .load_identity_by_dpns_name(&sdk, "Alice".into(), None)
            .await;
        assert!(
            matches!(result, Err(TaskError::NodeRequiresMasternodeImport { identity_id, .. }) if identity_id == target)
        );
        assert!(
            !ctx.load_local_qualified_identities()
                .unwrap()
                .iter()
                .any(|identity| identity.identity.id() == target)
        );
        ctx.wallet_backend()
            .unwrap()
            .set_node_import_fixture(false, target);
        assert!(ctx.ensure_generic_identity_import(target).await.is_ok());
    }

    fn documents(found: Document) -> Documents {
        Documents::from_iter([(found.id(), Some(found))])
    }

    /// The name's record, not its document owner, says whose identity to load;
    /// the network may hand that record back as plain bytes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn loading_by_name_follows_the_identity_the_name_points_at() {
        let secret_11 = crate::test_support::keys::secret_bytes();
        let secret_22 = crate::test_support::keys::secret_bytes();
        let staged =
            crate::context::test_staging::stage_identity_with_vaulted_keys(secret_11, secret_22)
                .await;
        let ctx = &staged.ctx;
        let target = Identifier::from([7; 32]);
        let name = crate::context::test_support::dpns_name_document(
            Identifier::from([0x5E; 32]),
            "Alice",
            Value::Bytes32(target.to_buffer()),
        );
        let mut sdk = crate::context::test_support::mock_sdk_for(ctx);
        sdk.mock()
            .expect_fetch_many::<Identifier, Document, _, Documents>(
                ctx.dpns_domain_query("a11ce"),
                Some(documents(name.clone())),
            )
            .await
            .expect("name lookup expectation");
        let identity =
            Identity::create_basic_identity(target, PlatformVersion::latest()).expect("identity");
        sdk.mock()
            .expect_fetch(target, Some(identity))
            .await
            .expect("identity expectation");
        sdk.mock()
            .expect_fetch_many::<Identifier, Document, _, Documents>(
                ctx.owned_dpns_names_query(target),
                Some(documents(name)),
            )
            .await
            .expect("owned names expectation");

        let loaded = ctx
            .load_identity_by_dpns_name(&sdk, " Alice.dash ".to_string(), None)
            .await
            .expect("the identity loads");

        let BackendTaskSuccessResult::LoadedIdentity {
            identity: loaded, ..
        } = loaded
        else {
            panic!("expected a loaded identity, got {loaded:?}");
        };
        assert_eq!(loaded.identity.id(), target);
        let names: Vec<&str> = loaded.dpns_names.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["Alice"]);
    }
}
