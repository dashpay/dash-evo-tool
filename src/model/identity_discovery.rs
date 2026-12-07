//! Pure, stateless decision logic for the rolling gap-limited identity scan.
//!
//! Identities are derived at wallet derivation indices that need not be
//! contiguous: a user may register identity 0, skip a few, then register at 8.
//! A fixed `0..=N` scan either misses high indices or wastes network round-trips
//! on a long empty tail. Instead the scan keeps a *rolling lookahead*: it keeps
//! probing while it is within [`IDENTITY_GAP_LIMIT`] indices of the highest
//! index that produced an identity, so each new discovery extends the window.
//!
//! This module owns only the stop/continue arithmetic so it can be unit-tested
//! without a wallet, an SDK, or the network. The async scan that calls it lives
//! in `backend_task/identity` (DET Module Placement Policy: pure decision logic
//! in `model/`, async business logic in `backend_task/`).

use crate::model::spv_status::SpvStatus;

/// Number of consecutive empty trailing indices the scan keeps probing past the
/// highest index that produced an identity. A higher value finds identities
/// registered after larger gaps at the cost of more network round-trips.
pub const IDENTITY_GAP_LIMIT: u32 = 5;

/// Absolute ceiling on the number of indices a single scan will probe,
/// regardless of the rolling window. Bounds the network fan-out if a corrupt
/// cache or a hostile node keeps reporting "found" at every index, so a
/// background sweep can never issue unbounded fetches.
pub const IDENTITY_SCAN_HARD_CAP: u32 = 100;

/// Highest wallet derivation index a user may type into the By-Wallet search to
/// seed the rolling scan. The scan cannot probe past [`IDENTITY_SCAN_HARD_CAP`]
/// regardless, so seeding beyond it is always a typo; rejecting it keeps a
/// fat-finger from launching a full hard-cap-deep scan.
pub const MAX_IDENTITY_SEARCH_INDEX: u32 = IDENTITY_SCAN_HARD_CAP - 1;

/// Validate a user-typed By-Wallet search index. Pure (no `AppContext`/DB), so
/// the UI can call it for instant feedback while the single source of truth
/// lives in `model/`.
pub fn validate_search_index(index: u32) -> Result<u32, IdentitySearchIndexError> {
    if index > MAX_IDENTITY_SEARCH_INDEX {
        Err(IdentitySearchIndexError::TooLarge {
            max: MAX_IDENTITY_SEARCH_INDEX,
        })
    } else {
        Ok(index)
    }
}

/// A By-Wallet search index failed validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum IdentitySearchIndexError {
    /// The index exceeds [`MAX_IDENTITY_SEARCH_INDEX`].
    #[error("Enter an identity index between 0 and {max}, then try again.")]
    TooLarge { max: u32 },
}

/// Decide whether the rolling gap-limited scan should probe `current_index`.
///
/// `highest_found` is the highest index that has produced an identity so far in
/// this scan (`None` if nothing has been found yet).
///
/// - With no hit yet (`None`), probing continues while
///   `current_index < IDENTITY_GAP_LIMIT` — i.e. indices `0..IDENTITY_GAP_LIMIT`.
/// - With a hit at `h` (`Some(h)`), probing continues while
///   `current_index <= h + IDENTITY_GAP_LIMIT`, so each new discovery rolls the
///   window forward by extending `h`.
///
/// In every case probing stops once `current_index` reaches
/// [`IDENTITY_SCAN_HARD_CAP`], so the scan is bounded even if `highest_found`
/// keeps advancing.
pub fn should_continue_scan(current_index: u32, highest_found: Option<u32>) -> bool {
    if current_index >= IDENTITY_SCAN_HARD_CAP {
        return false;
    }
    match highest_found {
        None => current_index < IDENTITY_GAP_LIMIT,
        Some(highest) => current_index <= highest.saturating_add(IDENTITY_GAP_LIMIT),
    }
}

/// Why a discovery pass is running, which decides whether it may re-add an
/// identity the user unloaded from this device.
///
/// Unloading is a per-device decision, so a pass the user did not ask for must
/// not undo it — automatic passes are refused by the unload marker, while a
/// pass the user explicitly started is itself the request to have the identity
/// back and retires the marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryIntent {
    /// Background or side-effect discovery: the boot sweep, an unlock, a wallet
    /// import. Never re-adds an unloaded identity.
    Automatic,
    /// The user asked for identities to be loaded, so an unloaded one is being
    /// asked for back.
    UserRequested,
}

impl DiscoveryIntent {
    /// Whether a pass with this intent may store an identity the user unloaded.
    pub fn may_restore_unloaded(self) -> bool {
        matches!(self, Self::UserRequested)
    }
}

/// Outcome counts of one gap-limited discovery pass over a single wallet.
///
/// `found` is the number of indices that resolved to an on-chain identity;
/// `stored` is how many of those were newly inserted or refreshed in the local
/// database. Only a pass that searched every index it meant to reports one.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DiscoverySummary {
    /// Indices that resolved to an on-chain identity during this pass.
    pub found: u32,
    /// Identities newly stored or refreshed in the local database.
    pub stored: u32,
    /// Confirmed nodes skipped by this scan.
    pub skipped_nodes: u32,
    /// First skipped node, retained for the interactive import handoff.
    pub first_node: Option<(
        dash_sdk::platform::Identifier,
        crate::model::qualified_identity::IdentityType,
    )>,
}

impl DiscoverySummary {
    /// Keep interactive handoff information; background scans remain silent.
    pub fn record_skipped_node(
        &mut self,
        intent: DiscoveryIntent,
        identity_id: dash_sdk::platform::Identifier,
        node_type: crate::model::qualified_identity::IdentityType,
    ) {
        if intent == DiscoveryIntent::UserRequested {
            self.skipped_nodes += 1;
            self.first_node.get_or_insert((identity_id, node_type));
        }
    }
}

#[cfg(test)]
mod node_import_discovery_tests {
    use super::*;
    use crate::model::qualified_identity::IdentityType;
    use dash_sdk::platform::Identifier;

    #[test]
    fn node_import_automatic_discovery_remains_silent() {
        let mut summary = DiscoverySummary::default();
        summary.record_skipped_node(
            DiscoveryIntent::Automatic,
            Identifier::from([42; 32]),
            IdentityType::Evonode,
        );
        assert_eq!(summary, DiscoverySummary::default());
    }

    #[test]
    fn node_import_interactive_discovery_keeps_first_node() {
        let mut summary = DiscoverySummary::default();
        let first = Identifier::from([42; 32]);
        summary.record_skipped_node(DiscoveryIntent::UserRequested, first, IdentityType::Evonode);
        summary.record_skipped_node(
            DiscoveryIntent::UserRequested,
            Identifier::from([43; 32]),
            IdentityType::Masternode,
        );
        assert_eq!(summary.skipped_nodes, 2);
        assert_eq!(summary.first_node, Some((first, IdentityType::Evonode)));
        assert_eq!(summary.stored, 0);
    }
}

/// Whether wallet identity discovery can run its proof-verified lookups now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryReadiness {
    /// Identity lookups can be proof-verified.
    Ready,
    /// Chain sync is running but cannot verify identity lookups yet.
    Syncing,
    /// Chain sync is not running, so readiness will not arrive on its own.
    SyncStopped,
}

impl DiscoveryReadiness {
    /// Classify readiness from whether this network verifies proofs and from
    /// the chain-sync status.
    pub fn assess(proofs_ready: bool, spv_status: SpvStatus) -> Self {
        if proofs_ready {
            Self::Ready
        } else if matches!(
            spv_status,
            SpvStatus::Starting | SpvStatus::Syncing | SpvStatus::Running
        ) {
            Self::Syncing
        } else {
            Self::SyncStopped
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_follows_proofs_then_sync_state() {
        for status in [
            SpvStatus::Idle,
            SpvStatus::Starting,
            SpvStatus::Syncing,
            SpvStatus::Running,
            SpvStatus::Stopping,
            SpvStatus::Stopped,
            SpvStatus::Error,
        ] {
            assert_eq!(
                DiscoveryReadiness::assess(true, status),
                DiscoveryReadiness::Ready,
                "verifiable proofs make discovery ready whatever the sync state ({status:?})",
            );
        }
        for status in [SpvStatus::Starting, SpvStatus::Syncing, SpvStatus::Running] {
            assert_eq!(
                DiscoveryReadiness::assess(false, status),
                DiscoveryReadiness::Syncing,
                "running sync without proofs is still syncing ({status:?})",
            );
        }
        for status in [
            SpvStatus::Idle,
            SpvStatus::Stopping,
            SpvStatus::Stopped,
            SpvStatus::Error,
        ] {
            assert_eq!(
                DiscoveryReadiness::assess(false, status),
                DiscoveryReadiness::SyncStopped,
                "sync that is not running will not become ready by waiting ({status:?})",
            );
        }
    }

    /// Collect every index a scan would probe, given the indices at which an
    /// identity is "found". Mirrors the real loop: start at 0, advance by 1,
    /// extend `highest_found` whenever the current index is a hit.
    fn probed_indices(hits: &[u32]) -> Vec<u32> {
        let mut probed = Vec::new();
        let mut highest_found: Option<u32> = None;
        let mut current = 0u32;
        while should_continue_scan(current, highest_found) {
            probed.push(current);
            if hits.contains(&current) {
                highest_found = Some(highest_found.map_or(current, |h| h.max(current)));
            }
            current += 1;
        }
        probed
    }

    // ── Decision-table tests (the design's `should_continue_scan` checklist) ──
    // These probe the pure function directly with an established `highest_found`,
    // independent of whether a cold scan could organically reach that index.

    #[test]
    fn no_hit_window_is_zero_until_gap_limit() {
        // With nothing found, continue for 0..GAP and stop at GAP.
        for i in 0..IDENTITY_GAP_LIMIT {
            assert!(should_continue_scan(i, None), "index {i} should continue");
        }
        assert!(!should_continue_scan(IDENTITY_GAP_LIMIT, None));
    }

    #[test]
    fn hit_at_zero_extends_to_five() {
        // Found at 0 ⇒ probe through 0+5=5 inclusive, stop at 6.
        assert!(should_continue_scan(5, Some(0)));
        assert!(!should_continue_scan(6, Some(0)));
    }

    #[test]
    fn hit_at_seven_extends_to_twelve() {
        // Found at 7 ⇒ probe through 7+5=12 inclusive, stop at 13.
        assert!(should_continue_scan(12, Some(7)));
        assert!(!should_continue_scan(13, Some(7)));
    }

    #[test]
    fn hits_at_zero_and_twelve_roll_to_seventeen() {
        // Window seeded by the latest hit at 12 ⇒ probe through 12+5=17.
        assert!(should_continue_scan(17, Some(12)));
        assert!(!should_continue_scan(18, Some(12)));
    }

    // ── Rolling-simulation tests (the loop the backend actually runs) ──────────

    #[test]
    fn empty_wallet_stops_at_gap_limit() {
        // No hits: probe 0..GAP, then stop.
        assert_eq!(probed_indices(&[]), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn hit_at_zero_scans_to_gap_limit() {
        // Found at 0 ⇒ window is 0..=0+5, probe 0..=5.
        assert_eq!(probed_indices(&[0]), vec![0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn rolling_chain_extends_window_past_static_range() {
        // A chain of hits inside each rolling window reaches index 8 — proving
        // the lookahead finds identities a static `0..=5` scan would miss.
        let probed = probed_indices(&[3, 8]);
        assert!(
            probed.contains(&8),
            "rolling window must reach the hit at 8"
        );
        assert_eq!(*probed.last().unwrap(), 13, "8+5 closes the window at 13");
    }

    #[test]
    fn hard_cap_clamps_a_pathological_always_found_scan() {
        // Every index is a hit ⇒ the rolling window never closes, but the hard
        // cap stops the scan at IDENTITY_SCAN_HARD_CAP exclusive.
        let all_hits: Vec<u32> = (0..200).collect();
        let probed = probed_indices(&all_hits);
        assert_eq!(probed.len() as u32, IDENTITY_SCAN_HARD_CAP);
        assert_eq!(*probed.last().unwrap(), IDENTITY_SCAN_HARD_CAP - 1);
    }

    #[test]
    fn stops_exactly_at_hard_cap_boundary() {
        assert!(should_continue_scan(
            IDENTITY_SCAN_HARD_CAP - 1,
            Some(u32::MAX)
        ));
        assert!(!should_continue_scan(
            IDENTITY_SCAN_HARD_CAP,
            Some(u32::MAX)
        ));
    }

    #[test]
    fn high_seed_never_overflows() {
        // A pre-existing identity at u32::MAX must not panic via overflow in the
        // `highest + GAP` arithmetic; the hard cap stops it regardless.
        assert!(!should_continue_scan(
            IDENTITY_SCAN_HARD_CAP,
            Some(u32::MAX)
        ));
    }

    #[test]
    fn validate_search_index_accepts_in_range_rejects_beyond_cap() {
        assert_eq!(validate_search_index(0), Ok(0));
        assert_eq!(
            validate_search_index(MAX_IDENTITY_SEARCH_INDEX),
            Ok(MAX_IDENTITY_SEARCH_INDEX)
        );
        assert_eq!(
            validate_search_index(MAX_IDENTITY_SEARCH_INDEX + 1),
            Err(IdentitySearchIndexError::TooLarge {
                max: MAX_IDENTITY_SEARCH_INDEX
            })
        );
        assert!(validate_search_index(u32::MAX).is_err());
    }
}
