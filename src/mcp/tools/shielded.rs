//! Shielded-related MCP tools: shield, transfer, unshield, withdraw.

use std::borrow::Cow;

use rmcp::handler::server::router::tool::{AsyncTool, ToolBase};
use rmcp::model::ToolAnnotations;
use rmcp::schemars;
use serde::{Deserialize, Serialize};

use crate::backend_task::error::TaskError;
use crate::backend_task::shielded::ShieldedTask;
use crate::backend_task::{BackendTask, BackendTaskSuccessResult};
use crate::mcp::dispatch::dispatch_task;
use crate::mcp::error::McpToolError;
use crate::mcp::resolve;
use crate::mcp::server::DashMcpService;
use crate::mcp::tools::WalletIdParams;
use crate::model::spend_limit::SpendLimitKind;
use crate::model::wallet::WalletSeedHash;
use crate::wallet_backend::WalletBackend;

// ---------------------------------------------------------------------------
// ShieldedShieldFromCore (Core -> Shielded via asset lock)
// ---------------------------------------------------------------------------

/// Shield DASH from Core wallet into the shielded pool via asset lock.
pub struct ShieldedShieldFromCore;

#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct ShieldFromCoreParams {
    /// Wallet alias or 64-char hex seed hash
    pub wallet_id: String,
    /// Amount in duffs to shield (1 DASH = 100,000,000 duffs)
    pub amount_duffs: u64,
    /// Expected network (required for destructive operations)
    pub network: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct ShieldFromCoreOutput {
    amount_duffs: u64,
    /// Credits shielded. `null` when the transfer succeeded but the exact
    /// figure is not known; read the shielded balance after the next sync.
    shielded_credits: Option<u64>,
}

impl ToolBase for ShieldedShieldFromCore {
    type Parameter = ShieldFromCoreParams;
    type Output = ShieldFromCoreOutput;
    type Error = McpToolError;

    fn name() -> Cow<'static, str> {
        "shielded_shield_from_core".into()
    }

    fn description() -> Option<Cow<'static, str>> {
        Some(
            "Shield DASH from Core wallet into the shielded pool. \
             Creates an asset lock, waits for proof (~30s), then shields. \
             Amount is in duffs. The 'network' parameter is required."
                .into(),
        )
    }

    fn annotations() -> Option<ToolAnnotations> {
        Some(
            ToolAnnotations::default()
                .read_only(false)
                .destructive(true)
                .idempotent(false)
                .open_world(true),
        )
    }
}

impl AsyncTool<DashMcpService> for ShieldedShieldFromCore {
    async fn invoke(
        service: &DashMcpService,
        param: ShieldFromCoreParams,
    ) -> Result<ShieldFromCoreOutput, McpToolError> {
        let ctx = service.tool_ctx().await?;
        resolve::require_network(&ctx, Some(&param.network))?;
        resolve::validate_positive_amount(param.amount_duffs, "duffs")?;

        resolve::ensure_wallets_hydrated(&ctx).await?;
        let seed_hash = resolve::wallet(&ctx, &param.wallet_id)?;
        resolve::ensure_spv_synced(&ctx).await?;

        let task = BackendTask::ShieldedTask(ShieldedTask::ShieldFromAssetLock {
            seed_hash,
            amount_duffs: param.amount_duffs,
        });

        let result = dispatch_task(&ctx, task)
            .await
            .map_err(McpToolError::TaskFailed)?;

        match result {
            BackendTaskSuccessResult::ShieldedFromAssetLock { amount, .. } => {
                Ok(ShieldFromCoreOutput {
                    amount_duffs: param.amount_duffs,
                    shielded_credits: amount,
                })
            }
            other => Err(McpToolError::Internal(format!(
                "Unexpected task result: {other:?}"
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// ShieldedShieldFromPlatform (Platform -> Shielded)
// ---------------------------------------------------------------------------

/// Shield credits from a Platform address into the shielded pool.
pub struct ShieldedShieldFromPlatform;

#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct ShieldFromPlatformParams {
    /// Wallet alias or 64-char hex seed hash
    pub wallet_id: String,
    /// Amount in credits to shield
    pub amount_credits: u64,
    /// Expected network (required for destructive operations)
    pub network: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct ShieldFromPlatformOutput {
    amount_credits: u64,
}

impl ToolBase for ShieldedShieldFromPlatform {
    type Parameter = ShieldFromPlatformParams;
    type Output = ShieldFromPlatformOutput;
    type Error = McpToolError;

    fn name() -> Cow<'static, str> {
        "shielded_shield_from_platform".into()
    }

    fn description() -> Option<Cow<'static, str>> {
        Some(
            "Shield credits from the wallet's Platform balance into the shielded pool. \
             The wallet selects the input addresses. \
             The 'network' parameter is required."
                .into(),
        )
    }

    fn annotations() -> Option<ToolAnnotations> {
        Some(
            ToolAnnotations::default()
                .read_only(false)
                .destructive(true)
                .idempotent(false)
                .open_world(true),
        )
    }
}

impl AsyncTool<DashMcpService> for ShieldedShieldFromPlatform {
    async fn invoke(
        service: &DashMcpService,
        param: ShieldFromPlatformParams,
    ) -> Result<ShieldFromPlatformOutput, McpToolError> {
        let ctx = service.tool_ctx().await?;
        resolve::require_network(&ctx, Some(&param.network))?;
        resolve::validate_positive_amount(param.amount_credits, "credits")?;

        resolve::ensure_wallets_hydrated(&ctx).await?;
        let seed_hash = resolve::wallet(&ctx, &param.wallet_id)?;
        resolve::ensure_spv_synced(&ctx).await?;

        let backend = ctx.wallet_backend().map_err(McpToolError::TaskFailed)?;
        ensure_amount_shieldable(&backend, &seed_hash, param.amount_credits).await?;

        let task = BackendTask::ShieldedTask(ShieldedTask::ShieldFromBalance {
            seed_hash,
            amount: param.amount_credits,
        });

        let result = dispatch_task(&ctx, task)
            .await
            .map_err(|error| shield_task_error(error, param.amount_credits))?;

        match result {
            BackendTaskSuccessResult::ShieldedCreditsShielded { .. } => {
                Ok(ShieldFromPlatformOutput {
                    amount_credits: param.amount_credits,
                })
            }
            other => Err(McpToolError::Internal(format!(
                "Unexpected task result: {other:?}"
            ))),
        }
    }
}

/// Refuse an amount above the shield-from-Platform Max before the shield
/// starts. The Max is the send screen's quote, taken from the planner that
/// selects the shield's inputs. While another shield from the wallet runs no
/// Max is quoted; the shield then waits for it and checks the amount itself.
async fn ensure_amount_shieldable(
    backend: &WalletBackend,
    seed_hash: &WalletSeedHash,
    amount_credits: u64,
) -> Result<(), McpToolError> {
    let max_credits = match backend
        .spend_limit_credits(seed_hash, SpendLimitKind::ShieldFromPlatform)
        .await
    {
        Ok(max_credits) => max_credits,
        Err(TaskError::SpendInProgress) => return Ok(()),
        Err(error) => return Err(McpToolError::TaskFailed(error)),
    };
    if amount_credits > max_credits {
        return Err(amount_not_shieldable(max_credits, amount_credits));
    }
    Ok(())
}

/// The refusal of an amount above the shieldable maximum, whichever check
/// made it.
fn amount_not_shieldable(max_credits: u64, amount_credits: u64) -> McpToolError {
    McpToolError::InvalidParam {
        message: format!(
            "Insufficient platform balance. At most {max_credits} credits can be shielded \
             but {amount_credits} were requested."
        ),
    }
}

/// The shield's own refusal of an amount the wallet cannot shield is a
/// parameter error, as the pre-flight's is.
fn shield_task_error(error: TaskError, amount_credits: u64) -> McpToolError {
    match error {
        TaskError::ShieldFromPlatformCapacityExceeded { max_shieldable, .. }
            if max_shieldable < amount_credits =>
        {
            amount_not_shieldable(max_shieldable, amount_credits)
        }
        // A live input shortfall: the cached maximum still holds the amount.
        TaskError::ShieldFromPlatformCapacityExceeded { .. } => McpToolError::InvalidParam {
            message: format!(
                "Insufficient platform balance. The platform balance changed and no longer \
                 covers {amount_credits} credits. Wait for the balance to refresh, then try again."
            ),
        },
        TaskError::ShieldFromPlatformNothingShieldable { .. } => McpToolError::InvalidParam {
            message: error.to_string(),
        },
        other => McpToolError::TaskFailed(other),
    }
}

// ---------------------------------------------------------------------------
// ShieldedTransfer (Shielded -> Shielded)
// ---------------------------------------------------------------------------

/// Private transfer within the shielded pool.
pub struct ShieldedTransferTool;

#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct ShieldedTransferParams {
    /// Wallet alias or 64-char hex seed hash
    pub wallet_id: String,
    /// Shielded address (dash1z.../tdash1z...)
    pub to_address: String,
    /// Amount in credits to transfer
    pub amount_credits: u64,
    /// Expected network (required for destructive operations)
    pub network: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct ShieldedTransferOutput {
    amount_credits: u64,
}

impl ToolBase for ShieldedTransferTool {
    type Parameter = ShieldedTransferParams;
    type Output = ShieldedTransferOutput;
    type Error = McpToolError;

    fn name() -> Cow<'static, str> {
        "shielded_transfer".into()
    }

    fn description() -> Option<Cow<'static, str>> {
        Some(
            "Send a private shielded transfer to another shielded address. \
             The 'network' parameter is required."
                .into(),
        )
    }

    fn annotations() -> Option<ToolAnnotations> {
        Some(
            ToolAnnotations::default()
                .read_only(false)
                .destructive(true)
                .idempotent(false)
                .open_world(true),
        )
    }
}

impl AsyncTool<DashMcpService> for ShieldedTransferTool {
    async fn invoke(
        service: &DashMcpService,
        param: ShieldedTransferParams,
    ) -> Result<ShieldedTransferOutput, McpToolError> {
        let ctx = service.tool_ctx().await?;
        resolve::require_network(&ctx, Some(&param.network))?;
        resolve::validate_positive_amount(param.amount_credits, "credits")?;
        resolve::ensure_wallets_hydrated(&ctx).await?;
        let seed_hash = resolve::wallet(&ctx, &param.wallet_id)?;
        resolve::ensure_spv_synced(&ctx).await?;

        let recipient_bytes =
            dash_sdk::dpp::address_funds::OrchardAddress::from_bech32m_string(&param.to_address)
                .map(|addr| addr.to_raw_bytes().to_vec())
                .map_err(|e| McpToolError::InvalidParam {
                    message: format!("Invalid shielded address: {e}"),
                })?;

        let task = BackendTask::ShieldedTask(ShieldedTask::ShieldedTransfer {
            seed_hash,
            amount: param.amount_credits,
            recipient_address_bytes: recipient_bytes,
        });

        let result = dispatch_task(&ctx, task)
            .await
            .map_err(McpToolError::TaskFailed)?;

        match result {
            BackendTaskSuccessResult::ShieldedTransferComplete { .. } => {
                Ok(ShieldedTransferOutput {
                    amount_credits: param.amount_credits,
                })
            }
            other => Err(McpToolError::Internal(format!(
                "Unexpected task result: {other:?}"
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// ShieldedUnshield (Shielded -> Platform)
// ---------------------------------------------------------------------------

/// Unshield credits to a Platform address.
pub struct ShieldedUnshield;

#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct ShieldedUnshieldParams {
    /// Wallet alias or 64-char hex seed hash
    pub wallet_id: String,
    /// Bech32m Platform address (dash1.../tdash1...)
    pub to_address: String,
    /// Amount in credits to unshield
    pub amount_credits: u64,
    /// Expected network (required for destructive operations)
    pub network: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct ShieldedUnshieldOutput {
    amount_credits: u64,
    to_address: String,
}

impl ToolBase for ShieldedUnshield {
    type Parameter = ShieldedUnshieldParams;
    type Output = ShieldedUnshieldOutput;
    type Error = McpToolError;

    fn name() -> Cow<'static, str> {
        "shielded_unshield".into()
    }

    fn description() -> Option<Cow<'static, str>> {
        Some(
            "Unshield credits to a Platform address. \
             The 'network' parameter is required."
                .into(),
        )
    }

    fn annotations() -> Option<ToolAnnotations> {
        Some(
            ToolAnnotations::default()
                .read_only(false)
                .destructive(true)
                .idempotent(false)
                .open_world(true),
        )
    }
}

impl AsyncTool<DashMcpService> for ShieldedUnshield {
    async fn invoke(
        service: &DashMcpService,
        param: ShieldedUnshieldParams,
    ) -> Result<ShieldedUnshieldOutput, McpToolError> {
        let ctx = service.tool_ctx().await?;
        resolve::require_network(&ctx, Some(&param.network))?;
        resolve::validate_positive_amount(param.amount_credits, "credits")?;
        resolve::ensure_wallets_hydrated(&ctx).await?;
        let seed_hash = resolve::wallet(&ctx, &param.wallet_id)?;
        resolve::ensure_spv_synced(&ctx).await?;

        let platform_addr =
            dash_sdk::dpp::address_funds::PlatformAddress::from_bech32m_string(&param.to_address)
                .map_err(|e| McpToolError::InvalidParam {
                message: format!("Invalid Platform address: {e}"),
            })?;

        let task = BackendTask::ShieldedTask(ShieldedTask::UnshieldCredits {
            seed_hash,
            amount: param.amount_credits,
            to_platform_address: platform_addr,
        });

        let result = dispatch_task(&ctx, task)
            .await
            .map_err(McpToolError::TaskFailed)?;

        match result {
            BackendTaskSuccessResult::ShieldedCreditsUnshielded { .. } => {
                Ok(ShieldedUnshieldOutput {
                    amount_credits: param.amount_credits,
                    to_address: param.to_address,
                })
            }
            other => Err(McpToolError::Internal(format!(
                "Unexpected task result: {other:?}"
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// ShieldedWithdraw (Shielded -> Core)
// ---------------------------------------------------------------------------

/// Withdraw from shielded pool to a Core address.
pub struct ShieldedWithdrawTool;

#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct ShieldedWithdrawParams {
    /// Wallet alias or 64-char hex seed hash
    pub wallet_id: String,
    /// Dash Core address to receive the withdrawal (X.../y...)
    pub to_address: String,
    /// Amount in credits to withdraw
    pub amount_credits: u64,
    /// Expected network (required for destructive operations)
    pub network: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct ShieldedWithdrawOutput {
    amount_credits: u64,
    to_address: String,
}

impl ToolBase for ShieldedWithdrawTool {
    type Parameter = ShieldedWithdrawParams;
    type Output = ShieldedWithdrawOutput;
    type Error = McpToolError;

    fn name() -> Cow<'static, str> {
        "shielded_withdraw".into()
    }

    fn description() -> Option<Cow<'static, str>> {
        Some(
            "Withdraw from shielded pool to a Core address. \
             The withdrawal is queued on Platform and settles after confirmation. \
             The 'network' parameter is required."
                .into(),
        )
    }

    fn annotations() -> Option<ToolAnnotations> {
        Some(
            ToolAnnotations::default()
                .read_only(false)
                .destructive(true)
                .idempotent(false)
                .open_world(true),
        )
    }
}

impl AsyncTool<DashMcpService> for ShieldedWithdrawTool {
    async fn invoke(
        service: &DashMcpService,
        param: ShieldedWithdrawParams,
    ) -> Result<ShieldedWithdrawOutput, McpToolError> {
        let ctx = service.tool_ctx().await?;
        resolve::require_network(&ctx, Some(&param.network))?;
        resolve::validate_positive_amount(param.amount_credits, "credits")?;
        resolve::validate_address(&param.to_address)?;
        resolve::ensure_wallets_hydrated(&ctx).await?;
        let seed_hash = resolve::wallet(&ctx, &param.wallet_id)?;
        resolve::ensure_spv_synced(&ctx).await?;

        let core_address = param
            .to_address
            .parse::<dash_sdk::dashcore_rpc::dashcore::Address<
                dash_sdk::dashcore_rpc::dashcore::address::NetworkUnchecked,
            >>()
            .map_err(|_| McpToolError::InvalidParam {
                message: "The Core address is invalid.".to_owned(),
            })?
            .require_network(ctx.network())
            .map_err(|_| McpToolError::InvalidParam {
                message: "The Core address does not match the active network.".to_owned(),
            })?;

        let task = BackendTask::ShieldedTask(ShieldedTask::ShieldedWithdrawal {
            seed_hash,
            amount: param.amount_credits,
            to_core_address: core_address,
        });

        let result = dispatch_task(&ctx, task)
            .await
            .map_err(McpToolError::TaskFailed)?;

        match result {
            BackendTaskSuccessResult::ShieldedWithdrawalComplete { .. } => {
                Ok(ShieldedWithdrawOutput {
                    amount_credits: param.amount_credits,
                    to_address: param.to_address,
                })
            }
            other => Err(McpToolError::Internal(format!(
                "Unexpected task result: {other:?}"
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// ShieldedInit (warm prover + bind shielded keys)
// ---------------------------------------------------------------------------

/// Warm the Orchard prover and bind shielded keys for a wallet.
pub struct ShieldedInit;

#[derive(Serialize, schemars::JsonSchema)]
pub struct ShieldedInitOutput {
    /// Whether the Halo2 proving key finished building (ready for spends).
    prover_ready: bool,
    /// Whether the wallet's Orchard keys are bound to the shielded coordinator.
    shielded_bound: bool,
}

impl ToolBase for ShieldedInit {
    type Parameter = WalletIdParams;
    type Output = ShieldedInitOutput;
    type Error = McpToolError;

    fn name() -> Cow<'static, str> {
        "shielded_init".into()
    }

    fn description() -> Option<Cow<'static, str>> {
        Some(
            "Prepare a wallet for shielded operations: bind its Orchard keys and \
             warm the proving key (~30s on first call). Idempotent — safe to call \
             repeatedly. Run this once before shielding or transferring."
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

impl AsyncTool<DashMcpService> for ShieldedInit {
    async fn invoke(
        service: &DashMcpService,
        param: WalletIdParams,
    ) -> Result<ShieldedInitOutput, McpToolError> {
        let ctx = service.tool_ctx().await?;
        resolve::verify_network(&ctx, param.network.as_deref())?;
        resolve::ensure_wallets_hydrated(&ctx).await?;
        let seed_hash = resolve::wallet(&ctx, &param.wallet_id)?;

        // Hydration wires the backend so the wallet and shielded coordinator
        // exist. This control tool also waits for SPV before coordinator work.
        resolve::ensure_spv_synced(&ctx).await?;

        let backend = ctx.wallet_backend().map_err(McpToolError::TaskFailed)?;

        // Bind first (fast), then warm the proving key (~30s). A successful bind
        // guarantees the wallet is bound; report it directly.
        backend
            .ensure_shielded_bound_jit(&seed_hash)
            .await
            .map_err(McpToolError::TaskFailed)?;
        let prover_ready = backend.warm_shielded_prover().await;

        Ok(ShieldedInitOutput {
            prover_ready,
            shielded_bound: true,
        })
    }
}

// ---------------------------------------------------------------------------
// ShieldedSync (force a coordinator sync, return fresh balance)
// ---------------------------------------------------------------------------

/// Force an immediate shielded sync and return the post-sync balance.
pub struct ShieldedSync;

#[derive(Serialize, schemars::JsonSchema)]
pub struct ShieldedSyncOutput {
    shielded_credits: u64,
    shielded_duffs: u64,
}

impl ToolBase for ShieldedSync {
    type Parameter = WalletIdParams;
    type Output = ShieldedSyncOutput;
    type Error = McpToolError;

    fn name() -> Cow<'static, str> {
        "shielded_sync".into()
    }

    fn description() -> Option<Cow<'static, str>> {
        Some(
            "Force an immediate shielded sync pass and return the wallet's \
             post-sync shielded balance (credits and duffs). Use this to verify \
             a balance change after a shield, transfer, unshield, or withdraw."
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

impl AsyncTool<DashMcpService> for ShieldedSync {
    async fn invoke(
        service: &DashMcpService,
        param: WalletIdParams,
    ) -> Result<ShieldedSyncOutput, McpToolError> {
        let ctx = service.tool_ctx().await?;
        resolve::verify_network(&ctx, param.network.as_deref())?;
        resolve::ensure_wallets_hydrated(&ctx).await?;
        let seed_hash = resolve::wallet(&ctx, &param.wallet_id)?;

        resolve::ensure_spv_synced(&ctx).await?;

        let backend = ctx.wallet_backend().map_err(McpToolError::TaskFailed)?;
        // `sync_now` fires `on_shielded_sync_completed` synchronously, so the
        // push snapshot is fresh by the time this returns (Phase E writer).
        backend.sync_shielded_now(true).await;

        Ok(ShieldedSyncOutput {
            shielded_credits: ctx.shielded_balance_credits(&seed_hash),
            shielded_duffs: ctx.shielded_balance_duffs(&seed_hash),
        })
    }
}

// ---------------------------------------------------------------------------
// ShieldedBalanceGet (read the push snapshot, no sync)
// ---------------------------------------------------------------------------

/// Read the wallet's shielded balance from the push snapshot (no sync).
pub struct ShieldedBalanceGet;

#[derive(Serialize, schemars::JsonSchema)]
pub struct ShieldedBalanceGetOutput {
    shielded_credits: u64,
    shielded_duffs: u64,
}

impl ToolBase for ShieldedBalanceGet {
    type Parameter = WalletIdParams;
    type Output = ShieldedBalanceGetOutput;
    type Error = McpToolError;

    fn name() -> Cow<'static, str> {
        "shielded_balance_get".into()
    }

    fn description() -> Option<Cow<'static, str>> {
        Some(
            "Read the wallet's shielded balance (credits and duffs) from the last \
             synced snapshot without triggering a sync. Returns zero when the \
             wallet has never synced. Use shielded_sync to refresh first."
                .into(),
        )
    }

    fn annotations() -> Option<ToolAnnotations> {
        Some(ToolAnnotations::default().read_only(true).open_world(false))
    }
}

impl AsyncTool<DashMcpService> for ShieldedBalanceGet {
    async fn invoke(
        service: &DashMcpService,
        param: WalletIdParams,
    ) -> Result<ShieldedBalanceGetOutput, McpToolError> {
        let ctx = service.tool_ctx().await?;
        resolve::verify_network(&ctx, param.network.as_deref())?;
        resolve::ensure_wallets_hydrated(&ctx).await?;
        let seed_hash = resolve::wallet(&ctx, &param.wallet_id)?;

        // INTENTIONAL: a pure snapshot read — no SPV gate, no sync. The figure
        // reflects the last completed shielded sync (zero if none).
        Ok(ShieldedBalanceGetOutput {
            shielded_credits: ctx.shielded_balance_credits(&seed_hash),
            shielded_duffs: ctx.shielded_balance_duffs(&seed_hash),
        })
    }
}

// ---------------------------------------------------------------------------
// ShieldedAddressGet (default Orchard receive address)
// ---------------------------------------------------------------------------

/// Return the wallet's default shielded (Orchard) receive address.
pub struct ShieldedAddressGet;

#[derive(Serialize, schemars::JsonSchema)]
pub struct ShieldedAddressGetOutput {
    /// Bech32m Orchard address (dash1z.../tdash1z...).
    address: String,
}

impl ToolBase for ShieldedAddressGet {
    type Parameter = WalletIdParams;
    type Output = ShieldedAddressGetOutput;
    type Error = McpToolError;

    fn name() -> Cow<'static, str> {
        "shielded_address_get".into()
    }

    fn description() -> Option<Cow<'static, str>> {
        Some(
            "Return the wallet's default shielded (Orchard) receive address as a \
             bech32m string, usable as the recipient for a shielded transfer. \
             Run shielded_init first if the wallet is not yet bound."
                .into(),
        )
    }

    fn annotations() -> Option<ToolAnnotations> {
        Some(ToolAnnotations::default().read_only(true).open_world(false))
    }
}

impl AsyncTool<DashMcpService> for ShieldedAddressGet {
    async fn invoke(
        service: &DashMcpService,
        param: WalletIdParams,
    ) -> Result<ShieldedAddressGetOutput, McpToolError> {
        let ctx = service.tool_ctx().await?;
        resolve::verify_network(&ctx, param.network.as_deref())?;
        resolve::ensure_wallets_hydrated(&ctx).await?;
        let seed_hash = resolve::wallet(&ctx, &param.wallet_id)?;

        let backend = ctx.wallet_backend().map_err(McpToolError::TaskFailed)?;
        let raw = backend
            .shielded_default_address(&seed_hash, 0)
            .await
            .map_err(McpToolError::TaskFailed)?
            .ok_or_else(|| McpToolError::InvalidParam {
                message: "This wallet has no shielded address yet. \
                          Run shielded_init first to bind its shielded keys."
                    .to_owned(),
            })?;

        let address = crate::model::address::encode_shielded_address(&raw, ctx.network())
            .map_err(|e| McpToolError::Internal(e.to_string()))?;

        Ok(ShieldedAddressGetOutput { address })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// When the pre-flight is skipped, the shield's capacity refusals still
    /// reach the caller as parameter errors; other failures stay task failures.
    #[test]
    fn shield_capacity_refusals_are_parameter_errors() {
        use platform_wallet::error::PlatformWalletError as P;
        let refusal = || {
            Box::new(P::PlatformShieldCapacityExceeded {
                available: 300,
                required: 400,
            })
        };

        let exceeded = shield_task_error(
            TaskError::ShieldFromPlatformCapacityExceeded {
                max_shieldable: 200,
                source: refusal(),
            },
            250,
        );
        let nothing = shield_task_error(
            TaskError::ShieldFromPlatformNothingShieldable { source: refusal() },
            250,
        );
        let other = shield_task_error(TaskError::SpendInProgress, 250);

        // The same message, in credits, as the pre-flight's refusal.
        assert!(
            matches!(
                &exceeded,
                McpToolError::InvalidParam { message } if message
                    == "Insufficient platform balance. At most 200 credits can be shielded \
                        but 250 were requested."
            ),
            "{exceeded:?}"
        );
        assert!(
            matches!(nothing, McpToolError::InvalidParam { .. }),
            "{nothing:?}"
        );
        assert!(
            matches!(other, McpToolError::TaskFailed(TaskError::SpendInProgress)),
            "{other:?}"
        );
    }

    /// A live input shortfall refuses an amount the cached plan still holds.
    /// The refusal then quotes no maximum, which would say the amount fits.
    #[test]
    fn a_live_shortfall_within_the_cached_maximum_quotes_no_maximum() {
        use platform_wallet::error::PlatformWalletError as P;

        for max_shieldable in [250, 300] {
            let refused = shield_task_error(
                TaskError::ShieldFromPlatformCapacityExceeded {
                    max_shieldable,
                    source: Box::new(P::PlatformShieldCapacityExceeded {
                        available: 100,
                        required: 400,
                    }),
                },
                250,
            );
            let McpToolError::InvalidParam { message } = &refused else {
                panic!("a capacity refusal is a parameter error: {refused:?}");
            };
            assert!(!message.contains("At most"), "{message}");
            assert!(!message.contains("300"), "{message}");
            assert!(message.contains("try again"), "{message}");
        }
    }

    /// An amount the wallet's Platform balance holds but the shield planner
    /// cannot shield (its fee reserve stays on the input) is refused as a
    /// parameter error before the shield starts; the quoted Max passes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shield_pre_flight_refuses_an_amount_above_the_shieldable_max() {
        use dash_sdk::dpp::key_wallet::PlatformP2PKHAddress;

        let dir = tempfile::tempdir().expect("temp dir");
        let (_ctx, backend, seed_hash) = backend_with_registered_wallet(dir.path()).await;
        let balance = 100_000_000_000;
        backend
            .set_platform_address_balance_for_test(
                &seed_hash,
                PlatformP2PKHAddress::new([1; 20]),
                balance,
            )
            .await;

        let refused = ensure_amount_shieldable(&backend, &seed_hash, balance).await;
        let max = backend
            .spend_limit_credits(&seed_hash, SpendLimitKind::ShieldFromPlatform)
            .await
            .expect("shield quote");
        let accepted = ensure_amount_shieldable(&backend, &seed_hash, max).await;
        backend.shutdown().await;

        assert!(
            matches!(refused, Err(McpToolError::InvalidParam { .. })),
            "{refused:?}"
        );
        assert!(0 < max && max < balance, "max {max}");
        assert!(accepted.is_ok(), "{accepted:?}");
    }

    /// While a shield from the wallet's Platform balance runs, no Max is
    /// quoted; the pre-flight leaves the amount to the shield, which waits
    /// for the running one, rather than failing the request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shield_pre_flight_defers_to_the_shield_while_another_runs() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (_ctx, backend, seed_hash) = backend_with_registered_wallet(dir.path()).await;

        let running = backend.begin_platform_shield(&seed_hash);
        let deferred = ensure_amount_shieldable(&backend, &seed_hash, 1).await;
        drop(running);
        let checked = ensure_amount_shieldable(&backend, &seed_hash, 1).await;
        backend.shutdown().await;

        assert!(deferred.is_ok(), "{deferred:?}");
        assert!(
            matches!(checked, Err(McpToolError::InvalidParam { .. })),
            "{checked:?}"
        );
    }

    /// A wired test context and its backend with one freshly generated wallet
    /// registered upstream.
    async fn backend_with_registered_wallet(
        dir: &std::path::Path,
    ) -> (
        std::sync::Arc<crate::context::AppContext>,
        std::sync::Arc<WalletBackend>,
        WalletSeedHash,
    ) {
        let ctx = crate::context::test_support::wired_test_app_context(dir).await;
        let backend = ctx.wallet_backend().expect("wired backend");
        // Generated per run: no wallet secret is ever committed.
        let seed: [u8; 64] = rand::random();
        let seed_hash = crate::model::wallet::ClosedKeyItem::compute_seed_hash(&seed);
        backend
            .register_wallet_from_seed(&seed_hash, &seed, None)
            .await
            .expect("register wallet");
        (ctx, backend, seed_hash)
    }

    /// Automation must be able to tell a transfer that succeeded without a
    /// known amount from one that reports a figure.
    #[test]
    fn shield_from_core_output_states_an_unknown_amount_as_null() {
        let output = serde_json::to_value(ShieldFromCoreOutput {
            amount_duffs: 100_000,
            shielded_credits: None,
        })
        .expect("serialize");
        assert_eq!(
            output,
            serde_json::json!({ "amount_duffs": 100_000, "shielded_credits": null })
        );
    }
}
