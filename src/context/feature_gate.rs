use crate::context::AppContext;
use crate::model::user_role::UserRole;

/// A feature that has not stabilised yet (the stability axis). Distinct from
/// role: when such a feature stabilises, its check is removed and it unlocks
/// for every role — misfiling it as a role gate would permanently hide the
/// stabilised feature from ordinary users.
///
/// Availability is resolved through [`AppContext::experimental_enabled`], which
/// today tracks the retired dev-mode gating (`>= Power`) so behaviour is
/// unchanged; stabilising a feature later is a one-line flip that unlocks it for
/// every role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExperimentalFeature {
    /// Shielded (ZK) send and shielded-tab surfaces — not stable yet.
    Shielded,
    /// DashPay payments and payment-history surfaces — not stable yet.
    DashPay,
}

/// One predicate contributing to a feature's availability. A feature is
/// available iff ALL of its checks are met (AND semantics).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Check {
    /// The proven network version supports deleting index-only entries.
    IndexOnlyDocumentDeleteSupported,
    /// The user is operating in at least this role (role axis).
    MinRole(UserRole),
    /// An experimental feature that has not stabilised yet (stability axis).
    /// When the feature stabilises this check is removed and it unlocks for
    /// EVERY role.
    Experimental(ExperimentalFeature),
    // FUTURE — not built now (YAGNI). Further context predicates ("wallet
    // loaded", "identity exists", …) would be added here as variants
    // evaluated in `is_met`, like the network-version check above.
}

/// Why the verified network version cannot currently enable index-only deletion.
#[derive(Debug, thiserror::Error)]
pub(crate) enum IndexOnlyDeleteUnavailable {
    #[error("Wait for the connection to confirm the network version, then try again.")]
    Unverified,
    #[error(
        "This network uses a newer version than this app supports. Update Dash Evo Tool and try again."
    )]
    UpdateRequired,
    #[error(
        "This network does not support deleting entries of this document type yet. Try again after the network upgrades."
    )]
    Unsupported,
}

impl IndexOnlyDeleteUnavailable {
    pub(crate) fn check(ctx: &AppContext) -> Result<(), Self> {
        let info = ctx.protocol_version_info();
        if info.newer_protocol_available {
            return Err(Self::UpdateRequired);
        }
        let verified = info.verified_version.ok_or(Self::Unverified)?;
        let version = dash_sdk::dpp::version::PlatformVersion::get_optional(verified)
            .ok_or(Self::UpdateRequired)?;
        if crate::model::index_only_document::index_only_delete_supported(version) {
            Ok(())
        } else {
            Err(Self::Unsupported)
        }
    }
}

impl Check {
    fn is_met(&self, ctx: &AppContext) -> bool {
        match self {
            Check::IndexOnlyDocumentDeleteSupported => {
                IndexOnlyDeleteUnavailable::check(ctx).is_ok()
            }
            Check::MinRole(min) => ctx.user_role().at_least(*min),
            Check::Experimental(f) => ctx.experimental_enabled(*f),
        }
    }
}

/// Named feature gate. Its role, experimental and network-version checks
/// must all pass.
///
/// Adding a new gate:
/// 1. Add a variant here
/// 2. Add its check list to `checks()`
/// 3. Use `FeatureGate::Variant.is_available(&ctx)` at the callsite
///
/// # Usage
///
/// ```ignore
/// if FeatureGate::Shielded.is_available(&ctx) {
///     items.push(something);
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FeatureGate {
    /// The Shielded account tab — the view of the wallet's shielded (Orchard)
    /// pool. Always available: DET configures the shielded coordinator on every
    /// network, so shielded balances can exist and must be viewable wherever the
    /// wallet runs. Distinct from [`FeatureGate::ShieldedOperations`], which gates
    /// *creating* shielded state transitions behind experimental access.
    Shielded,
    /// Shielded sending with experimental features enabled for the user's role.
    ShieldedOperations,
    /// DashPay social features — always available (placeholder for future restriction)
    DashPay,
    /// DashPay operations the user can actually invoke — pay buttons and the
    /// payment-history subscreen. Experimental only.
    DashPayOperations,
    /// Masternode operation — a Power User activity (the operator persona), so
    /// gated at [`UserRole::Power`]. Backs the Masternodes nav entry.
    Masternodes,
    /// The Developer-tools tier itself — features reserved for the Platform
    /// Developer role (raw protocol inspection, bulk operations, Devnet config).
    /// Gated at [`UserRole::Developer`]; the successor to the old overloaded
    /// developer-mode flag, which conflated this tier with Power-role disclosure.
    DeveloperTools,
    /// Deleting index-only entries, introduced in protocol 14 and so always
    /// available on the protocol 15 minimum DET requires.
    IndexOnlyDocumentDelete,
}

impl FeatureGate {
    /// Role, experimental and network-version checks that must all pass for
    /// this feature.
    fn checks(self) -> &'static [Check] {
        match self {
            FeatureGate::IndexOnlyDocumentDelete => &[Check::IndexOnlyDocumentDeleteSupported],
            FeatureGate::Shielded => &[],
            FeatureGate::ShieldedOperations => {
                &[Check::Experimental(ExperimentalFeature::Shielded)]
            }
            FeatureGate::DashPay => &[],
            FeatureGate::DashPayOperations => &[Check::Experimental(ExperimentalFeature::DashPay)],
            FeatureGate::Masternodes => &[Check::MinRole(UserRole::Power)],
            FeatureGate::DeveloperTools => &[Check::MinRole(UserRole::Developer)],
        }
    }

    /// Evaluate whether this feature is available in the current context.
    pub fn is_available(self, ctx: &AppContext) -> bool {
        self.checks().iter().all(|c| c.is_met(ctx))
    }

    /// The first role or experimental check that fails, if any.
    pub fn first_unmet_check(self, ctx: &AppContext) -> Option<Check> {
        self.checks().iter().copied().find(|c| !c.is_met(ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::test_support::test_app_context;
    use std::sync::Arc;

    const ROLES: [UserRole; 3] = [UserRole::Everyday, UserRole::Power, UserRole::Developer];

    /// A context in `role`, on its own data dir — the app k/v store refuses a
    /// second open of the same path, so contexts cannot share one.
    fn ctx_with_role(role: UserRole) -> (tempfile::TempDir, Arc<AppContext>) {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_app_context(tmp.path());
        ctx.set_user_role(role);
        (tmp, ctx)
    }

    /// Masternode operation is the operator persona's activity: Power and above.
    #[test]
    fn masternodes_requires_at_least_power() {
        for role in ROLES {
            let (_tmp, ctx) = ctx_with_role(role);
            assert_eq!(
                FeatureGate::Masternodes.is_available(&ctx),
                role.at_least(UserRole::Power),
                "Masternodes availability for {role:?}"
            );
        }
    }

    /// The developer tier is reserved for the Developer role — a Power user must
    /// not reach it (that conflation is exactly what the old dev-mode flag did).
    #[test]
    fn developer_tools_requires_the_developer_role() {
        for role in ROLES {
            let (_tmp, ctx) = ctx_with_role(role);
            assert_eq!(
                FeatureGate::DeveloperTools.is_available(&ctx),
                role == UserRole::Developer,
                "DeveloperTools availability for {role:?}"
            );
        }
    }

    /// The empty conjunction is `true`: a gate with no checks is available to
    /// every role, unconditionally.
    #[test]
    fn empty_check_list_is_always_available() {
        assert!(
            FeatureGate::DashPay.checks().is_empty(),
            "this test is about the empty-conjunction case"
        );
        for role in ROLES {
            let (_tmp, ctx) = ctx_with_role(role);
            assert!(
                FeatureGate::DashPay.is_available(&ctx),
                "DashPay nav entry must stay available for {role:?}"
            );
        }
    }

    /// The experimental axis is wired: DashPay *operations* (pay buttons, payment
    /// history) track today's `experimental_enabled` rule — Power and above — while
    /// the DashPay nav entry above stays open to everyone.
    #[test]
    fn dashpay_operations_track_the_experimental_axis() {
        for role in ROLES {
            let (_tmp, ctx) = ctx_with_role(role);
            assert_eq!(
                FeatureGate::DashPayOperations.is_available(&ctx),
                ctx.experimental_enabled(ExperimentalFeature::DashPay),
                "DashPayOperations must follow the experimental axis for {role:?}"
            );
            assert_eq!(
                FeatureGate::DashPayOperations.is_available(&ctx),
                role.at_least(UserRole::Power),
                "…which today means Power and above ({role:?})"
            );
        }
    }

    #[test]
    fn shielded_operations_only_require_experimental_access() {
        for role in ROLES {
            let (_tmp, ctx) = ctx_with_role(role);
            assert_eq!(
                FeatureGate::ShieldedOperations.is_available(&ctx),
                role.at_least(UserRole::Power)
            );
            assert!(FeatureGate::Shielded.is_available(&ctx));
        }
    }
}
