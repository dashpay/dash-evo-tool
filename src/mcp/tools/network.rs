//! Network MCP tools.

use std::{borrow::Cow, sync::Arc};

use rmcp::handler::server::router::tool::{AsyncTool, ToolBase};
use rmcp::model::ToolAnnotations;
use rmcp::schemars;
use serde::{Deserialize, Serialize};

use crate::backend_task::error::TaskError;
use crate::backend_task::{BackendTask, BackendTaskSuccessResult};
use crate::mcp::dispatch::{dispatch_task, dispatch_task_with};
use crate::mcp::error::McpToolError;
use crate::mcp::resolve;
use crate::mcp::server::{DashMcpService, collect_available, network_display_name};
use crate::mcp::tools::EmptyParams;
use dash_sdk::dpp::dashcore::Network;

// ---------------------------------------------------------------------------
// NetworkTool
// ---------------------------------------------------------------------------

/// Show the active network and which networks are configured.
pub struct NetworkTool;

#[derive(Serialize, schemars::JsonSchema)]
pub struct NetworkOutput {
    active: String,
    available: Vec<String>,
}

impl ToolBase for NetworkTool {
    type Parameter = EmptyParams;
    type Output = NetworkOutput;
    type Error = McpToolError;

    fn name() -> Cow<'static, str> {
        "network_info".into()
    }

    fn description() -> Option<Cow<'static, str>> {
        Some(
            "Show the active network and which networks are configured. \
             Returns JSON with 'active' and 'available' fields."
                .into(),
        )
    }

    fn annotations() -> Option<ToolAnnotations> {
        Some(ToolAnnotations::default().read_only(true).open_world(true))
    }
}

impl AsyncTool<DashMcpService> for NetworkTool {
    async fn invoke(
        service: &DashMcpService,
        _param: EmptyParams,
    ) -> Result<NetworkOutput, McpToolError> {
        let ctx = service.tool_ctx().await?;
        let active = network_display_name(ctx.network()).to_owned();

        let config = crate::config::Config::load_from(ctx.data_dir())
            .map_err(|e| McpToolError::Internal(format!("config load: {e}")))?;
        if let Some(source) = config.network_settings_error(ctx.network()) {
            return Err(McpToolError::InvalidSettings(
                crate::context::NetworkContextError::InvalidSettings {
                    network: ctx.network(),
                    source: source.clone(),
                },
            ));
        }
        let available = collect_available(&config)
            .into_iter()
            .map(|s| s.to_owned())
            .collect();

        Ok(NetworkOutput { active, available })
    }
}

// ---------------------------------------------------------------------------
// NetworkReinitSdk
// ---------------------------------------------------------------------------

/// Rebuild the Core RPC client and Platform SDK using the current network
/// configuration. Use this after changing RPC credentials or DAPI addresses
/// to apply the new settings without restarting the app.
pub struct NetworkReinitSdk;

#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct ReinitSdkParams {
    /// Target network. Required — must match the server's active network.
    pub network: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct ReinitSdkOutput {
    success: bool,
}

impl ToolBase for NetworkReinitSdk {
    type Parameter = ReinitSdkParams;
    type Output = ReinitSdkOutput;
    type Error = McpToolError;

    fn name() -> Cow<'static, str> {
        "network_reinit_sdk".into()
    }

    fn description() -> Option<Cow<'static, str>> {
        Some(
            "Rebuild the Core RPC client and Platform SDK using the current network \
             configuration. Use after changing RPC credentials or DAPI addresses."
                .into(),
        )
    }

    fn annotations() -> Option<ToolAnnotations> {
        Some(
            ToolAnnotations::default()
                .read_only(false)
                .destructive(false)
                .idempotent(true)
                .open_world(true),
        )
    }
}

impl AsyncTool<DashMcpService> for NetworkReinitSdk {
    async fn invoke(
        service: &DashMcpService,
        param: ReinitSdkParams,
    ) -> Result<ReinitSdkOutput, McpToolError> {
        let ctx = service.tool_ctx().await?;
        resolve::require_network(&ctx, Some(&param.network))?;

        let task = BackendTask::ReinitCoreClientAndSdk;
        let result = dispatch_task(&ctx, task)
            .await
            .map_err(McpToolError::TaskFailed)?;

        match result {
            BackendTaskSuccessResult::CoreClientReinitialized => {
                Ok(ReinitSdkOutput { success: true })
            }
            other => Err(McpToolError::Internal(format!(
                "Unexpected task result: {other:?}"
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// NetworkSwitch
// ---------------------------------------------------------------------------

/// Switch the active network. Creates a new context for the target network
/// if needed, then swaps the MCP server to use it.
pub struct NetworkSwitch;

#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct NetworkSwitchParams {
    /// Target network (e.g. "mainnet", "testnet", "devnet", "local").
    pub network: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct NetworkSwitchOutput {
    /// The network that is now active.
    active: String,
    /// Whether SPV was successfully started on the new network context.
    spv_started: bool,
}

impl ToolBase for NetworkSwitch {
    type Parameter = NetworkSwitchParams;
    type Output = NetworkSwitchOutput;
    type Error = McpToolError;

    fn name() -> Cow<'static, str> {
        "network_switch".into()
    }

    fn description() -> Option<Cow<'static, str>> {
        Some(
            "Switch and save the active network for subsequent startups. Creates the context if needed (may take \
             a few seconds). Requires that the target network has DAPI addresses \
             configured."
                .into(),
        )
    }

    fn annotations() -> Option<ToolAnnotations> {
        Some(
            ToolAnnotations::default()
                .read_only(false)
                .destructive(false)
                .idempotent(true)
                .open_world(true),
        )
    }
}

/// Parse a network name string into a `Network` enum value.
fn parse_network(name: &str) -> Result<Network, McpToolError> {
    match name.to_lowercase().as_str() {
        "mainnet" | "main" => Ok(Network::Mainnet),
        "testnet" | "test" => Ok(Network::Testnet),
        "devnet" | "dev" => Ok(Network::Devnet),
        "regtest" | "local" => Ok(Network::Regtest),
        other => Err(McpToolError::InvalidParam {
            message: format!("Unknown network '{other}'. Use mainnet, testnet, devnet, or local."),
        }),
    }
}

impl AsyncTool<DashMcpService> for NetworkSwitch {
    async fn invoke(
        service: &DashMcpService,
        param: NetworkSwitchParams,
    ) -> Result<NetworkSwitchOutput, McpToolError> {
        let target = parse_network(&param.network)?;

        let ctx = service.tool_ctx().await?;

        // A context can be selected without its network having been persisted.
        if ctx.network() == target {
            ctx.update_app_settings(|settings| settings.network = target)
                .map_err(|source| {
                    McpToolError::TaskFailed(TaskError::AppSettingsWrite { source })
                })?;
            let spv_running = ctx.connection_status().spv_status().is_active();
            return Ok(NetworkSwitchOutput {
                active: network_display_name(target).to_owned(),
                spv_started: spv_running,
            });
        }

        // Dispatch SwitchNetwork through the standard backend task system.
        let task = BackendTask::SwitchNetwork {
            network: target,
            start_spv: true,
        };
        let outgoing_context = Arc::clone(&ctx);
        let switch_service = service.clone();
        dispatch_task_with(&ctx, task, move |result| async move {
            match result {
                BackendTaskSuccessResult::NetworkContextCreated {
                    context,
                    spv_started,
                    ..
                } => {
                    if let Err(source) =
                        context.update_app_settings(|settings| settings.network = target)
                    {
                        if let Ok(backend) = context.wallet_backend() {
                            backend.shutdown().await;
                        }
                        return Err(McpToolError::TaskFailed(TaskError::AppSettingsWrite {
                            source,
                        }));
                    }
                    if let Ok(backend) = outgoing_context.wallet_backend() {
                        backend.shutdown().await;
                    }
                    switch_service.swap_context(context);
                    Ok(NetworkSwitchOutput {
                        active: network_display_name(target).to_owned(),
                        spv_started,
                    })
                }
                other => Err(McpToolError::Internal(format!(
                    "Unexpected task result: {other:?}"
                ))),
            }
        })
        .await
        .map_err(McpToolError::TaskFailed)?
    }
}

#[cfg(all(test, feature = "mcp"))]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::context::test_support::test_app_context;
    use crate::model::qualified_identity::PrivateKeyTarget;
    use crate::wallet_backend::secret_prompt::SecretScope;
    use crate::wallet_backend::secret_prompt::test_support::{ScriptedAnswer, TestPrompt};
    use crate::wallet_backend::{IdentityKeyView, SecretPrompt};
    use platform_wallet_storage::secrets::SecretString;

    /// `network_info` on a running server re-reads the settings file: once the
    /// active network's settings are rejected, it reports that instead of an
    /// empty list of networks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn network_info_reports_settings_rejected_while_running() {
        if crate::test_support::run_test_in_child(
            "mcp::tools::network::tests::network_info_reports_settings_rejected_while_running",
            &[],
        ) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_app_context(tmp.path());
        let service = DashMcpService::new_shared(Arc::new(arc_swap::ArcSwap::from(ctx)));
        NetworkTool::invoke(&service, EmptyParams {})
            .await
            .expect("valid settings");

        std::fs::write(tmp.path().join(".env"), "TESTNET_core_rpc_port=invalid\n").unwrap();
        let error = NetworkTool::invoke(&service, EmptyParams {}).await;
        service.shutdown_wallet_backend().await;
        let error = error.err().expect("rejected settings are reported");
        assert!(
            error
                .to_string()
                .contains("A setting saved for testnet has a value that is not valid"),
            "{error}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_network_save_keeps_the_active_context() {
        use crate::context::test_support::test_app_context_with_kv;
        use crate::wallet_backend::DetKv;
        use crate::wallet_backend::kv_test_support::FailingKv;
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(FailingKv::default());
        let ctx = test_app_context_with_kv(tmp.path(), Arc::new(DetKv::from_store(store.clone())));
        let service =
            DashMcpService::new_shared(Arc::new(arc_swap::ArcSwap::from(Arc::clone(&ctx))));
        store.fail_next_puts_containing("", usize::MAX);
        let result = NetworkSwitch::invoke(
            &service,
            NetworkSwitchParams {
                network: "mainnet".to_owned(),
            },
        )
        .await;
        let active = service.tool_ctx().await.unwrap();
        service.shutdown_wallet_backend().await;
        assert!(matches!(
            result,
            Err(McpToolError::TaskFailed(TaskError::AppSettingsWrite { .. }))
        ));
        assert!(
            Arc::ptr_eq(&active, &ctx),
            "a failed save must not replace the active context"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_regression_network_switch_persists_the_selected_network() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_app_context(tmp.path());
        ctx.update_app_settings(|settings| {
            settings.network = Network::Mainnet;
            settings.onboarding_completed = true;
        })
        .unwrap();
        let service = DashMcpService::new_shared(Arc::new(arc_swap::ArcSwap::from(ctx)));
        // Even a switch to the current context must persist the chosen network.
        for network in ["testnet", "mainnet", "testnet"] {
            NetworkSwitch::invoke(
                &service,
                NetworkSwitchParams {
                    network: network.to_owned(),
                },
            )
            .await
            .unwrap();
            let switched = service.tool_ctx().await.unwrap();
            let settings = switched
                .app_kv()
                .get::<crate::model::settings::AppSettings>(
                    crate::wallet_backend::DetScope::Global,
                    crate::model::settings::AppSettings::KV_KEY,
                )
                .unwrap()
                .unwrap();
            assert_eq!(settings.network, parse_network(network).unwrap());
            assert!(settings.onboarding_completed);
        }
        service.shutdown_wallet_backend().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn network_switch_tool_preserves_secret_prompt_identity() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(tmp.path());
        let identity_id = [0x92; 32];
        let target = PrivateKeyTarget::PrivateKeyOnMainIdentity;
        let key_id = 8;
        let key = crate::test_support::keys::secret_bytes();
        let password = "mcp-network-switch-password";
        let secret_store = ctx.secret_store();
        IdentityKeyView::new(&secret_store, identity_id)
            .store_protected(&target, key_id, &key, &SecretString::new(password))
            .expect("store protected identity key");
        let prompt = Arc::new(TestPrompt::new([ScriptedAnswer::once(password)]));
        ctx.install_secret_prompt(Arc::clone(&prompt) as Arc<dyn SecretPrompt>);
        let shared = Arc::new(arc_swap::ArcSwap::from(ctx));
        let service = DashMcpService::new_shared(shared);

        NetworkSwitch::invoke(
            &service,
            NetworkSwitchParams {
                network: "mainnet".to_owned(),
            },
        )
        .await
        .expect("switch network through MCP");

        let switched = service.tool_ctx().await.expect("switched context");
        let backend = switched.wallet_backend().expect("switched backend wired");
        let scope = SecretScope::IdentityKey {
            identity_id,
            target,
            key_id,
        };
        let resolved = backend
            .secret_access()
            .with_secret(&scope, |plaintext| {
                Ok(plaintext.expose_identity_key().copied() == Some(key))
            })
            .await
            .expect("resolve protected key through MCP-switched backend");
        assert!(
            resolved,
            "the MCP-swapped backend must resolve through the source interactive prompt"
        );
        assert_eq!(
            prompt.ask_count(),
            1,
            "the MCP-switched backend must prompt once"
        );
        backend.shutdown().await;
    }
}
