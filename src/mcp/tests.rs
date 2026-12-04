//! Unit tests for MCP layer validation.

use crate::mcp::error::McpToolError;
use crate::mcp::resolve;

#[test]
fn tool_input_schemas_reject_unknown_fields() {
    for tool in crate::mcp::server::DashMcpService::tool_router().list_all() {
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&serde_json::Value::Bool(false)),
            "{} must advertise a closed argument object",
            tool.name,
        );
    }
}

#[cfg(feature = "cli")]
#[tokio::test]
async fn tool_input_dispatch_rejects_malformed_arguments_and_accepts_valid_ones() {
    use crate::mcp::server::DashMcpService;
    use rmcp::model::{CallToolRequestParams, ErrorCode};
    use rmcp::{ServiceError, ServiceExt};
    use serde_json::json;

    let (client_io, server_io) = tokio::io::duplex(8192);
    let server = DashMcpService::new_lazy();
    let (client, server) = tokio::join!(().serve(client_io), server.serve(server_io));
    let client = client.unwrap();
    let _server = server.unwrap();
    let describe = |arguments| {
        CallToolRequestParams::new("tool_describe")
            .with_arguments(serde_json::from_value(arguments).unwrap())
    };

    let valid = client
        .call_tool(describe(json!({"name": "network_info"})))
        .await
        .unwrap();
    assert_eq!(
        valid.structured_content.unwrap()["tool"]["name"],
        "network_info"
    );

    let missing = client
        .call_tool(describe(json!({"name": "absent_tool"})))
        .await
        .unwrap_err();
    assert!(matches!(missing, ServiceError::McpError(error)
        if error.code == ErrorCode::INVALID_PARAMS && error.message.contains("absent_tool")));

    for arguments in [
        json!({"name": "network_info", "unexpected": "87413269"}),
        json!({"name": 87413269}),
    ] {
        let rejected = client.call_tool(describe(arguments)).await.unwrap();
        assert_eq!(rejected.is_error, Some(true));
        assert!(
            !serde_json::to_string(&rejected)
                .unwrap()
                .contains("87413269")
        );
    }
}

#[cfg(feature = "cli")]
struct DataDirOverride {
    prior: Option<std::ffi::OsString>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(feature = "cli")]
impl DataDirOverride {
    fn new(path: &std::path::Path) -> Self {
        let lock = crate::test_support::DASH_EVO_DATA_DIR_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let prior = std::env::var_os("DASH_EVO_DATA_DIR");
        // Safety: the data-directory mutex serializes this override.
        unsafe { std::env::set_var("DASH_EVO_DATA_DIR", path) };
        Self { prior, _lock: lock }
    }
}

#[cfg(feature = "cli")]
impl Drop for DataDirOverride {
    fn drop(&mut self) {
        // Safety: `_lock` is held until after the original value is restored.
        unsafe {
            match &self.prior {
                Some(value) => std::env::set_var("DASH_EVO_DATA_DIR", value),
                None => std::env::remove_var("DASH_EVO_DATA_DIR"),
            }
        }
    }
}

#[cfg(feature = "cli")]
#[tokio::test]
async fn standalone_storage_status_does_not_initialize_a_profile() {
    use crate::mcp::server::DashMcpService;
    use crate::mcp::tools::{NetworkParams, meta::AppStorageStatus};
    use rmcp::handler::server::router::tool::AsyncTool;

    let dir = tempfile::tempdir().expect("tempdir");
    let _override = DataDirOverride::new(dir.path());
    let service = DashMcpService::new_lazy();
    let output = AppStorageStatus::invoke(&service, NetworkParams::default())
        .await
        .expect("inspect an empty profile");
    let json = serde_json::to_value(output).expect("serialize status");
    assert!(json["data_db_version"].is_null());
    assert!(json["wallet_storage_lineage"].is_null());
    assert_eq!(
        std::fs::read_dir(dir.path())
            .expect("read directory")
            .count(),
        0
    );
}

/// The error of a first, lazily initializing tool call. In the test process
/// this prepares a data folder with `setup`, reruns `test` in a child process
/// pointed at the folder `setup` returns, and returns `None`.
#[cfg(feature = "cli")]
async fn lazy_startup_error(
    test: &str,
    setup: impl FnOnce(&std::path::Path) -> std::path::PathBuf,
) -> Option<McpToolError> {
    use crate::mcp::server::DashMcpService;
    use crate::mcp::tools::{EmptyParams, network::NetworkTool};
    use crate::test_support::{is_test_child, run_test_in_child};
    use rmcp::handler::server::router::tool::AsyncTool;

    if !is_test_child() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = setup(dir.path());
        run_test_in_child(test, &[("DASH_EVO_DATA_DIR", &data_dir)]);
        return None;
    }
    let result = NetworkTool::invoke(&DashMcpService::new_lazy(), EmptyParams {}).await;
    Some(result.err().expect("startup fails"))
}

#[cfg(feature = "cli")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_tool_call_reports_the_startup_cause() {
    use crate::config::{ConfigError, EnvFileError};

    let Some(error) = lazy_startup_error(
        "mcp::tests::standalone_tool_call_reports_the_startup_cause",
        |dir| {
            // A malformed first line stops dotenvy before it sets any variable.
            std::fs::write(dir.join(".env"), "MAINNET_core_host=\"unterminated\n")
                .expect("write .env");
            dir.to_path_buf()
        },
    )
    .await
    else {
        return;
    };

    let cause = ConfigError::InvalidEnvFile {
        source: EnvFileError::Other,
    }
    .to_string();
    assert!(error.to_string().contains(&cause), "got: {error}");
}

/// A file in place of a folder above the data folder is not reported as a
/// file at the data folder's own path.
#[cfg(feature = "cli")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_tool_call_reports_an_obstructed_data_folder() {
    use crate::backend_task::error::TaskError;

    let Some(error) = lazy_startup_error(
        "mcp::tests::standalone_tool_call_reports_an_obstructed_data_folder",
        |dir| {
            std::fs::write(dir.join("file"), "").expect("write file");
            dir.join("file").join("data")
        },
    )
    .await
    else {
        return;
    };

    assert!(
        matches!(
            error,
            McpToolError::StartupFailed(TaskError::DataFolderSetupFailed { .. })
        ),
        "{error:?}"
    );
}

/// The saved network's invalid setting is named, not reported as missing.
#[cfg(feature = "cli")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_tool_call_reports_invalid_network_settings() {
    use crate::context::NetworkContextError;
    use dash_sdk::dpp::dashcore::Network;

    let Some(error) = lazy_startup_error(
        "mcp::tests::standalone_tool_call_reports_invalid_network_settings",
        |dir| {
            std::fs::write(
                dir.join(".env"),
                "MAINNET_core_rpc_port=invalid\nTESTNET_core_host=127.0.0.1\n",
            )
            .expect("write .env");
            dir.to_path_buf()
        },
    )
    .await
    else {
        return;
    };

    let cause = NetworkContextError::InvalidSettings {
        network: Network::Mainnet,
        source: crate::config::NetworkSettingError::Unreadable,
    }
    .to_string();
    assert!(error.to_string().contains(&cause), "got: {error}");
}

/// The startup error for a rejected setting carries the setting and what is
/// wrong with it in its error data, never the value, which may be a
/// credential.
#[cfg(feature = "cli")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_invalid_settings_name_the_setting_but_not_its_value() {
    let Some(error) = lazy_startup_error(
        "mcp::tests::standalone_invalid_settings_name_the_setting_but_not_its_value",
        |dir| {
            let marker = format!("marker{:016x}", rand::random::<u64>());
            std::fs::write(
                dir.join(".env"),
                format!("MAINNET_core_rpc_port={marker}\nTESTNET_core_host=127.0.0.1\n"),
            )
            .expect("write .env");
            dir.to_path_buf()
        },
    )
    .await
    else {
        return;
    };
    let data_dir = std::env::var_os("DASH_EVO_DATA_DIR").expect("data dir");
    let settings =
        std::fs::read_to_string(std::path::Path::new(&data_dir).join(".env")).expect("read .env");
    let marker = settings
        .lines()
        .find_map(|line| line.strip_prefix("MAINNET_core_rpc_port="))
        .expect("marker");
    let error = rmcp::ErrorData::from(error);
    let data = error.data.as_ref().expect("error data").to_string();
    assert!(data.contains("core_rpc_port"), "{data}");
    assert!(!data.contains(marker), "{data}");
    assert!(!error.message.contains(marker), "{}", error.message);
}

/// When the network to start on has no settings, the report also names the
/// networks whose settings were rejected, which may be what needs fixing.
#[cfg(feature = "cli")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_missing_network_names_rejected_networks() {
    let Some(error) = lazy_startup_error(
        "mcp::tests::standalone_missing_network_names_rejected_networks",
        |dir| {
            std::fs::write(dir.join(".env"), "TESTNET_core_rpc_port=invalid\n")
                .expect("write .env");
            dir.to_path_buf()
        },
    )
    .await
    else {
        return;
    };
    assert!(
        error
            .to_string()
            .contains("Networks with invalid settings: testnet"),
        "{error}"
    );
}

#[cfg(feature = "cli")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_reports_invalid_settings_without_any_valid_network() {
    let Some(error) = lazy_startup_error(
        "mcp::tests::standalone_reports_invalid_settings_without_any_valid_network",
        |dir| {
            std::fs::write(dir.join(".env"), "MAINNET_core_rpc_port=invalid\n")
                .expect("write .env");
            dir.to_path_buf()
        },
    )
    .await
    else {
        return;
    };
    assert!(
        error
            .to_string()
            .contains("A setting saved for mainnet has a value that is not valid"),
        "{error}"
    );
}

#[cfg(feature = "cli")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_protected_vault_keeps_desktop_unlock_advice() {
    let Some(error) = lazy_startup_error(
        "mcp::tests::standalone_protected_vault_keeps_desktop_unlock_advice",
        |dir| {
            crate::context::AppContext::open_secret_store_with_passphrase(
                dir,
                platform_wallet_storage::secrets::SecretString::new(hex::encode(
                    crate::test_support::keys::secret_bytes(),
                )),
            )
            .expect("create protected vault");
            dir.to_path_buf()
        },
    )
    .await
    else {
        return;
    };
    assert!(
        error.to_string().contains("enter the passphrase to unlock"),
        "{error}"
    );
    assert!(!error.to_string().contains("other copy"), "{error}");
}

#[cfg(all(feature = "cli", unix))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_denied_vault_gets_permission_advice() {
    if !crate::test_support::file_modes_deny_access() {
        eprintln!("skipped: file modes do not deny this process access");
        return;
    }
    let Some(error) = lazy_startup_error(
        "mcp::tests::standalone_denied_vault_gets_permission_advice",
        |dir| {
            use std::os::unix::fs::PermissionsExt;
            drop(crate::context::AppContext::open_secret_store(dir).expect("create vault"));
            std::fs::set_permissions(
                crate::context::AppContext::secret_store_path(dir),
                std::fs::Permissions::from_mode(0o000),
            )
            .expect("deny vault read");
            dir.to_path_buf()
        },
    )
    .await
    else {
        return;
    };
    assert!(
        error.to_string().contains("permission to change"),
        "{error}"
    );
    assert!(!error.to_string().contains("other copy"), "{error}");
}

#[cfg(feature = "cli")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_startup_log_omits_the_env_file_text() {
    let marker = crate::test_support::keys::wif(dash_sdk::dpp::dashcore::Network::Testnet);
    let dir = tempfile::tempdir().expect("tempdir");
    // A malformed first line stops dotenvy before it sets any variable.
    std::fs::write(
        dir.path().join(".env"),
        format!("MAINNET_core_host=\"unterminated\nMAINNET_wallet_private_key={marker}\n"),
    )
    .expect("write .env");
    let _override = DataDirOverride::new(dir.path());
    let log = crate::test_support::CapturedLog::start();
    let _ = crate::mcp::server::init_app_context().await;

    let text = log.text();
    assert!(text.contains("Failed to load .env file"), "{text}");
    assert!(!text.contains(&marker), "the log carries .env text");
}

#[cfg(feature = "mcp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identity_list_reports_only_the_persisted_wallet_binding() {
    use crate::mcp::server::DashMcpService;
    use crate::mcp::tools::{NetworkParams, identity::ListIdentitiesTool};
    use crate::model::qualified_identity::{IdentityStatus, IdentityType, QualifiedIdentity};
    use dash_sdk::dpp::{dashcore::Network, identity::Identity, prelude::Identifier};
    use rmcp::handler::server::router::tool::AsyncTool;
    use std::sync::Arc;
    let seed_92 = crate::test_support::keys::seed();
    let seed_93 = crate::test_support::keys::seed();

    let dir = tempfile::tempdir().unwrap();
    let ctx = legacy_wallet_context(dir.path());
    let mut hashes = Vec::new();
    for (seed, alias) in [(seed_92, "Owner"), (seed_93, "Unrelated")] {
        let hash = crate::model::wallet::ClosedKeyItem::compute_seed_hash(&seed);
        let xpub = crate::database::test_helpers::legacy_master_epk_bytes(&seed, Network::Testnet);
        crate::database::test_helpers::seed_legacy_unprotected_hd_wallet_row(
            &ctx.db,
            &hash,
            &seed,
            &xpub,
            alias,
            Network::Testnet,
        )
        .unwrap();
        hashes.push(hash);
    }
    resolve::ensure_wallets_hydrated(&ctx).await.unwrap();
    for (byte, link) in [(1, Some((hashes[0], 7))), (2, None), (3, None)] {
        let identity = QualifiedIdentity {
            identity: Identity::create_basic_identity(
                Identifier::new([byte; 32]),
                dash_sdk::dpp::version::PlatformVersion::latest(),
            )
            .unwrap(),
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: if byte == 3 {
                IdentityType::Masternode
            } else {
                IdentityType::User
            },
            alias: Some(
                if byte == 3 {
                    "Administrative node name"
                } else {
                    "Legacy private name"
                }
                .into(),
            ),
            private_keys: Default::default(),
            dpns_names: Vec::new(),
            associated_wallets: Default::default(),
            secret_access: None,
            wallet_index: None,
            top_ups: Default::default(),
            status: IdentityStatus::Active,
            network: Network::Testnet,
        };
        ctx.insert_local_qualified_identity(&identity, &link)
            .unwrap();
    }
    ctx.save_identity_profile_name(Identifier::from([1; 32]), Some("Profile name"));
    let loaded = ctx.load_local_qualified_identities().unwrap();
    assert!(loaded.iter().all(|qi| qi.associated_wallets.len() == 2));
    let service = DashMcpService::new_shared(Arc::new(arc_swap::ArcSwap::new(Arc::clone(&ctx))));
    let output = ListIdentitiesTool::invoke(&service, NetworkParams::default())
        .await
        .unwrap();
    let json = serde_json::to_value(output).unwrap();
    assert_eq!(json["identities"][0]["display_name"], "Profile name");
    assert!(
        json["identities"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|identity| identity["identity_type"] == "User")
            .all(|identity| identity.get("alias").is_none())
    );
    assert_eq!(json["identities"][2]["alias"], "Administrative node name");
    ctx.wallet_backend().unwrap().shutdown().await;
    assert_eq!(
        json["identities"][0]["wallet_seed_hashes"],
        serde_json::json!([hex::encode(hashes[0])])
    );
    assert_eq!(json["identities"][0]["wallet_index"], 7);
    assert_eq!(
        json["identities"][1]["wallet_seed_hashes"],
        serde_json::json!([])
    );
    assert!(json["identities"][1]["wallet_index"].is_null());
}

pub(super) fn legacy_wallet_context(
    data_dir: &std::path::Path,
) -> std::sync::Arc<crate::context::AppContext> {
    use crate::context::AppContext;
    use dash_sdk::dpp::dashcore::Network;

    crate::app_dir::ensure_env_file(data_dir).expect("write .env");
    let db = std::sync::Arc::new(
        crate::database::test_helpers::create_database_at_path(&data_dir.join("data.db"))
            .expect("create legacy database"),
    );
    let app_kv = AppContext::open_app_kv(data_dir).expect("open app k/v");
    let secret_store = AppContext::open_secret_store(data_dir).expect("open secret store");
    AppContext::new(
        data_dir.to_path_buf(),
        Network::Testnet,
        db,
        Default::default(),
        Default::default(),
        egui::Context::default(),
        app_kv,
        secret_store,
        crate::model::user_role::UserRoleCell::default(),
    )
    .expect("create app context")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_wallets_hydrated_finishes_pending_legacy_migration() {
    use crate::context::migration_status::MigrationState;
    use dash_sdk::dpp::dashcore::Network;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let ctx = legacy_wallet_context(temp_dir.path());
    let seed = crate::test_support::keys::seed();
    let seed_hash = crate::model::wallet::ClosedKeyItem::compute_seed_hash(&seed);
    let xpub = crate::database::test_helpers::legacy_master_epk_bytes(&seed, Network::Testnet);
    crate::database::test_helpers::seed_legacy_unprotected_hd_wallet_row(
        &ctx.db,
        &seed_hash,
        &seed,
        &xpub,
        "Legacy savings",
        Network::Testnet,
    )
    .expect("seed legacy wallet");

    assert!(
        !ctx.wallet_context().has_hd_wallets(),
        "precondition: the legacy wallet is not hydrated yet"
    );

    resolve::ensure_wallets_hydrated(&ctx)
        .await
        .expect("hydrate and migrate wallets");

    let alias = ctx.wallet_context().hd_wallet(&seed_hash).map(|wallet| {
        ctx.wallet_context()
            .hd_alias(&wallet.read().expect("wallet").seed_hash())
    });
    let migration_state = ctx.migration_status().state();
    let backend = ctx.wallet_backend().expect("backend wired");
    let spv_started = backend.is_started();
    backend.shutdown().await;

    assert_eq!(alias, Some(Some("Legacy savings".to_owned())));
    assert_eq!(*migration_state, MigrationState::Success);
    assert!(!spv_started, "wallet hydration must not start chain sync");
}

// ── Amount validation ──────────────────────────────────────────

#[test]
fn zero_amount_rejected() {
    let result = resolve::validate_positive_amount(0, "duffs");
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        err.to_string().contains("greater than zero"),
        "got: {}",
        err
    );
}

#[test]
fn positive_amount_accepted() {
    assert!(resolve::validate_positive_amount(1, "duffs").is_ok());
    assert!(resolve::validate_positive_amount(100_000_000, "duffs").is_ok());
}

// ── Address validation ─────────────────────────────────────────

#[test]
fn empty_address_rejected() {
    let result = resolve::validate_address("");
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("must not be empty")
    );
}

#[test]
fn mainnet_address_accepted() {
    assert!(resolve::validate_address("XqHiz9VVXfjBnET2z6aZ9j5LKyuGNv3byP").is_ok());
    assert!(resolve::validate_address("7abc123").is_ok());
}

#[test]
fn testnet_address_accepted() {
    assert!(resolve::validate_address("yQ9JNCT4S9zVHaKYbr1FUY4YkUMYxSzWAj").is_ok());
    assert!(resolve::validate_address("8abc123").is_ok());
    assert!(resolve::validate_address("9abc123").is_ok());
}

#[test]
fn invalid_prefix_rejected() {
    let result = resolve::validate_address("1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN2");
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("does not look like a valid Dash address")
    );
}

// ── McpToolError Display ───────────────────────────────────────

#[test]
fn error_display_wallet_not_found() {
    let err = McpToolError::WalletNotFound {
        id: "my-wallet".into(),
    };
    assert_eq!(err.to_string(), "Wallet not found: my-wallet");
}

#[test]
fn error_display_invalid_param() {
    let err = McpToolError::InvalidParam {
        message: "bad input".into(),
    };
    assert_eq!(err.to_string(), "Invalid parameter: bad input");
}

#[test]
fn error_display_network_mismatch() {
    let err = McpToolError::NetworkMismatch {
        expected: "testnet".into(),
        actual: "mainnet".into(),
    };
    assert_eq!(
        err.to_string(),
        "Network mismatch: expected testnet, got mainnet"
    );
}

#[test]
fn error_display_spv_sync_failed() {
    let err = McpToolError::SpvSyncFailed;
    assert!(err.to_string().contains("SPV sync incomplete"));
}

#[test]
fn error_display_internal() {
    let err = McpToolError::Internal("oops".into());
    assert_eq!(err.to_string(), "oops");
}

// ── MCP error code mapping ─────────────────────────────────────

#[test]
fn error_codes_are_distinct() {
    use rmcp::ErrorData as McpError;

    let variants: Vec<McpToolError> = vec![
        McpToolError::WalletNotFound { id: "x".into() },
        McpToolError::InvalidParam {
            message: "x".into(),
        },
        McpToolError::NetworkMismatch {
            expected: "a".into(),
            actual: "b".into(),
        },
        McpToolError::SpvSyncFailed,
        McpToolError::StorageNotReady,
        McpToolError::Internal("x".into()),
        McpToolError::DesktopOwnsPasswordPrompt,
    ];

    let codes: Vec<i32> = variants
        .into_iter()
        .map(|e| {
            let mcp: McpError = e.into();
            mcp.code.0
        })
        .collect();

    // WalletNotFound, NetworkMismatch, SpvSyncFailed, StorageNotReady and
    // DesktopOwnsPasswordPrompt should have unique custom codes
    let custom_codes: Vec<i32> = vec![codes[0], codes[2], codes[3], codes[4], codes[6]];
    let unique: std::collections::HashSet<i32> = custom_codes.iter().copied().collect();
    assert_eq!(
        unique.len(),
        custom_codes.len(),
        "Custom error codes must be distinct: {custom_codes:?}"
    );
}

/// A standalone det-cli boot must restore the network an upgrading v0.9.3 user
/// saved in `data.db`, exactly as the GUI boot does. Falling back to mainnet
/// points the legacy wallet drain at a network holding none of their wallets.
#[cfg(feature = "cli")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_boot_restores_the_legacy_network() {
    use dash_sdk::dpp::dashcore::Network;

    let dir = tempfile::tempdir().expect("tempdir");
    {
        let conn = rusqlite::Connection::open(dir.path().join("data.db")).expect("create data.db");
        // The `settings` table exactly as v0.9.3 (schema version 11) left it.
        conn.execute_batch(
            "CREATE TABLE settings (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                password_check BLOB,
                main_password_salt BLOB,
                main_password_nonce BLOB,
                network TEXT NOT NULL,
                start_root_screen INTEGER NOT NULL,
                custom_dash_qt_path TEXT,
                overwrite_dash_conf INTEGER,
                theme_preference TEXT DEFAULT 'System',
                database_version INTEGER NOT NULL
            );
            INSERT INTO settings (id, network, start_root_screen, database_version)
            VALUES (1, 'testnet', 5, 11);",
        )
        .expect("write the v0.9.3 settings row");
    }
    let _override = DataDirOverride::new(dir.path());

    let ctx = crate::mcp::server::init_app_context()
        .await
        .expect("standalone boot over a v0.9.3 data dir");

    assert_eq!(
        ctx.network(),
        Network::Testnet,
        "an upgrading testnet user must not boot on mainnet"
    );
}

#[test]
fn storage_not_ready_display_is_actionable() {
    let err = McpToolError::StorageNotReady;
    let msg = err.to_string();
    assert!(
        msg.contains("starting up") || msg.contains("wait") || msg.contains("retry"),
        "StorageNotReady message should direct the user to wait/retry; got: {msg}"
    );
}

#[test]
fn storage_not_ready_has_dedicated_error_code() {
    use rmcp::ErrorData as McpError;

    let spv: McpError = McpToolError::SpvSyncFailed.into();
    let storage: McpError = McpToolError::StorageNotReady.into();
    assert_ne!(
        spv.code.0, storage.code.0,
        "StorageNotReady must have a different code from SpvSyncFailed"
    );
    // Custom range: must not collide with standard JSON-RPC codes
    assert!(
        storage.code.0 < -32000 || storage.code.0 == -32005,
        "StorageNotReady code should be in the custom range"
    );
}

// ── app_storage_update ─────────────────────────────────────────

/// Drives `app_storage_update` through its real `invoke` against `ctx`, over
/// the shared (GUI-embedded) service shape.
#[cfg(feature = "mcp")]
async fn invoke_storage_update(
    ctx: &std::sync::Arc<crate::context::AppContext>,
    password: &str,
) -> Result<crate::mcp::tools::meta::AppStorageUpdateOutput, McpToolError> {
    use rmcp::handler::server::router::tool::AsyncTool;

    let service = crate::mcp::server::DashMcpService::new_shared(std::sync::Arc::new(
        arc_swap::ArcSwap::new(std::sync::Arc::clone(ctx)),
    ));
    let params: crate::mcp::tools::meta::AppStorageUpdateParams =
        serde_json::from_value(serde_json::json!({ "password": password }))
            .expect("parameters deserialize");
    crate::mcp::tools::meta::AppStorageUpdate::invoke(&service, params).await
}

/// A desktop session asks for wallet passwords in its own window, so the tool
/// refuses before touching storage rather than open a remote channel into it.
#[cfg(feature = "mcp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_update_is_refused_while_the_desktop_owns_the_password_prompt() {
    use crate::context::migration_status::MigrationState;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let ctx = legacy_wallet_context(temp_dir.path());
    ctx.install_secret_prompt(std::sync::Arc::new(
        crate::wallet_backend::secret_prompt::test_support::TestPrompt::never(),
    ));

    let result = invoke_storage_update(&ctx, "any-wallet-password").await;

    assert!(
        matches!(result, Err(McpToolError::DesktopOwnsPasswordPrompt)),
        "a desktop session must refuse the tool"
    );
    assert_eq!(
        *ctx.migration_status().state(),
        MigrationState::Idle,
        "a refused call must not start the storage update"
    );
}

#[cfg(feature = "mcp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_update_refuses_an_empty_password() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let ctx = legacy_wallet_context(temp_dir.path());

    let result = invoke_storage_update(&ctx, "").await;

    assert!(
        matches!(result, Err(McpToolError::InvalidParam { .. })),
        "an empty password must be refused"
    );
}

/// A headless call prepares storage end to end and reports the terminal state.
/// With no protected wallet on disk the password is simply unused.
#[cfg(feature = "mcp")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_update_runs_the_update_headless_and_reports_its_state() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let ctx = legacy_wallet_context(temp_dir.path());

    let output = invoke_storage_update(&ctx, "unused-wallet-password")
        .await
        .expect("a headless storage update with nothing to unlock succeeds");
    let json = serde_json::to_value(&output).expect("output serializes");
    if let Ok(backend) = ctx.wallet_backend() {
        backend.shutdown().await;
    }

    let state = json["migration"]["state"].as_str();
    assert!(
        matches!(state, Some("ready") | Some("success")),
        "expected a terminal success state, got {json}"
    );
    assert!(
        !json.to_string().contains("unused-wallet-password"),
        "the output must never echo the password"
    );
}
