use super::AppContext;
use crate::backend_task::error::TaskError;
use crate::model::qualified_contract::{InsertTokensToo, QualifiedContract};
use crate::model::token::{
    IdentityTokenBalance, IdentityTokenIdentifier, IdentityTokensViewPrefs,
    TokenActionAvailability, token_display_name,
};
use crate::model::wallet::WalletSeedHash;
use crate::ui::tokens::tokens_screen::{TokenInfo, TokenInfoWithDataContract};
use crate::wallet_backend::{DetKv, DetScope, KvAdapterError, UpstreamTokenBalances};
use bincode::config;
use dash_sdk::dpp::dashcore::Network;
use dash_sdk::dpp::data_contract::TokenConfiguration;
use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
use dash_sdk::dpp::data_contract::accessors::v1::DataContractV1Getters;
use dash_sdk::dpp::data_contract::associated_token::token_configuration::accessors::v0::TokenConfigurationV0Getters;
use dash_sdk::dpp::data_contract::associated_token::token_configuration_convention::accessors::v0::TokenConfigurationConventionV0Getters;
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::dpp::serialization::{
    PlatformDeserializableWithPotentialValidationFromVersionedStructureUntrusted,
    PlatformSerializableWithPlatformVersion,
};
use dash_sdk::dpp::version::PlatformVersion;
use dash_sdk::platform::{DataContract, Identifier};
use dash_sdk::query_types::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

/// Key prefix for user-registered contract entries in the per-network
/// wallet k/v store. The full key is `det:contract:<contract_id_base58>`
/// and lives in the global (`None`) scope — contracts are a
/// network-scoped concept inside the per-network k/v store.
const CONTRACT_KEY_PREFIX: &str = "det:contract:";

/// Key prefix for the local token registry. One entry per known token at
/// `det:token:<base58_token_id>`. Lives in the global (`None`) scope —
/// tokens are network-scoped via the surrounding per-network k/v store.
const TOKEN_KEY_PREFIX: &str = "det:token:";

/// Versioned key for the user-chosen ordering of `(token_id, identity_id)`
/// pairs in the My Tokens screen. Per-network (each network has its own
/// k/v store, so each holds its own ordering).
const TOKEN_ORDER_KEY: &str = "det:token_order:v1";

/// Key prefix for the `(token_id, identity_id)` pairs the user stopped
/// tracking. Upstream's token watch set is in-memory only, so the dismissal is
/// persisted here and re-applied every time DET rebuilds a watch set.
///
/// One presence marker per pair at
/// `det:token_untracked:v2:<token_id_base58>:<identity_id_base58>`; the value is
/// empty, only the key carries meaning. Dismiss and re-track run as independent
/// backend tasks that can overlap, so a marker per pair (rather than one
/// set-valued blob) keeps each mutation a single self-contained write that no
/// concurrent mutation can read stale and clobber. Token id leads, so dropping
/// every dismissal of one token is a single prefix scan.
const TOKEN_UNTRACKED_PREFIX: &str = "det:token_untracked:v2:";

/// Marker key for one dismissed `(token, identity)` pair.
fn untracked_key(pair: &IdentityTokenIdentifier) -> String {
    format!(
        "{}{}",
        untracked_token_prefix(&pair.token_id),
        pair.identity_id.to_string(Encoding::Base58)
    )
}

/// Key prefix covering every identity that dismissed `token_id`.
fn untracked_token_prefix(token_id: &Identifier) -> String {
    format!(
        "{}{}:",
        TOKEN_UNTRACKED_PREFIX,
        token_id.to_string(Encoding::Base58)
    )
}

/// Key prefix for the once-per-identity claim hint of one token, filed under
/// the claiming identity's [`DetScope::Identity`] scope (so it goes with the
/// identity). The full key is `det:token_once_claimed:v1:<token_id_base58>`;
/// the value is the time of the claim in milliseconds (the block time of the
/// proved claim document, or the local clock when it carries none).
///
/// An advisory hint, not an authority: Platform offers no proved query for
/// "has this identity claimed", so DET records only the claims it saw succeed
/// (proof-backed), never a node's unproven "already claimed" refusal. The UI
/// warns with it but still lets the user claim, and the user can dismiss it.
const ONCE_PER_IDENTITY_CLAIM_PREFIX: &str = "det:token_once_claimed:v1:";

fn once_per_identity_claim_key(token_id: &Identifier) -> String {
    format!(
        "{}{}",
        ONCE_PER_IDENTITY_CLAIM_PREFIX,
        token_id.to_string(Encoding::Base58)
    )
}

fn contract_key(contract_id: &Identifier) -> String {
    format!(
        "{}{}",
        CONTRACT_KEY_PREFIX,
        contract_id.to_string(Encoding::Base58)
    )
}

fn token_key(token_id: &Identifier) -> String {
    format!(
        "{}{}",
        TOKEN_KEY_PREFIX,
        token_id.to_string(Encoding::Base58)
    )
}

/// Persisted shape of a token registry entry. Token configuration is held
/// in its bincode form to keep the registry compact — decoded on demand
/// with `bincode::config::standard()` (matches the pre-C7 SQLite blob).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredToken {
    /// Bincode-encoded `TokenConfiguration` (same shape as the pre-C7
    /// `token.token_config` BLOB column).
    config_bytes: Vec<u8>,
    /// Human-readable alias (e.g. the token's singular form in English).
    alias: String,
    /// Owning data-contract ID (base58 encoded in the key, raw bytes here).
    data_contract_id: [u8; 32],
    /// Token position within the contract's `tokens` map.
    position: u16,
}

/// Persisted shape of a DET-local contract entry. The contract itself is
/// stored as platform-serialized bytes (the canonical wire format), with
/// a user-chosen alias alongside. Decoded back into a [`DataContract`]
/// using the active SDK's [`platform_version`](AppContext::platform_version).
#[derive(Debug, Serialize, Deserialize)]
struct StoredContract {
    contract_bytes: Vec<u8>,
    alias: Option<String>,
}

/// Map a k/v adapter failure to the saved-contract storage error.
fn contract_err(source: KvAdapterError) -> TaskError {
    TaskError::ContractStorage { source }
}

/// Map a k/v adapter failure to the saved-token storage error.
fn token_err(source: KvAdapterError) -> TaskError {
    TaskError::TokenStorage { source }
}

impl AppContext {
    /// Whether `identity_id` can send token transactions. Those of a
    /// wallet-held identity (see [`Self::token_action_wallet`]) wait for that
    /// wallet to load.
    ///
    /// # Errors
    /// Fails when the identity record cannot be read.
    pub fn token_action_availability(
        &self,
        identity_id: &Identifier,
    ) -> std::result::Result<TokenActionAvailability, TaskError> {
        let linked_wallet_open = self.token_action_wallet(identity_id)?.map(|seed_hash| {
            self.wallet_backend()
                .is_ok_and(|backend| backend.is_wallet_registered(&seed_hash))
        });
        Ok(TokenActionAvailability::from_wallet_link(
            linked_wallet_open,
        ))
    }

    /// The wallet that carries `identity_id`'s token actions: its DET wallet
    /// link, unless that wallet is no longer in this app (it was removed), in
    /// which case the identity acts as one no wallet holds. Until storage is
    /// prepared the wallet list may still be filling, so the link is kept.
    ///
    /// # Errors
    /// Fails when the identity record cannot be read.
    pub(crate) fn token_action_wallet(
        &self,
        identity_id: &Identifier,
    ) -> std::result::Result<Option<WalletSeedHash>, TaskError> {
        let storage_prepared = self.storage_prepared.load(Ordering::Acquire);
        Ok(self
            .stored_identity_wallet_link(identity_id)?
            .map(|(seed_hash, _)| seed_hash)
            .filter(|seed_hash| !storage_prepared || self.wallet_context().contains_hd(seed_hash)))
    }

    /// Retrieves all user-registered contracts from the per-network k/v
    /// store, prepended with the system contracts (DPNS, token history,
    /// withdrawals, keyword search, DashPay).
    pub fn get_contracts(&self) -> std::result::Result<Vec<QualifiedContract>, TaskError> {
        let mut contracts = self.load_user_contracts()?;

        // Pin the system contracts at the head of the list, in display order.
        let system_contracts = [
            (self.dpns_contract(), "dpns"),
            (self.token_history_contract(), "token_history"),
            (self.withdraws_contract(), "withdrawals"),
            (self.keyword_search_contract(), "keyword_search"),
            (self.dashpay_contract(), "dashpay"),
        ];
        for (index, (contract, alias)) in system_contracts.into_iter().enumerate() {
            contracts.insert(
                index,
                QualifiedContract {
                    contract: contract.as_ref().clone(),
                    alias: Some(alias.to_string()),
                },
            );
        }

        Ok(contracts)
    }

    /// Read every user-registered contract from the per-network k/v
    /// store. Entries that fail to decode are skipped with a warning
    /// rather than aborting the whole listing.
    fn load_user_contracts(&self) -> std::result::Result<Vec<QualifiedContract>, TaskError> {
        let backend = self.wallet_backend()?;
        let kv = backend.kv();
        let keys = kv
            .list(DetScope::Global, Some(CONTRACT_KEY_PREFIX))
            .map_err(contract_err)?;
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            match kv.get::<StoredContract>(DetScope::Global, &key) {
                Ok(Some(stored)) => match self.decode_stored_contract(stored) {
                    Ok(qc) => out.push(qc),
                    Err(e) => tracing::warn!(
                        key = %key,
                        error = ?e,
                        "Skipping unreadable contract entry",
                    ),
                },
                Ok(None) => {}
                Err(e) => tracing::warn!(
                    key = %key,
                    error = ?e,
                    "Skipping unreadable contract entry",
                ),
            }
        }
        Ok(out)
    }

    fn decode_stored_contract(
        &self,
        stored: StoredContract,
    ) -> std::result::Result<QualifiedContract, TaskError> {
        Self::decode_stored_contract_at(stored, self.platform_version())
    }

    /// [`Self::decode_stored_contract`] at `platform_version`.
    fn decode_stored_contract_at(
        stored: StoredContract,
        platform_version: &PlatformVersion,
    ) -> std::result::Result<QualifiedContract, TaskError> {
        // DET wrote these bytes, but the untrusted decoder accepts every valid
        // stored contract under the same no-limit config and does not
        // pre-allocate from length prefixes, so a corrupt local entry fails
        // the decode instead of aborting on a huge allocation.
        let contract = DataContract::versioned_deserialize_untrusted(
            &stored.contract_bytes,
            false,
            platform_version,
        )
        .map_err(|source| TaskError::ContractEncoding {
            source: Box::new(source),
        })?;
        Ok(QualifiedContract {
            contract,
            alias: stored.alias,
        })
    }

    pub fn get_contract_by_id(
        &self,
        contract_id: &Identifier,
    ) -> std::result::Result<Option<QualifiedContract>, TaskError> {
        self.get_contract_by_id_at(contract_id, self.platform_version())
    }

    /// [`Self::get_contract_by_id`], decoded at `platform_version`. The proof
    /// verifier reads contracts at the version it verifies with, which can be
    /// newer than the SDK's.
    pub(crate) fn get_contract_by_id_at(
        &self,
        contract_id: &Identifier,
        platform_version: &PlatformVersion,
    ) -> std::result::Result<Option<QualifiedContract>, TaskError> {
        let backend = self.wallet_backend()?;
        let key = contract_key(contract_id);
        let stored: Option<StoredContract> = backend
            .kv()
            .get(DetScope::Global, &key)
            .map_err(contract_err)?;
        stored
            .map(|stored| Self::decode_stored_contract_at(stored, platform_version))
            .transpose()
    }

    pub fn get_unqualified_contract_by_id(
        &self,
        contract_id: &Identifier,
    ) -> std::result::Result<Option<DataContract>, TaskError> {
        Ok(self.get_contract_by_id(contract_id)?.map(|qc| qc.contract))
    }

    /// Insert or repair a contract entry using a Platform-confirmed contract.
    /// Readable existing records retain
    /// the pre-C6 `INSERT OR IGNORE` semantics. Also persists token
    /// metadata for the requested positions in the local `token` table.
    pub fn insert_contract_if_not_exists(
        &self,
        data_contract: &DataContract,
        contract_alias: Option<&str>,
        insert_tokens_too: InsertTokensToo,
    ) -> std::result::Result<(), TaskError> {
        let backend = self.wallet_backend()?;
        let kv = backend.kv();
        let key = contract_key(&data_contract.id());

        // Preserve readable envelope metadata; unknown schemas are not repairable.
        let mut alias = contract_alias.map(str::to_string);
        let needs_write = match kv.get::<StoredContract>(DetScope::Global, &key) {
            Ok(Some(stored)) => {
                alias = stored.alias.clone();
                match Self::decode_stored_contract_at(stored, self.platform_version()) {
                    Ok(_) => false,
                    Err(TaskError::ContractEncoding { .. }) => true,
                    Err(error) => return Err(error),
                }
            }
            Ok(None) => true,
            Err(KvAdapterError::Decode(_) | KvAdapterError::Truncated) => true,
            Err(error) => return Err(contract_err(error)),
        };
        if needs_write {
            let contract_bytes = data_contract
                .serialize_to_bytes_with_platform_version(self.platform_version())
                .map_err(|source| TaskError::ContractEncoding {
                    source: Box::new(source),
                })?;
            let stored = StoredContract {
                contract_bytes,
                alias,
            };
            kv.put(DetScope::Global, &key, &stored)
                .map_err(contract_err)?;
        }

        // Token metadata now also lives in the per-network k/v store (C7).
        if !data_contract.tokens().is_empty() {
            let positions: Vec<_> = match insert_tokens_too {
                InsertTokensToo::AllTokensShouldBeAdded => {
                    data_contract.tokens().keys().cloned().collect()
                }
                InsertTokensToo::NoTokensShouldBeAdded => return Ok(()),
                InsertTokensToo::SomeTokensShouldBeAdded(positions) => positions,
            };
            for token_contract_position in positions {
                if let Some(token_id) = data_contract.token_id(token_contract_position)
                    && let Ok(token_configuration) =
                        data_contract.expected_token_configuration(token_contract_position)
                {
                    let token_name = token_configuration
                        .conventions()
                        .singular_form_by_language_code_or_default("en")
                        .to_string();
                    self.insert_token(
                        &token_id,
                        &token_name,
                        token_configuration.clone(),
                        &data_contract.id(),
                        token_contract_position,
                    )?;
                }
            }
        }

        Ok(())
    }

    // Remove contract from the per-network k/v store by ID.
    pub fn remove_contract(&self, contract_id: &Identifier) -> std::result::Result<(), TaskError> {
        let backend = self.wallet_backend()?;
        backend
            .kv()
            .delete(DetScope::Global, &contract_key(contract_id))
            .map_err(contract_err)
    }

    /// Replace a contract entry while preserving the existing alias, if any.
    pub fn replace_contract(
        &self,
        contract_id: Identifier,
        new_contract: &DataContract,
    ) -> std::result::Result<(), TaskError> {
        let backend = self.wallet_backend()?;
        let kv = backend.kv();
        let key = contract_key(&contract_id);

        let existing_alias = kv
            .get::<StoredContract>(DetScope::Global, &key)
            .map_err(contract_err)?
            .and_then(|s| s.alias);

        let contract_bytes = new_contract
            .serialize_to_bytes_with_platform_version(self.platform_version())
            .map_err(|source| TaskError::ContractEncoding {
                source: Box::new(source),
            })?;

        let stored = StoredContract {
            contract_bytes,
            alias: existing_alias,
        };
        kv.put(DetScope::Global, &key, &stored)
            .map_err(contract_err)
    }

    /// Update (or clear) the alias of an existing contract entry. Returns
    /// `Ok(())` even if the contract is unknown — matching the lenient
    /// "alias is metadata" UX the UI relies on.
    pub fn set_contract_alias(
        &self,
        contract_id: &Identifier,
        new_alias: Option<&str>,
    ) -> std::result::Result<(), TaskError> {
        let backend = self.wallet_backend()?;
        let kv = backend.kv();
        let key = contract_key(contract_id);
        let Some(mut stored) = kv
            .get::<StoredContract>(DetScope::Global, &key)
            .map_err(contract_err)?
        else {
            // No entry — nothing to rename. UI handles "missing" elsewhere.
            return Ok(());
        };
        stored.alias = new_alias.map(str::to_string);
        kv.put(DetScope::Global, &key, &stored)
            .map_err(contract_err)
    }

    /// List every synced `(identity, token)` balance pair from upstream,
    /// decorated with the token alias / config / data-contract fields the My
    /// Tokens screen expects. Identities that have not yet completed a sync
    /// pass are omitted (the UI renders them as "balance unknown").
    pub fn identity_token_balances(
        &self,
    ) -> std::result::Result<IndexMap<IdentityTokenIdentifier, IdentityTokenBalance>, TaskError>
    {
        let kv = self.det_kv()?;
        let balances = self.token_balances_view()?.list();
        // Cache decoded token registry entries so repeated balances under
        // the same token only decode the configuration once.
        let mut token_cache: std::collections::HashMap<
            Identifier,
            (StoredToken, TokenConfiguration),
        > = std::collections::HashMap::new();

        let mut result = IndexMap::new();
        for (identity_id, token_id, balance) in balances {
            let entry = match token_cache.get(&token_id) {
                Some(cached) => cached.clone(),
                None => {
                    let token_key_s = token_key(&token_id);
                    let Some(stored) = kv
                        .get::<StoredToken>(DetScope::Global, &token_key_s)
                        .map_err(token_err)?
                    else {
                        tracing::debug!(
                            token = %token_id,
                            "Skipping balance for unknown token (registry entry missing)"
                        );
                        continue;
                    };
                    let cfg = decode_token_config(&stored.config_bytes)?;
                    let entry = (stored, cfg);
                    token_cache.insert(token_id, entry.clone());
                    entry
                }
            };
            let (stored, token_config) = entry;

            let data_contract_id = Identifier::from(stored.data_contract_id);
            result.insert(
                IdentityTokenIdentifier {
                    identity_id,
                    token_id,
                },
                IdentityTokenBalance {
                    token_id,
                    token_alias: token_display_name(&stored.alias, &token_id),
                    token_config,
                    identity_id,
                    balance,
                    estimated_unclaimed_rewards: None,
                    data_contract_id,
                    token_position: stored.position,
                },
            );
        }
        Ok(result)
    }

    /// Drop a single identity-token pair from the My Tokens ordering.
    /// Balances are owned upstream, so this only prunes DET's saved order
    /// list — see [`Self::mark_token_balance_untracked`] for the dismissal
    /// that keeps the pair out of future watch sets.
    pub fn remove_token_balance(
        &self,
        pair: IdentityTokenIdentifier,
    ) -> std::result::Result<(), TaskError> {
        let kv = self.det_kv()?;
        prune_token_order(&kv, |(t, i)| {
            !(*t == pair.token_id && *i == pair.identity_id)
        })?;
        Ok(())
    }

    /// When `identity_id` took its once-per-identity claim of `token_id`, as
    /// far as this device knows (see [`ONCE_PER_IDENTITY_CLAIM_PREFIX`]).
    pub fn once_per_identity_claimed_at(
        &self,
        token_id: &Identifier,
        identity_id: &Identifier,
    ) -> std::result::Result<Option<u64>, TaskError> {
        once_per_identity_claimed_at_in(&self.det_kv()?, token_id, identity_id)
    }

    /// Remember that `identity_id` took its once-per-identity claim of
    /// `token_id` at `claimed_at_ms`. Idempotent.
    pub fn record_once_per_identity_claim(
        &self,
        token_id: &Identifier,
        identity_id: &Identifier,
        claimed_at_ms: u64,
    ) -> std::result::Result<(), TaskError> {
        record_once_per_identity_claim_in(&self.det_kv()?, token_id, identity_id, claimed_at_ms)
    }

    /// Forget the once-per-identity claim hint of `identity_id` for
    /// `token_id` (the user dismissed it). Idempotent.
    pub fn clear_once_per_identity_claim(
        &self,
        token_id: &Identifier,
        identity_id: &Identifier,
    ) -> std::result::Result<(), TaskError> {
        clear_once_per_identity_claim_in(&self.det_kv()?, token_id, identity_id)
    }

    /// Every identity-token pair the user stopped tracking.
    pub fn untracked_token_balances(
        &self,
    ) -> std::result::Result<BTreeSet<IdentityTokenIdentifier>, TaskError> {
        read_untracked(&self.det_kv()?)
    }

    /// Record an identity-token pair as no longer tracked, so balance
    /// refreshes stop re-watching it upstream. Idempotent.
    pub fn mark_token_balance_untracked(
        &self,
        pair: IdentityTokenIdentifier,
    ) -> std::result::Result<(), TaskError> {
        mark_untracked_in(&self.det_kv()?, pair)
    }

    /// Track a previously dismissed identity-token pair again.
    /// Idempotent — a pair that was never dismissed is left alone.
    pub fn clear_untracked_token_balance(
        &self,
        pair: IdentityTokenIdentifier,
    ) -> std::result::Result<(), TaskError> {
        clear_untracked_in(&self.det_kv()?, pair)
    }

    /// Track a token again for every identity that dismissed it. Idempotent.
    pub fn clear_untracked_token(
        &self,
        token_id: &Identifier,
    ) -> std::result::Result<(), TaskError> {
        clear_untracked_token_in(&self.det_kv()?, token_id)
    }

    /// Insert (or refresh) a token entry in the local registry. Balances are
    /// owned upstream now; the upstream sync loop fetches them once the
    /// identity's watch list is registered, so no balance row is seeded here.
    pub fn insert_token(
        &self,
        token_id: &Identifier,
        token_name: &str,
        token_configuration: TokenConfiguration,
        contract_id: &Identifier,
        token_position: u16,
    ) -> std::result::Result<(), TaskError> {
        let config = config::standard();
        let config_bytes = bincode::encode_to_vec(&token_configuration, config)
            .map_err(|source| TaskError::TokenConfigSerialization { source })?;
        let stored = StoredToken {
            config_bytes,
            alias: token_name.to_string(),
            data_contract_id: contract_id.to_buffer(),
            position: token_position,
        };
        let kv = self.det_kv()?;
        kv.put(DetScope::Global, &token_key(token_id), &stored)
            .map_err(token_err)
    }

    /// Refresh a token configuration while retaining its saved alias.
    pub fn refresh_token_configuration(
        &self,
        token_id: &Identifier,
        fallback_name: &str,
        token_configuration: TokenConfiguration,
        contract_id: &Identifier,
        token_position: u16,
    ) -> std::result::Result<(), TaskError> {
        let stored = self
            .det_kv()?
            .get::<StoredToken>(DetScope::Global, &token_key(token_id))
            .map_err(token_err)?;
        let alias = stored
            .as_ref()
            .map_or(fallback_name, |token| token.alias.as_str());
        self.insert_token(
            token_id,
            alias,
            token_configuration,
            contract_id,
            token_position,
        )
    }

    /// Reflect a proof-derived post-transaction balance for one
    /// `(identity, token)` pair in the upstream-fed snapshot immediately.
    /// Token mutation tasks (mint / transfer / burn / purchase / claim) call
    /// this with the authoritative balance from the state-transition result so
    /// the My Tokens screen updates before the next upstream sync pass.
    pub fn insert_token_identity_balance(
        &self,
        token_id: &Identifier,
        identity_id: &Identifier,
        balance: u64,
    ) -> std::result::Result<(), TaskError> {
        self.wallet_backend()?
            .apply_known_token_balance(*identity_id, *token_id, balance);
        Ok(())
    }

    /// Remove a token from the registry and drop it from the saved order and
    /// the dismissal list. Per-identity balances are owned upstream, so there
    /// is nothing local to cascade-delete.
    pub fn remove_token(&self, token_id: &Identifier) -> std::result::Result<(), TaskError> {
        let kv = self.det_kv()?;
        kv.delete(DetScope::Global, &token_key(token_id))
            .map_err(token_err)?;
        prune_token_order(&kv, |(t, _)| t != token_id)?;
        clear_untracked_token_in(&kv, token_id)?;
        Ok(())
    }

    /// Whether a token entry is stored for `token_id`, readable or not.
    pub(crate) fn has_token_entry(
        &self,
        token_id: &Identifier,
    ) -> std::result::Result<bool, TaskError> {
        self.det_kv()?
            .contains(DetScope::Global, &token_key(token_id))
            .map_err(token_err)
    }

    /// Stores a token entry this build cannot decode: its configuration, or
    /// with `envelope` the stored record itself.
    #[cfg(test)]
    pub(crate) fn put_unreadable_token_entry_for_test(
        &self,
        token_id: &Identifier,
        contract_id: &Identifier,
        envelope: bool,
    ) {
        let kv = self.det_kv().unwrap();
        let key = token_key(token_id);
        if envelope {
            kv.put(DetScope::Global, &key, &0u8).unwrap();
        } else {
            let stored = StoredToken {
                config_bytes: vec![0xff; 4],
                alias: "Unreadable".into(),
                data_contract_id: contract_id.to_buffer(),
                position: 0,
            };
            kv.put(DetScope::Global, &key, &stored).unwrap();
        }
    }

    /// Stores a contract entry this build cannot decode: its contract, or
    /// with `envelope` the stored record itself.
    #[cfg(test)]
    pub(crate) fn put_unreadable_contract_entry_for_test(
        &self,
        contract_id: &Identifier,
        envelope: bool,
    ) {
        let backend = self.wallet_backend().unwrap();
        let key = contract_key(contract_id);
        if envelope {
            backend.kv().put(DetScope::Global, &key, &0u8).unwrap();
        } else {
            let stored = StoredContract {
                contract_bytes: vec![0xff; 4],
                alias: None,
            };
            backend.kv().put(DetScope::Global, &key, &stored).unwrap();
        }
    }

    /// Read the canonical [`TokenConfiguration`] stored at
    /// `det:token:<token_id>`, decoded with the pre-C7 bincode layout.
    pub fn get_token_config_for_id(
        &self,
        token_id: &Identifier,
    ) -> std::result::Result<Option<TokenConfiguration>, TaskError> {
        let kv = self.det_kv()?;
        let Some(stored) = kv
            .get::<StoredToken>(DetScope::Global, &token_key(token_id))
            .map_err(token_err)?
        else {
            return Ok(None);
        };
        Ok(Some(decode_token_config(&stored.config_bytes)?))
    }

    /// Reverse-lookup: find the data-contract ID that owns a given token.
    pub fn get_contract_id_by_token_id(
        &self,
        token_id: &Identifier,
    ) -> std::result::Result<Option<Identifier>, TaskError> {
        let kv = self.det_kv()?;
        let Some(stored) = kv
            .get::<StoredToken>(DetScope::Global, &token_key(token_id))
            .map_err(token_err)?
        else {
            return Ok(None);
        };
        Ok(Some(Identifier::from(stored.data_contract_id)))
    }

    /// Read every token registry entry, decode its configuration, and return
    /// the entries sorted by alias. Entries whose key does not decode back to a
    /// valid token id are skipped with a warning.
    fn load_sorted_tokens(
        &self,
    ) -> std::result::Result<Vec<(Identifier, StoredToken, TokenConfiguration)>, TaskError> {
        let kv = self.det_kv()?;
        let keys = kv
            .list(DetScope::Global, Some(TOKEN_KEY_PREFIX))
            .map_err(token_err)?;
        let mut sorted: Vec<(Identifier, StoredToken, TokenConfiguration)> = Vec::new();
        for key in keys {
            let Some(stored) = kv
                .get::<StoredToken>(DetScope::Global, &key)
                .map_err(token_err)?
            else {
                continue;
            };
            // Key has the base58 token-id appended directly after the
            // prefix — decode it back so we can use `Identifier` keys in
            // the resulting `IndexMap`.
            let suffix = match key.strip_prefix(TOKEN_KEY_PREFIX) {
                Some(s) => s,
                None => continue,
            };
            let Ok(token_id) = Identifier::from_string(suffix, Encoding::Base58) else {
                tracing::warn!(key = %key, "Skipping unparseable token key");
                continue;
            };
            let cfg = decode_token_config(&stored.config_bytes)?;
            sorted.push((token_id, stored, cfg));
        }
        sorted.sort_by_cached_key(|(id, stored, _)| token_display_name(&stored.alias, id));
        Ok(sorted)
    }

    /// List every token in the registry alongside its owning data
    /// contract. Falls back to the per-network k/v contract entry — the
    /// system-contract pinning lives in [`Self::get_contracts`].
    pub fn get_all_known_tokens_with_data_contract(
        &self,
    ) -> std::result::Result<IndexMap<Identifier, TokenInfoWithDataContract>, TaskError> {
        let mut result = IndexMap::new();
        for (token_id, stored, token_config) in self.load_sorted_tokens()? {
            let contract_id = Identifier::from(stored.data_contract_id);
            let Some(qc) = self.get_contract_by_id(&contract_id)? else {
                tracing::debug!(
                    token = %token_id,
                    contract = %contract_id,
                    "Skipping token: owning contract is not cached",
                );
                continue;
            };
            result.insert(
                token_id,
                TokenInfoWithDataContract {
                    token_id,
                    token_name: token_display_name(&stored.alias, &token_id),
                    data_contract: qc.contract,
                    token_position: stored.position,
                    token_configuration: token_config,
                    description: None,
                },
            );
        }
        Ok(result)
    }

    /// Lightweight variant of
    /// [`Self::get_all_known_tokens_with_data_contract`] that does not
    /// resolve the owning contract.
    pub fn get_all_known_tokens(
        &self,
    ) -> std::result::Result<IndexMap<Identifier, TokenInfo>, TaskError> {
        let mut result = IndexMap::new();
        for (token_id, stored, token_config) in self.load_sorted_tokens()? {
            result.insert(
                token_id,
                TokenInfo {
                    token_id,
                    token_name: token_display_name(&stored.alias, &token_id),
                    data_contract_id: Identifier::from(stored.data_contract_id),
                    token_position: stored.position,
                    token_configuration: token_config,
                    description: None,
                },
            );
        }
        Ok(result)
    }

    /// Persist the user-chosen `(token_id, identity_id)` ordering at
    /// `det:token_order:v1`. Mirrors pre-C7 semantics: the new list
    /// replaces the previous one wholesale.
    pub fn save_token_order(
        &self,
        all_ids: Vec<(Identifier, Identifier)>,
    ) -> std::result::Result<(), TaskError> {
        let kv = self.det_kv()?;
        let payload: Vec<([u8; 32], [u8; 32])> = all_ids
            .iter()
            .map(|(t, i)| (t.to_buffer(), i.to_buffer()))
            .collect();
        kv.put(DetScope::Global, TOKEN_ORDER_KEY, &payload)
            .map_err(token_err)
    }

    /// Load the user-chosen `(token_id, identity_id)` ordering. Returns
    /// an empty `Vec` when no ordering has been saved yet.
    pub fn load_token_order(
        &self,
    ) -> std::result::Result<Vec<(Identifier, Identifier)>, TaskError> {
        let kv = self.det_kv()?;
        let Some(payload): Option<Vec<([u8; 32], [u8; 32])>> = kv
            .get(DetScope::Global, TOKEN_ORDER_KEY)
            .map_err(token_err)?
        else {
            return Ok(Vec::new());
        };
        Ok(payload
            .into_iter()
            .map(|(t, i)| (Identifier::from(t), Identifier::from(i)))
            .collect())
    }

    /// How the Identity Hub's Tokens tab lists tokens on this device. A
    /// missing or unreadable blob yields the defaults; the read failure is
    /// logged, never shown.
    pub fn identity_tokens_view_prefs(&self) -> IdentityTokensViewPrefs {
        match self.try_identity_tokens_view_prefs() {
            Ok(prefs) => prefs,
            Err(error) => {
                tracing::warn!(
                    error = ?error,
                    "Could not read the Identity Hub token list preferences; using defaults"
                );
                IdentityTokensViewPrefs::default()
            }
        }
    }

    fn try_identity_tokens_view_prefs(
        &self,
    ) -> std::result::Result<IdentityTokensViewPrefs, TaskError> {
        let kv = self.app_kv();
        Ok(kv
            .get(DetScope::Global, IdentityTokensViewPrefs::KV_KEY)
            .map_err(token_err)?
            .unwrap_or_default())
    }

    /// Remember how the Identity Hub's Tokens tab lists tokens on this device.
    pub fn save_identity_tokens_view_prefs(
        &self,
        prefs: &IdentityTokensViewPrefs,
    ) -> std::result::Result<(), TaskError> {
        let kv = self.app_kv();
        let mut prefs = prefs.clone();
        prefs.clamp_filter();
        kv.put(DetScope::Global, IdentityTokensViewPrefs::KV_KEY, &prefs)
            .map_err(token_err)
    }

    /// Devnet-only sweep: drop the token registry, every balance entry,
    /// the saved order and the dismissal list. No-op on non-devnet networks.
    pub fn delete_all_local_tokens_in_devnet(&self) -> std::result::Result<(), TaskError> {
        if self.network != Network::Devnet {
            return Ok(());
        }
        let kv = self.det_kv()?;
        delete_by_prefix(&kv, TOKEN_KEY_PREFIX)?;
        delete_by_prefix(&kv, TOKEN_UNTRACKED_PREFIX)?;
        // Balances are owned upstream now — nothing local to wipe.
        kv.delete(DetScope::Global, TOKEN_ORDER_KEY)
            .map_err(token_err)?;
        Ok(())
    }

    /// Upstream-fed token-balance view (T6 seam). Reads the lock-free
    /// snapshot the wallet backend refreshes from the upstream identity-sync
    /// loop.
    fn token_balances_view(&self) -> std::result::Result<UpstreamTokenBalances, TaskError> {
        Ok(self.wallet_backend()?.token_balances())
    }

    /// Drop every user-registered contract entry for this network. Only
    /// applies to devnet contexts — guarded to match the pre-C6
    /// [`Database::remove_all_contracts_in_devnet`] behaviour.
    pub fn clear_user_contracts(&self) -> std::result::Result<(), TaskError> {
        if self.network != Network::Devnet {
            return Ok(());
        }
        let backend = self.wallet_backend()?;
        let kv = backend.kv();
        let keys = kv
            .list(DetScope::Global, Some(CONTRACT_KEY_PREFIX))
            .map_err(contract_err)?;
        for key in keys {
            kv.delete(DetScope::Global, &key).map_err(contract_err)?;
        }
        Ok(())
    }

    pub fn get_contract_by_token_id(
        &self,
        token_id: &Identifier,
    ) -> std::result::Result<Option<QualifiedContract>, TaskError> {
        let Some(contract_id) = self.get_contract_id_by_token_id(token_id)? else {
            return Ok(None);
        };
        self.get_contract_by_id(&contract_id)
    }
}

/// Decode a stored bincode-encoded [`TokenConfiguration`] blob. Mirrors
/// the pre-C7 read path that wrapped the same bytes inside SQLite.
fn decode_token_config(bytes: &[u8]) -> std::result::Result<TokenConfiguration, TaskError> {
    bincode::decode_from_slice::<TokenConfiguration, _>(bytes, config::standard())
        .map(|(cfg, _)| cfg)
        .map_err(|source| TaskError::TokenConfigEncoding { source })
}

/// Read the dismissed pairs back off their marker keys. No markers means
/// nothing was ever dismissed. A key that does not decode back to a
/// `(token, identity)` pair is skipped with a warning rather than failing the
/// whole read — one unreadable marker must not hide every other dismissal.
fn read_untracked(kv: &DetKv) -> std::result::Result<BTreeSet<IdentityTokenIdentifier>, TaskError> {
    let keys = kv
        .list(DetScope::Global, Some(TOKEN_UNTRACKED_PREFIX))
        .map_err(token_err)?;
    let mut pairs = BTreeSet::new();
    for key in keys {
        match parse_untracked_key(&key) {
            Some(pair) => {
                pairs.insert(pair);
            }
            None => tracing::warn!(key = %key, "Skipping unparseable token dismissal key"),
        }
    }
    Ok(pairs)
}

/// Decode a marker key back into the pair it dismisses. The inverse of
/// [`untracked_key`] — the sole place the `<token>:<identity>` key layout is
/// mapped back onto the named fields.
fn parse_untracked_key(key: &str) -> Option<IdentityTokenIdentifier> {
    let (token, identity) = key.strip_prefix(TOKEN_UNTRACKED_PREFIX)?.split_once(':')?;
    Some(IdentityTokenIdentifier {
        token_id: Identifier::from_string(token, Encoding::Base58).ok()?,
        identity_id: Identifier::from_string(identity, Encoding::Base58).ok()?,
    })
}

/// When `identity_id` took its once-per-identity claim of `token_id`, as
/// recorded on this device.
fn once_per_identity_claimed_at_in(
    kv: &DetKv,
    token_id: &Identifier,
    identity_id: &Identifier,
) -> std::result::Result<Option<u64>, TaskError> {
    let identity = identity_id.to_buffer();
    kv.get(
        DetScope::Identity(&identity),
        &once_per_identity_claim_key(token_id),
    )
    .map_err(token_err)
}

fn record_once_per_identity_claim_in(
    kv: &DetKv,
    token_id: &Identifier,
    identity_id: &Identifier,
    claimed_at_ms: u64,
) -> std::result::Result<(), TaskError> {
    let identity = identity_id.to_buffer();
    kv.put(
        DetScope::Identity(&identity),
        &once_per_identity_claim_key(token_id),
        &claimed_at_ms,
    )
    .map_err(token_err)
}

fn clear_once_per_identity_claim_in(
    kv: &DetKv,
    token_id: &Identifier,
    identity_id: &Identifier,
) -> std::result::Result<(), TaskError> {
    let identity = identity_id.to_buffer();
    kv.delete(
        DetScope::Identity(&identity),
        &once_per_identity_claim_key(token_id),
    )
    .map_err(token_err)
}

/// Dismiss one pair. A single upsert of that pair's marker — idempotent, and
/// independent of every other pair's marker.
fn mark_untracked_in(
    kv: &DetKv,
    pair: IdentityTokenIdentifier,
) -> std::result::Result<(), TaskError> {
    kv.put(DetScope::Global, &untracked_key(&pair), &())
        .map_err(token_err)
}

/// Re-track one pair. A single delete of that pair's marker — idempotent, and
/// independent of every other pair's marker.
fn clear_untracked_in(
    kv: &DetKv,
    pair: IdentityTokenIdentifier,
) -> std::result::Result<(), TaskError> {
    kv.delete(DetScope::Global, &untracked_key(&pair))
        .map_err(token_err)
}

/// Drop the token-list state belonging to `identity_id`: every balance
/// dismissal it recorded, and its entries in the saved ordering.
///
/// The identity counterpart of [`clear_untracked_token_in`] and of the pruning
/// [`AppContext::remove_token`] does — a marker naming an identity that no
/// longer exists is invisible to the user, so left behind it silently re-hides
/// that token if the identity is ever loaded again.
///
/// The dismissal keys lead with the token id, so one identity's markers are not
/// a single prefix scan: the whole family is listed and matched on the decoded
/// pair, keeping [`parse_untracked_key`] the only reader of the key layout.
pub(super) fn forget_identity_token_state(
    kv: &DetKv,
    identity_id: &Identifier,
) -> std::result::Result<(), TaskError> {
    // INTENTIONAL(identity-token-global-scan): the token-first on-disk layout requires a full
    // family scan per identity; changing that durable format is outside this cleanup change.
    for key in kv
        .list(DetScope::Global, Some(TOKEN_UNTRACKED_PREFIX))
        .map_err(token_err)?
    {
        if parse_untracked_key(&key).is_some_and(|pair| pair.identity_id == *identity_id) {
            kv.delete(DetScope::Global, &key).map_err(token_err)?;
        }
    }
    prune_token_order(kv, |(_, identity)| identity != identity_id)
}

/// Drop every dismissal recorded for `token_id`, whichever identity made it.
fn clear_untracked_token_in(
    kv: &DetKv,
    token_id: &Identifier,
) -> std::result::Result<(), TaskError> {
    delete_by_prefix(kv, &untracked_token_prefix(token_id))
}

/// Delete every Global-scoped key under `prefix`.
fn delete_by_prefix(kv: &DetKv, prefix: &str) -> std::result::Result<(), TaskError> {
    for key in kv.list(DetScope::Global, Some(prefix)).map_err(token_err)? {
        kv.delete(DetScope::Global, &key).map_err(token_err)?;
    }
    Ok(())
}

/// Filter the stored token-order list and write it back when the filter
/// drops any entries. No-op when no order list exists yet.
fn prune_token_order<F>(kv: &DetKv, keep: F) -> std::result::Result<(), TaskError>
where
    F: Fn(&(Identifier, Identifier)) -> bool,
{
    let Some(payload): Option<Vec<([u8; 32], [u8; 32])>> = kv
        .get(DetScope::Global, TOKEN_ORDER_KEY)
        .map_err(token_err)?
    else {
        return Ok(());
    };
    let before = payload.len();
    let kept: Vec<_> = payload
        .into_iter()
        .map(|(t, i)| (Identifier::from(t), Identifier::from(i)))
        .filter(|pair| keep(pair))
        .collect();
    if kept.len() == before {
        return Ok(());
    }
    let serialized: Vec<([u8; 32], [u8; 32])> = kept
        .iter()
        .map(|(t, i)| (t.to_buffer(), i.to_buffer()))
        .collect();
    kv.put(DetScope::Global, TOKEN_ORDER_KEY, &serialized)
        .map_err(token_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallet_backend::kv_test_support::{InMemoryKv, StallingReadKv};
    use platform_wallet_storage::{KvError, KvStore, ObjectId};
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn unreadable_contract_is_repaired_for_every_token_import_mode() {
        for envelope in [false, true] {
            for mode in [
                InsertTokensToo::AllTokensShouldBeAdded,
                InsertTokensToo::SomeTokensShouldBeAdded(vec![0]),
                InsertTokensToo::NoTokensShouldBeAdded,
            ] {
                let dir = tempfile::tempdir().unwrap();
                let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
                let version = PlatformVersion::latest();
                let owner = ident(7);
                let params = crate::model::token_creator::TokenDraft::example(false)
                    .parse(owner, ctx.network, version, 0)
                    .unwrap();
                let contract = crate::model::token_creator::contract::canonical_contract(
                    owner, 7, params, version,
                )
                .unwrap();
                let token_id = contract.token_id(0).unwrap();
                ctx.put_unreadable_contract_entry_for_test(&contract.id(), envelope);
                let adds_tokens = !matches!(mode, InsertTokensToo::NoTokensShouldBeAdded);
                ctx.insert_contract_if_not_exists(&contract, None, mode)
                    .unwrap();
                assert_eq!(ctx.has_token_entry(&token_id).unwrap(), adds_tokens);
                assert_eq!(
                    ctx.get_contract_by_id(&contract.id())
                        .unwrap()
                        .unwrap()
                        .contract,
                    contract
                );
                assert_eq!(
                    ctx.get_all_known_tokens_with_data_contract()
                        .unwrap()
                        .contains_key(&token_id),
                    adds_tokens
                );
            }
        }
    }

    #[tokio::test]
    async fn future_schema_contract_is_preserved_without_token_import() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let contract = repair_test_contract(&ctx);
        let store = ctx.wallet_backend().unwrap().kv().failing_store();
        let key = contract_key(&contract.id());
        ctx.wallet_backend()
            .unwrap()
            .kv()
            .put(DetScope::Global, &key, &0u8)
            .unwrap();
        let future = store.get(&ObjectId::Global, &key).unwrap().unwrap()[0] + 1;
        let raw = vec![future, 1, 2, 3];
        store.put(&ObjectId::Global, &key, &raw).unwrap();
        let result = ctx.insert_contract_if_not_exists(
            &contract,
            None,
            InsertTokensToo::AllTokensShouldBeAdded,
        );
        assert!(matches!(result, Err(TaskError::ContractStorage {
            source: KvAdapterError::SchemaVersion { found, .. },
        }) if found == future));
        assert_eq!(store.get(&ObjectId::Global, &key).unwrap(), Some(raw));
        assert!(!ctx.has_token_entry(&contract.token_id(0).unwrap()).unwrap());
    }

    #[tokio::test]
    async fn contract_bytes_repair_preserves_stored_alias() {
        check_repair_alias(false, Some("Custom alias")).await;
    }

    #[tokio::test]
    async fn envelope_repair_uses_caller_alias() {
        check_repair_alias(true, Some("Caller alias")).await;
    }

    async fn check_repair_alias(envelope: bool, expected: Option<&str>) {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let contract = repair_test_contract(&ctx);
        ctx.put_unreadable_contract_entry_for_test(&contract.id(), envelope);
        if !envelope {
            ctx.wallet_backend()
                .unwrap()
                .kv()
                .put(
                    DetScope::Global,
                    &contract_key(&contract.id()),
                    &StoredContract {
                        contract_bytes: vec![0xff; 4],
                        alias: Some("Custom alias".into()),
                    },
                )
                .unwrap();
        }
        ctx.insert_contract_if_not_exists(
            &contract,
            if envelope { Some("Caller alias") } else { None },
            InsertTokensToo::AllTokensShouldBeAdded,
        )
        .unwrap();
        let stored = ctx.get_contract_by_id(&contract.id()).unwrap().unwrap();
        assert_eq!(stored.contract, contract);
        assert_eq!(stored.alias.as_deref(), expected);
    }

    fn repair_test_contract(ctx: &AppContext) -> DataContract {
        let version = PlatformVersion::latest();
        let owner = ident(7);
        let params = crate::model::token_creator::TokenDraft::example(false)
            .parse(owner, ctx.network, version, 0)
            .unwrap();
        crate::model::token_creator::contract::canonical_contract(owner, 7, params, version)
            .unwrap()
    }

    fn empty_kv() -> DetKv {
        DetKv::from_store(Arc::new(InMemoryKv::default()))
    }

    fn ident(b: u8) -> Identifier {
        Identifier::from([b; 32])
    }

    #[test]
    fn identity_token_view_preferences_follow_the_device() {
        let dir = tempfile::tempdir().expect("device data dir");
        let testnet = crate::context::test_support::test_app_context(dir.path());
        let mainnet = AppContext::new(
            dir.path().to_path_buf(),
            Network::Mainnet,
            testnet.db.clone(),
            Default::default(),
            Default::default(),
            egui::Context::default(),
            testnet.app_kv(),
            testnet.secret_store(),
            Default::default(),
        )
        .expect("second network context");
        testnet.set_det_kv_override_for_test(empty_kv());
        mainnet.set_det_kv_override_for_test(empty_kv());

        let mut prefs = IdentityTokensViewPrefs {
            filter: "Coffee".into(),
            hide_zero_balances: true,
            sort: crate::model::token::TokenListSort::NameAToZ,
        };
        testnet
            .save_identity_tokens_view_prefs(&prefs)
            .expect("save");
        assert_eq!(mainnet.identity_tokens_view_prefs(), prefs);
        prefs.filter = "Tea".into();
        mainnet
            .save_identity_tokens_view_prefs(&prefs)
            .expect("save");
        assert_eq!(testnet.identity_tokens_view_prefs(), prefs);
    }

    /// The once-per-identity claim hint is per (identity, token) and holds
    /// the claim time.
    #[test]
    fn once_per_identity_claim_hint_is_per_identity_and_token() {
        let kv = empty_kv();
        let (token, other_token) = (ident(1), ident(2));
        let (identity, other_identity) = (ident(3), ident(4));

        assert_eq!(
            once_per_identity_claimed_at_in(&kv, &token, &identity).unwrap(),
            None
        );
        record_once_per_identity_claim_in(&kv, &token, &identity, 42).unwrap();
        clear_once_per_identity_claim_in(&kv, &token, &identity).unwrap();
        assert_eq!(
            once_per_identity_claimed_at_in(&kv, &token, &identity).unwrap(),
            None,
            "a dismissed hint is gone"
        );
        record_once_per_identity_claim_in(&kv, &token, &identity, 42).unwrap();
        assert_eq!(
            once_per_identity_claimed_at_in(&kv, &token, &identity).unwrap(),
            Some(42)
        );
        assert_eq!(
            once_per_identity_claimed_at_in(&kv, &other_token, &identity).unwrap(),
            None
        );
        assert_eq!(
            once_per_identity_claimed_at_in(&kv, &token, &other_identity).unwrap(),
            None
        );
    }

    /// Stored token configurations are bincode blobs; version 0 distribution
    /// rules (every token before protocol version 14) keep decoding as version
    /// 0, and version 1 rules (a once-per-identity distribution) round-trip.
    #[test]
    fn stored_token_configs_with_either_rules_version_round_trip() {
        use crate::model::token::distribution_rules_with_once_per_identity;
        use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationV0;
        use dash_sdk::dpp::data_contract::associated_token::token_distribution_rules::TokenDistributionRules;

        let v0_config = TokenConfigurationV0::default_most_restrictive();
        let TokenDistributionRules::V0(rules) = v0_config.distribution_rules.clone() else {
            panic!("the default rules are version 0");
        };
        let mut v1_config = v0_config.clone();
        v1_config.distribution_rules = distribution_rules_with_once_per_identity(rules, Some(7));

        for config in [v0_config, v1_config] {
            let config = TokenConfiguration::V0(config);
            let bytes = bincode::encode_to_vec(&config, config::standard()).unwrap();
            assert_eq!(decode_token_config(&bytes).unwrap(), config);
        }
    }

    fn stored_token(alias: &str, contract: u8, position: u16) -> StoredToken {
        StoredToken {
            config_bytes: vec![0xAB, 0xCD, 0xEF],
            alias: alias.to_string(),
            data_contract_id: [contract; 32],
            position,
        }
    }

    // ----------------------------------------------------------------
    // Token registry: Global-scoped k/v round-trip.
    // ----------------------------------------------------------------

    #[test]
    fn token_registry_entry_round_trips_in_global_scope() {
        let kv = empty_kv();
        let token = ident(1);
        let key = token_key(&token);
        let stored = stored_token("MyToken", 9, 3);
        kv.put(DetScope::Global, &key, &stored).unwrap();

        let got: StoredToken = kv.get(DetScope::Global, &key).unwrap().unwrap();
        assert_eq!(got.alias, "MyToken");
        assert_eq!(got.position, 3);
        assert_eq!(got.data_contract_id, [9u8; 32]);
        assert_eq!(got.config_bytes, vec![0xAB, 0xCD, 0xEF]);
    }

    #[test]
    fn missing_token_registry_entry_reads_as_none() {
        let kv = empty_kv();
        let got: Option<StoredToken> = kv.get(DetScope::Global, &token_key(&ident(2))).unwrap();
        assert!(got.is_none());
    }

    #[test]
    fn token_registry_put_upserts_in_place() {
        let kv = empty_kv();
        let token = ident(1);
        let key = token_key(&token);
        kv.put(DetScope::Global, &key, &stored_token("Old", 1, 0))
            .unwrap();
        kv.put(DetScope::Global, &key, &stored_token("New", 2, 5))
            .unwrap();
        let got: StoredToken = kv.get(DetScope::Global, &key).unwrap().unwrap();
        assert_eq!(got.alias, "New");
        assert_eq!(got.position, 5);
        assert_eq!(got.data_contract_id, [2u8; 32]);
    }

    #[test]
    fn token_keys_carry_a_base58_suffix_that_round_trips_to_the_id() {
        // The listing readers strip the prefix and decode the base58 suffix
        // back into an `Identifier`; assert that contract holds.
        let token = ident(5);
        let key = token_key(&token);
        let suffix = key.strip_prefix(TOKEN_KEY_PREFIX).unwrap();
        let decoded = Identifier::from_string(suffix, Encoding::Base58).unwrap();
        assert_eq!(decoded, token);
    }

    /// A user contract as DET builds one at `platform_version`: a document
    /// type with a unique index (charging `action_fees`, if given), and a token.
    fn user_contract_at(
        platform_version: &PlatformVersion,
        action_fees: Option<dash_sdk::dpp::platform_value::Value>,
    ) -> DataContract {
        use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationV0;
        use dash_sdk::dpp::data_contract::config::DataContractConfig;
        use dash_sdk::dpp::data_contract::document_type::DocumentType;
        use dash_sdk::dpp::data_contract::v1::DataContractV1;
        use dash_sdk::dpp::platform_value::platform_value;
        use std::collections::BTreeMap;

        let id = ident(8);
        let config = DataContractConfig::default_for_version(platform_version).expect("config");
        let mut schema = platform_value!({
            "type": "object",
            "properties": {"name": {"type": "string", "position": 0, "maxLength": 63_u32}},
            "required": ["name"],
            "indices": [{"name": "byName", "properties": [{"name": "asc"}], "unique": true}],
            "additionalProperties": false,
        });
        if let Some(action_fees) = action_fees {
            schema
                .insert("actionFees".to_string(), action_fees)
                .expect("a map schema");
        }
        let note = DocumentType::try_from_schema(
            id,
            1,
            config.version(),
            "note",
            schema,
            None,
            &BTreeMap::new(),
            &config,
            true,
            &mut Vec::new(),
            platform_version,
        )
        .expect("document type");
        DataContract::V1(DataContractV1 {
            id,
            version: 1,
            owner_id: ident(7),
            document_types: BTreeMap::from([("note".to_string(), note)]),
            config,
            schema_defs: None,
            groups: BTreeMap::new(),
            tokens: BTreeMap::from([(
                0,
                TokenConfiguration::V0(TokenConfigurationV0::default_most_restrictive()),
            )]),
            keywords: vec![],
            created_at: None,
            updated_at: None,
            created_at_block_height: None,
            updated_at_block_height: None,
            created_at_epoch: None,
            updated_at_epoch: None,
            description: None,
        })
    }

    /// A user contract using what a token creator's contract can carry: a
    /// group, keywords, a description, `$defs` with a `$ref`, a contested
    /// unique index and a token with group-controlled rules, perpetual and
    /// pre-programmed distribution.
    fn rich_user_contract_at(platform_version: &PlatformVersion) -> DataContract {
        use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationV0;
        use dash_sdk::dpp::data_contract::associated_token::token_distribution_rules::TokenDistributionRules;
        use dash_sdk::dpp::data_contract::associated_token::token_distribution_rules::v0::TokenDistributionRulesV0;
        use dash_sdk::dpp::data_contract::associated_token::token_perpetual_distribution::TokenPerpetualDistribution;
        use dash_sdk::dpp::data_contract::associated_token::token_perpetual_distribution::distribution_function::DistributionFunction;
        use dash_sdk::dpp::data_contract::associated_token::token_perpetual_distribution::distribution_recipient::TokenDistributionRecipient;
        use dash_sdk::dpp::data_contract::associated_token::token_perpetual_distribution::reward_distribution_type::RewardDistributionType;
        use dash_sdk::dpp::data_contract::associated_token::token_perpetual_distribution::v0::TokenPerpetualDistributionV0;
        use dash_sdk::dpp::data_contract::associated_token::token_pre_programmed_distribution::TokenPreProgrammedDistribution;
        use dash_sdk::dpp::data_contract::associated_token::token_pre_programmed_distribution::v0::TokenPreProgrammedDistributionV0;
        use dash_sdk::dpp::data_contract::change_control_rules::ChangeControlRules;
        use dash_sdk::dpp::data_contract::change_control_rules::authorized_action_takers::AuthorizedActionTakers;
        use dash_sdk::dpp::data_contract::change_control_rules::v0::ChangeControlRulesV0;
        use dash_sdk::dpp::data_contract::config::DataContractConfig;
        use dash_sdk::dpp::data_contract::group::Group;
        use dash_sdk::dpp::data_contract::group::v0::GroupV0;
        use dash_sdk::dpp::data_contract::serialized_version::DataContractInSerializationFormat;
        use dash_sdk::dpp::data_contract::document_type::DocumentType;
        use dash_sdk::dpp::data_contract::v1::DataContractV1;
        use dash_sdk::dpp::platform_value::platform_value;
        use dash_sdk::dpp::version::TryFromPlatformVersioned;
        use std::collections::BTreeMap;

        let (owner, member) = (ident(7), ident(9));
        let group_rules = |self_change: bool| {
            ChangeControlRules::V0(ChangeControlRulesV0 {
                authorized_to_make_change: AuthorizedActionTakers::Group(0),
                admin_action_takers: AuthorizedActionTakers::ContractOwner,
                changing_authorized_action_takers_to_no_one_allowed: true,
                changing_admin_action_takers_to_no_one_allowed: false,
                self_changing_admin_action_takers_allowed: self_change,
            })
        };
        let mut token = TokenConfigurationV0::default_most_restrictive();
        token.base_supply = 1_000_000;
        token.max_supply = Some(10_000_000);
        token.main_control_group = Some(0);
        token.main_control_group_can_be_modified = AuthorizedActionTakers::ContractOwner;
        token.manual_minting_rules = group_rules(true);
        token.manual_burning_rules = group_rules(false);
        token.freeze_rules = group_rules(false);
        token.max_supply_change_rules = group_rules(false);
        token.description = Some("A token to pin saved-contract bytes".to_string());
        token.distribution_rules = TokenDistributionRules::V0(TokenDistributionRulesV0 {
            perpetual_distribution: Some(TokenPerpetualDistribution::V0(
                TokenPerpetualDistributionV0 {
                    distribution_type: RewardDistributionType::BlockBasedDistribution {
                        interval: 100,
                        function: DistributionFunction::FixedAmount { amount: 7 },
                    },
                    distribution_recipient: TokenDistributionRecipient::ContractOwner,
                },
            )),
            perpetual_distribution_rules: group_rules(false),
            pre_programmed_distribution: Some(TokenPreProgrammedDistribution::V0(
                TokenPreProgrammedDistributionV0 {
                    distributions: BTreeMap::from([(
                        1_700_000_000_000,
                        BTreeMap::from([(member, 1_000)]),
                    )]),
                },
            )),
            new_tokens_destination_identity: Some(owner),
            new_tokens_destination_identity_rules: group_rules(false),
            minting_allow_choosing_destination: false,
            minting_allow_choosing_destination_rules: group_rules(false),
            change_direct_purchase_pricing_rules: group_rules(false),
        });

        let name = platform_value!({
            "type": "object",
            "documentsMutable": false,
            "canBeDeleted": true,
            "properties": {
                "label": {"$ref": "#/$defs/label", "position": 0},
                "normalizedLabel": {"type": "string", "position": 1, "maxLength": 63_u32},
            },
            "required": ["label", "normalizedLabel"],
            "indices": [{
                "name": "byNormalizedLabel",
                "properties": [{"normalizedLabel": "asc"}],
                "unique": true,
                "contested": {
                    "fieldMatches": [{"field": "normalizedLabel", "regexPattern": "^[a-z01-]{3,19}$"}],
                    "resolution": 0,
                    "description": "Short names are awarded by a masternode vote",
                },
            }],
            "additionalProperties": false,
        });
        let id = ident(10);
        let config = DataContractConfig::default_for_version(platform_version).expect("config");
        let schema_defs = BTreeMap::from([(
            "label".to_string(),
            platform_value!({"type": "string", "minLength": 3_u32, "maxLength": 63_u32}),
        )]);
        let tokens = BTreeMap::from([(0, token.into())]);
        let name = DocumentType::try_from_schema(
            id,
            1,
            config.version(),
            "name",
            name,
            Some(&schema_defs),
            &tokens,
            &config,
            true,
            &mut Vec::new(),
            platform_version,
        )
        .expect("document type");
        let contract = DataContract::V1(DataContractV1 {
            id,
            version: 1,
            owner_id: owner,
            document_types: BTreeMap::from([("name".to_string(), name)]),
            config,
            schema_defs: Some(schema_defs),
            groups: BTreeMap::from([(
                0,
                Group::V0(GroupV0 {
                    members: BTreeMap::from([(owner, 1), (member, 1)]),
                    required_power: 2,
                }),
            )]),
            tokens,
            keywords: vec!["Pinned".to_string(), "bytes".to_string()],
            created_at: None,
            updated_at: None,
            created_at_block_height: None,
            updated_at_block_height: None,
            created_at_epoch: None,
            updated_at_epoch: None,
            description: Some("A contract to pin saved-contract bytes".to_string()),
        });
        // Read back through the serialization format, as a contract fetched
        // from Platform is: that lowercases the keywords.
        let format = DataContractInSerializationFormat::try_from_platform_versioned(
            contract,
            platform_version,
        )
        .expect("serialization format");
        DataContract::try_from_platform_versioned(format, true, &mut Vec::new(), platform_version)
            .expect("rich user contract")
    }

    /// The contracts a user may hold locally, encoded as DET encodes them at
    /// `protocol_version`.
    fn stored_contracts_at(protocol_version: u32) -> Vec<(DataContract, StoredContract)> {
        use dash_sdk::dpp::system_data_contracts::{SystemDataContract, load_system_data_contract};

        let pv = PlatformVersion::get(protocol_version).expect("known version");
        [
            user_contract_at(pv, None),
            load_system_data_contract(SystemDataContract::DPNS, pv).expect("dpns"),
            load_system_data_contract(SystemDataContract::Dashpay, pv).expect("dashpay"),
            load_system_data_contract(SystemDataContract::TokenHistory, pv).expect("history"),
            rich_user_contract_at(pv),
        ]
        .into_iter()
        .map(|contract| {
            let stored = StoredContract {
                contract_bytes: contract
                    .serialize_to_bytes_with_platform_version(pv)
                    .expect("encode"),
                alias: Some("saved".to_string()),
            };
            (contract, stored)
        })
        .collect()
    }

    /// Protocol versions the pinned contract fixtures were written at.
    const PINNED_CONTRACT_PROTOCOLS: std::ops::RangeInclusive<u32> = 10..=15;

    /// Labels of [`stored_contracts_at`]'s contracts, in its order.
    const PINNED_CONTRACT_LABELS: [&str; 5] =
        ["user", "dpns", "dashpay", "token-history", "rich-user"];

    /// Pinned system contracts whose revision at their protocol version has
    /// moved since they were written: `(protocol, label, contract version,
    /// document types)` as the provenance build wrote them (see the fixtures'
    /// README). This build makes a newer revision for that protocol, so these
    /// are checked against the record, not against [`stored_contracts_at`].
    const PINNED_EARLIER_REVISIONS: [(u32, &str, u32, &[&str]); 2] = [
        (
            15,
            "dashpay",
            2,
            &["contactInfo", "contactRequest", "profile"],
        ),
        (15, "dpns", 3, &["domain", "preorder"]),
    ];

    fn pinned_contract_path(protocol_version: u32, label: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/context/testdata/stored_contracts")
            .join(format!("p{protocol_version}-{label}.hex"))
    }

    /// Contract bytes written by an earlier DET build, pinned in
    /// `testdata/stored_contracts` (see its README), still load after a
    /// dependency bump: each decodes at the protocol it was written at, to the
    /// contract this build makes, and at every later protocol version, without
    /// losing a byte. A failure here means an upgrade would break contracts
    /// users already saved. Never regenerate the fixtures to make it pass.
    #[test]
    fn contracts_saved_by_an_earlier_build_still_load() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::test_app_context(tmp.path());
        for written_at in PINNED_CONTRACT_PROTOCOLS {
            let written_version = PlatformVersion::get(written_at).expect("known version");
            let built_now = stored_contracts_at(written_at);
            for ((original, _), label) in built_now.into_iter().zip(PINNED_CONTRACT_LABELS) {
                let path = pinned_contract_path(written_at, label);
                let pinned = std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                let bytes = hex::decode(pinned.trim()).expect("hex fixture");

                for read_at in written_at..=PlatformVersion::latest().protocol_version {
                    crate::context::test_support::set_sdk_protocol_version(&ctx, read_at);
                    let decoded = ctx
                        .decode_stored_contract(StoredContract {
                            contract_bytes: bytes.clone(),
                            alias: Some("saved".to_string()),
                        })
                        .unwrap_or_else(|e| panic!("p{written_at}-{label} at {read_at}: {e:?}"));
                    assert_eq!(decoded.alias.as_deref(), Some("saved"));
                    let earlier_revision = PINNED_EARLIER_REVISIONS
                        .iter()
                        .find(|(at, name, ..)| *at == written_at && *name == label);
                    if let Some((_, _, version, document_types)) = earlier_revision {
                        assert_eq!(
                            decoded.contract.id(),
                            original.id(),
                            "p{written_at}-{label} id"
                        );
                        assert_eq!(
                            decoded.contract.version(),
                            *version,
                            "p{written_at}-{label} version"
                        );
                        assert_eq!(
                            decoded
                                .contract
                                .document_types()
                                .keys()
                                .map(String::as_str)
                                .collect::<Vec<_>>(),
                            *document_types,
                            "p{written_at}-{label} document types"
                        );
                    } else if read_at == written_at {
                        assert_eq!(
                            decoded.contract, original,
                            "p{written_at}-{label} decodes to a different contract"
                        );
                    }
                    assert_eq!(
                        decoded
                            .contract
                            .serialize_to_bytes_with_platform_version(written_version)
                            .expect("re-encode"),
                        bytes,
                        "p{written_at}-{label} read at {read_at} lost data"
                    );
                }
            }
        }
    }

    /// Contracts saved while DET built at protocol 12 still load, unchanged,
    /// once DET builds at the network's 14 or 15.
    #[test]
    fn contracts_stored_at_protocol_12_decode_at_14_and_15() {
        let v12 = PlatformVersion::get(12).expect("v12");
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::test_app_context(tmp.path());
        for version in [14, 15] {
            crate::context::test_support::set_sdk_protocol_version(&ctx, version);
            for (original, stored) in stored_contracts_at(12) {
                let bytes = stored.contract_bytes.clone();
                let decoded = ctx
                    .decode_stored_contract(stored)
                    .unwrap_or_else(|e| panic!("protocol {version}: {e:?}"));
                assert_eq!(decoded.alias.as_deref(), Some("saved"));
                assert_eq!(decoded.contract.id(), original.id());
                assert_eq!(
                    decoded
                        .contract
                        .serialize_to_bytes_with_platform_version(v12)
                        .expect("re-encode"),
                    bytes,
                    "protocol {version}: contract {} lost data",
                    original.id()
                );
            }
        }
    }

    /// Saved protocol-14 action fees survive startup and the next supported version.
    #[test]
    fn contracts_stored_at_protocol_14_keep_action_fees_after_upgrade() {
        use dash_sdk::dpp::platform_value::platform_value;

        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::test_app_context(tmp.path());
        crate::context::test_support::set_sdk_protocol_version(&ctx, 14);
        for (original, stored) in stored_contracts_at(14) {
            let decoded = ctx
                .decode_stored_contract(stored)
                .unwrap_or_else(|e| panic!("contract {}: {e:?}", original.id()));
            assert_eq!(decoded.contract, original);
        }

        let v14 = PlatformVersion::get(14).expect("v14");
        let charging = user_contract_at(v14, Some(platform_value!({"create": {"owner": 5_u64}})));
        let stored = || StoredContract {
            contract_bytes: charging
                .serialize_to_bytes_with_platform_version(v14)
                .expect("encode"),
            alias: None,
        };
        let at_14 = ctx.decode_stored_contract(stored()).expect("decodes at 14");
        assert_eq!(at_14.contract, charging);

        crate::context::test_support::set_sdk_protocol_version(&ctx, 15);
        let at_15 = ctx.decode_stored_contract(stored()).expect("decodes at 15");
        assert_eq!(at_15.contract, charging);
    }

    #[test]
    fn contract_keys_carry_a_base58_suffix_that_round_trips_to_the_id() {
        let contract = ident(6);
        let key = contract_key(&contract);
        let suffix = key.strip_prefix(CONTRACT_KEY_PREFIX).unwrap();
        let decoded = Identifier::from_string(suffix, Encoding::Base58).unwrap();
        assert_eq!(decoded, contract);
    }

    // ----------------------------------------------------------------
    // Token order: prune helper rewrites the list only when it shrinks.
    // ----------------------------------------------------------------

    /// Every screen listing known tokens gets the registry name cleaned of
    /// invisible and direction characters, like identity names.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn known_token_names_are_cleaned_for_display() {
        use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
        use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationV0;
        use dash_sdk::dpp::version::PlatformVersion;
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let contract = user_contract_at(PlatformVersion::latest(), None);
        ctx.insert_contract_if_not_exists(&contract, None, InsertTokensToo::NoTokensShouldBeAdded)
            .expect("contract");
        let token_id = ident(9);
        ctx.insert_token(
            &token_id,
            "\u{202E}Dash\u{200B}Coffee",
            TokenConfiguration::V0(TokenConfigurationV0::default_most_restrictive()),
            &contract.id(),
            0,
        )
        .expect("token");
        let names: Vec<String> = ctx
            .get_all_known_tokens_with_data_contract()
            .expect("known tokens")
            .into_values()
            .map(|token| token.token_name)
            .collect();
        assert_eq!(names, ["DashCoffee"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn saved_token_filter_is_capped_at_unicode_character_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let prefs = IdentityTokensViewPrefs {
            filter: "é".repeat(65),
            ..Default::default()
        };
        ctx.save_identity_tokens_view_prefs(&prefs).unwrap();
        assert_eq!(ctx.identity_tokens_view_prefs().filter, "é".repeat(64));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn token_list_order_uses_visible_names() {
        use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationV0;
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
        for (id, name) in [(ident(8), "Banana"), (ident(9), "\u{200b}Apple")] {
            ctx.insert_token(
                &id,
                name,
                TokenConfiguration::V0(TokenConfigurationV0::default_most_restrictive()),
                &ident(1),
                0,
            )
            .unwrap();
        }
        assert_eq!(
            ctx.get_all_known_tokens()
                .unwrap()
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![ident(9), ident(8)]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lightweight_token_listing_uses_clean_names_and_id_fallback() {
        use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationV0;
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let contract = user_contract_at(PlatformVersion::latest(), None);
        ctx.insert_contract_if_not_exists(&contract, None, InsertTokensToo::NoTokensShouldBeAdded)
            .unwrap();
        for (id, name) in [(ident(8), "\u{200b}Apple"), (ident(9), "")] {
            ctx.insert_token(
                &id,
                name,
                TokenConfiguration::V0(TokenConfigurationV0::default_most_restrictive()),
                &contract.id(),
                0,
            )
            .unwrap();
        }
        let light = ctx.get_all_known_tokens().unwrap();
        let full = ctx.get_all_known_tokens_with_data_contract().unwrap();
        for id in [ident(8), ident(9)] {
            assert_eq!(light[&id].token_name, full[&id].token_name);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn configuration_refresh_preserves_raw_saved_alias() {
        use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationV0;
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let id = ident(9);
        let config = TokenConfiguration::V0(TokenConfigurationV0::default_most_restrictive());
        ctx.insert_token(&id, "\u{200b}Apple", config.clone(), &ident(1), 0)
            .unwrap();
        let TokenConfiguration::V0(mut updated) = config else {
            panic!("version 0");
        };
        updated.max_supply = Some(1000);
        let updated = TokenConfiguration::V0(updated);
        ctx.refresh_token_configuration(&id, "Apple", updated.clone(), &ident(1), 0)
            .unwrap();
        let saved = ctx
            .det_kv()
            .unwrap()
            .get::<StoredToken>(DetScope::Global, &token_key(&id))
            .unwrap()
            .unwrap();
        assert_eq!(saved.alias, "\u{200b}Apple");
        assert_eq!(decode_token_config(&saved.config_bytes).unwrap(), updated);
    }

    #[test]
    fn prune_token_order_drops_only_filtered_pairs() {
        let kv = empty_kv();
        let keep_pair = (ident(1), ident(10));
        let drop_pair = (ident(2), ident(20));
        let payload: Vec<([u8; 32], [u8; 32])> = vec![
            (keep_pair.0.to_buffer(), keep_pair.1.to_buffer()),
            (drop_pair.0.to_buffer(), drop_pair.1.to_buffer()),
        ];
        kv.put(DetScope::Global, TOKEN_ORDER_KEY, &payload).unwrap();

        prune_token_order(&kv, |(t, i)| !(*t == drop_pair.0 && *i == drop_pair.1)).unwrap();

        let got: Vec<([u8; 32], [u8; 32])> =
            kv.get(DetScope::Global, TOKEN_ORDER_KEY).unwrap().unwrap();
        assert_eq!(
            got,
            vec![(keep_pair.0.to_buffer(), keep_pair.1.to_buffer())]
        );
    }

    #[test]
    fn prune_token_order_is_noop_when_no_order_list_exists() {
        let kv = empty_kv();
        // No order list has ever been written — pruning must not create one.
        prune_token_order(&kv, |_| true).unwrap();
        let got: Option<Vec<([u8; 32], [u8; 32])>> =
            kv.get(DetScope::Global, TOKEN_ORDER_KEY).unwrap();
        assert!(got.is_none());
    }

    #[test]
    fn prune_token_order_keeps_list_intact_when_filter_drops_nothing() {
        let kv = empty_kv();
        let payload: Vec<([u8; 32], [u8; 32])> =
            vec![(ident(1).to_buffer(), ident(10).to_buffer())];
        kv.put(DetScope::Global, TOKEN_ORDER_KEY, &payload).unwrap();
        prune_token_order(&kv, |_| true).unwrap();
        let got: Vec<([u8; 32], [u8; 32])> =
            kv.get(DetScope::Global, TOKEN_ORDER_KEY).unwrap().unwrap();
        assert_eq!(got, payload);
    }

    // ----------------------------------------------------------------
    // Untracked pairs: dismissals persist so refreshes stop re-watching.
    // ----------------------------------------------------------------

    fn pair(token: u8, identity: u8) -> IdentityTokenIdentifier {
        IdentityTokenIdentifier {
            token_id: ident(token),
            identity_id: ident(identity),
        }
    }

    #[test]
    fn untracked_pairs_read_as_empty_before_anything_is_dismissed() {
        let kv = empty_kv();
        assert!(read_untracked(&kv).unwrap().is_empty());
    }

    /// Seed dismissals through the same path the backend tasks use.
    fn dismiss_all(kv: &DetKv, pairs: impl IntoIterator<Item = IdentityTokenIdentifier>) {
        for pair in pairs {
            mark_untracked_in(kv, pair).expect("dismiss pair");
        }
    }

    #[test]
    fn untracked_pairs_round_trip_through_the_kv_store() {
        let kv = empty_kv();
        let pairs = BTreeSet::from([pair(1, 10), pair(2, 20)]);
        dismiss_all(&kv, pairs.iter().copied());
        assert_eq!(read_untracked(&kv).unwrap(), pairs);
    }

    #[test]
    fn dismissing_the_same_pair_twice_is_idempotent() {
        let kv = empty_kv();
        dismiss_all(&kv, [pair(1, 10), pair(1, 10)]);
        assert_eq!(read_untracked(&kv).unwrap(), BTreeSet::from([pair(1, 10)]));
    }

    #[test]
    fn re_tracking_a_pair_that_was_never_dismissed_is_a_noop() {
        let kv = empty_kv();
        dismiss_all(&kv, [pair(1, 10)]);
        clear_untracked_in(&kv, pair(2, 20)).unwrap();
        assert_eq!(read_untracked(&kv).unwrap(), BTreeSet::from([pair(1, 10)]));
    }

    /// A marker key carries `<token>:<identity>` in that order. Decoding it the
    /// other way round would silently un-track a pair nobody dismissed.
    #[test]
    fn a_marker_key_round_trips_back_to_its_pair_token_id_first() {
        let dismissed = pair(1, 10);
        let key = untracked_key(&dismissed);

        assert_eq!(
            key,
            format!(
                "{TOKEN_UNTRACKED_PREFIX}{}:{}",
                ident(1).to_string(Encoding::Base58),
                ident(10).to_string(Encoding::Base58)
            ),
            "token_id is keyed first, identity_id second"
        );
        assert_eq!(parse_untracked_key(&key), Some(dismissed));
    }

    #[test]
    fn an_unparseable_marker_key_is_skipped_rather_than_failing_the_read() {
        let kv = empty_kv();
        dismiss_all(&kv, [pair(1, 10)]);
        kv.put(
            DetScope::Global,
            &format!("{TOKEN_UNTRACKED_PREFIX}not-base58:nonsense"),
            &(),
        )
        .unwrap();

        assert_eq!(read_untracked(&kv).unwrap(), BTreeSet::from([pair(1, 10)]));
    }

    #[test]
    fn clearing_a_token_drops_its_dismissals_for_every_identity() {
        let kv = empty_kv();
        let cleared = ident(1);
        let kept = pair(2, 10);
        dismiss_all(&kv, [pair(1, 10), pair(1, 11), kept]);

        clear_untracked_token_in(&kv, &cleared).unwrap();

        assert_eq!(read_untracked(&kv).unwrap(), BTreeSet::from([kept]));
    }

    #[test]
    fn clearing_an_undismissed_token_is_a_noop() {
        let kv = empty_kv();
        let pairs = BTreeSet::from([pair(1, 10)]);
        dismiss_all(&kv, pairs.iter().copied());
        clear_untracked_token_in(&kv, &ident(9)).unwrap();
        assert_eq!(read_untracked(&kv).unwrap(), pairs);
    }

    // ----------------------------------------------------------------
    // Untracked pairs: concurrent dismissals must not clobber each other.
    //
    // Dismiss / re-track are independent backend tasks, each `tokio::spawn`ed,
    // so two of them can overlap. A mutation that reads the whole dismissal
    // set and writes it back has a window in which a concurrent mutation is
    // read-before / written-over — the lost update surfaces as a dismissed
    // token reappearing on the next refresh.
    // ----------------------------------------------------------------

    fn stalling_kv() -> DetKv {
        DetKv::from_store(Arc::new(StallingReadKv::default()))
    }

    #[test]
    fn concurrent_dismissals_of_different_pairs_both_survive() {
        let kv = stalling_kv();
        let (first, second) = (pair(1, 10), pair(2, 20));

        std::thread::scope(|scope| {
            scope.spawn(|| mark_untracked_in(&kv, first).expect("dismiss first"));
            scope.spawn(|| mark_untracked_in(&kv, second).expect("dismiss second"));
        });

        assert_eq!(
            read_untracked(&kv).unwrap(),
            BTreeSet::from([first, second]),
            "each dismissal must be an independent write — neither may clobber the other"
        );
    }

    #[test]
    fn a_dismissal_racing_a_re_track_of_another_pair_keeps_both_mutations() {
        let kv = stalling_kv();
        let (dismissed, kept, retracked) = (pair(1, 10), pair(2, 20), pair(3, 30));
        for seed in [retracked, kept] {
            mark_untracked_in(&kv, seed).expect("seed dismissal");
        }

        std::thread::scope(|scope| {
            scope.spawn(|| mark_untracked_in(&kv, dismissed).expect("dismiss"));
            scope.spawn(|| clear_untracked_in(&kv, retracked).expect("re-track"));
        });

        assert_eq!(
            read_untracked(&kv).unwrap(),
            BTreeSet::from([dismissed, kept]),
            "a dismissal and a re-track of different pairs must both land"
        );
    }

    /// Records every store operation so a read-modify-write can be spotted
    /// structurally, without relying on a thread interleaving.
    #[derive(Default)]
    struct RecordingKv {
        inner: InMemoryKv,
        ops: Mutex<Vec<String>>,
    }

    impl KvStore for RecordingKv {
        fn get(&self, scope: &ObjectId, key: &str) -> Result<Option<Vec<u8>>, KvError> {
            self.ops.lock().unwrap().push(format!("get {key}"));
            self.inner.get(scope, key)
        }

        fn put(&self, scope: &ObjectId, key: &str, value: &[u8]) -> Result<(), KvError> {
            self.ops.lock().unwrap().push(format!("put {key}"));
            self.inner.put(scope, key, value)
        }

        fn delete(&self, scope: &ObjectId, key: &str) -> Result<(), KvError> {
            self.ops.lock().unwrap().push(format!("delete {key}"));
            self.inner.delete(scope, key)
        }

        fn list_keys(
            &self,
            scope: &ObjectId,
            prefix: Option<&str>,
        ) -> Result<Vec<String>, KvError> {
            self.inner.list_keys(scope, prefix)
        }
    }

    /// The structural invariant behind the two race tests above: a dismissal
    /// and a re-track each touch exactly their own pair's key, and neither
    /// reads the dismissal set first — so there is no window to lose.
    #[test]
    fn dismissing_and_re_tracking_a_pair_are_single_writes_with_no_read_back() {
        let store = Arc::new(RecordingKv::default());
        let kv = DetKv::from_store(store.clone());
        let dismissed = pair(1, 10);
        let key = untracked_key(&dismissed);

        mark_untracked_in(&kv, dismissed).unwrap();
        clear_untracked_in(&kv, dismissed).unwrap();

        assert_eq!(
            *store.ops.lock().unwrap(),
            vec![format!("put {key}"), format!("delete {key}")],
            "a mutation that reads the dismissal set before writing it back would race a concurrent one"
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interop_contract_created_with_a_limited_v14_key_can_be_read_and_shown() {
        use crate::backend_task::BackendTaskSuccessResult;
        use crate::backend_task::contract::ContractTask;
        use crate::context::test_support::{
            auth_key, bound_to, identity_holding, mock_sdk_at_for, prove_protocol_version,
            wired_test_app_context,
        };
        use crate::ui::{
            ScreenLike, contracts_documents::contracts_documents_screen::DocumentQueryScreen,
        };
        use crate::utils::egui_mpsc::SenderAsync;
        use dash_sdk::dpp::bls::native_bls::NativeBlsModule;
        use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Setters;
        use dash_sdk::dpp::identity::accessors::{IdentityGettersV0, IdentitySettersV0};
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
        use dash_sdk::dpp::identity::identity_public_key::contract_bounds::ContractBounds;
        use dash_sdk::dpp::identity::{KeyType, PartialIdentity, SecurityLevel};
        use dash_sdk::dpp::platform_value::string_encoding::Encoding;
        use dash_sdk::dpp::serialization::{PlatformDeserializableUntrusted, PlatformSerializable};
        use dash_sdk::dpp::state_transition::{
            StateTransition,
            data_contract_create_transition::{
                DataContractCreateTransition, accessors::DataContractCreateTransitionAccessorsV0,
                methods::DataContractCreateTransitionMethodsV0,
            },
        };
        use dash_sdk::query_types::DataContracts;
        use egui_kittest::kittest::Queryable;
        use std::{collections::BTreeMap, sync::Arc};

        let dir = tempfile::tempdir().unwrap();
        let ctx = wired_test_app_context(dir.path()).await;
        let pv14 = PlatformVersion::get(14).unwrap();

        // Use the same generated secret that identity_holding files for key 1.
        let public_key = |id: u32, level| {
            let secret = crate::test_support::keys::labelled_secret(
                "context::test_support::identity_holding",
                u64::from(id),
            );
            let mut key = auth_key(id, level);
            let public_data = KeyType::ECDSA_SECP256K1
                .public_key_data_from_private_key_data(&secret, ctx.network())
                .expect("generated key");
            key.set_data(public_data.into());
            key
        };
        let signer_key =
            public_key(1, SecurityLevel::CRITICAL).with_limits(Some(1_000_000_000), None);
        let mut disabled =
            public_key(4, SecurityLevel::HIGH).with_limits(Some(1_000_000_000), None);
        disabled.set_disabled_at(2);
        let mut owner = identity_holding(&[
            signer_key.clone(),
            public_key(2, SecurityLevel::HIGH).with_limits(None, Some(1)),
            bound_to(
                public_key(3, SecurityLevel::HIGH),
                ContractBounds::SingleContract {
                    id: ctx.dashpay_contract().id(),
                },
            ),
            disabled,
        ]);
        let owner_id = owner.identity.id();
        let mut keys = owner.identity.public_keys().clone();
        keys.insert(0, public_key(0, SecurityLevel::MASTER)); // Public only.
        owner.identity.set_public_keys(keys);
        let nonce = 1;
        let id = DataContract::generate_data_contract_id_v0(owner_id, nonce);
        let mut contract = user_contract_at(pv14, None);
        contract.set_id(id);
        contract.set_owner_id(owner_id);
        let partial = PartialIdentity {
            id: owner_id,
            loaded_public_keys: BTreeMap::from([(1, signer_key.clone())]),
            balance: None,
            revision: None,
            not_found_public_keys: Default::default(),
        };
        let tx = DataContractCreateTransition::new_from_data_contract(
            contract.clone(),
            nonce,
            &partial,
            1,
            &owner,
            pv14,
            None,
        )
        .await
        .expect("limited signer creates a v14 transition");
        let wire = tx
            .serialize_to_bytes()
            .expect("serialize signed transition");
        let tx =
            StateTransition::deserialize_from_bytes_untrusted(&wire).expect("parse transition");
        assert_eq!(tx.signature_public_key_id(), Some(1));
        tx.verify_identity_signed_signature(&signer_key, &NativeBlsModule, pv14)
            .expect("real PV14 signature by the limited key");
        let StateTransition::DataContractCreate(create) = &tx else {
            panic!("contract creation transition expected");
        };
        assert_eq!(create.data_contract().id(), id);
        assert_eq!(create.data_contract().owner_id(), owner_id);

        ctx.insert_local_qualified_identity(&owner, &None)
            .expect("store owner");
        ctx.set_selected_identity(Some(owner_id));
        let mut sdk = mock_sdk_at_for(&ctx, 14);
        sdk.mock()
            .expect_fetch_many::<Identifier, DataContract, _, DataContracts>(
                vec![id],
                Some(DataContracts::from_iter([(id, Some(contract))])),
            )
            .await
            .expect("mock contract read");
        let sdk = Arc::new(sdk);
        ctx.sdk.store(sdk.clone());
        prove_protocol_version(&ctx, 14);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
        let result = ctx
            .run_contract_task(ContractTask::FetchContracts(vec![id]), &sdk, sender)
            .await
            .expect("contract loads through the SDK query");
        let BackendTaskSuccessResult::FetchedContracts(contracts) = result else {
            panic!("unexpected read result");
        };
        assert_eq!(contracts[0].as_ref().unwrap().owner_id(), owner_id);
        let stored = ctx.get_contract_by_id(&id).unwrap().expect("DB read");
        assert_eq!(stored.contract.owner_id(), owner_id);
        assert!(stored.contract.document_types().contains_key("note"));

        let label = id.to_string(Encoding::Base58);
        let mut harness = crate::test_support::harness_builder_with_app_fonts()
            .with_size(egui::vec2(1280.0, 800.0))
            .build_ui_state(
                |ui, screen: &mut DocumentQueryScreen| {
                    let _ = screen.ui(ui);
                },
                DocumentQueryScreen::new(&ctx),
            );
        harness.run_steps(4);
        assert!(harness.query_by_label(&label).is_some());
        harness.state_mut().refresh();
        harness.run_steps(4);
        harness.get_by_label(&label).click();
        harness.run_steps(4);
        harness.get_by_label("Contract JSON").click();
        harness.run_steps(4);
        assert!(harness.query_by_label_contains("\"note\"").is_some());
        ctx.wallet_backend().unwrap().shutdown().await;
    }
}
