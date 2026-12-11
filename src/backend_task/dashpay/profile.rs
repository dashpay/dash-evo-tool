use crate::backend_task::BackendTaskSuccessResult;
use crate::backend_task::dashpay::errors::DashPayError;
use crate::backend_task::error::TaskError;
use crate::context::AppContext;
use crate::model::dashpay::ProfileSnapshot;
use crate::model::qualified_identity::QualifiedIdentity;
use dash_sdk::Sdk;
use dash_sdk::dpp::document::DocumentV0Getters;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::platform_value::{Value, string_encoding::Encoding};
use dash_sdk::drive::query::{WhereClause, WhereOperator};
use dash_sdk::platform::{Document, DocumentQuery, FetchMany, Identifier};
use platform_wallet::{ProfilePaymentAddressKind, ProfileUpdate};
use std::sync::Arc;

pub async fn load_profile(
    app_context: &Arc<AppContext>,
    sdk: &Sdk,
    identity: QualifiedIdentity,
) -> Result<BackendTaskSuccessResult, TaskError> {
    let identity_id = identity.identity.id();
    let _operation = app_context.lock_identity_profile(identity_id).await;
    let name_revision = app_context.begin_identity_profile_load(identity_id);
    let dashpay_contract = app_context.dashpay_contract();

    // Query for profile document owned by this identity
    let mut profile_query = DocumentQuery::new(dashpay_contract, "profile").map_err(|e| {
        DashPayError::QueryCreation {
            query_target: "DashPay profile",
            source: Box::new(e.into()),
        }
    })?;

    profile_query = profile_query.with_where(WhereClause {
        field: "$ownerId".to_string(),
        operator: WhereOperator::Equal,
        value: identity_id.to_buffer().into(),
    });
    profile_query.limit = 1;

    let profile_docs = Document::fetch_many(sdk, profile_query).await?;

    if let Some((_, Some(doc))) = profile_docs.iter().next() {
        // Extract profile fields from the document
        let display_name = doc
            .get("displayName")
            .and_then(|v| v.as_text())
            .unwrap_or_default();
        // The "publicMessage" field in the DashPay contract is actually the bio
        let bio = doc
            .get("publicMessage")
            .and_then(|v| v.as_text())
            .unwrap_or_default();
        let avatar_url = doc
            .get("avatarUrl")
            .and_then(|v| v.as_text())
            .unwrap_or_default();

        let payment_address = |kind: ProfilePaymentAddressKind| {
            kind.property_names().iter().find_map(|property| {
                doc.get(property)
                    .and_then(|value| value.as_bytes_slice().ok())
                    .map(<[u8]>::to_vec)
            })
        };

        // A completed save invalidates older profile reads.
        if app_context.record_identity_profile_name(identity_id, name_revision, Some(display_name))
        {
            mirror_profile_to_backend(
                app_context,
                &identity_id,
                Some(BackendProfileFields {
                    display_name: non_empty(display_name),
                    bio: non_empty(bio),
                    avatar_url: non_empty(avatar_url),
                    avatar_hash: doc
                        .get("avatarHash")
                        .and_then(|value| value.as_bytes_slice().ok())
                        .and_then(|bytes| bytes.try_into().ok()),
                    avatar_fingerprint: doc
                        .get("avatarFingerprint")
                        .and_then(|value| value.as_bytes_slice().ok())
                        .and_then(|bytes| bytes.try_into().ok()),
                    core_payment_address: payment_address(ProfilePaymentAddressKind::Core),
                    platform_payment_address: payment_address(ProfilePaymentAddressKind::Platform),
                    shielded_address: payment_address(ProfilePaymentAddressKind::Shielded),
                }),
            )
            .await;
        }

        Ok(BackendTaskSuccessResult::DashPayProfile(ProfileSnapshot {
            network: app_context.network,
            owner: identity_id,
            revision: name_revision,
            profile: Some((
                display_name.to_string(),
                bio.to_string(),
                avatar_url.to_string(),
            )),
        }))
    } else {
        // No profile found — clear any stale upstream entry for this owner.
        if app_context.record_identity_profile_name(identity_id, name_revision, None) {
            mirror_profile_to_backend(app_context, &identity_id, None).await;
        }

        Ok(BackendTaskSuccessResult::DashPayProfile(ProfileSnapshot {
            network: app_context.network,
            owner: identity_id,
            revision: name_revision,
            profile: None,
        }))
    }
}

/// Profile fields suitable for [`DashPayProfile`] construction. Used by the
/// thin mirror that pushes profile state down to upstream `WalletBackend`.
struct BackendProfileFields {
    display_name: Option<String>,
    bio: Option<String>,
    avatar_url: Option<String>,
    avatar_hash: Option<[u8; 32]>,
    avatar_fingerprint: Option<[u8; 8]>,
    core_payment_address: Option<Vec<u8>>,
    platform_payment_address: Option<Vec<u8>>,
    shielded_address: Option<Vec<u8>>,
}

fn non_empty(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// The cache record of a fetched profile, normalized by upstream as its own
/// profile reader does: it decides which avatar URL and payment-address bytes
/// are kept. The raw form values in [`ProfileSnapshot`] are not affected.
fn cached_profile(
    f: BackendProfileFields,
) -> Option<platform_wallet::wallet::identity::types::dashpay::profile::DashPayProfile> {
    let profile = platform_wallet::normalize_persisted_profile(
        platform_wallet::wallet::identity::types::dashpay::profile::DashPayProfile {
            display_name: f.display_name,
            public_message: f.bio.clone(),
            bio: f.bio,
            avatar_url: f.avatar_url,
            avatar_hash: f.avatar_hash,
            avatar_fingerprint: f.avatar_fingerprint,
            core_payment_address: f.core_payment_address,
            platform_payment_address: f.platform_payment_address,
            shielded_address: f.shielded_address,
        },
    );
    (profile != Default::default()).then_some(profile)
}

/// Cache a fetched profile; a mirror failure leaves the next refresh to retry.
async fn mirror_profile_to_backend(
    app_context: &Arc<AppContext>,
    owner: &Identifier,
    fields: Option<BackendProfileFields>,
) {
    use dash_sdk::dpp::platform_value::string_encoding::Encoding;

    let Ok(backend) = app_context.wallet_backend() else {
        // Pre-init / headless: nothing to mirror. View paths fall back to
        // the upstream-empty default until the backend is wired.
        return;
    };

    let profile = fields.and_then(cached_profile);
    let has_profile = profile.is_some();

    if let Err(e) = backend.dashpay_set_profile(owner, profile).await {
        tracing::debug!(
            owner = %owner.to_string(Encoding::Base58),
            error = ?e,
            "DashPay profile mirror to WalletBackend failed; view will re-fetch on next refresh"
        );
        return;
    }

    let now_ms = chrono::Utc::now().timestamp_millis().max(0);
    if has_profile && let Err(e) = backend.dashpay_initialize_profile_timestamps(owner, now_ms) {
        tracing::debug!(
            owner = %owner.to_string(Encoding::Base58),
            error = ?e,
            "Fetched profile timestamps could not be initialized; refresh the profile to retry"
        );
    }
}

pub async fn update_profile(
    app_context: &Arc<AppContext>,
    sdk: &Sdk,
    identity: QualifiedIdentity,
    display_name: Option<String>,
    bio: Option<String>,
    avatar_url: Option<String>,
) -> Result<BackendTaskSuccessResult, TaskError> {
    let identity_id = identity.identity.id();
    let _operation = app_context.lock_identity_profile(identity_id).await;
    let mut input = profile_update_input(display_name, bio, avatar_url)?;
    if let Some(url) = &input.avatar_url {
        input.avatar_bytes = Some(
            super::avatar_processing::fetch_image_bytes(url)
                .await
                .map_err(DashPayError::from)?,
        );
    }
    let backend = app_context.wallet_backend()?;
    if let (Some(url), Some(bytes)) = (&input.avatar_url, &input.avatar_bytes)
        && let Err(error) = backend.avatar_cache().put(url, bytes.clone())
    {
        tracing::debug!(
            ?error,
            "Failed to cache the avatar fetched for a profile update"
        );
    }
    let mut query = DocumentQuery::new(app_context.dashpay_contract(), "profile").map_err(|e| {
        DashPayError::QueryCreation {
            query_target: "DashPay profile",
            source: Box::new(e.into()),
        }
    })?;
    query = query.with_where(WhereClause {
        field: "$ownerId".to_string(),
        operator: WhereOperator::Equal,
        value: identity_id.to_buffer().into(),
    });
    query.limit = 1;
    let profiles = Document::fetch_many(sdk, query).await?;
    let existing = profiles.values().flatten().next();
    ensure_profile_fields_preserved(existing, &input)?;

    let fields = (
        input.display_name.clone().unwrap_or_default(),
        input.public_message.clone().unwrap_or_default(),
        input.avatar_url.clone().unwrap_or_default(),
    );
    backend
        .dashpay_write_profile(&identity, input, existing.is_none())
        .await?;
    let revision = app_context.save_identity_profile_name(identity_id, Some(&fields.0));
    Ok(BackendTaskSuccessResult::DashPayProfileUpdated(
        ProfileSnapshot {
            network: app_context.network,
            owner: identity_id,
            revision,
            profile: Some(fields),
        },
    ))
}

fn profile_update_input(
    display_name: Option<String>,
    bio: Option<String>,
    avatar_url: Option<String>,
) -> Result<ProfileUpdate, TaskError> {
    let display_name = display_name.unwrap_or_default();
    let bio = bio.unwrap_or_default();
    let avatar_url = avatar_url.unwrap_or_default();
    let errors = crate::model::dashpay::validate_profile_fields(
        display_name.trim(),
        bio.trim(),
        avatar_url.trim(),
    );
    if !errors.is_empty() {
        return Err(DashPayError::ProfileValidationFailed { errors }.into());
    }
    Ok(ProfileUpdate {
        display_name: non_empty(display_name.trim()),
        public_message: non_empty(bio.trim()),
        avatar_url: non_empty(avatar_url.trim()),
        avatar_bytes: None,
        ..ProfileUpdate::default()
    })
}

fn ensure_profile_fields_preserved(
    existing: Option<&Document>,
    input: &ProfileUpdate,
) -> Result<(), TaskError> {
    let Some(existing) = existing else {
        return Ok(());
    };
    // Upstream treats None as unchanged, so it cannot fulfill a request to clear a field.
    for (field, replacement) in [
        ("displayName", &input.display_name),
        ("publicMessage", &input.public_message),
        ("avatarUrl", &input.avatar_url),
    ] {
        if replacement.is_none()
            && existing
                .get(field)
                .and_then(Value::as_text)
                .is_some_and(|value| !value.is_empty())
        {
            return Err(DashPayError::ProfileFieldRemovalUnsupported.into());
        }
    }
    Ok(())
}

pub async fn load_payment_history(
    app_context: &Arc<AppContext>,
    _sdk: &Sdk,
    identity: QualifiedIdentity,
    contact_id: Option<Identifier>,
) -> Result<BackendTaskSuccessResult, TaskError> {
    // Load payment history from local database
    let history = super::payments::load_payment_history(
        app_context,
        &identity.identity.id(),
        contact_id.as_ref(),
    )
    .await?;

    // Format the results
    if history.is_empty() {
        let filter_msg = if let Some(cid) = contact_id {
            format!(" with contact {}", cid.to_string(Encoding::Base58))
        } else {
            String::new()
        };

        Ok(BackendTaskSuccessResult::Message(format!(
            "No payment history found for {}{}",
            identity.identity.id().to_string(Encoding::Base58),
            filter_msg
        )))
    } else {
        // In production, this would return a structured result
        Ok(BackendTaskSuccessResult::Message(format!(
            "Found {} payment records",
            history.len()
        )))
    }
}

/// Fetch a contact's public profile from the Platform
pub async fn fetch_contact_profile(
    app_context: &Arc<AppContext>,
    sdk: &Sdk,
    _identity: QualifiedIdentity, // May be needed for future privacy features
    contact_id: Identifier,
) -> Result<BackendTaskSuccessResult, TaskError> {
    let dashpay_contract = app_context.dashpay_contract();

    // Query for the contact's profile document
    let mut query = DocumentQuery::new(dashpay_contract, "profile").map_err(|e| {
        DashPayError::QueryCreation {
            query_target: "DashPay profile",
            source: Box::new(e.into()),
        }
    })?;

    query = query.with_where(WhereClause {
        field: "$ownerId".to_string(),
        operator: WhereOperator::Equal,
        value: Value::Identifier(contact_id.to_buffer()),
    });
    query.limit = 1;

    let results = Document::fetch_many(sdk, query).await?;
    let profile_doc = results.into_iter().next().and_then(|(_, doc)| doc);
    Ok(BackendTaskSuccessResult::DashPayContactProfile(profile_doc))
}

/// Most names a profile search lists for one prefix.
const PROFILE_SEARCH_LIMIT: u32 = 20;

/// Search for users on the Platform by DPNS username (per DIP-12/DIP-15)
///
/// Per the DIPs, search should:
/// 1. Query DPNS for username prefix matches
/// 2. Get the identity IDs from those results
/// 3. Fetch profiles for display info (avatar, displayName)
/// 4. Return the DPNS username prominently (it's the verified identifier)
pub async fn search_profiles(
    app_context: &Arc<AppContext>,
    sdk: &Sdk,
    search_query: String,
) -> Result<BackendTaskSuccessResult, TaskError> {
    let dashpay_contract = app_context.dashpay_contract();
    let mut results: Vec<(Identifier, Option<Document>, String)> = Vec::new();

    let query_trimmed = search_query.trim();
    if query_trimmed.is_empty() {
        return Ok(BackendTaskSuccessResult::DashPayProfileSearchResults(
            results,
        ));
    }

    // Each name is listed under the identity its own record points at, which
    // after a transfer is not the document's owner.
    let prefix = crate::model::dpns::strip_dash_suffix(query_trimmed);
    let identity_usernames: Vec<(Identifier, String)> = sdk
        .search_dpns_names(prefix, Some(PROFILE_SEARCH_LIMIT))
        .await?
        .into_iter()
        .filter_map(|name| Some((name.records_identity_id?, name.full_name)))
        .collect();

    // Fetch profiles for each identity
    for (identity_id, username) in identity_usernames {
        // Query for profile document owned by this identity
        let mut profile_query =
            DocumentQuery::new(dashpay_contract.clone(), "profile").map_err(|e| {
                DashPayError::QueryCreation {
                    query_target: "DashPay profile",
                    source: Box::new(e.into()),
                }
            })?;

        profile_query = profile_query.with_where(WhereClause {
            field: "$ownerId".to_string(),
            operator: WhereOperator::Equal,
            value: Value::Identifier(identity_id.to_buffer()),
        });
        profile_query.limit = 1;

        let profile_results = Document::fetch_many(sdk, profile_query).await;

        // Get the profile document if it exists (profile is optional)
        let profile_doc = match profile_results {
            Ok(docs) => docs.into_iter().next().and_then(|(_, doc)| doc),
            Err(_) => None, // Profile fetch failed, but user exists
        };

        results.push((identity_id, profile_doc, username));
    }

    Ok(BackendTaskSuccessResult::DashPayProfileSearchResults(
        results,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_mirror_clears_normalized_empty_profile() {
        let mut fields = fetched_fields("http://example.com/a.png");
        fields.display_name = None;
        fields.bio = None;
        fields.avatar_hash = None;
        fields.avatar_fingerprint = None;
        fields.core_payment_address = None;
        fields.platform_payment_address = None;
        fields.shielded_address = None;
        assert!(cached_profile(fields).is_none());
    }

    /// A name found by prefix is listed under the identity its record points
    /// at, which after a transfer is not the document's owner.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn search_lists_the_identity_each_matching_name_points_at() {
        use dash_sdk::drive::query::OrderClause;
        use dash_sdk::query_types::Documents;

        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let previous_owner = Identifier::from([1; 32]);
        let holder = Identifier::from([2; 32]);
        let name = crate::context::test_support::dpns_name_document(
            previous_owner,
            "Alice",
            Value::Identifier(holder.to_buffer()),
        );
        let mut prefix_query = DocumentQuery::new(ctx.dpns_contract(), "domain")
            .expect("domain query")
            .with_where(WhereClause {
                field: "normalizedParentDomainName".to_string(),
                operator: WhereOperator::Equal,
                value: Value::Text("dash".to_string()),
            })
            .with_where(WhereClause {
                field: "normalizedLabel".to_string(),
                operator: WhereOperator::StartsWith,
                value: Value::Text("a11".to_string()),
            })
            .with_order_by(OrderClause {
                field: "normalizedLabel".to_string(),
                ascending: true,
            });
        prefix_query.limit = 20;
        let mut sdk = crate::context::test_support::mock_sdk_for(&ctx);
        sdk.mock()
            .expect_fetch_many::<Identifier, Document, _, Documents>(
                prefix_query,
                Some(Documents::from_iter([(name.id(), Some(name))])),
            )
            .await
            .expect("prefix search expectation");

        // The profile lookup has no expectation: a missing profile still lists the user.
        let found = search_profiles(&ctx, &sdk, " Ali ".to_string())
            .await
            .expect("search succeeds");

        let BackendTaskSuccessResult::DashPayProfileSearchResults(found) = found else {
            panic!("expected search results, got {found:?}");
        };
        assert_eq!(found, vec![(holder, None, "Alice.dash".to_string())]);
    }

    fn empty_identity() -> QualifiedIdentity {
        QualifiedIdentity {
            identity: dash_sdk::platform::Identity::default_versioned(
                dash_sdk::dpp::version::LATEST_PLATFORM_VERSION,
            )
            .expect("identity"),
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: crate::model::qualified_identity::IdentityType::User,
            alias: None,
            private_keys: Default::default(),
            dpns_names: Vec::new(),
            associated_wallets: Default::default(),
            secret_access: None,
            wallet_index: None,
            top_ups: Default::default(),
            status: Default::default(),
            network: dash_sdk::dpp::dashcore::Network::Testnet,
        }
    }

    #[tokio::test]
    async fn profile_write_rejects_unfetchable_avatar_before_network_or_signing() {
        let dir = tempfile::tempdir().expect("temporary app data");
        let context = crate::context::test_support::test_app_context(dir.path());
        let sdk = context.sdk.load_full();
        let error = update_profile(
            &context,
            &sdk,
            empty_identity(),
            Some("Alice".into()),
            None,
            Some("http://example.com/avatar.png".into()),
        )
        .await
        .expect_err("an unfetchable avatar must stop profile submission");
        assert!(
            matches!(
                error,
                TaskError::DashPay(DashPayError::ProfileAvatarFailed(
                    super::super::avatar_processing::AvatarProcessingError::HttpsRequired
                ))
            ),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn profile_write_validates_fields_before_network_or_signing() {
        let dir = tempfile::tempdir().expect("temporary app data");
        let context = crate::context::test_support::test_app_context(dir.path());
        let sdk = context.sdk.load_full();
        let error = update_profile(
            &context,
            &sdk,
            empty_identity(),
            Some("x".repeat(256)),
            None,
            None,
        )
        .await
        .expect_err("invalid input must not reach the network or signer");
        assert!(
            matches!(
                error,
                TaskError::DashPay(DashPayError::ProfileValidationFailed { .. })
            ),
            "unexpected error: {error:?}"
        );
    }

    fn fetched_fields(avatar_url: &str) -> BackendProfileFields {
        let shielded = platform_wallet::wallet::shielded::OrchardKeySet::from_seed(
            &crate::test_support::keys::seed(),
            dash_sdk::dpp::dashcore::Network::Testnet,
            0,
        )
        .expect("ZIP-32 derivation from a valid test seed")
        .address_at(0)
        .to_raw_address_bytes();
        let mut core = vec![0x00];
        core.extend_from_slice(&crate::test_support::keys::secret_bytes()[..20]);
        let mut platform = vec![0x01];
        platform.extend_from_slice(&crate::test_support::keys::secret_bytes()[..20]);
        BackendProfileFields {
            display_name: Some("Alice".into()),
            bio: Some("About me".into()),
            avatar_url: non_empty(avatar_url),
            avatar_hash: Some([7; 32]),
            avatar_fingerprint: Some([3; 8]),
            core_payment_address: Some(core),
            platform_payment_address: Some(platform),
            shielded_address: Some(shielded.to_vec()),
        }
    }

    /// The mirror caches every valid payment address of a fetched profile.
    #[test]
    fn profile_mirror_keeps_valid_payment_addresses() {
        let fields = fetched_fields("https://example.com/a.png");
        let (core, platform, shielded) = (
            fields.core_payment_address.clone(),
            fields.platform_payment_address.clone(),
            fields.shielded_address.clone(),
        );
        let cached = cached_profile(fields).expect("nonempty profile");
        assert_eq!(cached.core_payment_address, core);
        assert_eq!(cached.platform_payment_address, platform);
        assert_eq!(cached.shielded_address, shielded);
        assert_eq!(cached.display_name.as_deref(), Some("Alice"));
        assert_eq!(cached.bio.as_deref(), Some("About me"));
        assert_eq!(cached.public_message.as_deref(), Some("About me"));
        assert_eq!(
            cached.avatar_url.as_deref(),
            Some("https://example.com/a.png")
        );
    }

    /// A malformed payment address is dropped; its valid siblings are kept.
    #[test]
    fn profile_mirror_drops_only_the_malformed_address() {
        for malformed in 0..3 {
            let mut fields = fetched_fields("https://example.com/a.png");
            let expected = (
                fields.core_payment_address.clone(),
                fields.platform_payment_address.clone(),
                fields.shielded_address.clone(),
            );
            match malformed {
                0 => fields.core_payment_address = Some(vec![0x02; 21]),
                1 => fields.platform_payment_address = Some(vec![0x00; 20]),
                _ => fields.shielded_address = Some(vec![0xFF; 43]),
            }
            let cached = cached_profile(fields).expect("nonempty profile");
            let keep =
                |index, value: Option<Vec<u8>>| (malformed != index).then_some(value).flatten();
            assert_eq!(
                cached.core_payment_address,
                keep(0, expected.0),
                "case {malformed}"
            );
            assert_eq!(
                cached.platform_payment_address,
                keep(1, expected.1),
                "case {malformed}"
            );
            assert_eq!(
                cached.shielded_address,
                keep(2, expected.2),
                "case {malformed}"
            );
        }
    }

    /// The mirror caches an avatar URL exactly as upstream's own profile reader
    /// would: a non-HTTPS URL is dropped.
    #[test]
    fn profile_mirror_normalizes_the_avatar_url_like_upstream() {
        for url in ["http://example.com/a.png", "https://example.com/a.png"] {
            let cached = cached_profile(fetched_fields(url)).expect("nonempty profile");
            let upstream = platform_wallet::normalize_persisted_profile(
                platform_wallet::wallet::identity::types::dashpay::profile::DashPayProfile {
                    avatar_url: Some(url.into()),
                    ..Default::default()
                },
            );
            assert_eq!(cached.avatar_url, upstream.avatar_url, "{url}");
        }
        assert!(
            cached_profile(fetched_fields("http://example.com/a.png"))
                .expect("nonempty profile")
                .avatar_url
                .is_none()
        );
    }

    #[test]
    fn profile_input_omits_blank_fields_and_maps_bio_to_public_message() {
        let input = profile_update_input(
            Some("  Alice  ".into()),
            Some(" About me ".into()),
            Some(" \n ".into()),
        )
        .expect("valid input");
        assert_eq!(input.display_name.as_deref(), Some("Alice"));
        assert_eq!(input.public_message.as_deref(), Some("About me"));
        assert!(input.avatar_url.is_none());
        assert!(input.avatar_bytes.is_none());
        let blank = profile_update_input(Some(" ".into()), None, None).expect("empty profile");
        assert!(blank.display_name.is_none());
        assert!(blank.public_message.is_none());
        assert!(ensure_profile_fields_preserved(None, &blank).is_ok());
    }

    #[test]
    fn profile_removal_is_rejected_instead_of_silently_retaining_fields() {
        for field in ["displayName", "publicMessage", "avatarUrl"] {
            let existing = Document::V0(dash_sdk::dpp::document::DocumentV0 {
                moderated_at: None,
                moderated_by: None,
                properties: [(field.to_string(), Value::Text("existing value".into()))].into(),
                ..Default::default()
            });
            let input = profile_update_input(None, None, None).expect("blank input");
            assert!(
                matches!(
                    ensure_profile_fields_preserved(Some(&existing), &input),
                    Err(TaskError::DashPay(
                        DashPayError::ProfileFieldRemovalUnsupported
                    ))
                ),
                "clearing {field} must not report a successful save"
            );
        }
    }

    #[test]
    fn profile_replacement_is_allowed_with_unchanged_optional_fields() {
        let existing = Document::V0(dash_sdk::dpp::document::DocumentV0 {
            moderated_at: None,
            moderated_by: None,
            properties: [("displayName".to_string(), Value::Text("Alice".into()))].into(),
            ..Default::default()
        });
        let input = profile_update_input(Some("Bob".into()), None, None).expect("replacement");
        assert!(ensure_profile_fields_preserved(Some(&existing), &input).is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn profile_write_without_managing_wallet_is_an_error() {
        let dir = tempfile::tempdir().expect("temporary app data");
        let context = crate::context::test_support::test_app_context(dir.path());
        let (sender, _receiver) = tokio::sync::mpsc::channel(32);
        context
            .ensure_wallet_backend(crate::utils::egui_mpsc::SenderAsync::new(
                sender,
                context.egui_ctx().clone(),
            ))
            .await
            .expect("offline wallet backend");
        let backend = context.wallet_backend().expect("backend");
        for create in [true, false] {
            let error = backend
                .dashpay_write_profile(
                    &empty_identity(),
                    profile_update_input(Some("Alice".into()), None, None).expect("input"),
                    create,
                )
                .await
                .expect_err("a write cannot silently skip an unowned identity");
            assert!(matches!(
                error,
                TaskError::DashPay(DashPayError::ProfileWalletRequired)
            ));
        }
    }
}
