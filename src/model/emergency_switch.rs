//! Emergency switches (protocol version 16), as the Masternodes ▸ Emergency
//! switches segment words them: what each switch stops, the steps a share of
//! the evonodes takes, and what one evonode's vote would change.
//!
//! Nothing here decides a rule of the feature:
//!
//! - Which switches exist comes from the SDK's snapshot, which lists
//!   `EmergencySwitch::existing` at the protocol version of the block that
//!   answered. No switch is listed here, so a newer SDK brings its new
//!   switches with no change in this module.
//! - What a status means (running, paused until when, off, and off winning over
//!   a pause that has not ended) is `EmergencySwitchStatus::effect_at`, which
//!   the snapshot already applied at the answering block's time.
//! - What a share of the evonodes does is `EmergencySwitchStatus::advance`.
//!   What a vote would change is answered by asking `advance` about the counts
//!   the vote leaves, never by comparing shares here.
//! - The shares and pause lengths shown are read from the protocol version's
//!   `SystemLimits`.
//!
//! Pure and stateless: no network, no storage, no `AppContext`.

use std::borrow::Cow;

use dash_sdk::dpp::ProtocolError;
use dash_sdk::dpp::version::PlatformVersion;
pub use dash_sdk::platform::emergency_switches::{
    EmergencySwitch, EmergencySwitchEffect, EmergencySwitchFlip, EmergencySwitchSnapshot,
    EmergencySwitchSnapshotEntry, EmergencySwitchStatus,
};

use crate::model::datetime::local_date_time_from_unix_millis;

const MINUTE_MS: u64 = 60 * 1000;
const HOUR_MS: u64 = 60 * MINUTE_MS;
const DAY_MS: u64 = 24 * HOUR_MS;

/// Where a network stands on emergency switches.
#[derive(Debug, Clone, PartialEq)]
pub enum EmergencySwitchesRead {
    /// The network runs a protocol version that has no emergency switches.
    NotActive {
        /// The protocol version the network proved it runs.
        protocol_version: u32,
    },
    /// Every switch the network has, at the block that answered.
    Active(EmergencySwitchSnapshot),
}

impl EmergencySwitchesRead {
    /// The read of `snapshot`. A snapshot that lists no switch was answered at
    /// a protocol version that has none.
    pub fn from_snapshot(snapshot: EmergencySwitchSnapshot) -> Self {
        if snapshot.switches().is_empty() {
            Self::NotActive {
                protocol_version: snapshot.protocol_version(),
            }
        } else {
            Self::Active(snapshot)
        }
    }
}

/// The protocol version whose limits apply to `snapshot`: the answering
/// block's, or the newest this build knows when the block's is newer, which is
/// how the SDK reads such an answer.
pub fn snapshot_platform_version(snapshot: &EmergencySwitchSnapshot) -> &'static PlatformVersion {
    PlatformVersion::get(snapshot.protocol_version()).unwrap_or_else(|_| PlatformVersion::latest())
}

/// The words for one switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchCopy {
    /// The feature the switch stops, as a title.
    pub title: Cow<'static, str>,
    /// What flipping the switch stops, in one or two sentences.
    pub stops: Cow<'static, str>,
    /// What else turning the feature off means, when there is more to know.
    pub off_warning: Option<&'static str>,
}

/// Said of a switch that stops a key type identities sign with: an identity
/// with no key of another type can then sign nothing at all.
const SIGNING_KEY_TYPE_OFF_WARNING: &str = "Once this feature is off, an identity whose keys are all of this type can no longer sign anything, not even the update that would add a key of another type. Only a later protocol version can give it a way back.";

/// The words for `switch`. A switch this build has no words for (one a newer
/// SDK knows) is titled by its technical name and still listed and voted on.
pub fn switch_copy(switch: EmergencySwitch) -> SwitchCopy {
    match known_switch_copy(switch) {
        Some((title, stops, off_warning)) => SwitchCopy {
            title: Cow::Borrowed(title),
            stops: Cow::Borrowed(stops),
            off_warning,
        },
        None => SwitchCopy {
            title: Cow::Owned(switch.to_string()),
            stops: Cow::Owned(format!(
                "This version of Dash Evo Tool has no description of this switch. Look it up by its technical name, {name}.",
                name = switch
            )),
            off_warning: None,
        },
    }
}

/// The switch's technical name, the name the protocol and other tools use.
pub fn technical_name(switch: EmergencySwitch) -> String {
    switch.to_string()
}

/// Title, what it stops, and the off warning of each switch this build has
/// words for. The words come from the switch's documentation in `rs-dpp` and
/// the emergency switch chapter of the Platform book.
#[allow(
    unreachable_patterns,
    reason = "The SDK's list of switches grows with protocol versions. A switch added after this build's words falls through to its technical name instead of failing the build."
)]
fn known_switch_copy(
    switch: EmergencySwitch,
) -> Option<(&'static str, &'static str, Option<&'static str>)> {
    Some(match switch {
        EmergencySwitch::StopTransfersToCore => (
            "Withdrawals to Dash Core",
            "Stops every withdrawal to Dash Core: from identities, from Platform addresses and from the shielded pool. Withdrawals already queued wait. A transaction Dash Core already holds is not recalled.",
            None,
        ),
        EmergencySwitch::PlatformAddressSpends => (
            "Spending from P2PKH and P2SH Platform addresses",
            "Stops everything that spends from a P2PKH or P2SH Platform address. Spending from post-quantum addresses is stopped by the switch of each key type instead.",
            None,
        ),
        EmergencySwitch::KeyTypeEcdsaSecp256k1 => (
            "ECDSA secp256k1 identity keys",
            "Stops everything signed with an ECDSA secp256k1 identity key, and adding such a key.",
            Some(SIGNING_KEY_TYPE_OFF_WARNING),
        ),
        EmergencySwitch::KeyTypeBls12381 => (
            "BLS12-381 identity keys",
            "Stops everything signed with a BLS12-381 identity key, and adding such a key. Quorum signatures, ChainLocks and InstantSend locks are not affected.",
            Some(SIGNING_KEY_TYPE_OFF_WARNING),
        ),
        EmergencySwitch::KeyTypeEcdsaHash160 => (
            "ECDSA hash160 identity keys",
            "Stops everything signed with an ECDSA hash160 identity key, and adding such a key. Votes on emergency switches are not stopped, so masternode voting keys can still vote.",
            Some(SIGNING_KEY_TYPE_OFF_WARNING),
        ),
        EmergencySwitch::KeyTypeBip13ScriptHash => (
            "BIP13 script hash identity keys",
            "Stops adding a BIP13 script hash key to an identity. These keys sign nothing.",
            None,
        ),
        EmergencySwitch::KeyTypeEddsa25519Hash160 => (
            "EdDSA 25519 hash160 identity keys",
            "Stops adding an EdDSA 25519 hash160 key to an identity. These keys sign nothing.",
            None,
        ),
        EmergencySwitch::ShieldedPools => (
            "Shielded pools",
            "Stops everything that moves value into, inside or out of a shielded pool, for Dash credits and for every token. Notes already in a pool stay there, and wallets keep syncing.",
            None,
        ),
        EmergencySwitch::AssetLockFunding => (
            "Funding from Dash Core",
            "Stops everything funded by an asset lock: creating or topping up an identity, funding Platform addresses and shielding from Dash Core. A refused asset lock is not used up. Credits already on Platform keep moving.",
            None,
        ),
        EmergencySwitch::KeyTypeMlDsa65 => (
            "ML-DSA-65 keys",
            "Stops everything signed with an ML-DSA-65 identity key, adding such a key, and spending from a post-quantum Platform address with such a key.",
            Some(SIGNING_KEY_TYPE_OFF_WARNING),
        ),
        EmergencySwitch::KeyTypeMlKem768 => (
            "ML-KEM-768 identity keys",
            "Stops adding an ML-KEM-768 key to an identity. These keys sign nothing, and keys already registered stay readable.",
            None,
        ),
        EmergencySwitch::KeyTypeMlKem1024 => (
            "ML-KEM-1024 identity keys",
            "Stops adding an ML-KEM-1024 key to an identity. These keys sign nothing, and keys already registered stay readable.",
            None,
        ),
        EmergencySwitch::KeyTypeSlhDsaSha2128s => (
            "SLH-DSA-SHA2-128s keys",
            "Stops everything signed with an SLH-DSA-SHA2-128s identity key, adding such a key, and spending from a post-quantum Platform address with such a key.",
            Some(SIGNING_KEY_TYPE_OFF_WARNING),
        ),
        EmergencySwitch::KeyTypeMlDsa65Hash256 => (
            "ML-DSA-65 hash256 identity keys",
            "Stops everything signed with an ML-DSA-65 hash256 identity key, and adding such a key.",
            Some(SIGNING_KEY_TYPE_OFF_WARNING),
        ),
        EmergencySwitch::KeyTypeEcdsaP384 => (
            "ECDSA P-384 identity keys",
            "Stops everything signed with an ECDSA P-384 identity key, and adding such a key.",
            Some(SIGNING_KEY_TYPE_OFF_WARNING),
        ),
        EmergencySwitch::KeyTypeMlDsa65EcdsaP384 => (
            "Combined ML-DSA-65 and ECDSA P-384 keys",
            "Stops everything signed with a combined ML-DSA-65 and ECDSA P-384 identity key, adding such a key, and spending from a post-quantum Platform address with such a key.",
            Some(SIGNING_KEY_TYPE_OFF_WARNING),
        ),
        EmergencySwitch::KeyTypeMlDsa44 => (
            "ML-DSA-44 identity keys",
            "Stops everything signed with an ML-DSA-44 identity key, and adding such a key.",
            Some(SIGNING_KEY_TYPE_OFF_WARNING),
        ),
        _ => return None,
    })
}

/// The one-word state of a switch's feature, for its badge.
pub fn effect_badge(effect: EmergencySwitchEffect) -> &'static str {
    match effect {
        EmergencySwitchEffect::Allowed => "Running",
        EmergencySwitchEffect::Paused { .. } => "Paused",
        EmergencySwitchEffect::Off { .. } => "Off",
    }
}

/// What a switch does to its feature, as one or two sentences.
pub fn effect_sentence(effect: EmergencySwitchEffect) -> String {
    match effect {
        EmergencySwitchEffect::Allowed => "The feature is running.".to_owned(),
        EmergencySwitchEffect::Paused { until_ms } => format!(
            "The feature is paused until {until}.",
            until = local_date_time_from_unix_millis(until_ms)
        ),
        EmergencySwitchEffect::Off { since_ms } => format!(
            "The feature is off for good since {since}. No vote can turn it back on; only a later protocol version can.",
            since = local_date_time_from_unix_millis(since_ms)
        ),
    }
}

/// How many evonodes have flipped a switch, as one sentence.
///
/// The network keeps no count for a switch until the block after its first
/// flip: a block counts the switches before it applies its own votes. So a
/// switch with no count may already have a flip; the sentence says only that
/// none is counted. The count of a switch that is off is the one from the
/// block that turned it off.
pub fn tally_sentence(status: &EmergencySwitchStatus) -> String {
    let flipped = status.flipped_evonodes();
    let total = status.total_evonodes();
    if total == 0 {
        return "No flip of this switch has been counted. The network counts a switch from the block after its first flip.".to_owned();
    }
    let percent = percent_label(flipped, total);
    if status.is_off() {
        return format!(
            "When it turned off, {flipped} of {total} evonodes had flipped it ({percent})."
        );
    }
    match flipped {
        0 => format!("None of {total} evonodes has it flipped now."),
        1 => format!("Flipped by 1 of {total} evonodes ({percent})."),
        _ => format!("Flipped by {flipped} of {total} evonodes ({percent})."),
    }
}

/// `part` of `whole` as a percentage with at most one decimal. Cut, never
/// rounded up, so it never reads as a share that has not been reached.
pub fn percent_label(part: u32, whole: u32) -> String {
    if whole == 0 {
        return "0%".to_owned();
    }
    let permille = u64::from(part) * 1000 / u64::from(whole);
    let (whole_percent, tenth) = (permille / 10, permille % 10);
    if tenth == 0 {
        format!("{whole_percent}%")
    } else {
        format!("{whole_percent}.{tenth}%")
    }
}

/// A share of the evonodes as a fraction, such as `1/4`.
pub fn share_label(numerator: u32, denominator: u32) -> String {
    format!("{numerator}/{denominator}")
}

/// A length of time in its largest whole unit: `1 hour`, `6 hours`, `10 days`.
pub fn duration_label(duration_ms: u64) -> String {
    if duration_ms >= DAY_MS && duration_ms.is_multiple_of(DAY_MS) {
        match duration_ms / DAY_MS {
            1 => "1 day".to_owned(),
            days => format!("{days} days"),
        }
    } else if duration_ms >= HOUR_MS && duration_ms.is_multiple_of(HOUR_MS) {
        match duration_ms / HOUR_MS {
            1 => "1 hour".to_owned(),
            hours => format!("{hours} hours"),
        }
    } else {
        match (duration_ms / MINUTE_MS).max(1) {
            1 => "1 minute".to_owned(),
            minutes => format!("{minutes} minutes"),
        }
    }
}

/// What reaching a step does to the feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    /// The feature is paused for this long, from the block that reaches it.
    Pause { duration_ms: u64 },
    /// The feature goes off for good.
    Off,
}

impl StepOutcome {
    /// What the step does, as a short phrase for a table cell.
    pub fn label(self) -> String {
        match self {
            Self::Pause { duration_ms } => format!(
                "Paused for {duration}",
                duration = duration_label(duration_ms)
            ),
            Self::Off => "Off for good".to_owned(),
        }
    }
}

/// How many evonodes the network counts a switch's flips against, from the
/// snapshot: every block advances each switch that has a status and is not
/// off against the same count of evonodes that are not banned
/// (`evaluate_emergency_switches_v0` in Drive), so any such switch tells it.
/// `None` when the network has counted no switch yet; the SDK does not report
/// the count otherwise (dashpay/platform#7045).
pub fn counted_evonodes(snapshot: &EmergencySwitchSnapshot) -> Option<u32> {
    snapshot
        .switches()
        .iter()
        .map(EmergencySwitchSnapshotEntry::status)
        .filter(|status| !status.is_off())
        .map(EmergencySwitchStatus::total_evonodes)
        .filter(|total| *total > 0)
        .max()
}

/// The status a switch is counted from: its own when the network has counted
/// it; otherwise, when `counted_evonodes` is known, the status `advance` gives
/// a switch nobody has flipped among that many evonodes.
fn counting_status(
    status: &EmergencySwitchStatus,
    counted_evonodes: Option<u32>,
    block_time_ms: u64,
    platform_version: &PlatformVersion,
) -> Result<EmergencySwitchStatus, Box<ProtocolError>> {
    match counted_evonodes {
        Some(total) if status.total_evonodes() == 0 && !status.is_off() => {
            Ok(status.advance(0, total, block_time_ms, platform_version)?)
        }
        _ => Ok(status.clone()),
    }
}

/// One step of a switch: a share of the evonodes and what reaching it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchStep {
    /// The numerator of the share of the evonodes that reaches the step.
    pub numerator: u32,
    /// The denominator of that share.
    pub denominator: u32,
    /// What reaching it does.
    pub outcome: StepOutcome,
    /// Whether this switch has taken the step. Each pause step is taken once at
    /// most, ever.
    pub taken: bool,
    /// The fewest flipped evonodes that reach the step, out of the evonodes the
    /// network counts. `None` while it has counted none.
    pub evonodes_needed: Option<u32>,
}

/// The steps of a switch in `status`, in rising order of their share: each
/// pause of the protocol version's `SystemLimits`, then off.
///
/// Whether a step is taken is read from the status. How many flips reach a
/// step is found by asking [`EmergencySwitchStatus::advance`] which counts
/// reach it, so the shares are compared only where the protocol compares them.
/// A switch the network has not counted is measured against
/// `counted_evonodes` ([`counted_evonodes`]) when known.
///
/// # Errors
///
/// A [`ProtocolError`] when `platform_version` has no emergency switches.
pub fn switch_steps(
    status: &EmergencySwitchStatus,
    counted_evonodes: Option<u32>,
    block_time_ms: u64,
    platform_version: &PlatformVersion,
) -> Result<Vec<SwitchStep>, Box<ProtocolError>> {
    let limits = &platform_version.system_limits;
    let total = counting_status(status, counted_evonodes, block_time_ms, platform_version)?
        .total_evonodes();
    let mut steps = Vec::with_capacity(limits.emergency_switch_pause_tiers.len() + 1);
    for (index, tier) in limits.emergency_switch_pause_tiers.iter().enumerate() {
        steps.push(SwitchStep {
            numerator: tier.share_numerator,
            denominator: tier.share_denominator,
            outcome: StepOutcome::Pause {
                duration_ms: tier.pause_duration_ms,
            },
            taken: index < usize::from(status.pause_tiers_fired()),
            evonodes_needed: fewest_flips_reaching(
                total,
                |advanced| usize::from(advanced.pause_tiers_fired()) > index,
                block_time_ms,
                platform_version,
            )?,
        });
    }
    steps.push(SwitchStep {
        numerator: limits.emergency_switch_off_share_numerator,
        denominator: limits.emergency_switch_off_share_denominator,
        outcome: StepOutcome::Off,
        taken: status.is_off(),
        evonodes_needed: fewest_flips_reaching(
            total,
            EmergencySwitchStatus::is_off,
            block_time_ms,
            platform_version,
        )?,
    });
    Ok(steps)
}

/// The fewest of `total` evonodes whose flips, advanced from a switch nobody
/// voted on, give a status that `reached` accepts. `None` when `total` is zero
/// or no count reaches it.
///
/// `advance` only ever reaches more as more evonodes flip, so a binary search
/// over the counts finds the fewest.
fn fewest_flips_reaching(
    total: u32,
    reached: impl Fn(&EmergencySwitchStatus) -> bool,
    block_time_ms: u64,
    platform_version: &PlatformVersion,
) -> Result<Option<u32>, Box<ProtocolError>> {
    if total == 0 {
        return Ok(None);
    }
    let reaches = |flipped: u32| -> Result<bool, Box<ProtocolError>> {
        Ok(reached(&EmergencySwitchStatus::default().advance(
            flipped,
            total,
            block_time_ms,
            platform_version,
        )?))
    };
    if !reaches(total)? {
        return Ok(None);
    }
    if reaches(0)? {
        return Ok(Some(0));
    }
    // `low` never reaches, `high` always does.
    let (mut low, mut high) = (0, total);
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        if reaches(middle)? {
            high = middle;
        } else {
            low = middle;
        }
    }
    Ok(Some(high))
}

/// The step a switch takes next and how many more flips reach it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NextStep {
    /// The step.
    pub step: SwitchStep,
    /// How many more evonodes must flip the switch to reach it.
    pub more_flips: u32,
}

/// What one more flip would do, counted at the next block with nothing else
/// changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlipConsequence {
    /// The feature is already off for good; no vote changes it.
    AlreadyOff,
    /// The network has counted no switch yet, so this read cannot say how
    /// many evonodes the flip is measured against. On a network of very few
    /// evonodes one flip can pause the feature or turn it off.
    CountUnknown,
    /// The flip reaches no new step.
    NoNewStep {
        /// Evonodes that would have the switch flipped.
        flipped: u32,
        /// Evonodes the network counts.
        total: u32,
        /// The step after it, when the count is known and one is left.
        next: Option<NextStep>,
    },
    /// The flip reaches a pause step: the feature is paused until `until_ms`.
    Pauses {
        flipped: u32,
        total: u32,
        /// When the pause would end, counted from the block this read answered
        /// at; the real pause runs from the block that counts the vote.
        until_ms: u64,
    },
    /// The flip reaches the off step: the feature goes off for good.
    TurnsOff { flipped: u32, total: u32 },
}

/// What one more flip of a switch in `status` would do, asked of
/// [`EmergencySwitchStatus::advance`] at the answering block's time. A switch
/// the network has not counted is measured against `counted_evonodes`
/// ([`counted_evonodes`]) when known.
///
/// # Errors
///
/// A [`ProtocolError`] when `platform_version` has no emergency switches.
pub fn flip_consequence(
    status: &EmergencySwitchStatus,
    counted_evonodes: Option<u32>,
    block_time_ms: u64,
    platform_version: &PlatformVersion,
) -> Result<FlipConsequence, Box<ProtocolError>> {
    if status.is_off() {
        return Ok(FlipConsequence::AlreadyOff);
    }
    let status = &counting_status(status, counted_evonodes, block_time_ms, platform_version)?;
    let total = status.total_evonodes();
    if total == 0 {
        return Ok(FlipConsequence::CountUnknown);
    }
    let flipped = status.flipped_evonodes().saturating_add(1).min(total);
    let after = status.advance(flipped, total, block_time_ms, platform_version)?;
    if after.is_off() {
        return Ok(FlipConsequence::TurnsOff { flipped, total });
    }
    if after.pause_tiers_fired() > status.pause_tiers_fired()
        && let EmergencySwitchEffect::Paused { until_ms } = after.effect_at(block_time_ms)
    {
        return Ok(FlipConsequence::Pauses {
            flipped,
            total,
            until_ms,
        });
    }
    let next = switch_steps(&after, None, block_time_ms, platform_version)?
        .into_iter()
        .find(|step| !step.taken)
        .and_then(|step| {
            step.evonodes_needed.map(|needed| NextStep {
                step,
                more_flips: needed.saturating_sub(flipped),
            })
        });
    Ok(FlipConsequence::NoNewStep {
        flipped,
        total,
        next,
    })
}

/// What one more flip would do, as the sentence a confirmation shows.
/// `block_time_ms` is the answering block's time, which a pause end is counted
/// from.
pub fn flip_consequence_sentence(
    consequence: FlipConsequence,
    title: &str,
    block_time_ms: u64,
) -> String {
    match consequence {
        FlipConsequence::AlreadyOff => {
            format!("{title} is already off for good. No vote changes it.")
        }
        FlipConsequence::CountUnknown => "The network has not counted the evonodes for any switch yet, so this tool cannot tell what your vote changes. On a network with many evonodes one flip changes nothing, but on a very small one it can pause the feature or turn it off for good.".to_owned(),
        FlipConsequence::NoNewStep {
            flipped,
            total,
            next: Some(next),
        } => format!(
            "{flipped} of {total} evonodes will have flipped it. Nothing changes yet: {more} more flips are needed to reach {share} of the evonodes, where it becomes: {outcome}.",
            more = next.more_flips,
            share = share_label(next.step.numerator, next.step.denominator),
            outcome = next.step.outcome.label().to_lowercase(),
        ),
        FlipConsequence::NoNewStep {
            flipped,
            total,
            next: None,
        } => format!(
            "{flipped} of {total} evonodes will have flipped it. This reaches no new step."
        ),
        FlipConsequence::Pauses {
            flipped,
            total,
            until_ms,
        } => format!(
            "{flipped} of {total} evonodes will have flipped it. That reaches a pause step: {title} pauses for every user of the network for about {duration}, from the next block.",
            duration = duration_label(until_ms.saturating_sub(block_time_ms)),
        ),
        FlipConsequence::TurnsOff { flipped, total } => format!(
            "{flipped} of {total} evonodes will have flipped it. That reaches the last step: {title} turns off for good for every user of the network, from the next block. Only a later protocol version can turn it back on."
        ),
    }
}

/// What withdrawing one flip would leave, as the sentence a confirmation
/// shows. Steps already taken are never undone. While the feature is paused
/// the network refuses a withdrawal, so this one would not lower the count;
/// other evonodes' flips still move it.
pub fn withdraw_consequence_sentence(
    status: &EmergencySwitchStatus,
    effect: EmergencySwitchEffect,
) -> String {
    let total = status.total_evonodes();
    if matches!(effect, EmergencySwitchEffect::Paused { .. }) {
        let flipped = status.flipped_evonodes();
        return format!(
            "The network refuses withdrawals while the feature is paused. Your withdrawal would not reduce the current count of {flipped} of {total} evonodes."
        );
    }
    if total == 0 {
        return "Your flip is withdrawn. Steps already taken are not undone, and each pause happens at most once.".to_owned();
    }
    let flipped = status.flipped_evonodes().saturating_sub(1);
    format!(
        "{flipped} of {total} evonodes will have flipped it. Steps already taken are not undone, and each pause happens at most once."
    )
}

/// What to offer an evonode for one switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoteOffer {
    /// The feature is off for good: no vote changes it.
    NoVote,
    /// The evonode does not have the switch flipped: offer the flip.
    Flip,
    /// The evonode has the switch flipped: offer to withdraw it.
    Withdraw,
}

/// What to offer an evonode whose own vote on a switch, as read from the
/// network, is `own` (`None` when it never voted), on a switch whose feature
/// is in `effect`. Nothing is offered before the evonode's vote is read.
pub fn vote_offer(effect: EmergencySwitchEffect, own: Option<EmergencySwitchFlip>) -> VoteOffer {
    if matches!(effect, EmergencySwitchEffect::Off { .. }) {
        return VoteOffer::NoVote;
    }
    match own {
        Some(flip) if flip.flipped() => VoteOffer::Withdraw,
        _ => VoteOffer::Flip,
    }
}

/// An evonode's own vote on a switch, as one sentence. `limit` is how many
/// times the protocol version lets an evonode change its vote on one switch.
pub fn own_vote_sentence(own: Option<EmergencySwitchFlip>, limit: u16) -> String {
    match own {
        None => "This evonode has not voted on this switch.".to_owned(),
        Some(flip) if flip.flipped() => format!(
            "This evonode has flipped this switch. It has changed its vote {changes} of {limit} allowed times.",
            changes = flip.changes()
        ),
        Some(flip) => format!(
            "This evonode has withdrawn its flip of this switch. It has changed its vote {changes} of {limit} allowed times.",
            changes = flip.changes()
        ),
    }
}

/// How many times the protocol version lets an evonode change its vote on one
/// switch, its first flip included.
pub fn flip_change_limit(platform_version: &PlatformVersion) -> u16 {
    platform_version
        .system_limits
        .max_emergency_switch_flip_changes_per_evonode
}

/// The switches of a snapshot whose feature is off, and those paused, in the
/// snapshot's order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Incidents {
    pub off: Vec<EmergencySwitch>,
    pub paused: Vec<EmergencySwitch>,
}

impl Incidents {
    /// The incidents of `snapshot`, from each switch's effect.
    pub fn of(snapshot: &EmergencySwitchSnapshot) -> Self {
        let mut incidents = Self::default();
        for entry in snapshot.switches() {
            match entry.effect() {
                EmergencySwitchEffect::Off { .. } => incidents.off.push(entry.switch()),
                EmergencySwitchEffect::Paused { .. } => incidents.paused.push(entry.switch()),
                EmergencySwitchEffect::Allowed => {}
            }
        }
        incidents
    }

    /// How many switches stop their feature.
    pub fn count(&self) -> usize {
        self.off.len() + self.paused.len()
    }

    /// The sentences that sum the incidents up: one when all is well,
    /// otherwise one for what is off and one for what is paused.
    pub fn sentences(&self, switch_count: usize) -> Vec<String> {
        if self.count() == 0 {
            return vec![format!(
                "All {switch_count} features are running. No switch is paused or off."
            )];
        }
        let titles = |switches: &[EmergencySwitch]| {
            switches
                .iter()
                .map(|switch| switch_copy(*switch).title.into_owned())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut sentences = Vec::new();
        match self.off.len() {
            0 => {}
            1 => sentences.push(format!("Off for good: {list}.", list = titles(&self.off))),
            count => sentences.push(format!(
                "{count} features are off for good: {list}.",
                list = titles(&self.off)
            )),
        }
        match self.paused.len() {
            0 => {}
            1 => sentences.push(format!("Paused: {list}.", list = titles(&self.paused))),
            count => sentences.push(format!(
                "{count} features are paused: {list}.",
                list = titles(&self.paused)
            )),
        }
        sentences
    }
}

/// The entries of `snapshot` with every feature that is stopped first: off,
/// then paused, then running, each in the snapshot's order.
pub fn entries_incidents_first(
    snapshot: &EmergencySwitchSnapshot,
) -> Vec<&EmergencySwitchSnapshotEntry> {
    let rank = |entry: &&EmergencySwitchSnapshotEntry| match entry.effect() {
        EmergencySwitchEffect::Off { .. } => 0,
        EmergencySwitchEffect::Paused { .. } => 1,
        EmergencySwitchEffect::Allowed => 2,
    };
    let mut entries: Vec<_> = snapshot.switches().iter().collect();
    entries.sort_by_key(rank);
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use dash_sdk::dapi_grpc::platform::v0::ResponseMetadata;
    use dash_sdk::dpp::version::feature_initial_protocol_versions::EMERGENCY_SWITCHES_INITIAL_PROTOCOL_VERSION;
    use dash_sdk::platform::emergency_switches::EmergencySwitchStatuses;

    const NOW: u64 = 1_800_000_000_000;

    fn latest() -> &'static PlatformVersion {
        PlatformVersion::latest()
    }

    /// A status the network leaves after `flipped` of `total` evonodes flipped
    /// a switch nobody had voted on, in a block at [`NOW`].
    fn advanced(flipped: u32, total: u32) -> EmergencySwitchStatus {
        EmergencySwitchStatus::default()
            .advance(flipped, total, NOW, latest())
            .expect("advances")
    }

    fn snapshot_with(
        statuses: Vec<(EmergencySwitch, EmergencySwitchStatus)>,
        protocol_version: u32,
    ) -> EmergencySwitchSnapshot {
        EmergencySwitchSnapshot::new(
            Some(EmergencySwitchStatuses(statuses.into_iter().collect())),
            &ResponseMetadata {
                height: 1234,
                time_ms: NOW,
                protocol_version,
                ..Default::default()
            },
        )
        .expect("a known protocol version")
    }

    #[test]
    fn a_snapshot_below_the_first_version_with_switches_reads_as_not_active() {
        let below = EMERGENCY_SWITCHES_INITIAL_PROTOCOL_VERSION - 1;
        assert_eq!(
            EmergencySwitchesRead::from_snapshot(snapshot_with(vec![], below)),
            EmergencySwitchesRead::NotActive {
                protocol_version: below
            }
        );
        let active = snapshot_with(vec![], latest().protocol_version);
        assert!(matches!(
            EmergencySwitchesRead::from_snapshot(active),
            EmergencySwitchesRead::Active(_)
        ));
    }

    /// Every switch the SDK lists has words, and no two share a title.
    #[test]
    fn every_switch_of_the_latest_version_has_its_own_words() {
        let switches = EmergencySwitch::existing(latest()).expect("a known version");
        let mut titles = std::collections::BTreeSet::new();
        for switch in switches {
            assert!(
                known_switch_copy(*switch).is_some(),
                "{switch} has no words in this build"
            );
            let copy = switch_copy(*switch);
            assert!(
                titles.insert(copy.title.clone()),
                "{} is used twice",
                copy.title
            );
            assert!(copy.stops.ends_with('.'), "{switch}: a whole sentence");
        }
    }

    #[test]
    fn percentages_are_cut_never_rounded_up() {
        assert_eq!(percent_label(0, 4), "0%");
        assert_eq!(percent_label(1, 4), "25%");
        assert_eq!(percent_label(2, 3), "66.6%");
        assert_eq!(percent_label(249, 1000), "24.9%");
        assert_eq!(percent_label(2499, 10000), "24.9%");
        assert_eq!(percent_label(1, 0), "0%");
    }

    #[test]
    fn durations_use_their_largest_whole_unit() {
        assert_eq!(duration_label(HOUR_MS), "1 hour");
        assert_eq!(duration_label(6 * HOUR_MS), "6 hours");
        assert_eq!(duration_label(10 * DAY_MS), "10 days");
        assert_eq!(duration_label(DAY_MS), "1 day");
        assert_eq!(duration_label(90 * MINUTE_MS), "90 minutes");
        assert_eq!(duration_label(1), "1 minute");
    }

    /// The steps are the protocol version's pause tiers and its off share.
    #[test]
    fn the_steps_follow_the_protocol_versions_limits() {
        let limits = &latest().system_limits;
        let steps =
            switch_steps(&EmergencySwitchStatus::default(), None, NOW, latest()).expect("steps");
        assert_eq!(steps.len(), limits.emergency_switch_pause_tiers.len() + 1);
        for (step, tier) in steps.iter().zip(&limits.emergency_switch_pause_tiers) {
            assert_eq!(
                (step.numerator, step.denominator, step.outcome),
                (
                    tier.share_numerator,
                    tier.share_denominator,
                    StepOutcome::Pause {
                        duration_ms: tier.pause_duration_ms
                    }
                )
            );
            assert!(!step.taken);
            assert_eq!(step.evonodes_needed, None, "nobody counted yet");
        }
        let off = steps.last().expect("the off step");
        assert_eq!(off.outcome, StepOutcome::Off);
        assert_eq!(
            (off.numerator, off.denominator),
            (
                limits.emergency_switch_off_share_numerator,
                limits.emergency_switch_off_share_denominator
            )
        );
    }

    /// The evonodes a step needs are the fewest that `advance` lets reach it:
    /// one fewer does not.
    #[test]
    fn the_evonodes_a_step_needs_are_the_fewest_advance_accepts() {
        for total in [1, 2, 3, 4, 7, 100, 101, 487, 1000] {
            let status = advanced(0, total);
            let steps = switch_steps(&status, None, NOW, latest()).expect("steps");
            for (index, step) in steps.iter().enumerate() {
                let needed = step.evonodes_needed.expect("a counted network");
                let reaches = |flipped: u32| {
                    let after = advanced(flipped, total);
                    match step.outcome {
                        StepOutcome::Off => after.is_off(),
                        StepOutcome::Pause { .. } => usize::from(after.pause_tiers_fired()) > index,
                    }
                };
                assert!(reaches(needed), "{needed} of {total} reaches step {index}");
                assert!(
                    needed == 0 || !reaches(needed - 1),
                    "{} of {total} must not reach step {index}",
                    needed - 1
                );
            }
        }
        // The shares of protocol version 16 on 100 evonodes.
        let needed: Vec<_> = switch_steps(&advanced(0, 100), None, NOW, latest())
            .expect("steps")
            .iter()
            .map(|step| step.evonodes_needed)
            .collect();
        assert_eq!(needed, vec![Some(25), Some(50), Some(67), Some(75)]);
    }

    #[test]
    fn taken_steps_are_read_from_the_status() {
        let half = advanced(50, 100);
        let taken: Vec<_> = switch_steps(&half, None, NOW, latest())
            .expect("steps")
            .iter()
            .map(|step| step.taken)
            .collect();
        assert_eq!(taken, vec![true, true, false, false]);
        let off = advanced(75, 100);
        assert!(
            switch_steps(&off, None, NOW, latest())
                .expect("steps")
                .iter()
                .all(|step| step.taken)
        );
    }

    #[test]
    fn a_flip_with_no_count_anywhere_has_nothing_to_measure_against() {
        let consequence =
            flip_consequence(&EmergencySwitchStatus::default(), None, NOW, latest()).expect("asks");
        assert_eq!(consequence, FlipConsequence::CountUnknown);
        let sentence = flip_consequence_sentence(consequence, "Shielded pools", NOW);
        assert!(
            !sentence.contains("first"),
            "a flip may already be recorded but not counted: {sentence}"
        );
        assert!(sentence.contains("turn it off for good"), "{sentence}");
    }

    /// Every switch that has a status and is not off is counted against the
    /// same evonodes; a switch that is off keeps the count of its last block.
    #[test]
    fn the_counted_evonodes_come_from_a_switch_the_network_counts() {
        let none = snapshot_with(vec![], latest().protocol_version);
        assert_eq!(counted_evonodes(&none), None);
        let off_only = snapshot_with(
            vec![(EmergencySwitch::ShieldedPools, advanced(75, 100))],
            latest().protocol_version,
        );
        assert_eq!(counted_evonodes(&off_only), None, "an off count is frozen");
        let counted = snapshot_with(
            vec![
                (EmergencySwitch::ShieldedPools, advanced(75, 100)),
                (EmergencySwitch::StopTransfersToCore, advanced(3, 480)),
            ],
            latest().protocol_version,
        );
        assert_eq!(counted_evonodes(&counted), Some(480));
    }

    /// A switch nobody's flip has been counted on is measured against the
    /// evonodes another switch is counted against: on one evonode a single
    /// flip turns the feature off, on four it pauses it.
    #[test]
    fn an_uncounted_switch_is_measured_against_the_counted_evonodes() {
        let default = EmergencySwitchStatus::default();
        assert_eq!(
            flip_consequence(&default, Some(1), NOW, latest()).expect("asks"),
            FlipConsequence::TurnsOff {
                flipped: 1,
                total: 1
            }
        );
        assert_eq!(
            flip_consequence(&default, Some(4), NOW, latest()).expect("asks"),
            FlipConsequence::Pauses {
                flipped: 1,
                total: 4,
                until_ms: NOW + HOUR_MS
            }
        );
        let needed: Vec<_> = switch_steps(&default, Some(100), NOW, latest())
            .expect("steps")
            .iter()
            .map(|step| step.evonodes_needed)
            .collect();
        assert_eq!(needed, vec![Some(25), Some(50), Some(67), Some(75)]);
        // A switch the network counts keeps its own count.
        let own = switch_steps(&advanced(0, 8), Some(100), NOW, latest()).expect("steps");
        assert_eq!(own[0].evonodes_needed, Some(2));
    }

    #[test]
    fn a_withdrawal_while_paused_leaves_the_count() {
        let paused = advanced(25, 100);
        let effect = paused.effect_at(NOW);
        assert_eq!(
            withdraw_consequence_sentence(&paused, effect),
            "The network refuses withdrawals while the feature is paused. Your withdrawal would not reduce the current count of 25 of 100 evonodes."
        );
        let running = advanced(10, 100);
        assert!(
            withdraw_consequence_sentence(&running, running.effect_at(NOW))
                .starts_with("9 of 100 evonodes will have flipped it.")
        );
    }

    #[test]
    fn a_flip_below_the_next_share_says_how_many_more_are_needed() {
        let consequence = flip_consequence(&advanced(10, 100), None, NOW, latest()).expect("asks");
        let FlipConsequence::NoNewStep {
            flipped: 11,
            total: 100,
            next: Some(next),
        } = consequence
        else {
            panic!("expected no new step, got {consequence:?}");
        };
        assert_eq!(next.more_flips, 14);
        assert_eq!(
            next.step.outcome,
            StepOutcome::Pause {
                duration_ms: HOUR_MS
            }
        );
        let sentence = flip_consequence_sentence(consequence, "Shielded pools", NOW);
        assert_eq!(
            sentence,
            "11 of 100 evonodes will have flipped it. Nothing changes yet: 14 more flips are needed to reach 1/4 of the evonodes, where it becomes: paused for 1 hour."
        );
    }

    #[test]
    fn a_flip_that_reaches_a_pause_says_for_how_long() {
        let consequence = flip_consequence(&advanced(24, 100), None, NOW, latest()).expect("asks");
        assert_eq!(
            consequence,
            FlipConsequence::Pauses {
                flipped: 25,
                total: 100,
                until_ms: NOW + HOUR_MS
            }
        );
        assert!(
            flip_consequence_sentence(consequence, "Shielded pools", NOW)
                .contains("Shielded pools pauses for every user of the network for about 1 hour")
        );
    }

    /// A pause already running is never shortened: a flip that reaches a
    /// shorter step keeps the longer end, which `advance` reports.
    #[test]
    fn a_flip_during_a_longer_pause_keeps_its_end() {
        let ten_days = advanced(67, 100);
        let EmergencySwitchEffect::Paused { until_ms } = ten_days.effect_at(NOW) else {
            panic!("two thirds pauses the feature");
        };
        let consequence = flip_consequence(&ten_days, None, NOW, latest()).expect("asks");
        assert!(
            matches!(consequence, FlipConsequence::NoNewStep { flipped: 68, .. }),
            "{consequence:?}"
        );
        assert_eq!(until_ms, NOW + 10 * DAY_MS);
    }

    #[test]
    fn a_flip_that_reaches_three_quarters_turns_the_feature_off() {
        let consequence = flip_consequence(&advanced(74, 100), None, NOW, latest()).expect("asks");
        assert_eq!(
            consequence,
            FlipConsequence::TurnsOff {
                flipped: 75,
                total: 100
            }
        );
        assert!(
            flip_consequence_sentence(consequence, "Shielded pools", NOW)
                .contains("turns off for good")
        );
        assert_eq!(
            flip_consequence(&advanced(75, 100), None, NOW, latest()).expect("asks"),
            FlipConsequence::AlreadyOff
        );
    }

    /// Off wins over a pause that has not ended: the snapshot's effect says so,
    /// and no vote is offered.
    #[test]
    fn no_vote_is_offered_once_the_feature_is_off() {
        let off = advanced(2, 3)
            .advance(3, 4, NOW + 1, latest())
            .expect("advances");
        let snapshot = snapshot_with(
            vec![(EmergencySwitch::ShieldedPools, off)],
            latest().protocol_version,
        );
        let entry = snapshot
            .switches()
            .iter()
            .find(|entry| entry.switch() == EmergencySwitch::ShieldedPools)
            .expect("listed");
        assert!(matches!(entry.effect(), EmergencySwitchEffect::Off { .. }));
        let unflipped = EmergencySwitchFlip::new(false, 1);
        for own in [None, Some(unflipped)] {
            assert_eq!(vote_offer(entry.effect(), own), VoteOffer::NoVote);
        }
    }

    #[test]
    fn the_offer_follows_the_evonodes_own_vote() {
        let running = EmergencySwitchEffect::Allowed;
        assert_eq!(vote_offer(running, None), VoteOffer::Flip);
        assert_eq!(
            vote_offer(running, Some(EmergencySwitchFlip::new(true, 1))),
            VoteOffer::Withdraw
        );
        assert_eq!(
            vote_offer(running, Some(EmergencySwitchFlip::new(false, 2))),
            VoteOffer::Flip
        );
        // A paused feature still offers the withdrawal: the network, not this
        // tool, decides whether it accepts one.
        let paused = EmergencySwitchEffect::Paused { until_ms: NOW };
        assert_eq!(
            vote_offer(paused, Some(EmergencySwitchFlip::new(true, 1))),
            VoteOffer::Withdraw
        );
    }

    #[test]
    fn the_tally_names_the_count_and_its_share() {
        assert_eq!(
            tally_sentence(&EmergencySwitchStatus::default()),
            "No flip of this switch has been counted. The network counts a switch from the block after its first flip."
        );
        assert_eq!(
            tally_sentence(&advanced(12, 500)),
            "Flipped by 12 of 500 evonodes (2.4%)."
        );
        assert_eq!(
            tally_sentence(&advanced(0, 500)),
            "None of 500 evonodes has it flipped now."
        );
        assert_eq!(
            tally_sentence(&advanced(80, 100)),
            "When it turned off, 80 of 100 evonodes had flipped it (80%)."
        );
    }

    #[test]
    fn incidents_list_off_then_paused_and_sort_them_first() {
        let snapshot = snapshot_with(
            vec![
                (EmergencySwitch::StopTransfersToCore, advanced(25, 100)),
                (EmergencySwitch::AssetLockFunding, advanced(75, 100)),
            ],
            latest().protocol_version,
        );
        let incidents = Incidents::of(&snapshot);
        assert_eq!(incidents.off, vec![EmergencySwitch::AssetLockFunding]);
        assert_eq!(incidents.paused, vec![EmergencySwitch::StopTransfersToCore]);
        assert_eq!(
            incidents.sentences(snapshot.switches().len()),
            vec![
                "Off for good: Funding from Dash Core.".to_owned(),
                "Paused: Withdrawals to Dash Core.".to_owned(),
            ]
        );
        let order: Vec<_> = entries_incidents_first(&snapshot)
            .iter()
            .take(2)
            .map(|entry| entry.switch())
            .collect();
        assert_eq!(
            order,
            vec![
                EmergencySwitch::AssetLockFunding,
                EmergencySwitch::StopTransfersToCore
            ]
        );
        let calm = snapshot_with(vec![], latest().protocol_version);
        assert_eq!(
            Incidents::of(&calm).sentences(calm.switches().len()),
            vec![format!(
                "All {} features are running. No switch is paused or off.",
                calm.switches().len()
            )]
        );
    }

    #[test]
    fn the_own_vote_sentence_names_the_changes_used() {
        assert_eq!(
            own_vote_sentence(None, 4),
            "This evonode has not voted on this switch."
        );
        assert_eq!(
            own_vote_sentence(Some(EmergencySwitchFlip::new(true, 1)), 4),
            "This evonode has flipped this switch. It has changed its vote 1 of 4 allowed times."
        );
        assert_eq!(flip_change_limit(latest()), 4);
    }
}
