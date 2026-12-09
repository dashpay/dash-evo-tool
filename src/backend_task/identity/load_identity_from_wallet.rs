use super::{BackendTaskSuccessResult, IdentityIndex};
use crate::backend_task::TaskResult;
use crate::backend_task::error::TaskError;
use crate::context::AppContext;
use crate::model::derived_identity_key::recovery_scan_bound;
use crate::model::qualified_identity::encrypted_key_storage::{
    PrivateKeyData, WalletDerivationPath,
};
use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
use crate::model::qualified_identity::{
    IdentityStatus, IdentityType, PrivateKeyTarget, QualifiedIdentity,
};
use crate::model::wallet::{WalletArcRef, WalletSeedHash};
use dash_sdk::Sdk;
use dash_sdk::dpp::identity::KeyType;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::hash::IdentityPublicKeyHashMethodsV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::key_wallet::ChildIndex;
use dash_sdk::dpp::key_wallet::bip32::{DerivationPath, KeyDerivationType};
use dash_sdk::platform::types::identity::NonUniquePublicKeyHashQuery;
use dash_sdk::platform::{Fetch, Identity};
use std::collections::BTreeMap;
use std::sync::Arc;

impl AppContext {
    pub(super) async fn load_user_identity_from_wallet(
        &self,
        sdk: &Sdk,
        wallet_arc_ref: WalletArcRef,
        identity_index: IdentityIndex,
        _sender: crate::utils::egui_mpsc::SenderAsync<TaskResult>,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        const AUTH_KEY_LOOKUP_WINDOW: u32 = 12;

        self.admit_wallet_identity_search(&wallet_arc_ref.seed_hash)?;

        let mut fetched_identity: Option<(Identity, u64)> = None;
        let mut queried_public_key = None;
        let mut queried_wallet_key_index = None;

        for key_index in 0..AUTH_KEY_LOOKUP_WINDOW {
            let public_key = self
                .resolve_identity_auth_pubkey(
                    &wallet_arc_ref.wallet,
                    true,
                    identity_index,
                    key_index,
                )
                .await?;

            let key_hash = public_key.pubkey_hash().into();
            let query = NonUniquePublicKeyHashQuery {
                key_hash,
                after: None,
            };

            match Identity::fetch_with_metadata(sdk, query, None).await {
                Ok((Some(identity), metadata)) => {
                    fetched_identity = Some((identity, metadata.height));
                    queried_public_key = Some(public_key);
                    queried_wallet_key_index = Some(key_index);
                    break;
                }
                Ok((None, _)) => continue,
                Err(e) => return Err(TaskError::from(e)),
            }
        }

        let (identity, fetched_height) = match fetched_identity {
            Some(fetched) => fetched,
            None => {
                return Err(TaskError::WalletIdentityNotFound {
                    identity_index,
                    auth_key_count: AUTH_KEY_LOOKUP_WINDOW as usize,
                    wallet_seed_hash: wallet_arc_ref.seed_hash,
                });
            }
        };

        self.ensure_generic_identity_import(identity.id()).await?;

        let queried_public_key =
            queried_public_key.expect("queried public key should exist when identity is fetched");
        let queried_wallet_key_index = queried_wallet_key_index
            .expect("wallet key index should exist when identity is fetched");

        let queried_key_hash: [u8; 20] = queried_public_key.pubkey_hash().into();
        let matching_identity_key = identity.public_keys().values().find(|key| {
            key.public_key_hash()
                .ok()
                .map(|hash| hash == queried_key_hash)
                .unwrap_or(false)
        });

        let matching_identity_key = match matching_identity_key {
            Some(key) => key,
            None => {
                return Err(TaskError::WalletIdentityKeyMismatch);
            }
        };
        let matching_identity_key_id = matching_identity_key.id();

        let identity_id = identity.id();

        let maybe_owned_dpns_names = self.fetch_owned_dpns_names(sdk, identity_id).await?;

        let highest_identity_key_id = identity
            .public_keys()
            .keys()
            .copied()
            .max()
            .unwrap_or(matching_identity_key_id);

        let top_bound = wallet_key_scan_bound(highest_identity_key_id, queried_wallet_key_index);

        let wallet_seed_hash = wallet_arc_ref.wallet.read()?.seed_hash();
        let (public_key_result_map, public_key_hash_result_map) = self
            .resolve_identity_auth_pubkeys_data_map(
                &wallet_arc_ref.wallet,
                true,
                true,
                identity_index,
                0..top_bound,
            )
            .await?;

        let private_keys_map = identity
            .public_keys()
            .values()
            .filter_map(|public_key| {
                let index: u32 = match public_key.key_type() {
                    KeyType::ECDSA_SECP256K1 => public_key_result_map
                        .get(public_key.data().as_slice())
                        .cloned(),
                    KeyType::ECDSA_HASH160 => {
                        let hash: [u8; 20] = public_key.data().as_slice().try_into().ok()?;
                        public_key_hash_result_map.get(&hash).cloned()
                    }
                    _ => None,
                }?;
                let derivation_path = DerivationPath::identity_authentication_path(
                    self.network,
                    KeyDerivationType::ECDSA,
                    ChildIndex::new(identity_index).ok()?,
                    ChildIndex::new(index).ok()?,
                );
                let wallet_derivation_path = WalletDerivationPath {
                    wallet_seed_hash,
                    derivation_path,
                };
                Some((
                    (PrivateKeyTarget::PrivateKeyOnMainIdentity, public_key.id()),
                    (
                        QualifiedIdentityPublicKey::from_identity_public_key_in_wallet(
                            public_key.clone(),
                            Some(wallet_derivation_path.clone()),
                        ),
                        PrivateKeyData::AtWalletDerivationPath(wallet_derivation_path),
                    ),
                ))
            })
            .collect::<BTreeMap<_, _>>();

        if private_keys_map.is_empty() {
            return Err(TaskError::NoMatchingWalletKeys);
        }

        if !private_keys_map.contains_key(&(
            PrivateKeyTarget::PrivateKeyOnMainIdentity,
            matching_identity_key_id,
        )) {
            return Err(TaskError::WalletKeyDerivationPathNotFound);
        }

        let private_keys = private_keys_map.into();

        let wallet_seed_hash = wallet_arc_ref.wallet.read()?.seed_hash();

        let mut qualified_identity = QualifiedIdentity {
            identity: identity.clone(),
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::User,
            alias: None,
            private_keys: Default::default(),
            dpns_names: Vec::new(),
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: Default::default(),
            status: IdentityStatus::Active,
            network: self.network,
        };

        qualified_identity.identity = identity;
        qualified_identity.private_keys = private_keys;
        qualified_identity.dpns_names = maybe_owned_dpns_names;
        qualified_identity.associated_wallets =
            BTreeMap::from([(wallet_seed_hash, wallet_arc_ref.wallet.clone())]);
        qualified_identity.secret_access = self.wallet_backend().ok().map(|b| b.secret_access());
        qualified_identity.wallet_index = Some(identity_index);
        qualified_identity.status = IdentityStatus::Active;
        qualified_identity.network = self.network;

        // Insert, or refresh an existing record under its record lock while
        // keeping the user's alias and every key this wallet-only rebuild did
        // not recreate (manual and password-protected keys). The user asked
        // for this identity, so an earlier unload is lifted.
        self.store_discovered_identity(
            &mut qualified_identity,
            &Some((wallet_seed_hash, identity_index)),
            crate::model::identity_discovery::DiscoveryIntent::UserRequested,
            crate::model::identity_balance::BalanceProvenance::ObservedAt(fetched_height),
        )?;

        {
            let mut wallet = wallet_arc_ref.wallet.write()?;
            wallet
                .identities
                .insert(identity_index, qualified_identity.identity.clone());
        }

        Ok(BackendTaskSuccessResult::IdentitiesLoaded { count: 1 })
    }

    pub(super) async fn load_user_identities_up_to_index(
        self: &Arc<Self>,
        wallet_arc_ref: WalletArcRef,
        seed_identity_index: IdentityIndex,
        sender: crate::utils::egui_mpsc::SenderAsync<TaskResult>,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        self.admit_wallet_identity_search(&wallet_arc_ref.seed_hash)?;

        // The interactive search seeds the rolling window from the user-supplied
        // index and may prompt for the passphrase on a cold cache.
        let summary = self
            .discover_identities_gap_limited(
                &wallet_arc_ref.wallet,
                seed_identity_index,
                true,
                // The user typed an index and pressed Search, so this pass is a
                // request for what it finds — including an identity they
                // unloaded earlier and are now asking for back.
                crate::model::identity_discovery::DiscoveryIntent::UserRequested,
                Some(&sender),
            )
            .await?;

        wallet_search_result(summary, seed_identity_index, wallet_arc_ref.seed_hash)
    }
}

fn wallet_search_result(
    summary: crate::model::identity_discovery::DiscoverySummary,
    seed_identity_index: u32,
    wallet_seed_hash: WalletSeedHash,
) -> Result<BackendTaskSuccessResult, TaskError> {
    if let Some((identity_id, node_type)) = summary.first_node {
        return Err(TaskError::WalletSearchSkippedNodes {
            stored: summary.stored,
            skipped: summary.skipped_nodes,
            source: Box::new(TaskError::NodeRequiresMasternodeImport {
                identity_id,
                node_type,
            }),
        });
    }

    if summary.found == 0 {
        return Err(TaskError::NoWalletIdentitiesFound {
            max_index: seed_identity_index,
            wallet_seed_hash,
        });
    }

    Ok(BackendTaskSuccessResult::IdentitiesLoaded {
        count: summary.stored,
    })
}

/// Exclusive key-index bound of the load-from-wallet scan: the shared
/// seed-recovery window past whichever is higher, the identity's highest key id
/// or the wallet key index the user queried.
pub(super) fn wallet_key_scan_bound(
    highest_identity_key_id: u32,
    queried_wallet_key_index: u32,
) -> u32 {
    recovery_scan_bound(highest_identity_key_id.max(queried_wallet_key_index))
}

#[cfg(test)]
mod rolling_node_import_tests {
    use super::*;
    use crate::model::{identity_discovery::DiscoverySummary, qualified_identity::IdentityType};
    use dash_sdk::platform::Identifier;

    #[test]
    fn node_import_rolling_node_only_and_mixed_counts_and_handoff() {
        let id = Identifier::from([42; 32]);
        for stored in [0, 2] {
            let result = wallet_search_result(
                DiscoverySummary {
                    found: stored + 3,
                    stored,
                    skipped_nodes: 3,
                    first_node: Some((id, IdentityType::Evonode)),
                },
                0,
                [0; 32],
            );
            match result {
                Err(TaskError::WalletSearchSkippedNodes {
                    stored: actual,
                    skipped,
                    source,
                }) => {
                    assert_eq!(actual, stored);
                    assert_eq!(skipped, 3);
                    assert!(matches!(*source, TaskError::NodeRequiresMasternodeImport {
                        identity_id, node_type: IdentityType::Evonode
                    } if identity_id == id));
                }
                other => panic!("Expected node handoff, got {other:?}"),
            }
        }
    }

    #[test]
    fn load_identity_rolling_reports_stored_count() {
        let result = wallet_search_result(
            DiscoverySummary {
                found: 3,
                stored: 1,
                ..Default::default()
            },
            0,
            [0; 32],
        )
        .unwrap();
        assert!(matches!(
            result,
            BackendTaskSuccessResult::IdentitiesLoaded { count: 1 }
        ));
    }
}
