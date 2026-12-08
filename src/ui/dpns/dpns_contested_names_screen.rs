mod scheduled_vote_editor;
use crate::ui::components::styled::styled_text_edit_singleline;
use scheduled_vote_editor::{EditOutcome, ScheduledVoteEditor};

use crate::wallet_backend::poison::MutexRecover;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use chrono_humanize::HumanTime;
use dash_sdk::dpp::dashcore::Network;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::dpp::voting::vote_choices::resource_vote_choice::ResourceVoteChoice;
use dash_sdk::platform::Identifier;
use eframe::egui::{self, Button, ComboBox, Label, RichText, Ui};
use egui_extras::{Column, TableBuilder};

use crate::app::AppAction;
use crate::backend_task::contested_names::ContestedResourceTask;
use crate::backend_task::contested_names::{DpnsVotingPreference, RelativeScheduleLabels};
use crate::backend_task::error::TaskError;
use crate::backend_task::{BackendTask, BackendTaskContext};
use crate::context::AppContext;
use crate::model::contested_name::{ContestState, ContestedName};
use crate::model::datetime;
use crate::model::dpns::normalize_dpns_label;
use crate::model::dpns::{contest_durations, urgency_window};
use crate::model::dpns_voting::composer::{
    AggregatePlan, BatchTiming, ComposeError, ComposerNode, Decision, NodeStanding, NodeTiming,
    SkipReason, compose,
};
use crate::model::dpns_voting::operator::{
    ChangesLeft, NodeSet, ResolvedNodeSet, VotingNode, relative_schedule_preset, time_left,
    vote_proof_can_decide,
};
use crate::model::dpns_voting::operator::{ListMembership, NodeExclusion, node_exclusion};
use crate::model::dpns_voting::progress::needs_attention;
use crate::model::dpns_voting::{
    DpnsCurrentVoteState, DpnsScheduledVoteKey, DpnsVoteFailure, DpnsVoteOperation,
    DpnsVoteOperationId, DpnsVoteOutcome, DpnsVoteTarget, DpnsVoteTargetKey, DpnsVoteTargetStatus,
    VoteTiming, default_dpns_schedule_time, dpns_schedule_is_overdue, validate_dpns_schedule_time,
};
use crate::model::qualified_identity::QualifiedIdentity;
use crate::ui::components::component_trait::{Component, ComponentResponse};
use crate::ui::components::confirmation_dialog::{ConfirmationDialog, ConfirmationStatus};
use crate::ui::components::local_schedule_input::LocalScheduleInput;
use crate::ui::components::{BannerHandle, MessageBanner, OptionBannerExt};
use crate::ui::dpns::contest_card::node_label;
use crate::ui::dpns::contest_card::{CardEvent, CardView};
use crate::ui::dpns::copy::needs_attention_line;
use crate::ui::dpns::copy::{
    CAST_NEEDS_A_DECISION, CHANGE_VOTING_NODES_HINT, CLEAR_NEEDS_A_DECISION, NO_LISTED_NODE_HINT,
    NO_VOTING_NODE_HINT, TRAY_NOTHING_PICKED,
};
use crate::ui::dpns::copy::{
    JOURNAL_UNAVAILABLE_MESSAGE, LOCKED_FOR_GOOD, NAME_FILTER_LOOKALIKES_HINT, NOT_VOTED_YET,
    before_end_phrase, changes_left_label, confirm_button_label, confirm_change_warning,
    confirm_title, confirm_transactions_line, decision_row, ends_in_label, relative_schedule_label,
    scheduled_nodes_label, skipped_header, skipped_reason_line, went_to_label,
};
use crate::ui::dpns::copy::{
    confirm_recheck_line, review_choice_line, review_recheck_line, tray_label, tray_recheck_label,
};
use crate::ui::dpns::copy::{ends_soon_now_line, excluded_nodes_line};
use crate::ui::dpns::node_set_picker;
use crate::ui::dpns::progress_drawer;
use crate::ui::state::PendingRequest;
use crate::ui::state::dpns_contests::ActiveDpnsContestSnapshot;
use crate::ui::state::dpns_vote_cards::{
    CantVoteReason, CardPlacement, NodeContestState, NodeContestStatus, SHORTCUT_HELP, Shortcut,
    VoteCard, move_focus, place_card, shortcut_for, sort_by_time_left,
};
use crate::ui::state::dpns_vote_operations::{
    DpnsVoteOperationSnapshot, ScheduledDecisionGroup, ScheduledDpnsVoteRow, group_scheduled_rows,
};
use crate::ui::state::dpns_vote_state::DpnsVoteStateSnapshot;
use crate::ui::theme::{ComponentStyles, DashColors, ResponseExt};
use crate::ui::{BackendTaskSuccessResult, MessageType, ScreenLike};
use crate::utils::time::now_ms;

pub use super::VotesView;

const NO_OPEN_CONTESTS_MESSAGE: &str =
    "There are no open name contests right now. New contests appear here automatically.";
const CONTESTS_LOADING_MESSAGE: &str =
    "Name contests are still loading. Open contests appear here as soon as they are read.";
const CANT_VOTE_REASON: &str = "None of the nodes you vote with has a voting key that is in the masternode list. Load a voting key or change the nodes you vote with.";
const NO_VOTING_NODES_MESSAGE: &str = "No masternodes are loaded.";
const NO_VOTING_NODES_DETAIL: &str = "Load a masternode with its voting key to cast votes.";
const MISSED_SCHEDULE_GUIDANCE: &str = "The automatic voting time was missed. On the Scheduled tab, use Cast now to vote, Edit to reschedule, or Remove to cancel.";
const SCHEDULE_IN_FUTURE_MESSAGE: &str =
    "Choose a future date and time before scheduling these votes.";
const KEEP_RUNNING_MESSAGE: &str = "Keep Dash Evo Tool running and connected until the scheduled time, or the scheduled votes will not be cast.";

/// An absolute time in the user's time zone next to how far away it is, e.g.
/// `2026-01-02 03:04:05 (in 2 days)`.
fn timestamp_with_relative(date_time: DateTime<Utc>) -> String {
    let distance = HumanTime::from(date_time).to_string();
    let relative = if distance.contains("seconds") {
        "now"
    } else {
        &distance
    };
    format!(
        "{absolute} ({relative})",
        absolute = datetime::local_date_time_seconds(date_time),
    )
}

fn schedule_is_missed(status: DpnsVoteTargetStatus, timing: VoteTiming, now_ms: u64) -> bool {
    status == DpnsVoteTargetStatus::Scheduled
        && matches!(timing, VoteTiming::Scheduled(timestamp) if dpns_schedule_is_overdue(timestamp, now_ms))
}

fn short_identifier(identifier: Identifier) -> String {
    crate::model::identity_name::shorten_id(&identifier.to_string(Encoding::Base58))
}

use super::copy::{target_status_label, vote_choice_label};

/// Candidate display names resolved once per refresh: contest → candidate → name.
///
/// The render path is immediate-mode, so it looks candidates up here instead of
/// rescanning the contested-name cache — which grows without bound — on every
/// frame, for every row.
type CandidateNameIndex = BTreeMap<String, BTreeMap<Identifier, String>>;

fn candidate_name_index(
    active_contests: &ActiveDpnsContestSnapshot,
    contested_names: &[ContestedName],
) -> CandidateNameIndex {
    let active = active_contests.contests();
    let mut index = CandidateNameIndex::new();
    // Active contests are the fresher source, so they are indexed last and win.
    let contests = contested_names
        .iter()
        .chain(active.iter().map(|view| view.contest.as_ref()));
    for contest in contests {
        let Some(candidates) = contest.contestants.as_ref() else {
            continue;
        };
        let entry = index
            .entry(contest.normalized_contested_name.clone())
            .or_default();
        for candidate in candidates {
            entry.insert(candidate.id, candidate.name.clone());
        }
    }
    index
}

fn target_outcome_label(
    status: DpnsVoteTargetStatus,
    failure: Option<DpnsVoteFailure>,
) -> &'static str {
    if scheduled_failure_guidance(status, failure).is_some() {
        "Not submitted"
    } else {
        target_status_label(status)
    }
}

/// Whether a target this panel last saw as `previous` was applied by Platform
/// on its way to `Confirmed`, as opposed to being confirmed as an exact no-op.
///
/// A broadcast target keeps the choice it replaced, so it is not a no-op; a
/// reconciled one records the observed choice, but was `Unconfirmed` before.
/// A target first seen already confirmed is history the cards already count.
fn newly_applied_vote(previous: Option<DpnsVoteTargetStatus>, outcome: &DpnsVoteOutcome) -> bool {
    match previous {
        None | Some(DpnsVoteTargetStatus::Confirmed) => false,
        Some(DpnsVoteTargetStatus::Unconfirmed) => true,
        Some(_) => !outcome.target.is_no_op(),
    }
}

fn scheduled_failure_guidance(
    status: DpnsVoteTargetStatus,
    failure: Option<DpnsVoteFailure>,
) -> Option<&'static str> {
    if status != DpnsVoteTargetStatus::Scheduled {
        return None;
    }
    match failure? {
        DpnsVoteFailure::CurrentVoteUnavailable => Some(
            "Current vote could not be verified. On the Scheduled tab, use Cast now to check again or Edit to reschedule.",
        ),
        DpnsVoteFailure::SubmissionFailed => Some(
            "The vote could not be submitted. Check your connection and voting key, then use Cast now or Edit on the Scheduled tab.",
        ),
        DpnsVoteFailure::VotingKeyMissing => Some(
            "This node's voting key is not loaded. Load it on the Nodes tab, then use Cast now on the Scheduled tab.",
        ),
        DpnsVoteFailure::PlatformRejected
        | DpnsVoteFailure::ResultUnconfirmed
        | DpnsVoteFailure::VotingEnded => None,
    }
}

fn scheduled_vote_remove_enabled(status: DpnsVoteTargetStatus) -> bool {
    !matches!(
        status,
        DpnsVoteTargetStatus::Queued
            | DpnsVoteTargetStatus::Submitting
            | DpnsVoteTargetStatus::Confirming
            | DpnsVoteTargetStatus::Unconfirmed
    )
}

fn scheduled_vote_cast_enabled(status: DpnsVoteTargetStatus, dispatch_pending: bool) -> bool {
    !dispatch_pending
        && (status.is_reviewable_failure()
            || matches!(
                status,
                DpnsVoteTargetStatus::Scheduled | DpnsVoteTargetStatus::Cancelled
            ))
}

fn scheduled_vote_removal_task(row: &ScheduledDpnsVoteRow) -> ContestedResourceTask {
    ContestedResourceTask::CancelScheduledDpnsVote {
        operation_id: row.journal_target.0,
        key: row.journal_target.1.clone(),
    }
}

/// The loaded nodes that can actually cast a vote.
///
/// A masternode loaded read-only passes the identity-type filter but has no
/// voting key, so the DPNS surfaces must drop it here — otherwise it reaches the
/// composer and only fails once the vote is submitted.
fn loaded_voting_identities(app_context: &AppContext) -> Result<Vec<QualifiedIdentity>, TaskError> {
    Ok(app_context
        .load_local_voting_identities()?
        .into_iter()
        .filter(QualifiedIdentity::can_cast_masternode_vote)
        .collect())
}

/// Exactly what a confirm click would submit, resolved before the confirm
/// step is shown.
struct ReviewPlan {
    aggregate: AggregatePlan,
    /// One line per staged decision: name, choice, and the nodes casting it.
    decisions: Vec<(Decision, usize)>,
}

impl ReviewPlan {
    /// The targets that will really be submitted.
    fn targets(&self) -> &[DpnsVoteTarget] {
        &self.aggregate.targets
    }

    /// Every submitted target, including the ones only checked again.
    fn effective_count(&self) -> usize {
        self.aggregate.targets.len()
    }

    /// Targets that send a vote.
    fn transaction_count(&self) -> usize {
        self.aggregate.transaction_count()
    }

    /// Targets whose node already shows the requested choice: submitted to be
    /// checked again, sending a vote only if the choice is not in place.
    fn recheck_count(&self) -> usize {
        self.aggregate.recheck.len()
    }

    fn node_count(&self) -> usize {
        self.aggregate.node_count()
    }

    fn has_scheduled(&self) -> bool {
        self.targets()
            .iter()
            .any(|target| matches!(target.timing, VoteTiming::Scheduled(_)))
    }
}

/// What the staged decisions would submit, as the tray counts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct TrayCounts {
    /// Votes that would be sent.
    transactions: usize,
    /// Nodes shown on the staged choice by proof too old to decide: the
    /// backend's fresh proof settles whether their vote is really in place.
    rechecks: usize,
}

/// The batch timing picked in the confirm step (VOTE-FR-023).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConfirmTiming {
    #[default]
    Now,
    BeforeEnd,
    At,
}

impl ConfirmTiming {
    const ALL: [Self; 3] = [Self::Now, Self::BeforeEnd, Self::At];

    fn label(self) -> &'static str {
        match self {
            Self::Now => "Now",
            Self::BeforeEnd => "When voting is about to end",
            Self::At => "At a specific time",
        }
    }
}

/// A per-node choice under `Adjust nodes`.
fn node_timing_label(timing: NodeTiming) -> &'static str {
    match timing {
        NodeTiming::Batch => "Same as above",
        NodeTiming::Override(BatchTiming::Now) => "Now",
        NodeTiming::Override(BatchTiming::BeforeEnd(_)) => "When voting is about to end",
        NodeTiming::Override(BatchTiming::At(_)) => "At a specific time",
        NodeTiming::DontUse => "Don't use this node",
    }
}

fn review_current_choice_label(
    current: Option<ResourceVoteChoice>,
    candidate_name: Option<&str>,
) -> String {
    match current {
        Some(choice) => vote_choice_label(choice, candidate_name),
        None => NOT_VOTED_YET.to_owned(),
    }
}

/// Why the reviewed selection cannot be turned into a submittable plan.
///
/// One variant per condition so a caller can match on the outcome instead of
/// comparing sentences; the copy lives in the `#[error(...)]` attributes.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ReviewPlanError {
    #[error("{}", SCHEDULE_IN_FUTURE_MESSAGE)]
    ScheduleIsNotInTheFuture,
    #[error("Choose a valid date and time.")]
    ScheduleIsNotAValidTime,
    #[error("This vote could not be prepared. Refresh the contests and try again.")]
    VotePollUnavailable {
        #[source]
        source: Arc<TaskError>,
    },
    /// The composer refused the selection; the sentence is the composer's.
    #[error(transparent)]
    Compose(#[from] ComposeError),
}

/// A backend result the votes panel acts on.
///
/// The one place that names them: `AppState` routes exactly these to the
/// panel while it is hidden (via [`DPNSScreen::handles_result`]) and
/// `display_task_result` matches on this type, so a result cannot be handled
/// without also being routed.
enum VotesPanelResult {
    OperationUpdated {
        network: Network,
        operation_id: DpnsVoteOperationId,
    },
    ScheduledSweepCompleted {
        network: Network,
    },
    ScheduledVotesInProgress,
    ScheduledVotesCleared,
    ContestsRefreshed,
}

impl VotesPanelResult {
    fn of(result: &BackendTaskSuccessResult) -> Option<Self> {
        match result {
            BackendTaskSuccessResult::DpnsVoteOperationUpdated {
                network,
                operation_id,
            } => Some(Self::OperationUpdated {
                network: *network,
                operation_id: *operation_id,
            }),
            BackendTaskSuccessResult::ScheduledVoteSweepCompleted { network, .. } => {
                Some(Self::ScheduledSweepCompleted { network: *network })
            }
            BackendTaskSuccessResult::ScheduledVotesInProgress(_) => {
                Some(Self::ScheduledVotesInProgress)
            }
            BackendTaskSuccessResult::ScheduledVotesCleared(_) => Some(Self::ScheduledVotesCleared),
            BackendTaskSuccessResult::RefreshedDpnsContests { .. } => Some(Self::ContestsRefreshed),
            _ => None,
        }
    }
}

/// Why a submit click produced nothing to send.
#[derive(Debug, Clone, thiserror::Error)]
pub enum VoteSubmissionError {
    #[error(transparent)]
    Plan(#[from] ReviewPlanError),
    #[error("No votes selected. Choose at least one node and contest.")]
    NoTargets,
    #[error("Every selected node already has the requested vote. Nothing will be submitted.")]
    AllNoOps,
}

fn platform_explorer_contest_url(network: Network, normalized_label: &str) -> Option<String> {
    use base64::Engine;

    let host = match network {
        Network::Mainnet => "platform-explorer.com",
        Network::Testnet => "testnet.platform-explorer.com",
        Network::Devnet | Network::Regtest => return None,
    };
    let resource = serde_json::json!(["dash", normalized_label]).to_string();
    let encoded = base64::engine::general_purpose::STANDARD.encode(resource);
    Some(format!(
        "https://{host}/contestedResource/{}",
        urlencoding::encode(&encoded)
    ))
}

fn dpns_operation_id(
    context: &BackendTaskContext,
    network: dash_sdk::dpp::dashcore::Network,
) -> Option<DpnsVoteOperationId> {
    match context {
        BackendTaskContext::Dispatched { operation, .. } => dpns_operation_id(operation, network),
        BackendTaskContext::DpnsVoteOperation {
            operation_id,
            network: origin,
        } if *origin == network => Some(*operation_id),
        _ => None,
    }
}

/// Minimal object for storing the user’s currently selected vote on a single contested name.
#[derive(Clone, Debug, PartialEq)]
pub struct SelectedVote {
    pub contested_name: String,
    pub vote_choice: ResourceVoteChoice,
    pub end_time: Option<u64>,
}

/// A failed target under review from the progress drawer (`Review again`).
///
/// The confirm step covers this one node and decision instead of the staged
/// decisions, which stay in the tray untouched.
#[derive(Clone, Debug, PartialEq)]
struct RetryReview {
    voter: Identifier,
    vote: SelectedVote,
}

/// What the open confirm step has to show about its last submit click.
///
/// A dispatched submission closes the confirm step, so being in flight is
/// `pending_vote_operation`, not a state of this window.
pub enum VoteHandlingStatus {
    NotStarted,
    /// The click produced nothing to send; the window stays open on the reason.
    Failed(VoteSubmissionError),
}

#[derive(PartialEq)]
pub enum RefreshingStatus {
    Refreshing,
    NotRefreshing,
}

/// Sorting columns
#[derive(Clone, Copy, PartialEq, Eq)]
enum SortColumn {
    ContestedName,
    EndingTime,
    LastUpdated,
    AwardedTo,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortOrder {
    Ascending,
    Descending,
}

/// The Masternodes ▸ Votes panel: the single voting workspace.
///
/// One instance lives inside [`crate::ui::masternodes::MasternodesScreen`]; it
/// owns the contest cache, the composer and the scheduled-vote views.
pub struct DPNSScreen {
    voting_identities: Vec<QualifiedIdentity>,
    voting_identity_load_error: Option<TaskError>,
    contested_names: Arc<Mutex<Vec<ContestedName>>>,
    active_contests: ActiveDpnsContestSnapshot,
    /// Rebuilt from `active_contests` and `contested_names` whenever either is
    /// replaced. Keep the three in step: the render path reads only this.
    candidate_names: CandidateNameIndex,
    scheduled_votes: Arc<Mutex<Vec<ScheduledDpnsVoteRow>>>,
    scheduled_groups: Arc<[ScheduledDecisionGroup]>,
    pub selected_votes: Vec<SelectedVote>,
    pub app_context: Arc<AppContext>,
    pending_backend_task: Option<BackendTask>,
    /// A preference to persist through the backend once no user action is out.
    pending_preference: Option<DpnsVotingPreference>,
    vote_operations: DpnsVoteOperationSnapshot,
    vote_state: DpnsVoteStateSnapshot,
    pending_vote_operation: Option<DpnsVoteOperationId>,
    submitted_votes: BTreeMap<String, SelectedVote>,
    pending_scheduled_actions: BTreeMap<DpnsScheduledVoteKey, BackendTaskContext>,
    /// Set by `display_backend_task_error` when the failed task is this
    /// panel's pending submission; `display_task_error` then releases it.
    release_pending_on_error: bool,
    scheduled_clear_dialog: Option<(bool, ConfirmationDialog)>,
    scheduled_vote_editor: Option<ScheduledVoteEditor>,

    /// Order of the History list, the only list that reads it.
    sort_column: SortColumn,
    sort_order: SortOrder,
    active_filter_term: String,
    past_filter_term: String,

    /// The visible Votes sub-view.
    pub view: VotesView,
    refreshing_status: RefreshingStatus,
    /// The contest refresh this panel sent. A failure ends the panel's
    /// refresh only when it is this one: a refresh from the previous network
    /// ends after the switch, while the new network's may be running.
    contest_refresh: PendingRequest,
    refresh_banner: Option<BannerHandle>,
    journal_error_banner: Option<BannerHandle>,

    /// Whether the confirm step is open.
    confirm_open: bool,
    /// Per-node overrides under `Adjust nodes`; absent means "same as above".
    node_overrides: BTreeMap<Identifier, NodeTiming>,
    /// Nodes loaded after decisions were staged. The confirm step opens with
    /// them on `Don't use this node` until the operator picks another option
    /// for them or a fresh set of decisions is staged.
    late_nodes: BTreeSet<Identifier>,
    /// Set by `Review again`: the confirm step covers only this target.
    retry: Option<RetryReview>,
    /// The retried target of the pending submission, kept so a submission
    /// that needs another review reopens on it.
    submitted_retry: Option<RetryReview>,
    confirm_status: VoteHandlingStatus,
    submission_error_banner: Option<BannerHandle>,
    confirm_timing: ConfirmTiming,
    /// Lead time for "When voting is about to end" (VOTE-FR-081).
    relative_preset: std::time::Duration,
    /// Eagerly built, unlike most components: the read-only accessors below
    /// must see it. Each review that opens starts it from a time valid for
    /// the decisions under review.
    confirm_schedule: LocalScheduleInput,
    /// Set when the operator asks to load a node; the hosting Masternodes
    /// screen consumes it and opens its load form.
    load_node_requested: bool,

    /// Node set for this session; starts from the saved default (VOTE-FR-075).
    node_set: NodeSet,
    /// Network `node_set` was loaded for; `None` forces a reload.
    node_set_network: Option<dash_sdk::dpp::dashcore::Network>,
    voting_nodes: Vec<VotingNode>,
    resolved_nodes: ResolvedNodeSet,
    node_labels: BTreeMap<Identifier, String>,
    /// Open contests as cards, sorted by time left. Rebuilt by `rebuild_cards`.
    cards: Vec<VoteCard>,
    /// "Before the end" presets of scheduled rows, by target and time; a row
    /// without one shows its absolute time only (VOTE-FR-081).
    relative_schedule_labels: BTreeMap<(DpnsVoteTargetKey, u64), std::time::Duration>,
    /// Settled failures older than this are not raised in `Needs attention`.
    session_started_ms: u64,
    focused_card: Option<String>,
    /// Whether the contest list has keyboard focus for shortcuts.
    list_focused: bool,
    /// Height the tray took last frame: it grows when its sentences wrap, and
    /// the list leaves it that much room.
    tray_height: f32,
}

impl DPNSScreen {
    /// Start a contest refresh under a progress banner and return its
    /// dispatch.
    fn start_contest_refresh(&mut self, ctx: &egui::Context) -> AppAction {
        self.refresh_banner.take_and_clear();
        let handle = MessageBanner::set_global(ctx, "Refreshing name contests…", MessageType::Info);
        handle.with_elapsed();
        self.refresh_banner = Some(handle);
        self.refreshing_status = RefreshingStatus::Refreshing;
        let task = BackendTask::ContestedResourceTask(ContestedResourceTask::QueryDPNSContests);
        self.contest_refresh
            .dispatch_on(task, self.app_context.network())
    }

    /// End the wait for the contest refresh `context` belongs to, if this panel
    /// is waiting on that one. Any other refresh leaves the wait running.
    ///
    /// Besides a newer refresh or a network switch, the only teardown of
    /// `refresh_banner`: an error message names no request, and a failed
    /// sub-query of a running or older refresh must not take this refresh's
    /// progress banner down.
    fn finish_contest_refresh(&mut self, context: &BackendTaskContext) {
        if context.is_dpns_contest_refresh() && self.contest_refresh.settle(context).is_some() {
            self.refreshing_status = RefreshingStatus::NotRefreshing;
            self.refresh_banner.take_and_clear();
        }
    }

    #[cfg(feature = "testing")]
    #[doc(hidden)]
    /// Starts a contest refresh as the Refresh button does, without running
    /// it, and returns its dispatch.
    pub fn begin_contest_refresh_for_test(&mut self) -> BackendTaskContext {
        let ctx = self.app_context.egui_ctx().clone();
        match self.start_contest_refresh(&ctx) {
            AppAction::BackendTaskWithContext { context, .. } => context,
            other => panic!("a contest refresh is dispatched with its context, got {other:?}"),
        }
    }

    #[cfg(feature = "testing")]
    #[doc(hidden)]
    /// Whether the panel still waits for a contest refresh.
    pub fn contest_refresh_in_progress_for_test(&self) -> bool {
        self.refreshing_status == RefreshingStatus::Refreshing
    }

    #[cfg(feature = "testing")]
    #[doc(hidden)]
    /// Whether the contest refresh's progress banner is still shown.
    pub fn contest_refresh_banner_live_for_test(&self) -> bool {
        self.refresh_banner
            .as_ref()
            .is_some_and(|banner| banner.is_live())
    }

    /// Whether `display_task_result` acts on `result`. `AppState` delivers
    /// such results even while the panel is hidden; a missed one would strand
    /// the panel in the state that result was meant to clear.
    pub(crate) fn handles_result(result: &BackendTaskSuccessResult) -> bool {
        VotesPanelResult::of(result).is_some()
    }

    pub fn new(app_context: &Arc<AppContext>, view: VotesView) -> Self {
        let vote_operations = DpnsVoteOperationSnapshot::load(app_context);
        let scheduled_votes = Arc::new(Mutex::new(vote_operations.scheduled_vote_rows()));

        // One instance serves every sub-view, so it loads every cache.
        let contested_names = Arc::new(Mutex::new(
            app_context.all_contested_names().unwrap_or_default(),
        ));
        let active_contests = ActiveDpnsContestSnapshot::new(
            app_context,
            app_context.ongoing_contested_names().unwrap_or_default(),
        );

        let candidate_names =
            candidate_name_index(&active_contests, &contested_names.lock_recover());

        let (voting_identities, voting_identity_load_error) =
            match loaded_voting_identities(app_context) {
                Ok(identities) => (identities, None),
                Err(error) => {
                    tracing::warn!(?error, "Could not load local DPNS voting identities");
                    (Vec::new(), Some(error))
                }
            };
        let vote_poll_ids = active_contests.vote_poll_ids();
        let voter_ids = voting_identities
            .iter()
            .map(|identity| identity.identity.id())
            .collect::<Vec<_>>();
        let mut vote_state = DpnsVoteStateSnapshot::default();
        if let Err(error) = vote_state.refresh(app_context, &voter_ids, &vote_poll_ids) {
            tracing::warn!(?error, "Could not cache proved DPNS vote state");
        }

        let mut screen = Self {
            voting_identities,
            voting_identity_load_error,
            contested_names,
            active_contests,
            candidate_names,
            scheduled_votes,
            scheduled_groups: Arc::from([]),
            selected_votes: Vec::new(),
            app_context: app_context.clone(),
            // History opens with the contest that ended last on top.
            sort_column: SortColumn::EndingTime,
            sort_order: SortOrder::Descending,
            active_filter_term: String::new(),
            past_filter_term: String::new(),
            pending_backend_task: None,
            pending_preference: None,
            vote_operations,
            vote_state,
            pending_vote_operation: None,
            submitted_votes: BTreeMap::new(),
            pending_scheduled_actions: BTreeMap::new(),
            release_pending_on_error: false,
            session_started_ms: now_ms(),
            scheduled_clear_dialog: None,
            scheduled_vote_editor: None,
            view,
            refreshing_status: RefreshingStatus::NotRefreshing,
            contest_refresh: PendingRequest::default(),
            refresh_banner: None,
            journal_error_banner: None,

            // Vote handling
            confirm_open: false,
            node_overrides: BTreeMap::new(),
            late_nodes: BTreeSet::new(),
            retry: None,
            submitted_retry: None,
            confirm_status: VoteHandlingStatus::NotStarted,
            submission_error_banner: None,
            confirm_timing: ConfirmTiming::Now,
            relative_preset: relative_schedule_preset(app_context.network()),
            confirm_schedule: LocalScheduleInput::new(),
            load_node_requested: false,
            node_set: NodeSet::All,
            node_set_network: None,
            voting_nodes: Vec::new(),
            resolved_nodes: ResolvedNodeSet::default(),
            node_labels: BTreeMap::new(),
            cards: Vec::new(),
            relative_schedule_labels: BTreeMap::new(),
            focused_card: None,
            list_focused: false,
            tray_height: 0.0,
        };
        screen.rebuild_cards();
        screen.rebuild_scheduled_vote_rows();
        screen
    }

    /// Consume a pending "load a masternode" request from this panel.
    pub fn take_load_node_request(&mut self) -> bool {
        std::mem::take(&mut self.load_node_requested)
    }

    fn finish_scheduled_dispatch(&mut self, context: &BackendTaskContext) -> bool {
        let key = self
            .pending_scheduled_actions
            .iter()
            .find(|(_, pending)| *pending == context)
            .map(|(key, _)| key.clone());
        if let Some(key) = key {
            self.pending_scheduled_actions.remove(&key);
            true
        } else {
            false
        }
    }

    pub(crate) fn reset_for_network_switch(&mut self) {
        self.selected_votes.clear();
        self.confirm_open = false;
        self.confirm_status = VoteHandlingStatus::NotStarted;
        self.node_overrides.clear();
        self.late_nodes.clear();
        self.retry = None;
        self.submitted_retry = None;
        self.confirm_timing = ConfirmTiming::Now;
        self.relative_preset = relative_schedule_preset(self.app_context.network());
        self.pending_backend_task = None;
        self.pending_preference = None;
        self.pending_vote_operation = None;
        self.submitted_votes.clear();
        self.pending_scheduled_actions.clear();
        self.release_pending_on_error = false;
        self.scheduled_clear_dialog = None;
        self.scheduled_vote_editor = None;
        self.refresh_banner.take_and_clear();
        self.journal_error_banner.take_and_clear();
        self.submission_error_banner.take_and_clear();
        self.refreshing_status = RefreshingStatus::NotRefreshing;
        self.contest_refresh.clear();
        self.voting_identities.clear();
        self.voting_identity_load_error = None;
        self.vote_state = DpnsVoteStateSnapshot::default();
        self.vote_operations = DpnsVoteOperationSnapshot::default();
        self.active_contests = ActiveDpnsContestSnapshot::default();
        self.candidate_names.clear();
        self.contested_names.lock_recover().clear();
        self.scheduled_votes.lock_recover().clear();
        self.scheduled_groups = Arc::from([]);
        self.node_set_network = None;
        self.voting_nodes.clear();
        self.resolved_nodes = ResolvedNodeSet::default();
        self.cards.clear();
        self.focused_card = None;
        self.list_focused = false;
    }

    // ---------------------------
    // Sorting
    // ---------------------------
    fn toggle_sort(&mut self, column: SortColumn) {
        if self.sort_column == column {
            self.sort_order = match self.sort_order {
                SortOrder::Ascending => SortOrder::Descending,
                SortOrder::Descending => SortOrder::Ascending,
            };
        } else {
            self.sort_column = column;
            self.sort_order = SortOrder::Ascending;
        }
    }

    fn sort_contested_names(&self, contested_names: &mut [ContestedName]) {
        contested_names.sort_by(|a, b| {
            let order = match self.sort_column {
                SortColumn::ContestedName => a
                    .normalized_contested_name
                    .cmp(&b.normalized_contested_name),
                SortColumn::EndingTime => a.end_time.cmp(&b.end_time),
                SortColumn::LastUpdated => a.last_updated.cmp(&b.last_updated),
                SortColumn::AwardedTo => a.awarded_to.cmp(&b.awarded_to),
            };
            let order = if self.sort_order == SortOrder::Descending {
                order.reverse()
            } else {
                order
            };
            // Rows the column cannot tell apart follow their names, so they
            // keep their places from frame to frame.
            order.then_with(|| {
                a.normalized_contested_name
                    .cmp(&b.normalized_contested_name)
            })
        });
    }

    /// The finished contests History lists, filtered and in the order in use.
    fn past_contests(&self) -> Vec<ContestedName> {
        let mut contests = self.contested_names.lock_recover().clone();
        contests.retain(|c| c.awarded_to.is_some() || c.state == ContestState::Locked);
        if !self.past_filter_term.is_empty() {
            let filter = normalize_dpns_label(&self.past_filter_term);
            contests.retain(|c| c.normalized_contested_name.to_lowercase().contains(&filter));
        }
        self.sort_contested_names(&mut contests);
        contests
    }

    /// A History column heading, marked when the list is ordered by it.
    fn sort_header_label(&self, column: SortColumn, title: &str) -> String {
        if self.sort_column != column {
            return title.to_owned();
        }
        match self.sort_order {
            SortOrder::Ascending => format!("{title} ^"),
            SortOrder::Descending => format!("{title} v"),
        }
    }

    // ---------------------------
    // Rendering: Empty states
    // ---------------------------
    fn no_voting_nodes_copy(&self) -> (&'static str, &'static str, &'static str) {
        if self.voting_nodes.is_empty() {
            (
                NO_VOTING_NODES_MESSAGE,
                NO_VOTING_NODES_DETAIL,
                "Load a masternode",
            )
        } else {
            (
                "None of your nodes has a voting key on this device.",
                "Add a voting key to vote. One key can serve several nodes.",
                "Add a voting key",
            )
        }
    }

    fn render_no_voting_nodes(&mut self, ui: &mut Ui) {
        let (heading, detail, button) = self.no_voting_nodes_copy();
        let dark_mode = ui.style().visuals.dark_mode;
        ui.vertical_centered(|ui| {
            ui.add_space(24.0);
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_max_width(520.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(heading)
                            .strong()
                            .color(DashColors::warning_color(dark_mode)),
                    );
                    ui.label(RichText::new(detail).color(DashColors::text_primary(dark_mode)));
                    ui.add_space(12.0);
                    if ComponentStyles::add_primary_button(ui, button).clicked() {
                        self.load_node_requested = true;
                    }
                });
            });
        });
    }

    /// Heading and detail of the active view when it has nothing to list.
    fn empty_view_copy(&self) -> (&'static str, Option<&'static str>) {
        match self.view {
            // An unread name may turn out to be open; do not rule it out yet.
            VotesView::ToDecide | VotesView::Voted
                if self.app_context.dpns_contest_refresh_running()
                    && self
                        .contested_names
                        .lock_recover()
                        .iter()
                        .any(ContestedName::is_unread) =>
            {
                (CONTESTS_LOADING_MESSAGE, None)
            }
            VotesView::ToDecide | VotesView::Voted => (NO_OPEN_CONTESTS_MESSAGE, None),
            VotesView::History => ("There are no finished name contests yet.", None),
            VotesView::Scheduled => (
                "No scheduled votes.",
                Some("Pick a decision in To decide, then choose a later time in the confirm step."),
            ),
        }
    }

    fn render_empty_view(&mut self, ui: &mut Ui) -> AppAction {
        let mut app_action = AppAction::None;
        let dark_mode = ui.style().visuals.dark_mode;
        let (heading, detail) = self.empty_view_copy();
        ui.vertical_centered(|ui| {
            ui.add_space(20.0);
            ui.label(
                RichText::new(heading)
                    .heading()
                    .strong()
                    .color(DashColors::text_secondary(dark_mode)),
            );
            if let Some(detail) = detail {
                ui.add_space(10.0);
                ui.label(RichText::new(detail).color(DashColors::text_primary(dark_mode)));
            }
            if self.view != VotesView::Scheduled {
                ui.add_space(20.0);
                let refreshing = self.refreshing_status == RefreshingStatus::Refreshing;
                if ComponentStyles::add_primary_button_enabled(ui, !refreshing, "Refresh")
                    .disabled_tooltip("Contests are already being refreshed.")
                    .clicked()
                {
                    app_action = AppAction::BackendTask(BackendTask::ContestedResourceTask(
                        ContestedResourceTask::QueryDPNSContests,
                    ));
                }
            }
        });
        app_action
    }

    // ---------------------------
    // Rendering: To decide, Voted, Scheduled, History
    // ---------------------------

    /// The loaded voting nodes plus key-less ones, as the node-set picker sees them.
    fn collect_voting_nodes(&self) -> Vec<VotingNode> {
        let mut nodes: Vec<VotingNode> = self
            .voting_identities
            .iter()
            .map(|identity| self.app_context.dpns_voting_node(identity))
            .collect();
        match self.app_context.dpns_voting_nodes() {
            Ok(all) => {
                let known: BTreeSet<Identifier> = nodes.iter().map(|node| node.id).collect();
                nodes.extend(
                    all.into_iter()
                        .filter(|node| !node.has_voting_key && !known.contains(&node.id)),
                );
            }
            Err(error) => tracing::debug!(?error, "Could not list key-less nodes for the node set"),
        }
        nodes
    }

    /// Rebuild the card view-model from contests, proved state, the journal and
    /// the node set. Call after any of them changes; rendering only reads it.
    pub(crate) fn rebuild_cards(&mut self) {
        let network = self.app_context.network();
        if self.node_set_network != Some(network) {
            self.node_set = self
                .app_context
                .saved_dpns_node_set()
                .unwrap_or_else(|error| {
                    tracing::debug!(
                        ?error,
                        "Could not read the saved node set; voting with all nodes"
                    );
                    NodeSet::All
                });
            self.node_set_network = Some(network);
        }
        self.voting_nodes = self.collect_voting_nodes();
        self.resolved_nodes = self.node_set.resolve(&self.voting_nodes);
        self.node_labels = self
            .voting_nodes
            .iter()
            .filter_map(|node| node.alias.clone().map(|alias| (node.id, alias)))
            .collect();
        let mut cards: Vec<VoteCard> = self
            .active_contests
            .contests()
            .iter()
            .map(|view| {
                let nodes = view.vote_poll_id.map_or_else(Vec::new, |poll| {
                    self.resolved_nodes
                        .included
                        .iter()
                        .map(|voter| {
                            let state = self.vote_state.state(*voter, poll);
                            let lock = self.vote_operations.target_status(&DpnsVoteTargetKey {
                                network,
                                voter_id: *voter,
                                vote_poll_id: poll,
                            });
                            let changes = self.app_context.dpns_changes_left(*voter, poll, state);
                            NodeContestState {
                                node: *voter,
                                status: NodeContestStatus::classify(state, lock, changes),
                                current: match state {
                                    DpnsCurrentVoteState::Available(current) => current,
                                    _ => None,
                                },
                                changes,
                            }
                        })
                        .collect()
                });
                VoteCard::new(view.contest.clone(), view.vote_poll_id, nodes)
            })
            .collect();
        sort_by_time_left(&mut cards);
        self.cards = cards;
    }

    /// What the staged decisions would submit across their submittable
    /// nodes: votes for nodes not on the choice, and checks for nodes shown on
    /// it by proof too old to decide. Nodes proved on it recently count as
    /// neither, and so do nodes with no changes left, which the composer
    /// skips on any proof.
    fn tray_counts(&self) -> TrayCounts {
        let now = now_ms();
        let mut counts = TrayCounts::default();
        for vote in &self.selected_votes {
            let Some(card) = self
                .cards
                .iter()
                .find(|card| card.name() == vote.contested_name)
            else {
                continue;
            };
            for node in card.nodes.iter().filter(|node| node.status.can_submit()) {
                if node.current != Some(vote.vote_choice) {
                    counts.transactions += 1;
                } else if !card.vote_poll_id.is_some_and(|poll| {
                    vote_proof_can_decide(self.vote_state.proved_at(node.node, poll), now)
                }) {
                    counts.rechecks += 1;
                }
            }
        }
        counts
    }

    /// Show one contest by normalized label: the view holding its card, the
    /// filter set to the label and the card focused.
    pub(crate) fn show_contest(&mut self, label: String) {
        self.view = match self
            .cards
            .iter()
            .find(|card| card.name() == label)
            .map(|card| card.placement)
        {
            Some(CardPlacement::Voted) => VotesView::Voted,
            _ => VotesView::ToDecide,
        };
        self.active_filter_term = label.clone();
        self.focused_card = Some(label);
        self.list_focused = true;
    }

    /// Give up list keyboard focus, e.g. when the Votes segment is left.
    pub(crate) fn release_list_focus(&mut self) {
        self.list_focused = false;
    }

    /// Vote with one node for this session (VOTE-FR-076): To decide opens with
    /// that node as the node set and no staged decisions carried over.
    pub fn vote_with_node(&mut self, node: Identifier) {
        self.selected_votes.clear();
        self.view = VotesView::ToDecide;
        // The node may have been loaded after this panel last read its nodes.
        self.refresh_on_arrival();
        self.apply_node_set(NodeSet::Custom(BTreeSet::from([node])));
    }

    fn apply_node_set(&mut self, node_set: NodeSet) {
        self.node_set = node_set;
        self.rebuild_cards();
    }

    /// The `Vote with:` chip and its popover, when any node is loaded.
    fn render_node_set_chip(&mut self, ui: &mut Ui) {
        if self.voting_nodes.is_empty() {
            return;
        }
        let picked =
            node_set_picker::show(ui, &self.node_set, &self.resolved_nodes, &self.voting_nodes);
        if picked.save_default {
            self.pending_preference = Some(DpnsVotingPreference::NodeSet(self.node_set.clone()));
        }
        if let Some(node_set) = picked.changed {
            self.apply_node_set(node_set);
        }
    }

    /// Render To decide or Voted: node-set chip, filter, cards and the tray.
    fn render_active_contests(&mut self, ui: &mut Ui) {
        let dark_mode = ui.style().visuals.dark_mode;
        ui.horizontal(|ui| {
            self.render_node_set_chip(ui);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let shortcuts = ui.button("Shortcuts");
                egui::Popup::from_toggle_button_response(&shortcuts)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        ui.label(
                            RichText::new("Shortcuts work while the list of names has focus.")
                                .strong(),
                        );
                        egui::Grid::new("dpns_vote_shortcuts").show(ui, |ui| {
                            for (keys, action) in SHORTCUT_HELP {
                                ui.label(RichText::new(keys).monospace());
                                ui.label(action);
                                ui.end_row();
                            }
                        });
                    });
                let filter = ui
                    .add(
                        styled_text_edit_singleline(&mut self.active_filter_term)
                            .hint_text("Filter by name")
                            .desired_width(180.0),
                    )
                    .on_hover_text(NAME_FILTER_LOOKALIKES_HINT);
                if filter.has_focus() {
                    self.list_focused = false;
                }
            });
        });
        ui.add_space(8.0);

        let filter = normalize_dpns_label(&self.active_filter_term);
        let view = self.view;
        let now = crate::utils::time::now_ms();
        let network = self.app_context.network();
        let durations = contest_durations(network, self.app_context.platform_version());
        let urgency = urgency_window(network);
        let has_voting_nodes = !self.resolved_nodes.included.is_empty();
        let no_voting_node_hint = self.no_voting_node_hint();
        let matches_filter =
            |card: &VoteCard| filter.is_empty() || card.name().to_lowercase().contains(&filter);
        let listed: Vec<usize> = self
            .cards
            .iter()
            .enumerate()
            .filter(|(_, card)| matches_filter(card))
            .filter(|(_, card)| match view {
                VotesView::Voted => card.placement == CardPlacement::Voted,
                // Unproved state is temporary and fixed by a refresh, so those
                // cards stay in view rather than in the collapsed group.
                _ => matches!(
                    card.placement,
                    CardPlacement::ToDecide
                        | CardPlacement::CantVote(CantVoteReason::VoteStateUnavailable)
                ),
            })
            .map(|(index, _)| index)
            .collect();
        let cant_vote: Vec<usize> = if view == VotesView::ToDecide {
            self.cards
                .iter()
                .enumerate()
                .filter(|(_, card)| matches_filter(card))
                .filter(|(_, card)| {
                    card.placement == CardPlacement::CantVote(CantVoteReason::NoVotingNodes)
                })
                .map(|(index, _)| index)
                .collect()
        } else {
            Vec::new()
        };

        let scroll_to = self.handle_shortcuts(ui, &listed);

        let mut events: Vec<(usize, CardEvent)> = Vec::new();
        let list = egui::ScrollArea::vertical()
            .id_salt("active_contest_cards")
            .max_height(ui.available_height() - self.tray_height.max(48.0))
            .show(ui, |ui| {
                if listed.is_empty() {
                    let empty = match view {
                        VotesView::Voted => "Your nodes haven't voted on any open contest yet.",
                        _ => "Nothing needs your vote right now.",
                    };
                    ui.label(RichText::new(empty).color(DashColors::text_secondary(dark_mode)));
                }
                let render = |ui: &mut Ui, index: usize, events: &mut Vec<(usize, CardEvent)>| {
                    let card = &self.cards[index];
                    let staged = self
                        .selected_votes
                        .iter()
                        .find(|vote| vote.contested_name == card.name())
                        .map(|vote| vote.vote_choice);
                    let card_events = CardView {
                        card,
                        staged,
                        focused: self.focused_card.as_deref() == Some(card.name()),
                        scroll_into_view: scroll_to.as_deref() == Some(card.name()),
                        node_labels: &self.node_labels,
                        node_set_weight: self.resolved_nodes.weight,
                        now_ms: now,
                        urgency,
                        durations,
                        has_voting_nodes,
                        no_voting_node_hint,
                    }
                    .show(ui);
                    events.extend(card_events.into_iter().map(|event| (index, event)));
                    ui.add_space(8.0);
                };
                for index in &listed {
                    render(ui, *index, &mut events);
                }
                if !cant_vote.is_empty() {
                    egui::CollapsingHeader::new(format!(
                        "Can't vote with your nodes ({count})",
                        count = cant_vote.len()
                    ))
                    .default_open(!has_voting_nodes)
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(CANT_VOTE_REASON)
                                .color(DashColors::text_secondary(dark_mode)),
                        );
                        for index in &cant_vote {
                            render(ui, *index, &mut events);
                        }
                    });
                }
            });

        // The list owns keyboard focus after a click inside it (VOTE-NFR-010).
        if let Some(pos) = ui.input(|input| {
            input
                .pointer
                .any_pressed()
                .then(|| input.pointer.interact_pos())
                .flatten()
        }) {
            self.list_focused = list.inner_rect.contains(pos);
        }
        if !events.is_empty() {
            self.list_focused = true;
        }
        for (index, event) in events {
            let name = self.cards[index].name().to_owned();
            match event {
                CardEvent::Choose(choice) => {
                    let contest = Arc::clone(&self.cards[index].contest);
                    self.set_selected_vote(&contest, choice);
                }
                CardEvent::RefreshVoting
                    if self.refreshing_status != RefreshingStatus::Refreshing =>
                {
                    self.pending_backend_task = Some(BackendTask::ContestedResourceTask(
                        ContestedResourceTask::QueryDPNSContests,
                    ));
                }
                CardEvent::RefreshVoting => {}
            }
            self.focused_card = Some(name);
        }

        let tray_top = ui.min_rect().bottom();
        self.render_tray(ui);
        self.tray_height = ui.min_rect().bottom() - tray_top;
    }

    /// Stage `choice` for a contest (never toggles it off).
    fn stage_choice(&mut self, contest: &ContestedName, choice: ResourceVoteChoice) {
        match self
            .selected_votes
            .iter_mut()
            .find(|vote| vote.contested_name == contest.normalized_contested_name)
        {
            Some(vote) => vote.vote_choice = choice,
            None => {
                // A fresh set of decisions starts with every loaded node.
                if self.selected_votes.is_empty() {
                    self.late_nodes.clear();
                }
                self.selected_votes.push(SelectedVote {
                    contested_name: contest.normalized_contested_name.clone(),
                    vote_choice: choice,
                    end_time: contest.end_time,
                });
            }
        }
    }

    fn clear_choice(&mut self, contested_name: &str) {
        self.selected_votes
            .retain(|vote| vote.contested_name != contested_name);
    }

    /// Apply this frame's list shortcuts (VOTE-FR-082). Active only while the
    /// list has focus and no text field wants the keyboard (VOTE-NFR-010).
    /// Returns the card to scroll into view when focus moved.
    fn handle_shortcuts(&mut self, ui: &Ui, listed: &[usize]) -> Option<String> {
        if !self.list_focused || self.confirm_open || ui.ctx().egui_wants_keyboard_input() {
            return None;
        }
        let shortcuts: Vec<Shortcut> = ui.input(|input| {
            input
                .events
                .iter()
                .filter_map(|event| match event {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } if modifiers.is_none() => shortcut_for(*key),
                    _ => None,
                })
                .collect()
        });
        let mut scroll_to = None;
        for shortcut in shortcuts {
            let position = listed
                .iter()
                .position(|index| Some(self.cards[*index].name()) == self.focused_card.as_deref());
            let focused = position.map(|position| listed[position]);
            match shortcut {
                Shortcut::Next | Shortcut::Previous => {
                    if let Some(next) = move_focus(position, listed.len(), shortcut) {
                        let name = self.cards[listed[next]].name().to_owned();
                        scroll_to = Some(name.clone());
                        self.focused_card = Some(name);
                    }
                }
                Shortcut::Contender(_) | Shortcut::Lock | Shortcut::Abstain => {
                    let Some(index) = focused else { continue };
                    let card = &self.cards[index];
                    if !card.accepts_decision() {
                        continue;
                    }
                    let choice = match shortcut {
                        Shortcut::Lock => Some(ResourceVoteChoice::Lock),
                        Shortcut::Abstain => Some(ResourceVoteChoice::Abstain),
                        Shortcut::Contender(n) => card
                            .contest
                            .contestants
                            .as_ref()
                            .and_then(|contenders| contenders.get(n))
                            .map(|contender| ResourceVoteChoice::TowardsIdentity(contender.id)),
                        _ => None,
                    };
                    if let Some(choice) = choice {
                        let contest = Arc::clone(&card.contest);
                        self.stage_choice(&contest, choice);
                    }
                }
                Shortcut::Clear => {
                    if let Some(index) = focused {
                        let name = self.cards[index].name().to_owned();
                        self.clear_choice(&name);
                    }
                }
                Shortcut::Confirm => {
                    if !self.selected_votes.is_empty() {
                        self.open_review_for_node_set();
                    }
                }
            }
        }
        scroll_to
    }

    /// What to do when none of the nodes voted with can vote: pick other
    /// nodes if a loaded one can, load a listed one if every loaded node is
    /// outside the masternode list, load a voting key otherwise. A node the
    /// list holds, or may hold, votes once its key is loaded, so the key
    /// comes before the list.
    fn no_voting_node_hint(&self) -> &'static str {
        let nodes = &self.voting_nodes;
        let unlisted = |node: &VotingNode| node.membership == ListMembership::NotListed;
        if nodes.iter().any(|node| node_exclusion(node).is_none()) {
            CHANGE_VOTING_NODES_HINT
        } else if !nodes.is_empty() && nodes.iter().all(unlisted) {
            NO_LISTED_NODE_HINT
        } else {
            NO_VOTING_NODE_HINT
        }
    }

    /// Why the tray's Cast cannot be pressed right now, as its hover hint
    /// says it; `None` when it can.
    fn cast_blocked_reason(&self, counts: TrayCounts) -> Option<&'static str> {
        if self.resolved_nodes.included.is_empty() {
            Some(self.no_voting_node_hint())
        } else if self.selected_votes.is_empty() {
            Some(CAST_NEEDS_A_DECISION)
        } else if self.pending_vote_operation.is_some() {
            Some("Votes are being submitted. Wait for the result before sending another batch.")
        } else if counts.transactions + counts.rechecks == 0 {
            Some("Your nodes already hold these choices. Pick a different decision.")
        } else {
            None
        }
    }

    /// The tray under the list: what is staged and the Cast action
    /// (VOTE-FR-086). It is always there, so Cast and Clear keep their place;
    /// while one cannot be used it is greyed out and says why on hover.
    fn render_tray(&mut self, ui: &mut Ui) {
        let decisions = self.selected_votes.len();
        let counts = self.tray_counts();
        let blocked = self.cast_blocked_reason(counts);
        let dark_mode = ui.style().visuals.dark_mode;
        ui.separator();
        ui.horizontal(|ui| {
            // The buttons take their room first; the sentences wrap in what is left.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ComponentStyles::add_primary_button_enabled(ui, blocked.is_none(), "Cast")
                    .disabled_tooltip(blocked.unwrap_or_default())
                    .clicked()
                {
                    self.open_review_for_node_set();
                }
                if ui
                    .add_enabled(decisions > 0, Button::new("Clear"))
                    .disabled_tooltip(CLEAR_NEEDS_A_DECISION)
                    .clicked()
                {
                    self.selected_votes.clear();
                }
                ui.with_layout(
                    egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true),
                    |ui| {
                        if decisions == 0 {
                            ui.label(
                                RichText::new(TRAY_NOTHING_PICKED)
                                    .color(DashColors::text_secondary(dark_mode)),
                            );
                            return;
                        }
                        ui.label(
                            RichText::new(tray_label(decisions, counts.transactions)).strong(),
                        );
                        if counts.rechecks > 0 {
                            ui.label(tray_recheck_label(counts.rechecks));
                        }
                    },
                );
            });
        });
    }

    /// Open the confirm step for the staged decisions across the node set.
    fn open_review_for_node_set(&mut self) {
        self.open_review_for_node_set_at(Utc::now());
    }

    fn open_review_for_node_set_at(&mut self, now: DateTime<Utc>) {
        if self.pending_vote_operation.is_some() {
            return;
        }
        // This review may already be open: it keeps the time typed into it.
        let already_open = self.confirm_open && self.retry.is_none();
        self.retry = None;
        if !already_open {
            self.seed_confirm_schedule(now);
        }
        self.node_overrides.clear();
        for node in &self.late_nodes {
            self.node_overrides.insert(*node, NodeTiming::DontUse);
        }
        self.confirm_status = VoteHandlingStatus::NotStarted;
        self.confirm_open = true;
    }

    /// Apply an `Adjust nodes` choice for one node. Any choice other than
    /// `Don't use this node` includes a node loaded after the decisions were
    /// staged.
    fn set_node_timing(&mut self, voter: Identifier, timing: NodeTiming) {
        if timing == NodeTiming::Batch {
            self.node_overrides.remove(&voter);
        } else {
            self.node_overrides.insert(voter, timing);
        }
        if timing != NodeTiming::DontUse {
            self.late_nodes.remove(&voter);
        }
    }

    /// Stage `choice` for a contest, or clear it when it is already staged.
    fn set_selected_vote(&mut self, contest: &ContestedName, choice: ResourceVoteChoice) {
        let name = &contest.normalized_contested_name;
        if self
            .selected_votes
            .iter()
            .any(|vote| vote.contested_name == *name && vote.vote_choice == choice)
        {
            self.clear_choice(name);
        } else {
            self.stage_choice(contest, choice);
        }
    }

    /// Start the fixed-time input from a time the decisions under review
    /// accept: ahead of `now` and before the earliest of their deadlines.
    fn seed_confirm_schedule(&mut self, now: DateTime<Utc>) {
        let earliest_end = self
            .review_votes()
            .iter()
            .filter_map(|vote| self.review_end_time(vote))
            .min();
        let now_ms = datetime::unix_millis(now).unwrap_or_default();
        if let Some(time) =
            datetime::instant_from_unix_millis(default_dpns_schedule_time(now_ms, earliest_end))
        {
            self.confirm_schedule.set_time(time);
        }
    }

    /// The deadline a reviewed decision is held to. The cards may have read
    /// it after the choice was staged.
    fn review_end_time(&self, vote: &SelectedVote) -> Option<u64> {
        self.contest_end_time(&vote.contested_name)
            .or(vote.end_time)
    }

    /// The contest's voting deadline as the cards last read it.
    fn contest_end_time(&self, contested_name: &str) -> Option<u64> {
        self.cards
            .iter()
            .find(|card| card.name() == contested_name)
            .and_then(|card| card.contest.end_time)
    }

    /// Decisions the confirm step covers: the retried one alone, else every
    /// staged one.
    fn review_votes(&self) -> &[SelectedVote] {
        match &self.retry {
            Some(retry) => std::slice::from_ref(&retry.vote),
            None => &self.selected_votes,
        }
    }

    /// `Review again` on a failed drawer row: confirm that one node × name
    /// again. The staged decisions are not part of it and stay in the tray.
    fn review_failed_target(&mut self, outcome: &DpnsVoteOutcome) {
        self.review_failed_target_at(outcome, Utc::now());
    }

    fn review_failed_target_at(&mut self, outcome: &DpnsVoteOutcome, now: DateTime<Utc>) {
        self.retry = Some(RetryReview {
            voter: outcome.target.key.voter_id,
            vote: SelectedVote {
                contested_name: outcome.target.contested_name.clone(),
                vote_choice: outcome.target.requested_choice,
                end_time: self.contest_end_time(&outcome.target.contested_name),
            },
        });
        self.seed_confirm_schedule(now);
        self.node_overrides.clear();
        self.confirm_timing = ConfirmTiming::Now;
        self.confirm_status = VoteHandlingStatus::NotStarted;
        self.confirm_open = true;
    }

    /// `Needs attention` row (VOTE-FR-084): unconfirmed, failed or missed
    /// targets, linking to the drawer or Scheduled.
    fn render_needs_attention(&mut self, ui: &mut Ui) {
        let attention = needs_attention(
            self.vote_operations.operations(),
            self.session_started_ms,
            &self.app_context.dismissed_dpns_vote_operations(),
            now_ms(),
        );
        if attention.is_empty() {
            return;
        }
        let dark_mode = ui.visuals().dark_mode;
        egui::Frame::group(ui.style())
            .stroke(egui::Stroke::new(1.0, DashColors::warning_color(dark_mode)))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(needs_attention_line(attention))
                            .color(DashColors::warning_color(dark_mode)),
                    );
                    if attention.checking + attention.failed > 0
                        && ui.button("Show progress").clicked()
                    {
                        self.show_vote_progress(ui.ctx());
                    }
                    if attention.missed_schedules > 0 && ui.button("Open Scheduled").clicked() {
                        self.view = VotesView::Scheduled;
                    }
                });
            });
        ui.add_space(6.0);
    }

    /// Progress shows in the non-blocking drawer, never a window overlay
    /// (VOTE-FR-035/083).
    fn show_vote_progress(&self, ctx: &egui::Context) {
        progress_drawer::expand(ctx);
    }
    fn render_table_past_contests(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let dark_mode = ui.style().visuals.dark_mode;
            ui.label(RichText::new("Filter by name:").color(DashColors::text_primary(dark_mode)));
            ui.add(styled_text_edit_singleline(&mut self.past_filter_term))
                .on_hover_text(NAME_FILTER_LOOKALIKES_HINT);
        });

        let contested_names = self.past_contests();

        // Allocate space for refreshing indicator
        // Space allocation for UI elements is handled by the layout system

        egui::ScrollArea::both().show(ui, |ui| {
            TableBuilder::new(ui)
                .striped(false)
                .resizable(true)
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .column(Column::auto().resizable(true)) // Name
                .column(Column::auto().resizable(true)) // Ended Time
                .column(Column::auto().resizable(true)) // Last Updated
                .column(Column::auto().resizable(true)) // Outcome
                .column(Column::remainder()) // details
                .header(30.0, |mut header| {
                    header.col(|ui| {
                        let label = self.sort_header_label(SortColumn::ContestedName, "Name");
                        if ui.button(label).clicked() {
                            self.toggle_sort(SortColumn::ContestedName);
                        }
                    });
                    header.col(|ui| {
                        let label = self.sort_header_label(SortColumn::EndingTime, "Ended Time");
                        if ui.button(label).clicked() {
                            self.toggle_sort(SortColumn::EndingTime);
                        }
                    });
                    header.col(|ui| {
                        let label = self.sort_header_label(SortColumn::LastUpdated, "Last Updated");
                        if ui.button(label).clicked() {
                            self.toggle_sort(SortColumn::LastUpdated);
                        }
                    });
                    header.col(|ui| {
                        let label = self.sort_header_label(SortColumn::AwardedTo, "Outcome");
                        if ui.button(label).clicked() {
                            self.toggle_sort(SortColumn::AwardedTo);
                        }
                    });
                    header.col(|ui| {
                        ui.label(RichText::new("details").strong());
                    });
                })
                .body(|mut body| {
                    for contested_name in &contested_names {
                        body.row(crate::ui::theme::Spacing::TABLE_ROW_HEIGHT, |mut row| {
                            // Name
                            row.col(|ui| {
                                let dark_mode = ui.style().visuals.dark_mode;
                                ui.label(
                                    RichText::new(&contested_name.normalized_contested_name)
                                        .color(DashColors::text_primary(dark_mode)),
                                );
                            });
                            // Ended Time
                            row.col(|ui| {
                                let dark_mode = ui.style().visuals.dark_mode;
                                if let Some(ended_time) = contested_name.end_time {
                                    if let Some(dt) =
                                        datetime::instant_from_unix_millis(ended_time)
                                    {
                                        ui.label(
                                            RichText::new(timestamp_with_relative(dt))
                                                .color(DashColors::text_primary(dark_mode)),
                                        );
                                    } else {
                                        ui.label(
                                            RichText::new("Invalid timestamp")
                                                .color(DashColors::text_primary(dark_mode)),
                                        );
                                    }
                                } else {
                                    ui.label(
                                        RichText::new("Fetching")
                                            .color(DashColors::text_primary(dark_mode)),
                                    );
                                }
                            });
                            // Last Updated
                            row.col(|ui| {
                                let dark_mode = ui.style().visuals.dark_mode;
                                if let Some(last_updated) = contested_name.last_updated {
                                    if let Some(dt) =
                                        datetime::instant_from_unix_secs(last_updated)
                                    {
                                        let rel = HumanTime::from(dt).to_string();
                                        if rel.contains("seconds") {
                                            ui.label(
                                                RichText::new("now")
                                                    .color(DashColors::text_primary(dark_mode)),
                                            );
                                        } else {
                                            ui.label(
                                                RichText::new(rel)
                                                    .color(DashColors::text_primary(dark_mode)),
                                            );
                                        }
                                    } else {
                                        ui.label(
                                            RichText::new("Invalid timestamp")
                                                .color(DashColors::text_primary(dark_mode)),
                                        );
                                    }
                                } else {
                                    ui.label(
                                        RichText::new("Fetching")
                                            .color(DashColors::text_primary(dark_mode)),
                                    );
                                }
                            });
                            // Awarded To
                            row.col(|ui| {
                                let dark_mode = ui.style().visuals.dark_mode;
                                match contested_name.state {
                                    ContestState::Unknown => {
                                        ui.label(
                                            RichText::new("Fetching")
                                                .color(DashColors::text_primary(dark_mode)),
                                        );
                                    }
                                    ContestState::Joinable | ContestState::Ongoing => {
                                        ui.label(
                                            RichText::new("Active")
                                                .color(DashColors::text_primary(dark_mode)),
                                        );
                                    }
                                    ContestState::WonBy(identifier) => {
                                        let winner = contested_name
                                            .contestants
                                            .as_ref()
                                            .and_then(|contestants| {
                                                contestants
                                                    .iter()
                                                    .find(|contestant| contestant.id == identifier)
                                            })
                                            .map(|contestant| contestant.name.as_str());
                                        ui.label(went_to_label(
                                            winner,
                                            &short_identifier(identifier),
                                        ));
                                        if ui.small_button("Copy ID").clicked() {
                                            ui.ctx()
                                                .copy_text(identifier.to_string(Encoding::Base58));
                                        }
                                    }
                                    ContestState::Locked => {
                                        ui.label(
                                            RichText::new(LOCKED_FOR_GOOD)
                                                .color(DashColors::text_primary(dark_mode)),
                                        );
                                    }
                                }
                            });
                            row.col(|ui| {
                                if let Some(url) = platform_explorer_contest_url(
                                    self.app_context.network(),
                                    &contested_name.normalized_contested_name,
                                ) {
                                    ui.hyperlink_to("details", url)
                                        .on_hover_text("Open this contest in Platform Explorer in your web browser.");
                                }
                            });
                        });
                    }
                });
        });
    }

    /// Scheduled view grouped by decision (VOTE-FR-088): one row per name ×
    /// choice × time with an expandable node list carrying per-node status
    /// and actions. The order is fixed (name, then time): the view has no
    /// sort control, and the History sort must not reach it.
    fn render_table_scheduled_votes(&mut self, ui: &mut Ui) -> AppAction {
        let mut action = AppAction::None;
        let mut show_cast_progress = false;
        let groups = Arc::clone(&self.scheduled_groups);
        let now = Utc::now().timestamp_millis().max(0) as u64;
        egui::ScrollArea::both().show(ui, |ui| {
            for (index, group) in groups.iter().enumerate() {
                let dark_mode = ui.visuals().dark_mode;
                let choice = vote_choice_label(
                    group.choice,
                    self.candidate_name(&group.contested_name, group.choice),
                );
                let preset = group.rows.iter().find_map(|row| {
                    let (_, key) = &row.journal_target;
                    self.relative_schedule_labels
                        .get(&(key.clone(), group.unix_timestamp))
                });
                let when = match preset {
                    Some(preset) => relative_schedule_label(
                        *preset,
                        &datetime::local_date_time_from_unix_millis(group.unix_timestamp),
                    ),
                    None => datetime::instant_from_unix_millis(group.unix_timestamp)
                        .map_or_else(|| "Invalid timestamp".to_owned(), timestamp_with_relative),
                };
                let needs_attention = group.rows.iter().any(|row| {
                    schedule_is_missed(
                        row.status,
                        VoteTiming::Scheduled(row.vote.unix_timestamp),
                        now,
                    ) || scheduled_failure_guidance(row.status, row.failure).is_some()
                });
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        RichText::new(format!(
                            "{name}.dash · {choice}",
                            name = group.contested_name
                        ))
                        .strong()
                        .color(DashColors::text_primary(dark_mode)),
                    );
                    ui.label(RichText::new(when).color(DashColors::text_secondary(dark_mode)));
                    egui::CollapsingHeader::new(scheduled_nodes_label(group.rows.len()))
                        .id_salt(("scheduled_group", index))
                        .default_open(group.rows.len() <= 3 || needs_attention)
                        .show(ui, |ui| {
                            self.render_scheduled_group_rows(
                                ui,
                                index,
                                &group.rows,
                                &mut action,
                                &mut show_cast_progress,
                            );
                        });
                });
                ui.add_space(6.0);
            }
        });
        if show_cast_progress {
            self.show_vote_progress(ui.ctx());
        }
        action
    }

    /// The node list inside one scheduled decision: status, guidance and the
    /// per-node Remove / Edit / Cast now actions.
    fn render_scheduled_group_rows(
        &mut self,
        ui: &mut Ui,
        group_index: usize,
        rows: &[ScheduledDpnsVoteRow],
        action: &mut AppAction,
        show_cast_progress: &mut bool,
    ) {
        let now = Utc::now().timestamp_millis().max(0) as u64;
        TableBuilder::new(ui)
            .id_salt(("scheduled_group_rows", group_index))
            .striped(false)
            .resizable(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::auto().resizable(true)) // Voter
            .column(Column::initial(280.0).resizable(true)) // Status
            .column(Column::auto().resizable(true)) // Actions
            .body(|mut body| {
                for scheduled_row in rows {
                    let vote = &scheduled_row.vote;
                    let pending_key = DpnsScheduledVoteKey {
                        network: scheduled_row.journal_target.1.network,
                        voter_id: vote.voter_id,
                        contested_name: vote.contested_name.clone(),
                    };
                    let missed = schedule_is_missed(
                        scheduled_row.status,
                        VoteTiming::Scheduled(vote.unix_timestamp),
                        now,
                    );
                    let failure_guidance = if missed {
                        Some(MISSED_SCHEDULE_GUIDANCE)
                    } else {
                        scheduled_failure_guidance(scheduled_row.status, scheduled_row.failure)
                    };
                    let height = if failure_guidance.is_some() { 95.0 } else { 25.0 };
                    body.row(height, |mut row| {
                        row.col(|ui| {
                            let voter = self
                                .voting_identities
                                .iter()
                                .find(|identity| identity.identity.id() == vote.voter_id)
                                .and_then(|identity| identity.alias.clone())
                                .unwrap_or_else(|| crate::model::identity_name::masternode_label(vote.voter_id, None));
                            ui.add(Label::new(voter));
                        });
                        row.col(|ui| {
                            let dark_mode = ui.style().visuals.dark_mode;
                            ui.vertical(|ui| {
                                let status = if missed {
                                    "Missed automatic vote"
                                } else {
                                    target_outcome_label(scheduled_row.status, scheduled_row.failure)
                                };
                                ui.label(
                                    RichText::new(status)
                                        .color(DashColors::text_primary(dark_mode)),
                                );
                                if let Some(guidance) = failure_guidance {
                                    ui.add(Label::new(guidance).wrap());
                                }
                            });
                        });
                        row.col(|ui| {
                            if ui
                                .add_enabled(
                                    scheduled_vote_remove_enabled(scheduled_row.status),
                                    Button::new("Remove"),
                                )
                                .disabled_tooltip(
                                    "This scheduled vote cannot be removed while its result is being checked.",
                                )
                                .clicked()
                            {
                                *action = AppAction::BackendTask(BackendTask::ContestedResourceTask(
                                    scheduled_vote_removal_task(scheduled_row),
                                ));
                            }
                            let dispatch_pending =
                                self.pending_scheduled_actions.contains_key(&pending_key);
                            if ui
                                .add_enabled(
                                    scheduled_row.status == DpnsVoteTargetStatus::Scheduled
                                        && !dispatch_pending,
                                    Button::new("Edit"),
                                )
                                .disabled_tooltip(
                                    "Only scheduled votes that have not started can be edited.",
                                )
                                .clicked()
                            {
                                self.open_schedule_editor(scheduled_row);
                            }
                            let voter = self
                                .voting_identities
                                .iter()
                                .find(|identity| identity.identity.id() == vote.voter_id)
                                .cloned();
                            let cast_enabled =
                                scheduled_vote_cast_enabled(scheduled_row.status, dispatch_pending)
                                    && voter.is_some();
                            if ui
                                .add_enabled(cast_enabled, Button::new("Cast now"))
                                .disabled_tooltip(
                                    "Load this node's voting key and wait for any pending submission to finish before casting.",
                                )
                                .clicked()
                                && let Some(found) = voter
                            {
                                let task = BackendTask::ContestedResourceTask(
                                    ContestedResourceTask::CastScheduledVote(
                                        vote.clone(),
                                        Box::new(found),
                                    ),
                                );
                                let context = BackendTaskContext::for_dispatch_on(
                                    &task,
                                    self.app_context.network(),
                                );
                                self.pending_scheduled_actions
                                    .insert(pending_key.clone(), context.clone());
                                *action = AppAction::BackendTaskWithContext { task, context };
                                *show_cast_progress = true;
                            }
                        });
                    });
                }
            });
    }

    fn open_schedule_editor(&mut self, row: &ScheduledDpnsVoteRow) {
        let Ok(poll_id) = self.app_context.dpns_vote_poll_id(&row.vote.contested_name) else {
            return;
        };
        let key = DpnsVoteTargetKey {
            network: self.app_context.network(),
            voter_id: row.vote.voter_id,
            vote_poll_id: poll_id,
        };
        let node_label = self
            .voting_identities
            .iter()
            .find(|identity| identity.identity.id() == row.vote.voter_id)
            .and_then(|identity| identity.alias.clone())
            .unwrap_or_else(|| {
                crate::model::identity_name::masternode_label(row.vote.voter_id, None)
            });
        let mut choices = vec![
            (
                ResourceVoteChoice::Lock,
                vote_choice_label(ResourceVoteChoice::Lock, None),
            ),
            (
                ResourceVoteChoice::Abstain,
                vote_choice_label(ResourceVoteChoice::Abstain, None),
            ),
        ];
        if let Some(candidates) = self.candidate_names.get(&row.vote.contested_name) {
            choices.extend(candidates.iter().map(|(candidate_id, name)| {
                (
                    ResourceVoteChoice::TowardsIdentity(*candidate_id),
                    vote_choice_label(
                        ResourceVoteChoice::TowardsIdentity(*candidate_id),
                        Some(name),
                    ),
                )
            }));
        }
        if !choices.iter().any(|(choice, _)| *choice == row.vote.choice) {
            choices.push((row.vote.choice, vote_choice_label(row.vote.choice, None)));
        }
        self.scheduled_vote_editor = ScheduledVoteEditor::new(
            row.clone(),
            key,
            node_label,
            choices,
            self.contest_end_time(&row.vote.contested_name),
        );
    }

    /// The batch timing the confirm step resolves targets with.
    fn batch_timing(&self, now_ms: u64) -> Result<BatchTiming, ReviewPlanError> {
        match self.confirm_timing {
            ConfirmTiming::Now => Ok(BatchTiming::Now),
            ConfirmTiming::BeforeEnd => Ok(BatchTiming::BeforeEnd(self.relative_preset)),
            ConfirmTiming::At => {
                let at = self
                    .confirm_schedule
                    .current_value()
                    .ok_or(ReviewPlanError::ScheduleIsNotAValidTime)?;
                // Each contest's deadline is checked when the plan is composed.
                validate_dpns_schedule_time(at, now_ms, None)
                    .map_err(|_| ReviewPlanError::ScheduleIsNotInTheFuture)?;
                Ok(BatchTiming::At(at))
            }
        }
    }

    /// The cached display name of a `TowardsIdentity` candidate.
    ///
    /// A keyed lookup into the refresh-time index — no lock and no allocation,
    /// because every render path calls this once per row, every frame.
    fn candidate_name(&self, contested_name: &str, choice: ResourceVoteChoice) -> Option<&str> {
        let ResourceVoteChoice::TowardsIdentity(candidate_id) = choice else {
            return None;
        };
        self.candidate_names
            .get(contested_name)?
            .get(&candidate_id)
            .map(String::as_str)
    }

    fn rebuild_candidate_names(&mut self) {
        self.candidate_names =
            candidate_name_index(&self.active_contests, &self.contested_names.lock_recover());
    }

    fn sync_vote_progress(&mut self) {
        let Some(changed) = self.vote_operations.sync_progress(&self.app_context) else {
            return;
        };
        self.rebuild_scheduled_vote_rows();
        let changed: BTreeMap<_, _> = changed
            .into_iter()
            .map(|(previous, outcome)| (outcome.target.key.clone(), (previous, outcome)))
            .collect();
        for card in &mut self.cards {
            let Some(poll) = card.vote_poll_id else {
                continue;
            };
            for node in &mut card.nodes {
                let key = DpnsVoteTargetKey {
                    network: self.app_context.network(),
                    voter_id: node.node,
                    vote_poll_id: poll,
                };
                let Some((previous, outcome)) = changed.get(&key) else {
                    continue;
                };
                let state = if outcome.status == DpnsVoteTargetStatus::Confirmed {
                    if newly_applied_vote(*previous, outcome) {
                        node.changes = node.changes.after_applied_vote(node.current.is_some());
                    }
                    node.current = Some(outcome.target.requested_choice);
                    DpnsCurrentVoteState::Available(node.current)
                } else {
                    self.vote_state.state(node.node, poll)
                };
                node.status = NodeContestStatus::classify(
                    state,
                    self.vote_operations.target_status(&key),
                    node.changes,
                );
            }
            card.placement = place_card(&card.nodes);
        }
    }

    fn rebuild_scheduled_vote_rows(&mut self) {
        let rows = self.vote_operations.scheduled_vote_rows();
        self.relative_schedule_labels = rows
            .iter()
            .filter_map(|row| {
                let (operation_id, key) = &row.journal_target;
                let at = row.vote.unix_timestamp;
                let preset = self
                    .vote_operations
                    .operation(*operation_id)?
                    .outcome(key)?
                    .relative_schedule_preset_ms?;
                let preset = std::time::Duration::from_millis(preset);
                Some(((key.clone(), at), preset))
            })
            .collect();
        self.scheduled_groups = group_scheduled_rows(rows.clone()).into();
        *self.scheduled_votes.lock_recover() = rows;
    }

    fn render_voting_identity_load_error(&mut self, ui: &mut Ui) {
        ui.colored_label(
            DashColors::warning_color(ui.visuals().dark_mode),
            "Your nodes could not be loaded from this device. Retry loading before voting.",
        );
        if ui.button("Retry loading nodes").clicked() {
            self.refresh_on_arrival();
        }
    }

    /// The confirm step (VOTE-FR-080): an aggregate of the staged decisions
    /// across the node set, the batch timing, and `Adjust nodes`.
    fn show_confirm_step(&mut self, ui: &mut Ui) -> AppAction {
        let mut action = AppAction::None;
        let dark_mode = ui.style().visuals.dark_mode;

        if self.voting_identity_load_error.is_some() {
            self.render_voting_identity_load_error(ui);
            if ComponentStyles::add_secondary_button(ui, "Close", dark_mode).clicked() {
                self.confirm_open = false;
            }
            return action;
        }
        if self.voting_identities.is_empty() {
            let (heading, detail, button) = self.no_voting_nodes_copy();
            ui.colored_label(DashColors::warning_color(dark_mode), heading);
            ui.label(detail);
            ui.horizontal(|ui| {
                if ComponentStyles::add_primary_button(ui, button).clicked() {
                    self.load_node_requested = true;
                    self.confirm_open = false;
                }
                if ComponentStyles::add_secondary_button(ui, "Close", dark_mode).clicked() {
                    self.confirm_open = false;
                }
            });
            return action;
        }
        if self.review_votes().is_empty() {
            ui.colored_label(
                DashColors::warning_color(dark_mode),
                "No decisions are staged. Pick a choice on at least one name, then try again.",
            );
            if ComponentStyles::add_secondary_button(ui, "Back to To decide", dark_mode).clicked() {
                self.confirm_open = false;
            }
            return action;
        }

        let plan = self.build_review_plan();
        match &plan {
            Ok(plan) => {
                ui.heading(confirm_title(plan.decisions.len(), plan.node_count()));
                for (decision, nodes) in &plan.decisions {
                    let choice = vote_choice_label(
                        decision.choice,
                        self.candidate_name(&decision.contested_name, decision.choice),
                    );
                    let mut row = decision_row(&decision.contested_name, &choice, *nodes);
                    if let Some(end) = decision.end_time {
                        row = format!(
                            "{row} · {ends}",
                            ends = ends_in_label(time_left(end, now_ms()))
                        );
                    }
                    ui.label(row);
                }
                ui.add_space(6.0);
                if let Some(line) = confirm_transactions_line(plan.transaction_count()) {
                    ui.label(line);
                }
                if plan.recheck_count() > 0 {
                    ui.label(confirm_recheck_line(plan.recheck_count()));
                }
                let changes = plan.aggregate.change_count();
                if changes > 0 {
                    ui.colored_label(
                        DashColors::warning_color(dark_mode),
                        confirm_change_warning(changes),
                    );
                }
                if plan.aggregate.ends_soon_now > 0 {
                    ui.label(ends_soon_now_line(plan.aggregate.ends_soon_now));
                }
                let skipped = plan.aggregate.skipped_by_reason();
                if !skipped.is_empty() {
                    ui.label(RichText::new(skipped_header(plan.aggregate.skipped.len())).strong());
                    for (reason, count) in skipped {
                        ui.label(skipped_reason_line(count, reason));
                    }
                }
                for exclusion in [
                    NodeExclusion::NotInMasternodeList,
                    NodeExclusion::NoVotingKey,
                ] {
                    let count = self
                        .resolved_nodes
                        .excluded
                        .iter()
                        .filter(|(_, reason)| *reason == exclusion)
                        .count();
                    if count > 0 {
                        ui.label(excluded_nodes_line(count, exclusion));
                    }
                }
            }
            Err(error) => {
                ui.colored_label(DashColors::warning_color(dark_mode), error.to_string());
            }
        }

        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.label("When:");
            for timing in ConfirmTiming::ALL {
                if ui
                    .selectable_label(self.confirm_timing == timing, timing.label())
                    .clicked()
                {
                    self.confirm_timing = timing;
                }
            }
        });
        match self.confirm_timing {
            ConfirmTiming::Now => {}
            ConfirmTiming::BeforeEnd => {
                ui.horizontal(|ui| {
                    let mut minutes = self.relative_preset.as_secs() / 60;
                    ui.label("Lead time before the end, in minutes:");
                    if ui
                        .add(egui::DragValue::new(&mut minutes).range(1..=7 * 24 * 60))
                        .changed()
                    {
                        self.set_relative_preset(std::time::Duration::from_secs(minutes * 60));
                    }
                    ui.label(before_end_phrase(self.relative_preset));
                });
                ui.colored_label(DashColors::warning_color(dark_mode), KEEP_RUNNING_MESSAGE);
            }
            ConfirmTiming::At => {
                self.confirm_schedule.show(ui);
                ui.colored_label(DashColors::warning_color(dark_mode), KEEP_RUNNING_MESSAGE);
            }
        }

        egui::CollapsingHeader::new("Adjust nodes")
            .default_open(false)
            .show(ui, |ui| self.render_adjust_nodes(ui, plan.as_ref().ok()));

        let submitted = plan.as_ref().map_or(0, ReviewPlan::effective_count);
        let transactions = plan.as_ref().map_or(0, ReviewPlan::transaction_count);
        let rechecks = plan.as_ref().map_or(0, ReviewPlan::recheck_count);
        let all_now = plan.as_ref().is_ok_and(|plan| !plan.has_scheduled());
        let submit_disabled_reason = if plan.is_err() {
            "These votes cannot be submitted yet. Fix the problem shown above and try again."
        } else {
            "Nothing can be submitted. Choose at least one node and a vote it has not already cast."
        };
        // Holding Enter after opening the sheet must never confirm a vote,
        // including when the primary button has keyboard focus.
        let repeated_enter = ui.input(|input| {
            input.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Key {
                        key: egui::Key::Enter,
                        pressed: true,
                        repeat: true,
                        ..
                    }
                )
            })
        });
        let can_submit = submitted > 0 && !repeated_enter;
        let (mut submit_clicked, mut cancel_clicked) = ui
            .with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let submit_clicked = ComponentStyles::add_primary_button_enabled(
                    ui,
                    can_submit,
                    confirm_button_label(transactions, rechecks, all_now),
                )
                .disabled_tooltip(submit_disabled_reason)
                .clicked();
                let cancel_clicked = ui
                    .add(ComponentStyles::secondary_button("Cancel", dark_mode))
                    .clicked();
                (submit_clicked, cancel_clicked)
            })
            .inner;
        // Enter confirms, Esc cancels (VOTE-FR-080) — unless a text field has focus.
        if !ui.ctx().egui_wants_keyboard_input() {
            ui.input_mut(|input| {
                if can_submit && input.consume_key(egui::Modifiers::NONE, egui::Key::Enter) {
                    submit_clicked = true;
                }
                if input.consume_key(egui::Modifiers::NONE, egui::Key::Escape) {
                    cancel_clicked = true;
                }
            });
        }
        if submit_clicked {
            action = self.submit_confirmed_votes();
            if matches!(action, AppAction::BackendTask(_)) {
                // The confirm step closes at once; the drawer tracks progress
                // and the staged decisions clear when the operation reports.
                self.confirm_open = false;
                self.show_vote_progress(ui.ctx());
            }
        }
        if cancel_clicked {
            // Cancel closes the confirm step; staged decisions stay in the tray.
            self.confirm_open = false;
            self.retry = None;
            self.confirm_status = VoteHandlingStatus::NotStarted;
        }
        if let VoteHandlingStatus::Failed(error) = &self.confirm_status {
            ui.colored_label(DashColors::error_color(dark_mode), error.to_string());
        }
        action
    }

    /// Change the "before the end" lead time. Nodes set to it under `Adjust
    /// nodes` follow, so the header and every node use one lead time.
    fn set_relative_preset(&mut self, preset: std::time::Duration) {
        self.relative_preset = preset;
        for timing in self.node_overrides.values_mut() {
            if let NodeTiming::Override(BatchTiming::BeforeEnd(lead)) = timing {
                *lead = preset;
            }
        }
    }

    /// Targets of `operation` placed "before the end" and the lead time they
    /// used: nodes following a `When voting is about to end` batch and nodes
    /// set to it under `Adjust nodes`.
    fn relative_schedule_labels_for(
        &self,
        operation: &DpnsVoteOperation,
    ) -> Option<RelativeScheduleLabels> {
        let targets: BTreeSet<DpnsVoteTargetKey> = operation
            .targets
            .iter()
            .map(|outcome| &outcome.target.key)
            .filter(|key| match self.node_overrides.get(&key.voter_id) {
                Some(NodeTiming::Override(timing)) => matches!(timing, BatchTiming::BeforeEnd(_)),
                Some(NodeTiming::DontUse) => false,
                Some(NodeTiming::Batch) | None => self.confirm_timing == ConfirmTiming::BeforeEnd,
            })
            .cloned()
            .collect();
        (!targets.is_empty()).then_some(RelativeScheduleLabels {
            preset: self.relative_preset,
            targets,
        })
    }

    /// `Adjust nodes`: per-node timing and the full node × name list.
    fn render_adjust_nodes(&mut self, ui: &mut Ui, plan: Option<&ReviewPlan>) {
        let nodes = self.confirm_nodes();
        for node in &nodes {
            let current = self
                .node_overrides
                .get(&node.voter_id)
                .copied()
                .unwrap_or(NodeTiming::Batch);
            let mut picked = None;
            ui.horizontal(|ui| {
                ui.label(node_label(node.voter_id, &self.node_labels));
                ComboBox::from_id_salt(("adjust_node", node.voter_id))
                    .selected_text(node_timing_label(current))
                    .show_ui(ui, |ui| {
                        for option in [
                            NodeTiming::Batch,
                            NodeTiming::Override(BatchTiming::Now),
                            NodeTiming::Override(BatchTiming::BeforeEnd(self.relative_preset)),
                            NodeTiming::DontUse,
                        ] {
                            if ui
                                .selectable_label(current == option, node_timing_label(option))
                                .clicked()
                            {
                                picked = Some(option);
                            }
                        }
                    });
            });
            if let Some(option) = picked {
                self.set_node_timing(node.voter_id, option);
            }
        }
        let Some(plan) = plan else {
            return;
        };
        ui.separator();
        egui::Grid::new("adjust_nodes_targets")
            .num_columns(4)
            .striped(true)
            .show(ui, |ui| {
                for target in plan.targets() {
                    ui.label(node_label(target.key.voter_id, &self.node_labels));
                    ui.label(format!("{name}.dash", name = target.contested_name));
                    ui.label(self.review_choice_line(plan, target));
                    let timing = match target.timing {
                        VoteTiming::Now => "Now".to_owned(),
                        VoteTiming::Scheduled(at) => datetime::local_date_time_from_unix_millis(at),
                    };
                    let changes = self
                        .cards
                        .iter()
                        .find(|card| card.vote_poll_id == Some(target.key.vote_poll_id))
                        .and_then(|card| {
                            card.nodes
                                .iter()
                                .find(|node| node.node == target.key.voter_id)
                        })
                        .map(|node| node.changes);
                    ui.label(match changes {
                        Some(changes) if target.current_choice.is_some() => {
                            format!("{timing} · {left}", left = changes_left_label(changes))
                        }
                        _ => timing,
                    });
                    ui.end_row();
                }
            });
    }

    /// One `Adjust nodes` row: the choice the node holds and the requested one.
    ///
    /// A target only checked again carries no reviewed current choice, so it
    /// is worded from the plan instead of being read as a node that never voted.
    fn review_choice_line(&self, plan: &ReviewPlan, target: &DpnsVoteTarget) -> String {
        let requested = vote_choice_label(
            target.requested_choice,
            self.candidate_name(&target.contested_name, target.requested_choice),
        );
        if plan.aggregate.is_recheck(&target.key) {
            return review_recheck_line(&requested);
        }
        let current = review_current_choice_label(
            target.current_choice,
            target
                .current_choice
                .and_then(|choice| self.candidate_name(&target.contested_name, choice)),
        );
        review_choice_line(&current, &requested)
    }

    /// Record a failed submission and surface it the way the rest of the app
    /// surfaces errors: a banner carrying the technical chain in its details.
    ///
    /// Raised here rather than in the render loop, because `set_global` called
    /// every frame would resurrect a banner the user just dismissed.
    fn fail_submission(&mut self, error: impl Into<VoteSubmissionError>) {
        let error = error.into();
        self.submission_error_banner.raise_persistent(
            self.app_context.egui_ctx(),
            error.to_string(),
            MessageType::Error,
        );
        if let Some(handle) = &self.submission_error_banner {
            handle.with_details(&error);
        }
        self.confirm_status = VoteHandlingStatus::Failed(error);
    }

    /// Resolve every node × contest target the current review would submit.
    ///
    /// The confirm step and the submit click share this so the step cannot
    /// promise something other than what is sent.
    ///
    /// # Errors
    ///
    /// A [`ReviewPlanError`] naming the condition that blocks submission; its
    /// `Display` is the sentence the operator reads.
    fn build_review_plan(&self) -> Result<ReviewPlan, ReviewPlanError> {
        self.build_review_plan_at(Utc::now())
    }

    /// Nodes the confirm step composes with: the retried node alone, else the
    /// node set's voting nodes.
    fn confirm_nodes(&self) -> Vec<ComposerNode> {
        let included: BTreeSet<Identifier> = self.resolved_nodes.included.iter().copied().collect();
        self.voting_identities
            .iter()
            .map(|identity| identity.identity.id())
            .filter(|id| match &self.retry {
                Some(retry) => *id == retry.voter,
                None => included.contains(id),
            })
            .map(|voter_id| ComposerNode {
                voter_id,
                alias: self
                    .voting_identities
                    .iter()
                    .find(|identity| identity.identity.id() == voter_id)
                    .and_then(|identity| identity.alias.clone()),
            })
            .collect()
    }

    fn build_review_plan_at(&self, now: DateTime<Utc>) -> Result<ReviewPlan, ReviewPlanError> {
        let now_ms = now.timestamp_millis() as u64;
        let decisions = self
            .review_votes()
            .iter()
            .map(|vote| {
                let vote_poll_id = self
                    .app_context
                    .dpns_vote_poll_id(&vote.contested_name)
                    .map_err(|error| {
                        tracing::warn!(
                            ?error,
                            contested_name = vote.contested_name,
                            "Could not build a DPNS vote target"
                        );
                        ReviewPlanError::VotePollUnavailable {
                            source: Arc::new(error),
                        }
                    })?;
                Ok(Decision {
                    contested_name: vote.contested_name.clone(),
                    vote_poll_id,
                    choice: vote.vote_choice,
                    end_time: self.review_end_time(vote),
                })
            })
            .collect::<Result<Vec<_>, ReviewPlanError>>()?;
        let network = self.app_context.network();
        let standing = |voter_id: Identifier, vote_poll_id: Identifier| {
            let key = DpnsVoteTargetKey {
                network,
                voter_id,
                vote_poll_id,
            };
            // Changes left come from the card cache; an uncached contest never
            // blocks a vote, since Platform enforces the limit itself.
            let changes = self
                .cards
                .iter()
                .find(|card| card.vote_poll_id == Some(vote_poll_id))
                .and_then(|card| card.nodes.iter().find(|node| node.node == voter_id))
                .map_or(ChangesLeft::Unknown, |node| node.changes);
            NodeStanding {
                state: self.vote_state.state(voter_id, vote_poll_id),
                locked: self.vote_operations.target_status(&key).is_some(),
                changes,
                proof_can_decide: vote_proof_can_decide(
                    self.vote_state.proved_at(voter_id, vote_poll_id),
                    now_ms,
                ),
            }
        };
        let aggregate = compose(
            network,
            &decisions,
            &self.confirm_nodes(),
            standing,
            self.batch_timing(now_ms)?,
            &self.node_overrides,
            now_ms,
        )?;
        let decisions = decisions
            .into_iter()
            .map(|decision| {
                let nodes = aggregate
                    .targets
                    .iter()
                    .filter(|target| target.key.vote_poll_id == decision.vote_poll_id)
                    .count();
                (decision, nodes)
            })
            .collect();
        Ok(ReviewPlan {
            aggregate,
            decisions,
        })
    }

    /// Clone the signing identities of the nodes casting in `plan`.
    ///
    /// Kept out of [`ReviewPlan`], which the confirm step rebuilds every frame:
    /// only the submit click needs owned identities.
    fn casting_voters(&self, plan: &ReviewPlan) -> Vec<QualifiedIdentity> {
        let casting: BTreeSet<Identifier> = plan
            .targets()
            .iter()
            .map(|target| target.key.voter_id)
            .collect();
        self.voting_identities
            .iter()
            .filter(|identity| casting.contains(&identity.identity.id()))
            .cloned()
            .collect()
    }

    fn submit_confirmed_votes(&mut self) -> AppAction {
        if self.pending_vote_operation.is_some() {
            return AppAction::None;
        }
        let plan = match self.build_review_plan() {
            Ok(plan) => plan,
            Err(error) => {
                self.fail_submission(error);
                return AppAction::None;
            }
        };
        if plan.aggregate.targets.is_empty() {
            let all_no_ops = !plan.aggregate.skipped.is_empty()
                && plan
                    .aggregate
                    .skipped
                    .iter()
                    .all(|skipped| skipped.reason == SkipReason::AlreadyVoted);
            self.fail_submission(if all_no_ops {
                VoteSubmissionError::AllNoOps
            } else {
                VoteSubmissionError::NoTargets
            });
            return AppAction::None;
        }
        let voters = self.casting_voters(&plan);
        let operation = AppContext::new_dpns_vote_operation(plan.aggregate.targets);
        let labels = self.relative_schedule_labels_for(&operation);
        self.submission_error_banner.take_and_clear();
        self.confirm_status = VoteHandlingStatus::NotStarted;
        self.submitted_retry = self.retry.take();
        self.pending_vote_operation = Some(operation.id);
        if self.submitted_retry.is_some() {
            // A retried target is not one of the staged decisions, so its
            // result must not clear any of them from the tray.
            self.submitted_votes.clear();
        } else {
            self.submitted_votes = self
                .selected_votes
                .iter()
                .cloned()
                .map(|vote| (vote.contested_name.clone(), vote))
                .collect();
        }
        AppAction::BackendTask(BackendTask::ContestedResourceTask(
            ContestedResourceTask::SubmitDpnsVoteOperation {
                operation,
                voters,
                replacing_scheduled_key: None,
                network: self.app_context.network(),
                relative_labels: labels,
            },
        ))
    }
}

// ---------------------------
// ScreenLike implementation
// ---------------------------
impl ScreenLike for DPNSScreen {
    fn refresh(&mut self) {
        if let Err(error) = self.vote_operations.refresh(&self.app_context) {
            tracing::warn!(?error, "Could not refresh cached DPNS vote operations");
        }
        self.rebuild_scheduled_vote_rows();

        self.active_contests = ActiveDpnsContestSnapshot::new(
            &self.app_context,
            self.app_context
                .ongoing_contested_names()
                .unwrap_or_default(),
        );
        *self.contested_names.lock_recover() =
            self.app_context.all_contested_names().unwrap_or_default();
        self.rebuild_candidate_names();

        let voter_ids = self
            .voting_identities
            .iter()
            .map(|identity| identity.identity.id())
            .collect::<Vec<_>>();
        let poll_ids = self.active_contests.vote_poll_ids();
        if let Err(error) = self
            .vote_state
            .refresh(&self.app_context, &voter_ids, &poll_ids)
        {
            tracing::warn!(?error, "Could not refresh cached DPNS vote state");
        }
        self.rebuild_cards();
        self.app_context.recompute_dpns_vote_attention();
    }

    fn refresh_on_arrival(&mut self) {
        // After a failed read the earlier nodes are unknown, so none is new.
        let nodes_were_known = self.voting_identity_load_error.is_none();
        let previous_voters: BTreeSet<Identifier> = self
            .voting_identities
            .iter()
            .map(|identity| identity.identity.id())
            .collect();
        match loaded_voting_identities(&self.app_context) {
            Ok(identities) => {
                self.voting_identities = identities;
                self.voting_identity_load_error = None;
            }
            Err(error) => {
                tracing::warn!(?error, "Could not reload local DPNS voting identities");
                self.voting_identities.clear();
                self.voting_identity_load_error = Some(error);
            }
        }
        // A node loaded after decisions were staged never joins them silently.
        if nodes_were_known && !self.selected_votes.is_empty() {
            for identity in &self.voting_identities {
                let id = identity.identity.id();
                if !previous_voters.contains(&id) {
                    self.late_nodes.insert(id);
                    self.node_overrides.entry(id).or_insert(NodeTiming::DontUse);
                }
            }
        }
        self.refresh();
    }

    fn display_backend_task_error(&mut self, context: &BackendTaskContext, _error: &TaskError) {
        self.finish_contest_refresh(context);
        self.finish_scheduled_dispatch(context);
        self.release_pending_on_error = self.pending_vote_operation.is_some_and(|operation_id| {
            dpns_operation_id(context, self.app_context.network()) == Some(operation_id)
        });
    }

    fn display_task_error(&mut self, error: &TaskError) -> bool {
        if let Err(refresh_error) = self.vote_state.reload(&self.app_context) {
            tracing::warn!(
                ?refresh_error,
                "Could not refresh proved DPNS votes after a task error"
            );
        }
        if self.release_pending_on_error {
            self.pending_vote_operation = None;
            self.submitted_votes.clear();
            self.release_pending_on_error = false;
            let retried = self.submitted_retry.take();
            // The confirm step closed when the submission was dispatched and
            // AppState banners the error; the decisions stay staged, so the
            // operator can confirm them again.
            if matches!(error, TaskError::DpnsVoteReviewRequired) {
                // A first vote became a change during preflight: reopen the
                // confirm on fresh vote state so it shows the change warning.
                self.confirm_status = VoteHandlingStatus::NotStarted;
                self.retry = retried;
                self.confirm_open = !self.review_votes().is_empty();
            }
        }
        if let Err(refresh_error) = self.vote_operations.refresh(&self.app_context) {
            tracing::warn!(
                ?refresh_error,
                "Could not refresh DPNS voting state after a task error"
            );
        }
        self.rebuild_scheduled_vote_rows();
        self.rebuild_cards();
        super::task_feedback::is_quiet(error)
    }

    fn display_backend_task_result(
        &mut self,
        context: &BackendTaskContext,
        result: BackendTaskSuccessResult,
    ) {
        self.finish_contest_refresh(context);
        self.finish_scheduled_dispatch(context);
        self.display_task_result(result);
    }

    fn display_task_result(&mut self, backend_task_success_result: BackendTaskSuccessResult) {
        let Some(result) = VotesPanelResult::of(&backend_task_success_result) else {
            return;
        };
        let current_network = self.app_context.network();
        match result {
            // A result for another network is not this panel's to apply.
            VotesPanelResult::OperationUpdated { network, .. }
            | VotesPanelResult::ScheduledSweepCompleted { network }
                if network != current_network => {}
            VotesPanelResult::OperationUpdated { operation_id, .. } => {
                if let Err(error) = self.vote_state.reload(&self.app_context) {
                    tracing::warn!(
                        ?error,
                        "Could not reload proved DPNS vote state after an operation update"
                    );
                }
                let owns_result = self.pending_vote_operation == Some(operation_id);
                if owns_result {
                    self.pending_vote_operation = None;
                    self.submitted_retry = None;
                    self.confirm_status = VoteHandlingStatus::NotStarted;
                    self.selected_votes.retain(|vote| {
                        self.submitted_votes.get(&vote.contested_name) != Some(vote)
                    });
                    self.submitted_votes.clear();
                }
                if let Err(error) = self.vote_operations.refresh(&self.app_context) {
                    tracing::warn!(
                        ?error,
                        "Could not refresh scheduled votes after an operation update"
                    );
                }
                self.rebuild_scheduled_vote_rows();
                self.rebuild_cards();
                self.app_context.recompute_dpns_vote_attention();
            }
            VotesPanelResult::ScheduledSweepCompleted { .. } => {
                self.refresh();
            }
            VotesPanelResult::ScheduledVotesInProgress => {
                if let Err(error) = self.vote_operations.refresh(&self.app_context) {
                    tracing::warn!(?error, "Could not refresh scheduled-vote operation state");
                }
                self.rebuild_scheduled_vote_rows();
            }
            VotesPanelResult::ScheduledVotesCleared => {
                if let Err(error) = self.vote_operations.refresh(&self.app_context) {
                    tracing::warn!(
                        ?error,
                        "Could not refresh scheduled votes after clearing them"
                    );
                }
                self.rebuild_scheduled_vote_rows();
            }
            // Sent mid-task and alike from every refresh, an older one on this
            // network included: it reloads the data, and only the refresh's
            // own result ends the wait.
            VotesPanelResult::ContestsRefreshed => self.refresh(),
        }
    }

    /// Render the Votes body inside an already laid-out central panel.
    ///
    /// The Masternodes screen owns the window chrome (top bar, left nav,
    /// segment header); this draws the sub-view chips and the active view.
    fn ui(&mut self, ui: &mut egui::Ui) -> AppAction {
        self.sync_vote_progress();
        let ctx = ui.ctx().clone();
        let ctx = &ctx;
        let mut action = AppAction::None;

        // `Review again` from the progress drawer, which lives outside this panel.
        if self.pending_vote_operation.is_none()
            && let Some(outcome) = self.app_context.take_dpns_vote_review_request()
        {
            self.view = VotesView::ToDecide;
            self.review_failed_target(&outcome);
        }
        if let Some(label) = self.app_context.take_dpns_votes_name_request() {
            self.show_contest(label);
        }

        ui.horizontal(|ui| {
            for view in VotesView::ALL {
                if ui.selectable_label(self.view == view, view.label()).clicked() {
                    self.view = view;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let dark_mode = ui.visuals().dark_mode;
                match self.view {
                    VotesView::Scheduled => {
                        if ComponentStyles::add_secondary_button(
                            ui,
                            "Remove finished votes",
                            dark_mode,
                        )
                        .clicked()
                        {
                            self.scheduled_clear_dialog = Some((
                                false,
                                ConfirmationDialog::new(
                                    "Remove finished votes",
                                    "Remove every finished scheduled vote from this device? Pending votes will stay scheduled.",
                                )
                                .danger_mode(true)
                                .confirm_text(Some("Remove finished votes")),
                            ));
                        }
                        if ComponentStyles::add_secondary_button(ui, "Remove all", dark_mode)
                            .clicked()
                        {
                            self.scheduled_clear_dialog = Some((
                                true,
                                ConfirmationDialog::new(
                                    "Remove all scheduled votes",
                                    "Remove every scheduled vote from this device? Votes already submitted to Platform cannot be undone.",
                                )
                                .danger_mode(true)
                                .confirm_text(Some("Remove all scheduled votes")),
                            ));
                        }
                    }
                    VotesView::ToDecide | VotesView::Voted | VotesView::History => {
                        let refreshing = self.refreshing_status == RefreshingStatus::Refreshing;
                        if ui
                            .add_enabled(
                                !refreshing,
                                ComponentStyles::secondary_button("Refresh", dark_mode),
                            )
                            .disabled_tooltip("Contests are already being refreshed.")
                        .clicked()
                        {
                            action = AppAction::BackendTask(BackendTask::ContestedResourceTask(
                                ContestedResourceTask::QueryDPNSContests,
                            ));
                        }
                    }
                }
            });
        });
        ui.add_space(8.0);

        if let Some(error) = self.vote_operations.read_error() {
            if self.journal_error_banner.is_none() || self.journal_error_banner.was_evicted() {
                self.journal_error_banner.raise_persistent(
                    ui.ctx(),
                    JOURNAL_UNAVAILABLE_MESSAGE,
                    MessageType::Warning,
                );
                if let Some(handle) = &self.journal_error_banner {
                    handle.with_details(error);
                }
            }
            // The banner is dismissible, but the warning has to outlive a
            // dismissal for as long as the history is unreliable — so the same
            // sentence falls back inline once the banner is gone, and never
            // renders twice at once.
            if self
                .journal_error_banner
                .as_ref()
                .and_then(BannerHandle::text)
                .is_none()
            {
                ui.label(JOURNAL_UNAVAILABLE_MESSAGE);
            }
            if ComponentStyles::add_secondary_button(ui, "Retry loading", ui.visuals().dark_mode)
                .clicked()
            {
                self.refresh();
            }
            ui.separator();
        } else {
            self.journal_error_banner.take_and_clear();
        }
        if let Some((clear_all, dialog)) = self.scheduled_clear_dialog.as_mut()
            && let Some(status) = dialog.show(ui).inner.dialog_response
        {
            let clear_all = *clear_all;
            self.scheduled_clear_dialog = None;
            if status == ConfirmationStatus::Confirmed {
                action = AppAction::BackendTask(BackendTask::ContestedResourceTask(if clear_all {
                    ContestedResourceTask::ClearAllScheduledVotes
                } else {
                    ContestedResourceTask::ClearExecutedScheduledVotes
                }));
            }
        }
        if let Some(editor) = self.scheduled_vote_editor.as_mut() {
            match editor.show(ui.ctx()) {
                EditOutcome::KeepOpen => {}
                EditOutcome::Cancel => self.scheduled_vote_editor = None,
                EditOutcome::Save(edit) => {
                    let key = editor.scheduled_key();
                    let task = BackendTask::ContestedResourceTask(edit);
                    let context =
                        BackendTaskContext::for_dispatch_on(&task, self.app_context.network());
                    self.pending_scheduled_actions.insert(key, context.clone());
                    action = AppAction::BackendTaskWithContext { task, context };
                    self.scheduled_vote_editor = None;
                }
            }
        }
        if self.confirm_open {
            egui::Window::new("Confirm votes")
                .collapsible(false)
                .resizable(true)
                .vscroll(true)
                .show(ui.ctx(), |ui| {
                    action |= self.show_confirm_step(ui);
                });
        }

        if self.voting_identity_load_error.is_some() && !self.confirm_open {
            self.render_voting_identity_load_error(ui);
        }
        match self.view {
            VotesView::ToDecide | VotesView::Voted => {
                if self.voting_identities.is_empty() && self.voting_identity_load_error.is_none() {
                    self.render_no_voting_nodes(ui);
                }
                self.render_needs_attention(ui);
                if self.active_contests.is_empty() {
                    self.render_node_set_chip(ui);
                    action |= self.render_empty_view(ui);
                } else {
                    self.render_active_contests(ui);
                }
            }
            VotesView::History => {
                if self.contested_names.lock_recover().is_empty() {
                    action |= self.render_empty_view(ui);
                } else {
                    self.render_table_past_contests(ui);
                }
            }
            VotesView::Scheduled => {
                if self.scheduled_votes.lock_recover().is_empty() {
                    action |= self.render_empty_view(ui);
                } else {
                    action |= self.render_table_scheduled_votes(ui);
                }
            }
        }

        if action == AppAction::None
            && let Some(task) = self.pending_backend_task.take()
        {
            action = AppAction::BackendTask(task);
        }
        if let AppAction::BackendTask(BackendTask::ContestedResourceTask(
            ContestedResourceTask::QueryDPNSContests,
        )) = &action
        {
            action = self.start_contest_refresh(ctx);
        }

        if action == AppAction::None
            && let Some(preference) = self.pending_preference.take()
        {
            action = AppAction::BackendTask(BackendTask::ContestedResourceTask(
                ContestedResourceTask::SaveDpnsVotingPreference(preference),
            ));
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend_task::contested_names::ScheduledDPNSVote;
    use crate::context::connection_status::ConnectionStatus;
    use crate::database::test_helpers::create_database_at_path;
    use crate::model::user_role::UserRoleCell;
    use crate::utils::tasks::TaskManager;
    use chrono::TimeZone;
    use dash_sdk::dpp::dashcore::Network;

    fn finished_contest(name: &str, end_time: Option<u64>) -> ContestedName {
        ContestedName {
            normalized_contested_name: name.to_owned(),
            contestants: None,
            locked_votes: None,
            abstain_votes: None,
            awarded_to: None,
            end_time,
            state: ContestState::Locked,
            last_updated: Some(1),
            my_votes: BTreeMap::new(),
        }
    }

    #[test]
    fn voting_observer_interest_matches_supported_results() {
        for handled in [
            BackendTaskSuccessResult::DpnsVoteOperationUpdated {
                network: Network::Testnet,
                operation_id: DpnsVoteOperationId::from_bytes([5; 16]),
            },
            BackendTaskSuccessResult::ScheduledVoteSweepCompleted {
                network: Network::Testnet,
                preserve_eligibility_since_ms: None,
            },
            BackendTaskSuccessResult::ScheduledVotesInProgress(Vec::new()),
            BackendTaskSuccessResult::ScheduledVotesCleared(Vec::new()),
            BackendTaskSuccessResult::RefreshedDpnsContests {
                network: Network::Testnet,
            },
        ] {
            assert!(DPNSScreen::handles_result(&handled));
        }
        for unrelated in [
            BackendTaskSuccessResult::None,
            BackendTaskSuccessResult::CacheUpdated(crate::backend_task::CacheUpdate {
                network: Network::Testnet,
                domain: crate::backend_task::CacheDomain::Dpns,
            }),
            BackendTaskSuccessResult::MyUsernameRequestsRefreshed,
        ] {
            assert!(!DPNSScreen::handles_result(&unrelated));
        }
    }

    fn history_names(screen: &DPNSScreen) -> Vec<String> {
        screen
            .past_contests()
            .into_iter()
            .map(|contest| contest.normalized_contested_name)
            .collect()
    }

    /// History opens with the contest that ended last on top. Contests that
    /// ended together follow their names, and one with no end time comes last.
    #[test]
    fn history_opens_with_the_contest_that_ended_last_on_top() {
        let (ctx, _dir) = kv_ctx();
        let screen = DPNSScreen::new(&ctx, VotesView::History);
        *screen.contested_names.lock_recover() = vec![
            finished_contest("alpha", Some(100)),
            finished_contest("charlie", Some(300)),
            finished_contest("delta", None),
            finished_contest("bravo", Some(300)),
            finished_contest("echo", Some(200)),
        ];
        assert_eq!(
            history_names(&screen),
            ["bravo", "charlie", "echo", "alpha", "delta"]
        );
    }

    /// The headings say which column orders the list and in which direction,
    /// from the first frame on.
    #[test]
    fn history_headings_show_the_order_in_use() {
        let (ctx, _dir) = kv_ctx();
        let mut screen = DPNSScreen::new(&ctx, VotesView::History);
        let headings = |screen: &DPNSScreen| {
            [
                screen.sort_header_label(SortColumn::ContestedName, "Name"),
                screen.sort_header_label(SortColumn::EndingTime, "Ended Time"),
            ]
        };
        assert_eq!(headings(&screen), ["Name", "Ended Time v"]);

        screen.toggle_sort(SortColumn::EndingTime);
        assert_eq!(headings(&screen), ["Name", "Ended Time ^"]);

        screen.toggle_sort(SortColumn::ContestedName);
        assert_eq!(headings(&screen), ["Name ^", "Ended Time"]);
    }

    /// Choosing a column still reorders the list, and choosing it again turns
    /// the order around.
    #[test]
    fn a_history_heading_still_reorders_the_list() {
        let (ctx, _dir) = kv_ctx();
        let mut screen = DPNSScreen::new(&ctx, VotesView::History);
        *screen.contested_names.lock_recover() = vec![
            finished_contest("bravo", Some(300)),
            finished_contest("alpha", Some(100)),
            finished_contest("charlie", Some(200)),
        ];
        screen.toggle_sort(SortColumn::ContestedName);
        assert_eq!(history_names(&screen), ["alpha", "bravo", "charlie"]);
        screen.toggle_sort(SortColumn::ContestedName);
        assert_eq!(history_names(&screen), ["charlie", "bravo", "alpha"]);
        screen.toggle_sort(SortColumn::EndingTime);
        assert_eq!(history_names(&screen), ["alpha", "charlie", "bravo"]);
    }

    /// The table itself opens in that order: the contest that ended last is
    /// the first row, and the heading that orders the list carries the mark.
    #[test]
    fn the_history_table_opens_newest_first_and_marks_its_heading() {
        use egui_kittest::kittest::Queryable;
        let (ctx, _dir) = kv_ctx();
        ctx.seed_dpns_contest_for_test("alpha", Some(100), true);
        ctx.seed_dpns_contest_for_test("bravo", Some(200), true);
        let mut screen = DPNSScreen::new(&ctx, VotesView::History);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_ui(move |ui| {
                screen.ui(ui);
            });
        harness.run();
        assert!(harness.query_by_label("Ended Time v").is_some());
        assert!(harness.query_by_label("Name").is_some());
        let top = |name: &str| harness.get_by_label(name).rect().top();
        assert!(
            top("bravo") < top("alpha"),
            "the contest that ended last is the first row"
        );

        harness.get_by_label("Name").click();
        harness.run();
        assert!(harness.query_by_label("Name ^").is_some());
        assert!(harness.query_by_label("Ended Time").is_some());
        let top = |name: &str| harness.get_by_label(name).rect().top();
        assert!(top("alpha") < top("bravo"), "the chosen heading reorders");
    }

    #[test]
    fn review_regression_failed_manual_contest_refresh_can_be_retried() {
        let (ctx, _dir) = kv_ctx();
        let mut screen = DPNSScreen::new(&ctx, VotesView::History);
        let egui_ctx = ctx.egui_ctx().clone();
        let AppAction::BackendTaskWithContext { context, .. } =
            screen.start_contest_refresh(&egui_ctx)
        else {
            panic!("a contest refresh is dispatched with its context");
        };
        let other_refresh = BackendTaskContext::for_dispatch_on(
            &BackendTask::ContestedResourceTask(ContestedResourceTask::QueryDPNSContests),
            ctx.network(),
        );
        screen.display_backend_task_error(&other_refresh, &TaskError::DpnsCurrentVoteUnavailable);
        assert!(
            screen.refreshing_status == RefreshingStatus::Refreshing,
            "another refresh's failure leaves this one running"
        );
        screen.display_backend_task_error(&context, &TaskError::DpnsCurrentVoteUnavailable);
        assert!(screen.refreshing_status == RefreshingStatus::NotRefreshing);
    }

    #[test]
    fn completed_contest_refresh_reloads_visible_contests_and_votes() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        assert!(screen.active_contests.is_empty());
        let voter = screen.voting_identities[0].identity.id();
        let poll = screen.app_context.dpns_vote_poll_id("alpha").unwrap();
        screen
            .app_context
            .seed_dpns_contest_for_test("alpha", Some(now_ms() + 600_000), false);
        screen
            .app_context
            .cache_confirmed_dpns_vote(voter, poll, ResourceVoteChoice::Abstain)
            .unwrap();
        let egui_ctx = screen.app_context.egui_ctx().clone();
        let AppAction::BackendTaskWithContext { context, .. } =
            screen.start_contest_refresh(&egui_ctx)
        else {
            panic!("a contest refresh is dispatched with its context");
        };
        screen.display_task_result(BackendTaskSuccessResult::RefreshedDpnsContests {
            network: screen.app_context.network(),
        });
        assert!(!screen.active_contests.is_empty());
        assert_eq!(
            screen.vote_state.state(voter, poll),
            DpnsCurrentVoteState::Available(Some(ResourceVoteChoice::Abstain))
        );
        assert!(
            screen.refreshing_status == RefreshingStatus::Refreshing,
            "the mid-task result reloads the data and ends nothing"
        );
        screen.display_backend_task_result(&context, BackendTaskSuccessResult::None);
        assert!(screen.refreshing_status == RefreshingStatus::NotRefreshing);
    }

    /// The operator must be able to vote on an open contest as soon as it and
    /// the node's votes are read. Listed names nobody has read yet stay out
    /// of the list — during a first load and after a start that follows an
    /// interrupted one, when no refresh has run yet.
    #[test]
    fn an_open_contest_accepts_a_decision_while_history_is_unread() {
        let (ctx, _dir) = kv_ctx();
        let voter = masternode_identity(1, "node-one", true, ctx.network());
        ctx.seed_dpns_contest_for_test("alpha", Some(now_ms() + 600_000), false);
        let history: Vec<String> = (0..50).map(|index| format!("history-{index:02}")).collect();
        ctx.insert_name_contests_as_normalized_names(history)
            .expect("list the unread history");
        ctx.seed_proved_dpns_votes_at_for_test(voter.identity.id(), BTreeMap::new(), now_ms())
            .unwrap();
        let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
        screen.voting_identities = vec![voter];

        screen.refresh();

        let cards: Vec<&str> = screen.cards.iter().map(VoteCard::name).collect();
        assert_eq!(cards, ["alpha"]);
        assert_eq!(screen.cards[0].placement, CardPlacement::ToDecide);
        assert!(screen.cards[0].accepts_decision());
    }

    /// With nothing open but unread names still being read, To decide must
    /// not claim there are no open contests: one of them may be open.
    #[tokio::test]
    async fn to_decide_does_not_say_none_are_open_while_unread_names_load() {
        let (ctx, _dir) = kv_ctx();
        ctx.insert_name_contests_as_normalized_names(vec!["unread".to_owned()])
            .expect("list an unread name");
        let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
        screen.refresh();
        assert!(screen.cards.is_empty());

        let pass = ctx.dpns_contest_refresh_pass.lock().await;
        assert_eq!(screen.empty_view_copy().0, CONTESTS_LOADING_MESSAGE);

        drop(pass);
        assert_eq!(screen.empty_view_copy().0, NO_OPEN_CONTESTS_MESSAGE);
    }

    fn offline_ctx() -> (Arc<AppContext>, tempfile::TempDir) {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let data_dir = temp_dir.path().to_path_buf();
        crate::app_dir::ensure_env_file(&data_dir).expect("write .env");
        let db = Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("db"));
        let app_kv = AppContext::open_app_kv(&data_dir).expect("app kv");
        let secret_store = AppContext::open_secret_store(&data_dir).expect("secret store");
        let ctx = AppContext::new(
            data_dir,
            Network::Regtest,
            db,
            Arc::new(TaskManager::new()),
            Arc::new(ConnectionStatus::new()),
            egui::Context::default(),
            app_kv,
            secret_store,
            UserRoleCell::default(),
        )
        .expect("offline regtest AppContext::new");
        (ctx, temp_dir)
    }

    fn kv_ctx() -> (Arc<AppContext>, tempfile::TempDir) {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let kv = crate::wallet_backend::DetKv::from_store(Arc::new(
            crate::wallet_backend::kv_test_support::InMemoryKv::default(),
        ));
        let ctx = crate::context::test_support::test_app_context_with_kv(
            temp_dir.path(),
            Arc::new(kv.clone()),
        );
        ctx.set_det_kv_override_for_test(kv);
        (ctx, temp_dir)
    }

    async fn wired_ctx() -> (
        Arc<AppContext>,
        tempfile::TempDir,
        tokio::sync::mpsc::Receiver<crate::app::TaskResult>,
    ) {
        let (ctx, temp_dir) = offline_ctx();
        let (tx, events) = tokio::sync::mpsc::channel(32);
        ctx.ensure_wallet_backend(crate::utils::egui_mpsc::SenderAsync::new(
            tx,
            ctx.egui_ctx().clone(),
        ))
        .await
        .expect("wire the wallet backend offline");
        (ctx, temp_dir, events)
    }

    /// A masternode identity as the DPNS screen sees it: `voting` decides whether
    /// its voter identity — the key the vote submission path needs — is loaded.
    fn masternode_identity(
        id: u8,
        alias: &str,
        voting: bool,
        network: Network,
    ) -> QualifiedIdentity {
        use dash_sdk::dpp::identity::Identity;
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
        use dash_sdk::dpp::version::PlatformVersion;
        use dash_sdk::platform::IdentityPublicKey;

        let platform_version = PlatformVersion::latest();
        let identity =
            Identity::create_basic_identity(Identifier::from([id; 32]), platform_version)
                .expect("identity");
        let associated_voter_identity = voting.then(|| {
            let voter = Identity::create_basic_identity(
                Identifier::from([id.wrapping_add(100); 32]),
                platform_version,
            )
            .expect("voter identity");
            (
                voter,
                IdentityPublicKey::random_key(0, Some(id as u64), platform_version),
            )
        });
        let mut private_keys =
            crate::model::qualified_identity::encrypted_key_storage::KeyStorage::default();
        if let Some((_, key)) = &associated_voter_identity {
            private_keys.insert_at((crate::model::qualified_identity::PrivateKeyTarget::PrivateKeyOnVoterIdentity, key.id()), (
                crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey::from(key.clone()),
                crate::model::qualified_identity::encrypted_key_storage::PrivateKeyData::InVault,
            ));
        }
        QualifiedIdentity {
            identity,
            associated_voter_identity,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: crate::model::qualified_identity::IdentityType::Masternode,
            alias: Some(alias.to_owned()),
            private_keys,
            dpns_names: vec![],
            associated_wallets: std::collections::BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: Default::default(),
            status: Default::default(),
            network,
        }
    }

    fn pending_scheduled_key(context: &AppContext) -> DpnsScheduledVoteKey {
        DpnsScheduledVoteKey {
            network: context.network(),
            voter_id: Identifier::from([1; 32]),
            contested_name: "pending".to_owned(),
        }
    }

    /// VOTE-TC-100: no window overlay; staged decisions clear only when this
    /// panel's own operation reports, never on another operation's update.
    #[test]
    fn own_operation_result_clears_staged_decisions_without_an_overlay() {
        let (mut screen, _temp_dir) = voting_ui_review_fixture();
        let ctx = Arc::clone(&screen.app_context);
        assert!(matches!(
            screen.submit_confirmed_votes(),
            AppAction::BackendTask(_)
        ));
        let operation_id = screen.pending_vote_operation.unwrap();

        screen.display_task_result(BackendTaskSuccessResult::DpnsVoteOperationUpdated {
            network: ctx.network(),
            operation_id: DpnsVoteOperationId::from_bytes([8; 16]),
        });
        assert_eq!(screen.selected_votes.len(), 1);
        assert!(screen.pending_vote_operation.is_some());

        screen
            .pending_scheduled_actions
            .insert(pending_scheduled_key(&ctx), BackendTaskContext::Unknown);
        screen.display_task_result(BackendTaskSuccessResult::DpnsVoteOperationUpdated {
            network: ctx.network(),
            operation_id,
        });

        assert!(screen.selected_votes.is_empty());
        assert!(screen.pending_vote_operation.is_none());
        assert!(matches!(
            screen.confirm_status,
            VoteHandlingStatus::NotStarted
        ));
        assert!(!screen.pending_scheduled_actions.is_empty());
        assert!(
            !crate::ui::components::progress_overlay::ProgressOverlay::has_global(ctx.egui_ctx())
        );
    }

    #[test]
    fn successful_vote_change_reloads_the_new_proved_choice() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let kv = crate::wallet_backend::DetKv::from_store(Arc::new(
            crate::wallet_backend::kv_test_support::InMemoryKv::default(),
        ));
        let ctx = crate::context::test_support::test_app_context_with_kv(
            temp_dir.path(),
            Arc::new(kv.clone()),
        );
        ctx.set_det_kv_override_for_test(kv);
        let voter = Identifier::from([1; 32]);
        let poll = Identifier::from([2; 32]);
        let old_choice = ResourceVoteChoice::TowardsIdentity(Identifier::from([3; 32]));
        ctx.cache_confirmed_dpns_vote(voter, poll, old_choice)
            .expect("seed old proved choice");

        let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
        screen.vote_state = DpnsVoteStateSnapshot::load(&ctx, &[voter], &[poll])
            .expect("load initial proved choice");
        assert_eq!(
            screen.vote_state.state(voter, poll),
            DpnsCurrentVoteState::Available(Some(old_choice))
        );

        ctx.cache_confirmed_dpns_vote(voter, poll, ResourceVoteChoice::Lock)
            .expect("cache confirmed vote change");
        screen.display_task_result(BackendTaskSuccessResult::DpnsVoteOperationUpdated {
            network: ctx.network(),
            operation_id: DpnsVoteOperationId::from_bytes([7; 16]),
        });

        assert_eq!(
            screen.vote_state.state(voter, poll),
            DpnsCurrentVoteState::Available(Some(ResourceVoteChoice::Lock))
        );
    }

    #[test]
    fn review_regression_review_choice_names_the_candidate_or_falls_back_to_its_identifier() {
        let candidate_id = Identifier::from([42; 32]);
        let encoded = candidate_id.to_string(Encoding::Base58);

        let named = vote_choice_label(
            ResourceVoteChoice::TowardsIdentity(candidate_id),
            Some("alice"),
        );
        assert!(named.starts_with("Vote for alice ("));
        assert!(named.contains(&encoded));

        let unresolved = vote_choice_label(ResourceVoteChoice::TowardsIdentity(candidate_id), None);
        assert_eq!(unresolved, format!("Vote for {encoded}"));
    }

    /// Submission is not blocked when a candidate name cannot be resolved, so
    /// the review line has to carry the identifier itself.
    #[test]
    fn review_sheet_identifies_an_uncached_candidate_by_its_identifier() {
        use egui_kittest::kittest::Queryable;
        let (mut screen, _dir) = voting_ui_review_fixture();
        let candidate_id = Identifier::from([3; 32]);
        let choice = ResourceVoteChoice::TowardsIdentity(candidate_id);
        screen.selected_votes[0].vote_choice = choice;
        assert!(
            screen.candidate_name("alpha", choice).is_none(),
            "the fixture must leave the candidate name uncached, or this proves nothing"
        );
        let expected = decision_row(
            "alpha",
            &format!(
                "Vote for {handle}",
                handle = candidate_id.to_string(Encoding::Base58)
            ),
            1,
        );

        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1000.0, 800.0))
            .build_ui(move |ui| {
                screen.show_confirm_step(ui);
            });
        harness.run();

        assert!(harness.query_by_label(&expected).is_some());
        for label in [
            "Cast 1 decision with 1 node",
            "1 transaction, one per node and name. Voting is free for your nodes.",
            "Cast 1 vote",
        ] {
            assert!(
                harness.query_by_label(label).is_some(),
                "Missing review detail: {label}"
            );
        }
    }

    /// Candidate labels are resolved once per refresh, so the render path does a
    /// keyed lookup instead of rescanning every contest this install ever cached.
    #[test]
    fn candidate_labels_come_from_the_refresh_time_index_not_a_per_frame_scan() {
        let (ctx, _temp_dir) = kv_ctx();
        ctx.seed_dpns_contest_for_test("alpha", None, false);
        let mut screen = DPNSScreen::new(&ctx, VotesView::Scheduled);
        let candidate = ResourceVoteChoice::TowardsIdentity(Identifier::from([3; 32]));
        assert_eq!(screen.candidate_name("alpha", candidate), Some("alpha"));

        screen.contested_names.lock_recover().clear();
        assert_eq!(
            screen.candidate_name("alpha", candidate),
            Some("alpha"),
            "rendering a row must not depend on scanning the contested-name cache"
        );

        ctx.seed_dpns_contest_for_test("beta", None, false);
        assert_eq!(
            screen.candidate_name("beta", candidate),
            None,
            "a contest cached after the last refresh resolves only on the next refresh"
        );
        screen.refresh();
        assert_eq!(screen.candidate_name("beta", candidate), Some("beta"));
    }

    #[test]
    fn activity_choice_uses_the_cached_candidate_name() {
        let candidate_id = Identifier::from([42; 32]);
        let label = vote_choice_label(
            ResourceVoteChoice::TowardsIdentity(candidate_id),
            Some("alice"),
        );

        assert_eq!(
            label,
            vote_choice_label(
                ResourceVoteChoice::TowardsIdentity(candidate_id),
                Some("alice")
            )
        );
        assert!(label.contains(&candidate_id.to_string(Encoding::Base58)));
    }

    #[test]
    fn absolute_vote_times_are_shown_in_local_time() {
        let at = Utc.with_ymd_and_hms(2026, 10, 5, 12, 34, 56).unwrap();
        let shown = timestamp_with_relative(at);
        let local = at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S");
        assert!(shown.starts_with(&format!("{local} (")), "{shown}");
        assert!(!shown.contains("UTC"), "{shown}");
    }

    #[test]
    fn missing_voting_nodes_copy_is_actionable_and_avoids_the_stale_route() {
        assert!(NO_VOTING_NODES_DETAIL.contains("masternode"));
        assert!(!NO_VOTING_NODES_MESSAGE.contains("Identities screen"));
    }

    #[test]
    fn scheduled_vote_sweep_error_preserves_unrelated_manual_cast() {
        let (ctx, _temp_dir) = offline_ctx();
        let mut screen = DPNSScreen::new(&ctx, VotesView::Scheduled);
        let error = TaskError::ScheduledVoteSweepFailed {
            network: Network::Regtest,
            source: Box::new(TaskError::NoVotingIdentity {
                identity_id: "voter-id".to_string(),
            }),
        };

        screen
            .pending_scheduled_actions
            .insert(pending_scheduled_key(&ctx), BackendTaskContext::Unknown);
        assert!(screen.display_task_error(&error));
        assert!(!screen.pending_scheduled_actions.is_empty());
    }

    #[test]
    fn direct_scheduled_vote_error_remains_available_to_global_handling() {
        let (ctx, _temp_dir) = offline_ctx();
        let mut screen = DPNSScreen::new(&ctx, VotesView::Scheduled);

        screen
            .pending_scheduled_actions
            .insert(pending_scheduled_key(&ctx), BackendTaskContext::Unknown);
        assert!(!screen.display_task_error(&TaskError::ScheduledVoteResultUnavailable));
        assert!(!screen.pending_scheduled_actions.is_empty());

        let sweep_error = TaskError::ScheduledVoteSweepFailed {
            network: Network::Regtest,
            source: Box::new(TaskError::ScheduledVoteResultUnavailable),
        };
        assert!(!screen.display_task_error(&sweep_error));

        screen
            .pending_scheduled_actions
            .insert(pending_scheduled_key(&ctx), BackendTaskContext::Unknown);
        let exhausted_error = TaskError::ScheduledVoteSweepAllAddressesExhausted {
            network: Network::Regtest,
            source: Box::new(TaskError::DapiNoAddresses {
                source_error: Box::new(dash_sdk::Error::DapiClientError(
                    dash_sdk::dapi_client::DapiClientError::NoAvailableAddresses,
                )),
            }),
        };
        assert!(!screen.display_task_error(&exhausted_error));
        assert!(!screen.pending_scheduled_actions.is_empty());
    }

    #[test]
    fn scheduled_vote_actions_follow_the_journal_status() {
        for status in [
            DpnsVoteTargetStatus::Scheduled,
            DpnsVoteTargetStatus::Confirmed,
            DpnsVoteTargetStatus::Rejected,
            DpnsVoteTargetStatus::FailedBeforeSubmission,
            DpnsVoteTargetStatus::Cancelled,
            DpnsVoteTargetStatus::NotApplied,
        ] {
            assert!(scheduled_vote_remove_enabled(status), "{status:?}");
        }
        for status in [
            DpnsVoteTargetStatus::Queued,
            DpnsVoteTargetStatus::Submitting,
            DpnsVoteTargetStatus::Confirming,
            DpnsVoteTargetStatus::Unconfirmed,
        ] {
            assert!(!scheduled_vote_remove_enabled(status), "{status:?}");
        }
        for status in [
            DpnsVoteTargetStatus::Scheduled,
            DpnsVoteTargetStatus::Rejected,
            DpnsVoteTargetStatus::FailedBeforeSubmission,
            DpnsVoteTargetStatus::Cancelled,
            DpnsVoteTargetStatus::NotApplied,
        ] {
            assert!(scheduled_vote_cast_enabled(status, false), "{status:?}");
        }
        for status in [
            DpnsVoteTargetStatus::Queued,
            DpnsVoteTargetStatus::Submitting,
            DpnsVoteTargetStatus::Confirming,
            DpnsVoteTargetStatus::Confirmed,
            DpnsVoteTargetStatus::Unconfirmed,
        ] {
            assert!(!scheduled_vote_cast_enabled(status, false), "{status:?}");
        }
        assert!(!scheduled_vote_cast_enabled(
            DpnsVoteTargetStatus::Scheduled,
            true
        ));
    }

    #[test]
    fn scheduled_vote_removal_dispatches_the_journal_task() {
        let operation_id = DpnsVoteOperationId::from_bytes([31; 16]);
        let key = DpnsVoteTargetKey {
            network: Network::Testnet,
            voter_id: Identifier::from([32; 32]),
            vote_poll_id: Identifier::from([33; 32]),
        };
        let vote = ScheduledDPNSVote {
            contested_name: "dispatch".to_owned(),
            voter_id: key.voter_id,
            choice: ResourceVoteChoice::Lock,
            unix_timestamp: 42,
            executed_successfully: false,
        };
        let journal_row = ScheduledDpnsVoteRow {
            vote: vote.clone(),
            journal_target: (operation_id, key.clone()),
            status: DpnsVoteTargetStatus::Scheduled,
            failure: None,
        };
        assert!(matches!(
            scheduled_vote_removal_task(&journal_row),
            ContestedResourceTask::CancelScheduledDpnsVote {
                operation_id: id,
                key: task_key,
            } if id == operation_id && task_key == key
        ));
    }

    /// A failed submission must release the pending submission and keep the
    /// staged decisions, so the operator can confirm them again from the tray.
    #[test]
    fn failed_submission_frees_the_staged_decisions_for_another_confirm() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        let staged = screen.selected_votes.clone();
        assert!(matches!(
            screen.submit_confirmed_votes(),
            AppAction::BackendTask(_)
        ));
        let operation_id = screen.pending_vote_operation.unwrap();
        screen.confirm_open = false;
        let error = TaskError::DpnsCurrentVoteUnavailable;

        screen.display_backend_task_error(
            &BackendTaskContext::DpnsVoteOperation {
                network: screen.app_context.network(),
                operation_id,
            },
            &error,
        );
        screen.display_task_error(&error);

        assert_eq!(screen.pending_vote_operation, None);
        assert_eq!(screen.selected_votes, staged);
        assert!(!staged.is_empty());
        assert!(!screen.confirm_open);
        screen.open_review_for_node_set();
        assert!(
            screen.confirm_open,
            "the confirm step must open again once the failed submission is released"
        );
        assert!(matches!(
            screen.confirm_status,
            VoteHandlingStatus::NotStarted
        ));
    }

    /// An error belonging to a different operation must not release the
    /// submission this screen is still waiting on.
    #[test]
    fn unrelated_error_keeps_the_pending_submission_in_progress() {
        let (ctx, _temp_dir) = offline_ctx();
        let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
        let error = TaskError::DpnsCurrentVoteUnavailable;
        screen.pending_vote_operation = Some(DpnsVoteOperationId::from_bytes([11; 16]));

        screen.display_backend_task_error(
            &BackendTaskContext::DpnsVoteOperation {
                network: ctx.network(),
                operation_id: DpnsVoteOperationId::from_bytes([12; 16]),
            },
            &error,
        );
        screen.display_task_error(&error);

        assert_eq!(
            screen.pending_vote_operation,
            Some(DpnsVoteOperationId::from_bytes([11; 16]))
        );
    }

    /// VOTE-TC-013: a masternode loaded without its voting key must not reach the
    /// composer — the actionable "no voting key" state has to come first. This is
    /// distinct from having no masternode loaded at all.
    #[tokio::test]
    async fn a_loaded_masternode_without_a_voting_key_cannot_compose_votes() {
        let (ctx, _temp_dir, _events) = wired_ctx().await;
        ctx.insert_local_qualified_identity(
            &masternode_identity(41, "read-only-node", false, ctx.network()),
            &None,
        )
        .expect("insert keyless masternode");

        let screen = DPNSScreen::new(&ctx, VotesView::ToDecide);

        assert!(
            !ctx.load_local_voting_identities()
                .expect("load voting identities")
                .is_empty(),
            "the keyless masternode must still be loaded, or this proves nothing"
        );
        assert!(
            screen.voting_identities.is_empty(),
            "a node with no voting key cannot satisfy the submit path"
        );
    }

    #[tokio::test]
    async fn a_loaded_masternode_with_a_voting_key_can_compose_votes() {
        let (ctx, _temp_dir, _events) = wired_ctx().await;
        ctx.insert_local_qualified_identity(
            &masternode_identity(42, "voting-node", true, ctx.network()),
            &None,
        )
        .expect("insert voting masternode");

        let screen = DPNSScreen::new(&ctx, VotesView::ToDecide);

        assert_eq!(screen.voting_identities.len(), 1);
    }

    #[test]
    fn cards_show_in_flight_and_partial_completion_without_storage_reads() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let store = Arc::new(crate::wallet_backend::kv_test_support::FailingKv::default());
        ctx.set_det_kv_override_for_test(crate::wallet_backend::DetKv::from_store(store.clone()));
        ctx.seed_dpns_contest_for_test("alpha", None, false);
        let poll = ctx.dpns_vote_poll_id("alpha").unwrap();
        let voter = Identifier::from([1; 32]);
        let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
        screen.cards = vec![VoteCard::new(
            Arc::new(ctx.all_contested_names().unwrap().remove(0)),
            Some(poll),
            vec![NodeContestState {
                node: voter,
                status: NodeContestStatus::NotVoted,
                current: None,
                changes: ChangesLeft::Unknown,
            }],
        )];
        let target = DpnsVoteTarget {
            key: DpnsVoteTargetKey {
                network: ctx.network(),
                voter_id: voter,
                vote_poll_id: poll,
            },
            voter_alias: None,
            contested_name: "alpha".into(),
            requested_choice: ResourceVoteChoice::Lock,
            current_choice: None,
            timing: VoteTiming::Now,
        };
        let key = target.key.clone();
        let mut sibling = target.clone();
        sibling.key.vote_poll_id = ctx.dpns_vote_poll_id("beta").unwrap();
        sibling.contested_name = "beta".into();
        let mut operation = AppContext::new_dpns_vote_operation(vec![target, sibling]);
        ctx.insert_dpns_vote_operation(&mut operation, None)
            .unwrap();
        store.fail_all_reads(true);
        screen.sync_vote_progress();
        assert_eq!(screen.cards[0].nodes[0].status, NodeContestStatus::InFlight);
        store.fail_all_reads(false);
        ctx.update_dpns_vote_target(operation.id, &key, DpnsVoteTargetStatus::Confirmed, None)
            .unwrap();
        store.fail_all_reads(true);
        screen.sync_vote_progress();
        assert_eq!(
            screen.cards[0].nodes[0].status,
            NodeContestStatus::Voted(ResourceVoteChoice::Lock)
        );
        assert_eq!(
            screen.cards[0].nodes[0].current,
            Some(ResourceVoteChoice::Lock)
        );
        assert_eq!(
            screen
                .vote_operations
                .operation(operation.id)
                .unwrap()
                .targets[1]
                .status,
            DpnsVoteTargetStatus::Queued
        );
    }

    /// A vote this device just saw applied leaves a record, so the card must
    /// show the new remainder instead of claiming it has none.
    #[test]
    fn a_vote_confirmed_in_live_progress_updates_changes_left() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let store = Arc::new(crate::wallet_backend::kv_test_support::FailingKv::default());
        ctx.set_det_kv_override_for_test(crate::wallet_backend::DetKv::from_store(store.clone()));
        ctx.seed_dpns_contest_for_test("alpha", None, false);
        let poll = ctx.dpns_vote_poll_id("alpha").unwrap();
        let voter = Identifier::from([1; 32]);
        let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
        screen.cards = vec![VoteCard::new(
            Arc::new(ctx.all_contested_names().unwrap().remove(0)),
            Some(poll),
            vec![NodeContestState {
                node: voter,
                status: NodeContestStatus::Voted(ResourceVoteChoice::Abstain),
                current: Some(ResourceVoteChoice::Abstain),
                changes: ChangesLeft::Known(3),
            }],
        )];
        let key = DpnsVoteTargetKey {
            network: ctx.network(),
            voter_id: voter,
            vote_poll_id: poll,
        };
        let mut operation = AppContext::new_dpns_vote_operation(vec![DpnsVoteTarget {
            key: key.clone(),
            voter_alias: None,
            contested_name: "alpha".into(),
            requested_choice: ResourceVoteChoice::Lock,
            current_choice: Some(ResourceVoteChoice::Abstain),
            timing: VoteTiming::Now,
        }]);
        ctx.insert_dpns_vote_operation(&mut operation, None)
            .unwrap();
        assert!(ctx.claim_dpns_vote_target(operation.id, &key).unwrap());
        assert!(ctx.mark_dpns_vote_broadcast(operation.id, &key).unwrap());
        store.fail_all_reads(true);
        screen.sync_vote_progress();
        assert_eq!(screen.cards[0].nodes[0].status, NodeContestStatus::InFlight);
        assert_eq!(screen.cards[0].nodes[0].changes, ChangesLeft::Known(3));
        store.fail_all_reads(false);
        ctx.update_dpns_vote_target(operation.id, &key, DpnsVoteTargetStatus::Confirmed, None)
            .unwrap();
        store.fail_all_reads(true);
        screen.sync_vote_progress();
        let node = screen.cards[0].nodes[0];
        assert_eq!(
            node.status,
            NodeContestStatus::Voted(ResourceVoteChoice::Lock)
        );
        assert_eq!(
            node.changes,
            ChangesLeft::Known(2),
            "the change this device just saw applied must be counted, not unknown"
        );
        store.fail_all_reads(false);
        assert_eq!(
            ctx.dpns_changes_left(voter, poll, DpnsCurrentVoteState::Available(node.current)),
            ChangesLeft::Known(4),
            "the durable count holds this one vote; the card started from an older count"
        );
    }

    #[tokio::test]
    async fn entering_votes_reloads_new_voters_without_expanding_staged_choices() {
        use crate::model::dpns_voting::operator::MasternodesSegment;
        use crate::ui::masternodes::list_screen::MasternodesScreen;
        let (ctx, _temp_dir, _events) = wired_ctx().await;
        let mut screen = MasternodesScreen::new(&ctx);
        screen.select_segment(MasternodesSegment::Nodes);
        assert!(screen.votes_mut().voting_identities.is_empty());
        let first = masternode_identity(42, "first-node", true, ctx.network());
        ctx.insert_local_qualified_identity(&first, &None).unwrap();
        screen.select_segment(MasternodesSegment::Votes);
        assert_eq!(screen.votes_mut().voting_identities.len(), 1);
        screen.votes_mut().selected_votes.push(SelectedVote {
            contested_name: "alpha".into(),
            vote_choice: ResourceVoteChoice::Lock,
            end_time: None,
        });
        screen.select_segment(MasternodesSegment::Nodes);
        let second = masternode_identity(43, "second-node", true, ctx.network());
        ctx.insert_local_qualified_identity(&second, &None).unwrap();
        screen.select_segment(MasternodesSegment::Votes);
        assert_eq!(screen.votes_mut().voting_identities.len(), 2);
        assert_eq!(
            screen.votes_mut().node_overrides.get(&second.identity.id()),
            Some(&NodeTiming::DontUse)
        );
        assert!(
            !screen
                .votes_mut()
                .node_overrides
                .contains_key(&first.identity.id())
        );
    }

    /// VOTE-FR-080: with Cancel focused, Enter activates Cancel only and
    /// casts nothing (any focused widget turns the window's Enter shortcut
    /// off); with nothing focused, Enter casts.
    #[test]
    fn enter_in_the_confirm_never_casts_while_cancel_has_focus() {
        use egui_kittest::kittest::Queryable;
        let render = |screen: &Arc<Mutex<DPNSScreen>>| {
            let rendering = screen.clone();
            egui_kittest::Harness::builder()
                .with_size(egui::vec2(1000.0, 800.0))
                .build_ui(move |ui| {
                    rendering.lock_recover().show_confirm_step(ui);
                })
        };
        let (mut screen, _dir) = voting_ui_review_fixture();
        screen.confirm_open = true;
        let screen = Arc::new(Mutex::new(screen));

        let mut harness = render(&screen);
        harness.run();
        harness.get_by_label("Cancel").focus();
        harness.run();
        harness.key_press(egui::Key::Enter);
        harness.run();
        {
            let screen = screen.lock_recover();
            assert!(
                screen.pending_vote_operation.is_none(),
                "Enter on Cancel must not cast"
            );
            assert!(!screen.confirm_open, "Enter on Cancel cancels");
        }

        screen.lock_recover().confirm_open = true;
        let mut harness = render(&screen);
        harness.run();
        harness.key_press(egui::Key::Enter);
        harness.run_steps(2); // casting shows a spinner, which keeps repainting
        assert!(
            screen.lock_recover().pending_vote_operation.is_some(),
            "Enter with nothing focused casts"
        );
    }

    #[tokio::test]
    async fn followup_repeated_enter_does_not_submit_confirmation() {
        let (screen, _dir) = two_contest_screen().await;
        let rendering = screen.clone();
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1400.0, 1200.0))
            .build_ui(move |ui| {
                rendering.lock_recover().ui(ui);
            });
        harness.run();
        screen.lock_recover().list_focused = true;
        for key in [egui::Key::J, egui::Key::L] {
            harness.key_press(key);
            harness.run();
        }
        let enter = |pressed| egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed,
            repeat: false, // egui derives repeat from the held-key state.
            modifiers: egui::Modifiers::NONE,
        };
        harness.event(enter(true));
        harness.run();
        assert!(screen.lock_recover().confirm_open);
        assert!(screen.lock_recover().pending_vote_operation.is_none());
        harness.event(enter(true));
        harness.run_steps(2);
        assert!(screen.lock_recover().pending_vote_operation.is_none());
        harness.event(enter(false));
        harness.run_steps(2);
        harness.event(enter(true));
        harness.run_steps(2);
        assert!(
            screen.lock_recover().pending_vote_operation.is_some(),
            "a fresh press after release confirms"
        );
    }

    fn voting_ui_review_fixture() -> (DPNSScreen, tempfile::TempDir) {
        let (ctx, temp_dir) = kv_ctx();
        let voter = masternode_identity(1, "node-one", true, ctx.network());
        let poll = ctx.dpns_vote_poll_id("alpha").unwrap();
        ctx.cache_confirmed_dpns_vote(voter.identity.id(), poll, ResourceVoteChoice::Lock)
            .unwrap();
        let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
        screen.voting_identities = vec![voter.clone()];
        screen.rebuild_cards();
        screen.selected_votes = vec![SelectedVote {
            contested_name: "alpha".to_owned(),
            vote_choice: ResourceVoteChoice::Abstain,
            end_time: None,
        }];
        screen.vote_state =
            DpnsVoteStateSnapshot::load(&ctx, &[voter.identity.id()], &[poll]).unwrap();
        (screen, temp_dir)
    }

    #[test]
    fn review_safety_submission_result_preserves_new_staged_decisions() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        for name in ["alpha", "beta"] {
            screen
                .app_context
                .seed_dpns_contest_for_test(name, Some(now_ms() + 600_000), false);
        }
        screen.refresh();
        assert!(matches!(
            screen.submit_confirmed_votes(),
            AppAction::BackendTask(_)
        ));
        let operation_id = screen.pending_vote_operation.unwrap();
        let new_vote = SelectedVote {
            contested_name: "beta".to_owned(),
            vote_choice: ResourceVoteChoice::Lock,
            end_time: None,
        };
        screen.selected_votes.push(new_vote.clone());
        screen.display_task_result(BackendTaskSuccessResult::DpnsVoteOperationUpdated {
            network: screen.app_context.network(),
            operation_id,
        });
        assert_eq!(screen.selected_votes, vec![new_vote]);
        assert!(screen.pending_vote_operation.is_none());
    }

    #[test]
    fn review_safety_pending_submission_cannot_be_replaced_by_reopening_review() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        assert!(matches!(
            screen.submit_confirmed_votes(),
            AppAction::BackendTask(_)
        ));
        let operation_id = screen.pending_vote_operation;
        screen.confirm_open = false;
        screen.open_review_for_node_set();
        assert!(!screen.confirm_open);
        assert!(matches!(screen.submit_confirmed_votes(), AppAction::None));
        assert_eq!(screen.pending_vote_operation, operation_id);
    }

    #[test]
    fn review_safety_submission_result_preserves_changed_staged_choice() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        assert!(matches!(
            screen.submit_confirmed_votes(),
            AppAction::BackendTask(_)
        ));
        let operation_id = screen.pending_vote_operation.unwrap();
        screen.selected_votes[0].vote_choice = ResourceVoteChoice::Lock;
        let revised = screen.selected_votes.clone();
        screen.display_task_result(BackendTaskSuccessResult::DpnsVoteOperationUpdated {
            network: screen.app_context.network(),
            operation_id,
        });
        assert_eq!(screen.selected_votes, revised);
    }

    #[test]
    fn voting_ui_unconfirmed_activity_is_reachable_without_active_contests_after_restart() {
        use egui_kittest::kittest::Queryable;
        let (screen, _dir) = voting_ui_review_fixture();
        let target = screen.build_review_plan().unwrap().aggregate.targets[0].clone();
        let mut operation = AppContext::new_dpns_vote_operation(vec![target]);
        operation.targets[0].status = DpnsVoteTargetStatus::Unconfirmed;
        screen
            .app_context
            .insert_dpns_vote_operation(&mut operation, None)
            .unwrap();
        let mut reopened = DPNSScreen::new(&screen.app_context, VotesView::ToDecide);
        assert!(reopened.active_contests.is_empty());
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1000.0, 1200.0))
            .build_ui(move |ui| {
                reopened.ui(ui);
            });
        harness.run();
        // VOTE-TC-102: the Needs attention row leads to the drawer's Check again.
        assert!(
            harness
                .query_by_label(
                    "Votes still being checked: 1. Do not submit the pending votes again."
                )
                .is_some()
        );
        assert!(harness.query_by_label("Show progress").is_some());
    }

    #[test]
    fn additional_scenarios_missed_schedule_is_explained_after_reopening() {
        use egui_kittest::kittest::Queryable;
        for status in [
            DpnsVoteTargetStatus::Scheduled,
            DpnsVoteTargetStatus::Queued,
        ] {
            let (screen, _dir) = voting_ui_review_fixture();
            let mut target = screen.build_review_plan().unwrap().aggregate.targets[0].clone();
            target.timing = VoteTiming::Scheduled(1);
            let mut operation = AppContext::new_dpns_vote_operation(vec![target]);
            operation.targets[0].status = status;
            screen
                .app_context
                .insert_dpns_vote_operation(&mut operation, None)
                .unwrap();
            let mut reopened = DPNSScreen::new(&screen.app_context, VotesView::Scheduled);
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(1600.0, 1200.0))
                .build_ui(move |ui| {
                    reopened.ui(ui);
                });
            harness.run();
            assert_eq!(
                harness.query_by_label("Missed automatic vote").is_some(),
                status == DpnsVoteTargetStatus::Scheduled
            );
            if status == DpnsVoteTargetStatus::Scheduled {
                assert!(harness.query_by_label("The automatic voting time was missed. On the Scheduled tab, use Cast now to vote, Edit to reschedule, or Remove to cancel.").is_some());
                assert!(harness.query_by_label("Cast now").is_some());
                assert!(harness.query_by_label("Edit").is_some());
            }
        }
    }

    #[test]
    fn additional_scenarios_journal_failure_stays_visible_until_refresh_succeeds() {
        use egui_kittest::kittest::Queryable;
        for fail_at_construction in [true, false] {
            let (context, _dir) = kv_ctx();
            let store = Arc::new(crate::wallet_backend::kv_test_support::FailingKv::default());
            context.set_det_kv_override_for_test(crate::wallet_backend::DetKv::from_store(
                store.clone(),
            ));
            if fail_at_construction {
                store.fail_next_gets_containing("det:dpns_vote_operations:v2:", 1);
            }
            let mut screen = DPNSScreen::new(&context, VotesView::Scheduled);
            if !fail_at_construction {
                store.fail_next_gets_containing("det:dpns_vote_operations:v2:", 1);
                screen.refresh();
            }
            let screen = Arc::new(Mutex::new(screen));
            let rendering = screen.clone();
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(1600.0, 1200.0))
                .build_ui(move |ui| {
                    // The hosting Masternodes screen renders global banners
                    // through its island panel.
                    crate::ui::components::styled::island_central_panel(ui, |ui| {
                        rendering.lock_recover().ui(ui)
                    });
                });
            harness.run();
            let message = "Saved voting progress could not be read. The displayed history may be incomplete or out of date. Do not submit votes again until you have retried loading and checked their status.";
            assert!(harness.query_by_label(message).is_some());
            screen
                .lock_recover()
                .journal_error_banner
                .as_ref()
                .unwrap()
                .clone()
                .clear();
            harness.run();
            assert!(harness.query_by_label(message).is_some());
            harness.get_by_label("Retry loading").click();
            harness.run();
            assert!(harness.query_by_label(message).is_none());
        }
    }

    #[test]
    fn voting_ui_scheduled_failure_reason_survives_reopening() {
        use crate::model::dpns_voting::DpnsVoteFailure;
        use egui_kittest::kittest::Queryable;
        for (failure, reason) in [
            (
                DpnsVoteFailure::CurrentVoteUnavailable,
                "Current vote could not be verified. On the Scheduled tab, use Cast now to check again or Edit to reschedule.",
            ),
            (
                DpnsVoteFailure::SubmissionFailed,
                "The vote could not be submitted. Check your connection and voting key, then use Cast now or Edit on the Scheduled tab.",
            ),
        ] {
            let (screen, _dir) = voting_ui_review_fixture();
            let mut target = screen.build_review_plan().unwrap().aggregate.targets[0].clone();
            target.timing = VoteTiming::Scheduled(Utc::now().timestamp_millis() as u64);
            let mut operation = AppContext::new_dpns_vote_operation(vec![target]);
            operation.targets[0].failure = Some(failure);
            screen
                .app_context
                .insert_dpns_vote_operation(&mut operation, None)
                .unwrap();
            // The reason lives on the Scheduled tab, which its own copy names.
            let mut reopened = DPNSScreen::new(&screen.app_context, VotesView::Scheduled);
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(1600.0, 1200.0))
                .build_ui(move |ui| {
                    reopened.ui(ui);
                });
            harness.run();
            assert!(harness.query_by_label("Not submitted").is_some());
            assert!(harness.query_by_label(reason).is_some());
        }
    }

    #[tokio::test]
    async fn voting_ui_constructor_keeps_other_voters_when_one_snapshot_read_fails() {
        let (context, _dir, _events) = wired_ctx().await;
        let store = Arc::new(crate::wallet_backend::kv_test_support::FailingKv::default());
        let kv = crate::wallet_backend::DetKv::from_store(store.clone());
        context.set_det_kv_override_for_test(kv);
        for id in [1, 2] {
            let voter = masternode_identity(id, &format!("node-{id}"), true, context.network());
            context
                .insert_local_qualified_identity(&voter, &None)
                .unwrap();
            let poll = context.dpns_vote_poll_id("alpha").unwrap();
            context
                .cache_confirmed_dpns_vote(voter.identity.id(), poll, ResourceVoteChoice::Lock)
                .unwrap();
        }
        context.seed_dpns_contest_for_test("alpha", Some(now_ms() + 600_000), false);
        store.fail_next_gets_containing("det:dpns_current_votes:v3:", 1);
        let screen = DPNSScreen::new(&context, VotesView::ToDecide);
        assert_eq!(screen.voting_identities.len(), 2);
        let poll = context.dpns_vote_poll_id("alpha").unwrap();
        assert_eq!(
            screen
                .vote_state
                .state(screen.voting_identities[0].identity.id(), poll),
            DpnsCurrentVoteState::Unavailable
        );
        assert_eq!(
            screen
                .vote_state
                .state(screen.voting_identities[1].identity.id(), poll),
            DpnsCurrentVoteState::Available(Some(ResourceVoteChoice::Lock))
        );
    }

    #[tokio::test]
    async fn voting_ui_task_error_reloads_current_state_and_preserves_valid_confirmations() {
        let (context, _dir) = kv_ctx();
        let voter = Identifier::from([1; 32]);
        let poll = context.dpns_vote_poll_id("alpha").unwrap();
        let other = context.dpns_vote_poll_id("beta").unwrap();
        context
            .seed_proved_dpns_votes_for_test(
                voter,
                BTreeMap::from([(poll.to_buffer(), ResourceVoteChoice::Lock)]),
            )
            .await
            .unwrap();
        context
            .cache_confirmed_dpns_vote(voter, other, ResourceVoteChoice::Lock)
            .unwrap();
        let mut screen = DPNSScreen::new(&context, VotesView::ToDecide);
        screen
            .vote_state
            .refresh(&context, &[voter], &[poll, other])
            .unwrap();
        assert_eq!(
            screen.vote_state.state(voter, poll),
            DpnsCurrentVoteState::Available(Some(ResourceVoteChoice::Lock))
        );
        let error = TaskError::DpnsVotePreflightFailed {
            source: Arc::new(
                context
                    .fail_proved_dpns_votes_for_test(voter)
                    .await
                    .unwrap_err(),
            ),
        };
        assert_eq!(
            context.dpns_current_vote_state(voter, poll).unwrap(),
            DpnsCurrentVoteState::Unavailable
        );
        screen.display_task_error(&error);
        assert_eq!(
            screen.vote_state.state(voter, poll),
            DpnsCurrentVoteState::Unavailable
        );
        assert_eq!(
            screen.vote_state.state(voter, other),
            DpnsCurrentVoteState::Available(Some(ResourceVoteChoice::Lock))
        );
    }

    /// VOTE-FR-081: absolute and relative schedules must fall strictly
    /// before each contest's end and after now.
    #[test]
    fn voting_ui_review_rejects_absolute_and_relative_schedules_at_contest_deadline() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        let now = Utc::now();
        screen.confirm_timing = ConfirmTiming::At;
        screen.confirm_schedule =
            LocalScheduleInput::new().with_time(now + chrono::Duration::hours(1));
        let scheduled_at = screen.confirm_schedule.current_value().unwrap();
        for deadline in [scheduled_at - 1, scheduled_at, scheduled_at + 1] {
            screen.selected_votes[0].end_time = Some(deadline);
            assert_eq!(
                screen.build_review_plan_at(now).is_ok(),
                deadline > scheduled_at
            );
        }

        screen.confirm_timing = ConfirmTiming::BeforeEnd;
        screen.relative_preset = std::time::Duration::from_secs(10 * 60);
        let now_ms = now.timestamp_millis() as u64;
        screen.selected_votes[0].end_time = Some(now_ms + 5 * 60_000);
        let plan = screen.build_review_plan_at(now).unwrap();
        assert_eq!(
            (
                plan.aggregate.targets[0].timing,
                plan.aggregate.ends_soon_now
            ),
            (VoteTiming::Now, 1),
            "ten minutes before an end five minutes away has passed, so it votes now"
        );
        let end = now_ms + 60 * 60_000;
        screen.selected_votes[0].end_time = Some(end);
        assert_eq!(
            screen.build_review_plan_at(now).unwrap().aggregate.targets[0].timing,
            VoteTiming::Scheduled(end - 10 * 60_000)
        );

        screen.confirm_timing = ConfirmTiming::At;
        screen.selected_votes[0].end_time = Some(scheduled_at + 1);
        screen.selected_votes.push(SelectedVote {
            contested_name: "beta".into(),
            vote_choice: ResourceVoteChoice::Abstain,
            end_time: Some(scheduled_at),
        });
        let Err(error) = screen.build_review_plan_at(now) else {
            panic!("the second contest has ended before the schedule");
        };
        assert!(matches!(
            error,
            ReviewPlanError::Compose(ComposeError::ScheduleOutlastsContest { contested_name })
                if contested_name == "beta"
        ));
    }

    /// A fixed mid-winter instant, 30 seconds past a whole minute: no zone
    /// changes its clocks near it.
    fn review_opened_at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2031, 1, 15, 12, 0, 30).unwrap()
    }

    const MINUTE_MS: u64 = 60_000;

    /// The time "At a specific time" starts from in a review opened at `now`.
    fn specific_time_default(screen: &mut DPNSScreen, now: DateTime<Utc>) -> u64 {
        screen.open_review_for_node_set_at(now);
        screen.confirm_timing = ConfirmTiming::At;
        screen
            .confirm_schedule
            .current_value()
            .expect("a seeded time")
    }

    #[test]
    fn specific_time_starts_an_hour_after_the_review_opens() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        let now = review_opened_at();
        let now_ms = now.timestamp_millis() as u64;
        screen.selected_votes[0].end_time = Some(now_ms + 3 * 24 * 60 * MINUTE_MS);

        let at = specific_time_default(&mut screen, now);

        assert_eq!(at, now_ms - 30_000 + 60 * MINUTE_MS);
        let plan = screen.build_review_plan_at(now).unwrap();
        assert_eq!(plan.effective_count(), 1);
        assert_eq!(plan.aggregate.targets[0].timing, VoteTiming::Scheduled(at));
    }

    /// A contest ending within the hour: the sheet must still open on a time
    /// it accepts, with a vote to schedule.
    #[test]
    fn specific_time_starts_before_a_deadline_under_an_hour_away() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        let now = review_opened_at();
        let now_ms = now.timestamp_millis() as u64;
        screen.selected_votes[0].end_time = Some(now_ms + 40 * MINUTE_MS);

        let at = specific_time_default(&mut screen, now);

        assert_eq!(at, now_ms - 30_000 + 20 * MINUTE_MS);
        let plan = screen.build_review_plan_at(now).unwrap();
        assert_eq!(plan.effective_count(), 1);
        assert_eq!(plan.aggregate.targets[0].timing, VoteTiming::Scheduled(at));
    }

    /// Central European clocks show 02:30 twice on 2031-10-26. A review opened
    /// just after the first starts an hour ahead, at the second, and must
    /// keep that instant instead of reading its own fields as the first.
    #[test]
    fn specific_time_default_keeps_its_instant_in_a_repeated_hour() {
        use crate::model::datetime::test_zone::CentralEurope2031;
        use egui::accesskit::Role;
        use egui_kittest::kittest::{NodeT, Queryable};
        let (mut screen, _dir) = voting_ui_review_fixture();
        screen.confirm_schedule = LocalScheduleInput::new().with_zone(CentralEurope2031);
        let now = Utc.with_ymd_and_hms(2031, 10, 26, 0, 30, 30).unwrap();
        let now_ms = now.timestamp_millis() as u64;
        screen.selected_votes[0].end_time = Some(now_ms + 3 * 24 * 60 * MINUTE_MS);

        let at = specific_time_default(&mut screen, now);

        assert_eq!(at, now_ms - 30_000 + 60 * MINUTE_MS);
        let plan = screen.build_review_plan_at(now).unwrap();
        assert_eq!(plan.effective_count(), 1);
        assert_eq!(plan.aggregate.targets[0].timing, VoteTiming::Scheduled(at));

        let mut harness = egui_kittest::Harness::builder().build_ui(move |ui| {
            screen.show_confirm_step(ui);
        });
        harness.run();
        assert_eq!(
            harness.get_by_role(Role::TextInput).value().as_deref(),
            Some("2031-10-26")
        );
        let spinners: Vec<_> = harness
            .query_all_by_role(Role::SpinButton)
            .filter_map(|spinner| spinner.accesskit_node().numeric_value())
            .collect();
        assert_eq!(spinners, [2.0, 30.0], "the second 02:30");
        assert!(
            harness
                .query_by_label("Cast on (your local time, UTC+01:00):")
                .is_some(),
            "the second 02:30 is on winter time"
        );
    }

    #[test]
    fn specific_time_starts_before_the_earliest_deadline_under_review() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        let now = review_opened_at();
        let now_ms = now.timestamp_millis() as u64;
        screen.selected_votes[0].end_time = Some(now_ms + 3 * 24 * 60 * MINUTE_MS);
        screen.selected_votes.push(SelectedVote {
            contested_name: "beta".into(),
            vote_choice: ResourceVoteChoice::Abstain,
            end_time: Some(now_ms + 30 * MINUTE_MS),
        });

        let at = specific_time_default(&mut screen, now);

        assert_eq!(at, now_ms - 30_000 + 15 * MINUTE_MS);
        let plan = screen.build_review_plan_at(now).unwrap();
        assert!(plan.effective_count() > 0);
    }

    #[test]
    fn a_typed_specific_time_is_kept_until_the_review_closes() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        let now = review_opened_at();
        let now_ms = now.timestamp_millis() as u64;
        screen.selected_votes[0].end_time = Some(now_ms + 3 * 24 * 60 * MINUTE_MS);
        specific_time_default(&mut screen, now);
        let typed = now + chrono::Duration::minutes(10) - chrono::Duration::seconds(30);
        screen.confirm_schedule = LocalScheduleInput::new().with_time(typed);

        screen.open_review_for_node_set_at(now + chrono::Duration::minutes(1));
        assert_eq!(
            screen.confirm_schedule.current_value(),
            Some(typed.timestamp_millis() as u64),
            "the review is still open, so the typed time stays"
        );

        screen.confirm_open = false;
        let reopened = now + chrono::Duration::hours(2);
        assert_eq!(
            specific_time_default(&mut screen, reopened),
            now_ms - 30_000 + 3 * 60 * MINUTE_MS,
            "a new review starts from its own opening time"
        );
    }

    /// `Review again` covers one contest, so its deadline is the one that
    /// bounds the starting time.
    #[test]
    fn review_again_starts_the_specific_time_before_that_contests_deadline() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        let now = review_opened_at();
        let now_ms = now.timestamp_millis() as u64;
        screen.app_context.seed_dpns_contest_for_test(
            "alpha",
            Some(now_ms + 40 * MINUTE_MS),
            false,
        );
        screen.refresh();
        let operation = AppContext::new_dpns_vote_operation(vec![
            screen
                .build_review_plan_at(now)
                .unwrap()
                .aggregate
                .targets
                .remove(0),
        ]);

        screen.review_failed_target_at(&operation.targets[0], now);
        screen.confirm_timing = ConfirmTiming::At;

        let plan = screen.build_review_plan_at(now).unwrap();
        assert_eq!(
            plan.aggregate.targets[0].timing,
            VoteTiming::Scheduled(now_ms - 30_000 + 20 * MINUTE_MS)
        );
    }

    #[test]
    fn voting_ui_absolute_schedule_preserves_the_requested_minute() {
        let (mut screen, _temp_dir) = voting_ui_review_fixture();
        let requested = (Utc::now() + chrono::Duration::days(1))
            .date_naive()
            .and_hms_opt(18, 30, 0)
            .unwrap()
            .and_utc();
        screen.confirm_schedule = LocalScheduleInput::new().with_time(requested);
        screen.confirm_timing = ConfirmTiming::At;
        let plan = screen.build_review_plan().unwrap();
        assert_eq!(
            plan.aggregate.targets[0].timing,
            VoteTiming::Scheduled(requested.timestamp_millis() as u64)
        );
        let delayed = screen
            .build_review_plan_at(Utc::now() + chrono::Duration::minutes(20))
            .unwrap();
        assert_eq!(
            delayed.aggregate.targets[0].timing,
            plan.aggregate.targets[0].timing
        );
    }

    #[test]
    fn followup_manual_cast_failure_during_bulk_clears_only_its_dispatch() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        let voter = screen.voting_identities[0].clone();
        let vote = crate::backend_task::contested_names::ScheduledDPNSVote {
            contested_name: "alpha".into(),
            voter_id: voter.identity.id(),
            choice: ResourceVoteChoice::Abstain,
            unix_timestamp: 123,
            executed_successfully: false,
        };
        let task = BackendTask::ContestedResourceTask(ContestedResourceTask::CastScheduledVote(
            vote,
            Box::new(voter),
        ));
        let dispatch = BackendTaskContext::for_dispatch_on(&task, screen.app_context.network());
        let unrelated_dispatch =
            BackendTaskContext::for_dispatch_on(&task, screen.app_context.network());
        let key = DpnsScheduledVoteKey {
            network: screen.app_context.network(),
            voter_id: screen.voting_identities[0].identity.id(),
            contested_name: "alpha".into(),
        };
        screen
            .pending_scheduled_actions
            .insert(key.clone(), dispatch.clone());
        let updated = BackendTaskSuccessResult::DpnsVoteOperationUpdated {
            network: screen.app_context.network(),
            operation_id: DpnsVoteOperationId::from_bytes([9; 16]),
        };
        screen.display_backend_task_result(&unrelated_dispatch, updated.clone());
        assert!(screen.pending_scheduled_actions.contains_key(&key));
        let sweep = BackendTaskContext::ScheduledVoteSweep {
            network: screen.app_context.network(),
        };
        screen.display_backend_task_result(
            &sweep,
            BackendTaskSuccessResult::ScheduledVoteSweepCompleted {
                network: screen.app_context.network(),
                preserve_eligibility_since_ms: None,
            },
        );
        let error = TaskError::ScheduledVoteResultUnavailable;
        screen.display_backend_task_error(&sweep, &error);
        screen.display_task_error(&error);
        assert!(screen.pending_scheduled_actions.contains_key(&key));
        screen.display_backend_task_result(&dispatch, updated);
        assert!(screen.pending_scheduled_actions.is_empty());
        screen
            .pending_scheduled_actions
            .insert(key.clone(), dispatch.clone());
        let bulk_id = DpnsVoteOperationId::from_bytes([13; 16]);
        screen.pending_vote_operation = Some(bulk_id);
        screen.display_backend_task_error(&dispatch, &error);
        screen.display_task_error(&error);
        assert!(screen.pending_scheduled_actions.is_empty());
        screen
            .pending_scheduled_actions
            .insert(key, dispatch.clone());
        assert_eq!(screen.pending_vote_operation, Some(bulk_id));
        screen.reset_for_network_switch();
        assert!(screen.pending_scheduled_actions.is_empty());
        assert!(!screen.finish_scheduled_dispatch(&dispatch));
    }

    #[test]
    fn followup_card_refresh_enters_shared_progress_state() {
        use egui_kittest::kittest::Queryable;
        use std::sync::atomic::{AtomicBool, Ordering};
        let (mut screen, _dir) = voting_ui_review_fixture();
        screen
            .app_context
            .seed_dpns_contest_for_test("alpha", None, false);
        screen.refresh();
        screen.vote_state = DpnsVoteStateSnapshot::default();
        screen.rebuild_cards();
        let refreshed = Arc::new(AtomicBool::new(false));
        let received_refresh = refreshed.clone();
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1000.0, 1200.0))
            .build_ui(move |ui| {
                if matches!(
                    screen.ui(ui),
                    AppAction::BackendTaskWithContext {
                        task: BackendTask::ContestedResourceTask(
                            ContestedResourceTask::QueryDPNSContests
                        ),
                        ..
                    }
                ) {
                    received_refresh.store(
                        screen.refreshing_status == RefreshingStatus::Refreshing
                            && screen.refresh_banner.is_some(),
                        Ordering::Relaxed,
                    );
                }
            });
        harness.run();
        assert!(
            harness.query_by_label("alpha.dash").is_some(),
            "unavailable state must not hide the contest"
        );
        assert!(harness.query_by_label("Refresh voting").is_some());
        assert!(
            harness
                .query_by_label("Vote state is unavailable for 1 node; it's left out.")
                .is_some()
        );
        harness.get_by_label("Refresh voting").click();
        harness.run();
        assert!(refreshed.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn review_fixes_changed_vote_error_reloads_the_review_warning() {
        use egui_kittest::kittest::Queryable;
        let (mut screen, _dir) = voting_ui_review_fixture();
        let voter = screen.voting_identities[0].identity.id();
        let poll = screen.app_context.dpns_vote_poll_id("alpha").unwrap();
        screen
            .app_context
            .seed_proved_dpns_votes_for_test(voter, BTreeMap::new())
            .await
            .unwrap();
        screen.vote_state.reload(&screen.app_context).unwrap();
        assert!(matches!(
            screen.submit_confirmed_votes(),
            AppAction::BackendTask(_)
        ));
        let operation_id = screen.pending_vote_operation.unwrap();
        screen
            .app_context
            .cache_confirmed_dpns_vote(voter, poll, ResourceVoteChoice::Lock)
            .unwrap();
        let error = TaskError::DpnsVoteReviewRequired;
        screen.display_backend_task_error(
            &BackendTaskContext::DpnsVoteOperation {
                network: screen.app_context.network(),
                operation_id,
            },
            &error,
        );
        screen.display_task_error(&error);
        assert!(screen.pending_vote_operation.is_none());
        assert!(matches!(
            screen.confirm_status,
            VoteHandlingStatus::NotStarted
        ));
        assert!(
            screen.confirm_open,
            "DPN-005: the confirm reopens with the change warning"
        );
        assert_eq!(
            screen.build_review_plan().unwrap().aggregate.targets[0].current_choice,
            Some(ResourceVoteChoice::Lock)
        );
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1000.0, 800.0))
            .build_ui(move |ui| {
                screen.show_confirm_step(ui);
            });
        harness.run();
        assert!(
            harness
                .query_by_label(
                    "1 of these changes an earlier vote. Each node can change its vote 4 times per name."
                )
                .is_some()
        );
    }

    /// VOTE-TC-089: a contest only some node-set nodes voted on stays in To
    /// decide and says how many voted; the Voted view does not list it.
    #[tokio::test]
    async fn partly_voted_contest_stays_in_to_decide() {
        use egui_kittest::kittest::Queryable;
        let (ctx, _dir) = kv_ctx();
        ctx.seed_dpns_contest_for_test("alpha", None, false);
        let voted = masternode_identity(1, "node-one", true, ctx.network());
        let pending = masternode_identity(2, "node-two", true, ctx.network());
        let poll = ctx.dpns_vote_poll_id("alpha").unwrap();
        ctx.seed_proved_dpns_votes_for_test(pending.identity.id(), BTreeMap::new())
            .await
            .unwrap();
        ctx.cache_confirmed_dpns_vote(voted.identity.id(), poll, ResourceVoteChoice::Lock)
            .unwrap();
        let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
        screen.voting_identities = vec![voted.clone(), pending.clone()];
        screen.vote_state = DpnsVoteStateSnapshot::load(
            &ctx,
            &[voted.identity.id(), pending.identity.id()],
            &[poll],
        )
        .unwrap();
        screen.rebuild_cards();
        assert_eq!(screen.cards[0].placement, CardPlacement::ToDecide);

        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1200.0, 1200.0))
            .build_ui(move |ui| {
                screen.ui(ui);
            });
        harness.run();
        assert!(harness.query_by_label("alpha.dash").is_some());
        assert!(harness.query_by_label("Voted with 1 of 2 nodes").is_some());
        assert!(
            harness
                .query_by_label("1 of your nodes has not voted. 1 of your nodes voted: Lock name.")
                .is_some()
        );
    }

    /// A request from another screen opens the contest's card, filtered and
    /// focused, once.
    #[tokio::test]
    async fn name_request_shows_that_contest() {
        let (screen, _dir) = two_contest_screen().await;
        let ctx = screen.lock_recover().app_context.clone();
        ctx.request_dpns_votes_for_name("beta".to_owned());
        let rendering = screen.clone();
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1400.0, 1200.0))
            .build_ui(move |ui| {
                rendering.lock_recover().ui(ui);
            });
        harness.run();
        let screen = screen.lock_recover();
        assert_eq!(screen.view, VotesView::ToDecide);
        assert_eq!(screen.active_filter_term, "beta");
        assert_eq!(screen.focused_card.as_deref(), Some("beta"));
        assert!(ctx.take_dpns_votes_name_request().is_none());
    }

    /// Two open contests a single voting node has not voted on yet.
    async fn two_contest_screen() -> (Arc<Mutex<DPNSScreen>>, tempfile::TempDir) {
        contest_screen(["alpha", "beta"]).await
    }

    /// Open contests with these names that a single voting node has not voted
    /// on yet.
    async fn contest_screen(names: [&str; 2]) -> (Arc<Mutex<DPNSScreen>>, tempfile::TempDir) {
        let (ctx, dir) = kv_ctx();
        for name in names {
            ctx.seed_dpns_contest_for_test(name, None, false);
        }
        let node = masternode_identity(1, "node-one", true, ctx.network());
        ctx.seed_proved_dpns_votes_for_test(node.identity.id(), BTreeMap::new())
            .await
            .unwrap();
        let polls = names.map(|name| ctx.dpns_vote_poll_id(name).unwrap());
        let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
        screen.voting_identities = vec![node.clone()];
        screen.vote_state =
            DpnsVoteStateSnapshot::load(&ctx, &[node.identity.id()], &polls).unwrap();
        screen.rebuild_cards();
        assert_eq!(screen.cards.len(), 2);
        (Arc::new(Mutex::new(screen)), dir)
    }

    fn staged(screen: &Arc<Mutex<DPNSScreen>>) -> Vec<(String, ResourceVoteChoice)> {
        screen
            .lock_recover()
            .selected_votes
            .iter()
            .map(|vote| (vote.contested_name.clone(), vote.vote_choice))
            .collect()
    }

    /// Window widths to lay the Votes body out in: about what the narrowest
    /// window the app opens in (800 px) leaves it, that window, and 1260 px.
    const WINDOW_WIDTHS: [f32; 3] = [600.0, 800.0, 1260.0];

    /// The long names: 19 characters, the longest that can be contested.
    const LONG_NAMES: [&str; 2] = ["longestcontest10101", "longestcontest01010"];

    fn window_rect(size: egui::Vec2) -> egui::Rect {
        egui::Rect::from_min_size(egui::Pos2::ZERO, size)
    }

    /// Mount `render` in a window of `size`, with the app's fonts and theme so
    /// that text takes the room it takes in the app.
    fn app_styled_harness(
        size: egui::Vec2,
        render: impl FnMut(&mut Ui) + 'static,
    ) -> egui_kittest::Harness<'static> {
        let mut harness = egui_kittest::Harness::builder()
            .with_size(size)
            .build_ui(render);
        harness
            .ctx
            .set_fonts(crate::bundled::fonts().expect("bundled fonts"));
        crate::ui::theme::apply_theme(&harness.ctx, crate::ui::theme::ThemeMode::Light);
        harness.run_steps(6);
        harness
    }

    /// A contender's full identifier never widens a card: at every window
    /// width the cards and the tray stay inside the window, and the decision
    /// choices stay clear of the tally, one per row.
    #[tokio::test]
    async fn contest_cards_and_tray_fit_the_window_at_every_width() {
        use egui::accesskit::Role;
        use egui_kittest::kittest::{By, Queryable};
        for width in WINDOW_WIDTHS {
            let (screen, _dir) = contest_screen(LONG_NAMES).await;
            {
                let mut screen = screen.lock_recover();
                let contest = Arc::clone(&screen.cards[0].contest);
                screen.stage_choice(&contest, ResourceVoteChoice::Abstain);
            }
            let size = egui::vec2(width, 1200.0);
            let harness = app_styled_harness(size, move |ui| {
                screen.lock_recover().ui(ui);
            });
            let window = window_rect(size);

            for label in ["Cast", "Clear"] {
                let button = harness.get_by_role_and_label(Role::Button, label).rect();
                assert!(
                    window.contains_rect(button),
                    "{width} px: {label} at {button:?} is outside the window"
                );
            }
            for role in [
                Role::Button,
                Role::RadioButton,
                Role::Label,
                Role::ProgressIndicator,
                Role::CheckBox,
            ] {
                for node in harness.query_all_by_role(role) {
                    let rect = node.rect();
                    assert!(
                        rect.left() >= window.left() && rect.right() <= window.right(),
                        "{width} px: a {role:?} at {rect:?} is cut off by the window edge"
                    );
                }
            }
            let bars: Vec<egui::Rect> = harness
                .query_all_by_role(Role::ProgressIndicator)
                .map(|bar| bar.rect())
                .collect();
            let choices: Vec<egui::Rect> = harness
                .query_all(By::new().role(Role::RadioButton).label_contains("  ["))
                .map(|choice| choice.rect())
                .collect();
            assert_eq!(
                (bars.len(), choices.len()),
                (6, 6),
                "{width} px: two cards, each with three tally rows and three choices"
            );
            for choice in &choices {
                for bar in &bars {
                    assert!(
                        !choice.intersects(*bar),
                        "{width} px: the choice at {choice:?} covers the tally bar at {bar:?}"
                    );
                }
            }
            for card_choices in choices.chunks(3) {
                for pair in card_choices.windows(2) {
                    assert!(
                        pair[1].top() >= pair[0].bottom(),
                        "{width} px: the choice at {:?} is not under {:?}",
                        pair[1],
                        pair[0]
                    );
                }
            }
        }
    }

    /// With little room, the tray's sentences wrap beside Cast and Clear
    /// instead of running under them.
    #[test]
    fn tray_sentences_wrap_beside_the_buttons_in_a_narrow_window() {
        use egui::accesskit::Role;
        use egui_kittest::kittest::Queryable;
        let (mut screen, _dir) = voting_ui_review_fixture();
        let (voter, poll) = stage_lock_on_alpha_card(&mut screen);
        age_lock_proof(&mut screen, voter, poll);
        let size = egui::vec2(WINDOW_WIDTHS[0], 1200.0);
        let harness = app_styled_harness(size, move |ui| {
            screen.ui(ui);
        });
        let window = window_rect(size);

        let texts = [tray_label(1, 0), tray_recheck_label(1)];
        let sentences = texts
            .each_ref()
            .map(|text| harness.get_by_label(text).rect());
        let buttons = ["Cast", "Clear"]
            .map(|label| harness.get_by_role_and_label(Role::Button, label).rect());
        for rect in sentences.iter().chain(&buttons) {
            assert!(
                window.contains_rect(*rect),
                "the tray item at {rect:?} is outside the window"
            );
        }
        for sentence in sentences {
            for button in buttons {
                assert!(
                    !sentence.intersects(button),
                    "the sentence at {sentence:?} runs under the button at {button:?}"
                );
            }
        }
    }

    /// A tray whose sentence wraps is taller; under a list that fills the
    /// window it still ends inside the window.
    #[tokio::test]
    async fn wrapped_tray_stays_inside_the_window_under_a_full_list() {
        use egui::accesskit::Role;
        use egui_kittest::kittest::Queryable;
        let (screen, _dir) = contest_screen(LONG_NAMES).await;
        {
            let mut screen = screen.lock_recover();
            let contests: Vec<Arc<ContestedName>> = screen
                .cards
                .iter()
                .map(|card| Arc::clone(&card.contest))
                .collect();
            for contest in contests {
                screen.stage_choice(&contest, ResourceVoteChoice::Abstain);
            }
        }
        // Too narrow for the sentence beside the buttons, too low for two cards.
        let size = egui::vec2(500.0, 500.0);
        let harness = app_styled_harness(size, move |ui| {
            screen.lock_recover().ui(ui);
        });

        let sentence = harness.get_by_label(&tray_label(2, 2)).rect();
        let cast = harness.get_by_role_and_label(Role::Button, "Cast").rect();
        for rect in [sentence, cast] {
            assert!(
                rect.bottom() <= size.y,
                "the tray item at {rect:?} ends below the window"
            );
        }
    }

    /// Mount the Votes body and check that `Cast` is shown but cannot be
    /// pressed, and that hovering it explains why with `hint`.
    fn assert_cast_waits(
        screen: Arc<Mutex<DPNSScreen>>,
        hint: &str,
    ) -> egui_kittest::Harness<'static> {
        use egui::accesskit::Role;
        use egui_kittest::kittest::Queryable;
        let rendering = Arc::clone(&screen);
        let mut harness = app_styled_harness(egui::vec2(1260.0, 1200.0), move |ui| {
            rendering.lock_recover().ui(ui);
        });
        harness.get_by_role_and_label(Role::Button, "Cast").click();
        harness.run();
        assert!(
            !screen.lock_recover().confirm_open,
            "Cast opened the confirm step although it should wait: {hint}"
        );
        assert!(
            harness.query_by_label(hint).is_none(),
            "control: no hint yet"
        );
        harness.get_by_role_and_label(Role::Button, "Cast").hover();
        harness.run();
        assert!(
            harness.query_by_label(hint).is_some(),
            "hovering Cast does not say: {hint}"
        );
        harness
    }

    /// The tray is under the list before anything is picked: Cast and Clear
    /// are greyed out and say what they wait for. Picking a decision enables
    /// them where they already stood.
    #[tokio::test]
    async fn cast_waits_in_the_tray_until_a_decision_is_picked() {
        use egui::accesskit::Role;
        use egui_kittest::kittest::{NodeT, Queryable};
        let (screen, _dir) = two_contest_screen().await;
        let mut harness = assert_cast_waits(Arc::clone(&screen), CAST_NEEDS_A_DECISION);
        let button = |harness: &egui_kittest::Harness<'_>, label: &str| -> (egui::Rect, bool) {
            let node = harness.get_by_role_and_label(Role::Button, label);
            (node.rect(), node.accesskit_node().is_disabled())
        };
        let (cast_waiting, _) = button(&harness, "Cast");
        let (clear_waiting, clear_disabled) = button(&harness, "Clear");
        assert!(clear_disabled, "there is nothing to clear yet");
        assert!(harness.query_by_label(TRAY_NOTHING_PICKED).is_some());
        harness.get_by_role_and_label(Role::Button, "Clear").hover();
        harness.run();
        assert!(harness.query_by_label(CLEAR_NEEDS_A_DECISION).is_some());

        {
            let mut screen = screen.lock_recover();
            let contest = Arc::clone(&screen.cards[0].contest);
            screen.stage_choice(&contest, ResourceVoteChoice::Abstain);
        }
        harness.run();
        assert!(harness.query_by_label(TRAY_NOTHING_PICKED).is_none());
        assert!(harness.query_by_label(&tray_label(1, 1)).is_some());
        assert_eq!(button(&harness, "Cast").0, cast_waiting, "Cast moved");
        assert_eq!(
            button(&harness, "Clear"),
            (clear_waiting, false),
            "Clear moved or stayed greyed out"
        );
        harness.get_by_role_and_label(Role::Button, "Cast").click();
        harness.run();
        assert!(screen.lock_recover().confirm_open);
    }

    /// Whatever keeps the staged decisions from being cast, Cast stays in
    /// place and names it.
    #[tokio::test]
    async fn cast_names_what_it_waits_for() {
        let (ctx, _dir) = kv_ctx();
        ctx.seed_dpns_contest_for_test("alpha", None, false);
        let mut no_node = DPNSScreen::new(&ctx, VotesView::ToDecide);
        no_node.rebuild_cards();
        assert_eq!(no_node.cards.len(), 1);
        assert_cast_waits(Arc::new(Mutex::new(no_node)), NO_VOTING_NODE_HINT);

        // A loaded node without a voting key is no reason to pick other nodes.
        let (wired, _dir, _events) = wired_ctx().await;
        wired.seed_dpns_contest_for_test("alpha", None, false);
        wired
            .insert_local_qualified_identity(
                &masternode_identity(41, "read-only-node", false, wired.network()),
                &None,
            )
            .unwrap();
        let mut keyless = DPNSScreen::new(&wired, VotesView::ToDecide);
        keyless.rebuild_cards();
        assert_eq!(keyless.voting_nodes.len(), 1, "control: the node is loaded");
        assert_cast_waits(Arc::new(Mutex::new(keyless)), NO_VOTING_NODE_HINT);

        let (submitting, _dir) = two_contest_screen().await;
        {
            let mut screen = submitting.lock_recover();
            let contest = Arc::clone(&screen.cards[0].contest);
            screen.stage_choice(&contest, ResourceVoteChoice::Abstain);
            screen.pending_vote_operation = Some(DpnsVoteOperationId::from_bytes([11; 16]));
        }
        assert_cast_waits(
            submitting,
            "Votes are being submitted. Wait for the result before sending another batch.",
        );

        let (mut held, _dir) = voting_ui_review_fixture();
        stage_lock_on_alpha_card(&mut held);
        assert_eq!(held.tray_counts(), TrayCounts::default());
        assert_cast_waits(
            Arc::new(Mutex::new(held)),
            "Your nodes already hold these choices. Pick a different decision.",
        );
    }

    /// The loaded node has its voting key but is outside the masternode list:
    /// Cast and the cards' choices name the list, since loading the key again
    /// would change nothing.
    #[tokio::test]
    async fn cast_names_the_masternode_list_when_no_loaded_node_is_in_it() {
        use egui::accesskit::Role;
        use egui_kittest::kittest::Queryable;
        let (screen, _dir) = two_contest_screen().await;
        {
            let mut screen = screen.lock_recover();
            let another_node = Identifier::from([200; 32]);
            screen
                .app_context
                .set_masternode_list_membership(Some(BTreeMap::from([(another_node, true)])));
            screen.rebuild_cards();
            assert!(screen.resolved_nodes.included.is_empty(), "control");
            let node = &screen.voting_nodes[0];
            assert!(
                node.has_voting_key && node.membership == ListMembership::NotListed,
                "control: the node has its key and is outside the list"
            );
        }
        assert_cast_waits(Arc::clone(&screen), NO_LISTED_NODE_HINT);

        let mut harness = app_styled_harness(egui::vec2(1260.0, 1200.0), move |ui| {
            screen.lock_recover().ui(ui);
        });
        harness
            .get_all_by_role(Role::RadioButton)
            .next()
            .expect("a decision choice")
            .hover();
        harness.run();
        assert!(
            harness.query_by_label(NO_LISTED_NODE_HINT).is_some(),
            "a greyed-out choice does not name the masternode list"
        );
    }

    /// Which hint the loaded nodes call for when none of the nodes voted with
    /// can vote: the one whose advice can actually help.
    #[test]
    fn no_voting_node_hint_names_what_can_help() {
        use crate::model::dpns_voting::operator::VotingNodeKind;
        use ListMembership::{Listed, NotListed, Unknown};
        let (ctx, _dir) = kv_ctx();
        let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
        let cases: [(&[(bool, ListMembership)], &str); 9] = [
            (&[], NO_VOTING_NODE_HINT),
            (&[(false, Listed)], NO_VOTING_NODE_HINT),
            (&[(false, Unknown)], NO_VOTING_NODE_HINT),
            (&[(true, NotListed)], NO_LISTED_NODE_HINT),
            (&[(false, NotListed)], NO_LISTED_NODE_HINT),
            (
                &[(true, NotListed), (false, NotListed)],
                NO_LISTED_NODE_HINT,
            ),
            // The key of the listed node would let it vote.
            (&[(true, NotListed), (false, Listed)], NO_VOTING_NODE_HINT),
            (
                &[(true, NotListed), (true, Listed)],
                CHANGE_VOTING_NODES_HINT,
            ),
            (&[(true, Unknown)], CHANGE_VOTING_NODES_HINT),
        ];
        for (nodes, hint) in cases {
            screen.voting_nodes = nodes
                .iter()
                .zip(1u8..)
                .map(|(&(has_voting_key, membership), id)| VotingNode {
                    id: Identifier::from([id; 32]),
                    kind: VotingNodeKind::Masternode,
                    has_voting_key,
                    membership,
                    alias: None,
                })
                .collect();
            assert_eq!(
                screen.no_voting_node_hint(),
                hint,
                "loaded nodes: {nodes:?}"
            );
        }
    }

    /// A node that can vote is loaded, but the nodes voted with include none
    /// that can: Cast and the cards' choices ask for another selection, since
    /// loading a node again would change nothing.
    #[tokio::test]
    async fn cast_asks_for_other_nodes_when_the_selection_has_none_that_can_vote() {
        use egui::accesskit::Role;
        use egui_kittest::kittest::Queryable;
        for node_set in [NodeSet::Custom(BTreeSet::new()), NodeSet::EvonodesOnly] {
            let (screen, _dir) = two_contest_screen().await;
            {
                let mut screen = screen.lock_recover();
                assert_eq!(screen.resolved_nodes.included.len(), 1, "control");
                screen.apply_node_set(node_set.clone());
                assert!(
                    screen.resolved_nodes.included.is_empty(),
                    "control: {node_set:?} must leave out the loaded masternode"
                );
            }
            assert_cast_waits(Arc::clone(&screen), CHANGE_VOTING_NODES_HINT);

            let mut harness = app_styled_harness(egui::vec2(1260.0, 1200.0), move |ui| {
                screen.lock_recover().ui(ui);
            });
            harness
                .get_all_by_role(Role::RadioButton)
                .next()
                .expect("a decision choice")
                .hover();
            harness.run();
            assert!(
                harness.query_by_label(CHANGE_VOTING_NODES_HINT).is_some(),
                "{node_set:?}: a greyed-out choice does not ask for another selection"
            );
        }
    }

    /// VOTE-TC-098: J, 1, J, L, Enter stages both decisions and opens the
    /// confirm step; keys do nothing without list focus or in the filter field.
    #[tokio::test]
    async fn keyboard_flow_stages_decisions_and_opens_confirm() {
        use egui_kittest::kittest::Queryable;
        let (screen, _dir) = two_contest_screen().await;
        let rendering = screen.clone();
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1400.0, 1200.0))
            .build_ui(move |ui| {
                rendering.lock_recover().ui(ui);
            });
        harness.run();

        harness.key_press(egui::Key::J);
        harness.run();
        assert!(staged(&screen).is_empty(), "no list focus, no shortcut");

        screen.lock_recover().list_focused = true;
        for key in [egui::Key::J, egui::Key::Num1, egui::Key::J, egui::Key::L] {
            harness.key_press(key);
            harness.run();
        }
        let contender = ResourceVoteChoice::TowardsIdentity(Identifier::from([3; 32]));
        assert_eq!(
            staged(&screen),
            vec![
                ("alpha".to_owned(), contender),
                ("beta".to_owned(), ResourceVoteChoice::Lock),
            ]
        );

        harness
            .get_by_role(egui::accesskit::Role::TextInput)
            .click();
        harness.run();
        harness.key_press(egui::Key::A);
        harness.run();
        assert_eq!(
            staged(&screen)[1],
            ("beta".to_owned(), ResourceVoteChoice::Lock),
            "a focused text field swallows shortcuts"
        );

        screen.lock_recover().list_focused = true;
        harness.key_press(egui::Key::Escape);
        harness.run();
        screen.lock_recover().list_focused = true;
        harness.key_press(egui::Key::Enter);
        harness.run();
        assert!(screen.lock_recover().confirm_open);
        assert!(
            harness
                .query_by_label("Cast 2 decisions with 1 node")
                .is_some()
        );
    }

    /// VOTE-TC-099: a name counts as picked once it has a decision; there is
    /// no selection besides it. Cards carry no checkbox, Space picks nothing,
    /// and decided names bring no bar beside the tray.
    #[tokio::test]
    async fn a_decision_is_the_only_way_to_pick_a_name() {
        use egui::accesskit::Role;
        use egui_kittest::kittest::Queryable;
        let (screen, _dir) = two_contest_screen().await;
        let rendering = screen.clone();
        let mut harness = app_styled_harness(egui::vec2(1260.0, 1200.0), move |ui| {
            rendering.lock_recover().ui(ui);
        });
        assert_eq!(
            harness.query_all_by_role(Role::CheckBox).count(),
            0,
            "a card offers a checkbox"
        );

        screen.lock_recover().list_focused = true;
        for key in [
            egui::Key::J,
            egui::Key::Space,
            egui::Key::J,
            egui::Key::Space,
        ] {
            harness.key_press(key);
            harness.run();
        }
        assert!(staged(&screen).is_empty(), "Space picked a name");
        assert!(harness.query_by_label_contains("names selected").is_none());

        for key in [egui::Key::L, egui::Key::K, egui::Key::A] {
            harness.key_press(key);
            harness.run();
        }
        assert_eq!(
            staged(&screen),
            vec![
                ("beta".to_owned(), ResourceVoteChoice::Lock),
                ("alpha".to_owned(), ResourceVoteChoice::Abstain),
            ]
        );
        for label in ["Lock name", "Abstain"] {
            assert!(
                harness
                    .query_by_role_and_label(Role::Button, label)
                    .is_none(),
                "a bar offers {label} for the decided names"
            );
        }
        assert_eq!(
            harness
                .get_all_by_role_and_label(Role::Button, "Clear")
                .count(),
            1,
            "only the tray clears the decisions"
        );
    }

    #[tokio::test]
    async fn blocker_empty_state_distinguishes_absent_nodes_from_missing_keys() {
        use egui_kittest::kittest::Queryable;
        for has_node in [false, true] {
            let (ctx, _dir, _events) = wired_ctx().await;
            if has_node {
                ctx.insert_local_qualified_identity(
                    &masternode_identity(41, "read-only-node", false, ctx.network()),
                    &None,
                )
                .unwrap();
            }
            let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(1000.0, 1200.0))
                .build_ui(move |ui| {
                    screen.ui(ui);
                });
            harness.run();
            let (message, action) = if has_node {
                (
                    "None of your nodes has a voting key on this device.",
                    "Add a voting key",
                )
            } else {
                ("No masternodes are loaded.", "Load a masternode")
            };
            assert!(
                harness.query_by_label(message).is_some(),
                "missing {message}"
            );
            assert!(harness.query_by_label(action).is_some(), "missing {action}");
        }
    }

    #[test]
    fn voting_ui_keyless_users_can_read_cached_active_contests() {
        use egui_kittest::kittest::Queryable;
        let (context, _dir) = kv_ctx();
        let mut screen = DPNSScreen::new(&context, VotesView::ToDecide);
        screen.active_contests = ActiveDpnsContestSnapshot::new(
            &context,
            vec![ContestedName {
                normalized_contested_name: "readable".into(),
                contestants: None,
                locked_votes: Some(2),
                abstain_votes: Some(3),
                awarded_to: None,
                end_time: None,
                state: ContestState::Ongoing,
                last_updated: None,
                my_votes: BTreeMap::new(),
            }],
        );
        screen.rebuild_cards();
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1000.0, 1200.0))
            .build_ui(move |ui| {
                screen.ui(ui);
            });
        harness.run();
        assert!(harness.query_by_label(NO_VOTING_NODES_MESSAGE).is_some());
        assert!(harness.query_by_label("readable.dash").is_some());
    }

    #[test]
    fn voting_ui_identity_storage_error_is_not_reported_as_a_missing_key() {
        use egui_kittest::kittest::Queryable;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::wallet_backend::kv_test_support::FailingKv::default());
        let kv = crate::wallet_backend::DetKv::from_store(store.clone());
        let context = crate::context::test_support::test_app_context_with_kv(
            dir.path(),
            Arc::new(kv.clone()),
        );
        context.set_det_kv_override_for_test(kv);
        store.fail_all_reads(true);
        assert!(loaded_voting_identities(&context).is_err());
        for reviewing in [false, true] {
            let mut screen = DPNSScreen::new(&context, VotesView::ToDecide);
            assert!(screen.voting_identity_load_error.is_some());
            screen.confirm_open = reviewing;
            let mut harness = egui_kittest::Harness::builder().build_ui(move |ui| {
                screen.ui(ui);
            });
            harness.run();
            assert!(harness.query_by_label("Your nodes could not be loaded from this device. Retry loading before voting.").is_some());
            assert!(harness.query_by_label(NO_VOTING_NODES_MESSAGE).is_none());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn voting_ui_retry_keeps_its_node_selection_after_returning_to_the_page() {
        let (ctx, _dir, _events) = wired_ctx().await;
        let first = masternode_identity(1, "first-node", true, ctx.network());
        let second = masternode_identity(2, "other-node", true, ctx.network());
        ctx.insert_local_qualified_identity(&first, &None).unwrap();
        ctx.insert_local_qualified_identity(&second, &None).unwrap();
        let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
        screen.selected_votes = vec![SelectedVote {
            contested_name: "alpha".into(),
            vote_choice: ResourceVoteChoice::Lock,
            end_time: None,
        }];
        screen
            .node_overrides
            .insert(second.identity.id(), NodeTiming::DontUse);
        screen.refresh_on_arrival();
        assert_eq!(
            screen.node_overrides.get(&second.identity.id()),
            Some(&NodeTiming::DontUse),
            "an operator's per-node choice survives returning to the page"
        );
        assert!(!screen.node_overrides.contains_key(&first.identity.id()));
        let newly_loaded = masternode_identity(3, "new-node", true, ctx.network());
        ctx.insert_local_qualified_identity(&newly_loaded, &None)
            .unwrap();
        screen.refresh_on_arrival();
        assert_eq!(
            screen.node_overrides.get(&newly_loaded.identity.id()),
            Some(&NodeTiming::DontUse),
            "a node loaded after decisions were staged does not join them"
        );
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    /// A Votes panel with `Lock` staged on `alpha` while only `first-node` is
    /// loaded. Both nodes hold `Abstain` there; `late-node` is not loaded yet.
    fn panel_with_a_staged_decision(
        ctx: &Arc<AppContext>,
    ) -> (DPNSScreen, QualifiedIdentity, QualifiedIdentity) {
        ctx.seed_dpns_contest_for_test("alpha", None, false);
        let poll = ctx.dpns_vote_poll_id("alpha").unwrap();
        let first = masternode_identity(1, "first-node", true, ctx.network());
        let late = masternode_identity(2, "late-node", true, ctx.network());
        for node in [&first, &late] {
            ctx.cache_confirmed_dpns_vote(node.identity.id(), poll, ResourceVoteChoice::Abstain)
                .unwrap();
        }
        ctx.insert_local_qualified_identity(&first, &None).unwrap();
        let mut screen = DPNSScreen::new(ctx, VotesView::ToDecide);
        screen.selected_votes = vec![SelectedVote {
            contested_name: "alpha".into(),
            vote_choice: ResourceVoteChoice::Lock,
            end_time: None,
        }];
        (screen, first, late)
    }

    /// The nodes the confirm step would submit with.
    fn casting_nodes(screen: &DPNSScreen) -> BTreeSet<Identifier> {
        screen
            .build_review_plan()
            .expect("review plan")
            .targets()
            .iter()
            .map(|target| target.key.voter_id)
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_node_loaded_after_staging_stays_out_of_the_confirm_step_until_included() {
        let (ctx, _dir, _events) = wired_ctx().await;
        let (mut screen, first, late) = panel_with_a_staged_decision(&ctx);
        ctx.insert_local_qualified_identity(&late, &None).unwrap();
        let (first, late) = (first.identity.id(), late.identity.id());

        screen.refresh_on_arrival();
        assert_eq!(screen.voting_identities.len(), 2);
        screen.open_review_for_node_set();
        assert!(screen.confirm_open);
        assert_eq!(
            casting_nodes(&screen),
            BTreeSet::from([first]),
            "opening the confirm step must not add the node loaded after staging"
        );
        assert_eq!(
            screen
                .build_review_plan()
                .unwrap()
                .aggregate
                .skipped_by_reason(),
            BTreeMap::from([(SkipReason::NotUsed, 1)]),
            "the confirm step reports the node as not used"
        );

        screen.confirm_open = false;
        screen.open_review_for_node_set();
        assert_eq!(
            casting_nodes(&screen),
            BTreeSet::from([first]),
            "cancelling and opening the confirm step again keeps the node out"
        );

        screen.set_node_timing(late, NodeTiming::Batch);
        assert_eq!(casting_nodes(&screen), BTreeSet::from([first, late]));
        screen.confirm_open = false;
        screen.open_review_for_node_set();
        assert_eq!(
            casting_nodes(&screen),
            BTreeSet::from([first, late]),
            "a node the operator included stays included"
        );
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fresh_set_of_decisions_uses_a_node_loaded_during_the_previous_set() {
        let (ctx, _dir, _events) = wired_ctx().await;
        let (mut screen, first, late) = panel_with_a_staged_decision(&ctx);
        ctx.insert_local_qualified_identity(&late, &None).unwrap();
        let (first, late) = (first.identity.id(), late.identity.id());
        screen.refresh_on_arrival();
        screen.open_review_for_node_set();
        assert_eq!(casting_nodes(&screen), BTreeSet::from([first]));
        screen.confirm_open = false;

        screen.selected_votes.clear();
        let contest = Arc::clone(&screen.cards[0].contest);
        screen.stage_choice(&contest, ResourceVoteChoice::Lock);
        screen.open_review_for_node_set();
        assert_eq!(
            casting_nodes(&screen),
            BTreeSet::from([first, late]),
            "decisions staged after the node was loaded include it"
        );
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    /// Nodes read again after a failed read were loaded before the decisions
    /// were staged, so the confirm step leaves none of them out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nodes_read_again_after_a_failed_read_stay_in_the_staged_decisions() {
        let (ctx, _dir, _events) = wired_ctx().await;
        let store = Arc::new(crate::wallet_backend::kv_test_support::FailingKv::default());
        ctx.set_det_kv_override_for_test(crate::wallet_backend::DetKv::from_store(store.clone()));
        let (mut screen, first, _late) = panel_with_a_staged_decision(&ctx);

        store.fail_all_reads(true);
        screen.refresh_on_arrival();
        assert!(screen.voting_identity_load_error.is_some());
        store.fail_all_reads(false);
        screen.refresh_on_arrival();
        assert!(screen.voting_identity_load_error.is_none());

        screen.open_review_for_node_set();
        assert_eq!(
            casting_nodes(&screen),
            BTreeSet::from([first.identity.id()])
        );
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    #[test]
    fn voting_ui_retry_reviews_only_the_failed_node_and_contest() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        let operation = AppContext::new_dpns_vote_operation(vec![
            screen
                .build_review_plan()
                .unwrap()
                .aggregate
                .targets
                .remove(0),
        ]);
        screen.voting_identities.push(masternode_identity(
            2,
            "node-two",
            true,
            screen.app_context.network(),
        ));
        screen.selected_votes.push(SelectedVote {
            contested_name: "unrelated".into(),
            vote_choice: ResourceVoteChoice::Lock,
            end_time: None,
        });
        let staged = screen.selected_votes.clone();
        screen.review_failed_target(&operation.targets[0]);
        let plan = screen.build_review_plan().unwrap();
        assert_eq!(plan.effective_count(), 1);
        assert_eq!(
            plan.aggregate.targets[0].key,
            operation.targets[0].target.key
        );
        assert_eq!(
            screen.selected_votes, staged,
            "reviewing a failed vote again must not discard the staged decisions"
        );

        assert!(matches!(
            screen.submit_confirmed_votes(),
            AppAction::BackendTask(_)
        ));
        let operation_id = screen.pending_vote_operation.unwrap();
        screen.display_task_result(BackendTaskSuccessResult::DpnsVoteOperationUpdated {
            network: screen.app_context.network(),
            operation_id,
        });
        assert!(screen.pending_vote_operation.is_none());
        assert_eq!(
            screen.selected_votes, staged,
            "the retried vote's result must leave the staged decisions in the tray"
        );
        assert_eq!(screen.retry, None);
    }

    /// A retried vote that needs another review reopens the confirm step on
    /// that same target, not on the unrelated staged decisions.
    #[test]
    fn a_retry_needing_another_review_reopens_on_the_retried_target() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        let operation = AppContext::new_dpns_vote_operation(vec![
            screen
                .build_review_plan()
                .unwrap()
                .aggregate
                .targets
                .remove(0),
        ]);
        screen.selected_votes = vec![SelectedVote {
            contested_name: "unrelated".into(),
            vote_choice: ResourceVoteChoice::Lock,
            end_time: None,
        }];
        screen.review_failed_target(&operation.targets[0]);
        let retried = screen.retry.clone();
        assert!(retried.is_some());
        assert!(matches!(
            screen.submit_confirmed_votes(),
            AppAction::BackendTask(_)
        ));
        screen.confirm_open = false;
        let error = TaskError::DpnsVoteReviewRequired;
        screen.display_backend_task_error(
            &BackendTaskContext::DpnsVoteOperation {
                network: screen.app_context.network(),
                operation_id: screen.pending_vote_operation.unwrap(),
            },
            &error,
        );
        screen.display_task_error(&error);

        assert!(screen.confirm_open);
        assert_eq!(screen.retry, retried);
        assert_eq!(screen.selected_votes.len(), 1);
        assert_eq!(screen.selected_votes[0].contested_name, "unrelated");
    }

    /// `Review again` must carry the contest's deadline, or "when voting is
    /// about to end" has nothing to count back from.
    #[test]
    fn review_again_schedules_against_the_contest_deadline() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        let now = Utc::now();
        let deadline = now.timestamp_millis() as u64 + 60 * 60_000;
        screen
            .app_context
            .seed_dpns_contest_for_test("alpha", Some(deadline), false);
        screen.refresh();
        let operation = AppContext::new_dpns_vote_operation(vec![
            screen
                .build_review_plan_at(now)
                .unwrap()
                .aggregate
                .targets
                .remove(0),
        ]);

        screen.review_failed_target(&operation.targets[0]);
        screen.confirm_timing = ConfirmTiming::BeforeEnd;
        screen.relative_preset = std::time::Duration::from_secs(10 * 60);
        let plan = screen.build_review_plan_at(now).unwrap();

        assert_eq!(plan.decisions[0].0.end_time, Some(deadline));
        assert_eq!(
            plan.aggregate.targets[0].timing,
            VoteTiming::Scheduled(deadline - 10 * 60_000)
        );
    }

    #[test]
    fn voting_ui_review_warns_before_using_a_limited_change() {
        use egui_kittest::kittest::Queryable;
        let (mut screen, _temp_dir) = voting_ui_review_fixture();
        let mut harness = egui_kittest::Harness::builder().build_ui(move |ui| {
            screen.show_confirm_step(ui);
        });
        harness.run();
        assert!(
            harness
                .query_by_label(
                    "1 of these changes an earlier vote. Each node can change its vote 4 times per name."
                )
                .is_some()
        );
    }

    #[test]
    fn voting_ui_no_op_review_does_not_warn_that_a_change_will_be_used() {
        use egui_kittest::kittest::Queryable;
        let (mut screen, _dir) = voting_ui_review_fixture();
        screen.selected_votes[0].vote_choice = ResourceVoteChoice::Lock;
        assert_eq!(screen.build_review_plan().unwrap().effective_count(), 0);
        let mut harness = egui_kittest::Harness::builder().build_ui(move |ui| {
            screen.show_confirm_step(ui);
        });
        harness.run();
        assert!(
            harness
                .query_by_label(
                    "1 of these changes an earlier vote. Each node can change its vote 4 times per name."
                )
                .is_none()
        );
    }

    /// VOTE-TC-101: the drawer names each node and its typed status, and
    /// offers only the valid action.
    #[test]
    fn progress_drawer_identifies_each_node_and_status() {
        use egui_kittest::kittest::Queryable;
        let (screen, _temp_dir) = voting_ui_review_fixture();
        let plan = screen.build_review_plan().unwrap();
        let mut first = plan.aggregate.targets[0].clone();
        first.voter_alias = Some("node-one".to_owned());
        let mut second = first.clone();
        second.key.voter_id = Identifier::from([2; 32]);
        second.voter_alias = None;
        let mut third = first.clone();
        third.key.voter_id = Identifier::from([3; 32]);
        third.voter_alias = Some("node-three".to_owned());
        let mut operation = AppContext::new_dpns_vote_operation(vec![first, second, third]);
        operation.targets[0].status = DpnsVoteTargetStatus::Confirmed;
        operation.targets[1].status = DpnsVoteTargetStatus::Rejected;
        operation.targets[2].status = DpnsVoteTargetStatus::Unconfirmed;
        let context = screen.app_context.clone();
        context
            .insert_dpns_vote_operation(&mut operation, None)
            .unwrap();
        context.recompute_dpns_vote_attention();
        let mut state = progress_drawer::DrawerState::new(0);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1000.0, 800.0))
            .build_ui(move |ui| {
                progress_drawer::expand(ui.ctx());
                progress_drawer::show(ui.ctx(), &context, &mut state);
            });
        harness.run();
        for label in [
            "Casting 3 votes · 2 done · 0 sending · 1 being checked",
            "node-one · alpha.dash · Abstain",
            "Confirmed",
            "02020…202 · alpha.dash · Abstain",
            "Rejected",
            "Review again",
            "Still being checked. Do not submit it again.",
            "Check again",
        ] {
            assert!(harness.query_by_label(label).is_some(), "missing {label}");
        }
    }

    #[test]
    fn voting_ui_network_switch_discards_staged_choices() {
        let (mut screen, _temp_dir) = voting_ui_review_fixture();
        screen.confirm_open = true;
        screen.pending_scheduled_actions.insert(
            pending_scheduled_key(&screen.app_context),
            BackendTaskContext::Unknown,
        );
        let new_dir = tempfile::tempdir().unwrap();
        let new_context = crate::context::test_support::test_app_context_for_network(
            new_dir.path(),
            Network::Regtest,
        );
        assert_ne!(screen.app_context.network(), new_context.network());
        // What `MasternodesScreen::reset_for_network_change` does for its panel.
        screen.app_context = new_context;
        screen.reset_for_network_switch();
        screen.refresh_on_arrival();
        assert!(screen.selected_votes.is_empty());
        assert!(!screen.confirm_open);
        assert!(screen.pending_scheduled_actions.is_empty());
    }

    #[test]
    fn voting_ui_sweep_completion_refreshes_the_scheduled_row() {
        let (mut screen, _temp_dir) = voting_ui_review_fixture();
        screen.view = VotesView::Scheduled;
        let mut target = screen
            .build_review_plan()
            .unwrap()
            .aggregate
            .targets
            .remove(0);
        target.timing = VoteTiming::Scheduled(42);
        let mut operation = AppContext::new_dpns_vote_operation(vec![target]);
        operation.targets[0].status = DpnsVoteTargetStatus::Queued;
        screen
            .app_context
            .insert_dpns_vote_operation(&mut operation, None)
            .unwrap();
        screen.refresh();
        assert_eq!(
            screen.scheduled_votes.lock_recover()[0].status,
            DpnsVoteTargetStatus::Queued
        );
        operation.targets[0].status = DpnsVoteTargetStatus::Confirmed;
        screen
            .app_context
            .update_dpns_vote_operation(&operation)
            .unwrap();
        screen.display_task_result(BackendTaskSuccessResult::ScheduledVoteSweepCompleted {
            network: screen.app_context.network(),
            preserve_eligibility_since_ms: None,
        });
        assert_eq!(
            screen.scheduled_votes.lock_recover()[0].status,
            DpnsVoteTargetStatus::Confirmed
        );
    }

    /// Stage `Lock` on the review fixture's `alpha` contest and give the
    /// contest a card, so the tray has nodes to count. Returns the voter and
    /// the poll.
    fn stage_lock_on_alpha_card(screen: &mut DPNSScreen) -> (Identifier, Identifier) {
        let voter = screen.voting_identities[0].identity.id();
        let poll = screen.app_context.dpns_vote_poll_id("alpha").unwrap();
        screen.selected_votes[0].vote_choice = ResourceVoteChoice::Lock;
        screen.active_contests = ActiveDpnsContestSnapshot::new(
            &screen.app_context,
            vec![ContestedName {
                normalized_contested_name: "alpha".into(),
                contestants: None,
                locked_votes: Some(1),
                abstain_votes: Some(0),
                awarded_to: None,
                end_time: None,
                state: ContestState::Ongoing,
                last_updated: None,
                my_votes: BTreeMap::new(),
            }],
        );
        screen.rebuild_cards();
        (voter, poll)
    }

    /// Replace the node's proof of `Lock` with one four minutes old: still
    /// shown on the card, too old to decide that nothing needs sending.
    fn age_lock_proof(screen: &mut DPNSScreen, voter: Identifier, poll: Identifier) {
        let four_minutes_ago = now_ms() - 4 * 60_000;
        screen
            .app_context
            .seed_proved_dpns_votes_at_for_test(
                voter,
                BTreeMap::from([(poll.to_buffer(), ResourceVoteChoice::Lock)]),
                four_minutes_ago,
            )
            .unwrap();
        screen.vote_state =
            DpnsVoteStateSnapshot::load(&screen.app_context, &[voter], &[poll]).unwrap();
        assert_eq!(
            screen.vote_state.state(voter, poll),
            DpnsCurrentVoteState::Available(Some(ResourceVoteChoice::Lock)),
            "the proof is still fresh enough to display"
        );
        screen.rebuild_cards();
    }

    /// The cards may show proof far older than a submission may rest on. A
    /// node shown on the requested choice by such proof must still be sent to
    /// the backend's fresh check instead of being skipped as already voted —
    /// and the operator must read it as a vote to check again, not as a first
    /// vote or a transaction.
    #[test]
    fn a_vote_matching_only_stale_proof_is_sent_for_a_fresh_check() {
        use egui_kittest::kittest::Queryable;
        let (mut screen, _dir) = voting_ui_review_fixture();
        let (voter, poll) = stage_lock_on_alpha_card(&mut screen);
        assert_eq!(
            screen.build_review_plan().unwrap().effective_count(),
            0,
            "control: fresh proof of the same choice is an exact no-op"
        );
        assert_eq!(
            screen.tray_counts(),
            TrayCounts::default(),
            "control: the tray offers nothing for a vote proved in place just now"
        );

        age_lock_proof(&mut screen, voter, poll);

        let plan = screen.build_review_plan().unwrap();
        assert_eq!(plan.effective_count(), 1);
        assert!(plan.aggregate.skipped.is_empty());
        assert_eq!(plan.aggregate.targets[0].current_choice, None);

        assert_eq!(
            plan.transaction_count(),
            0,
            "a vote that is only checked again is not a promised transaction"
        );
        assert_eq!(plan.recheck_count(), 1);
        assert_eq!(
            screen.review_choice_line(&plan, &plan.aggregate.targets[0]),
            "Current choice: Lock name, as requested. It will be checked again before a vote is sent.",
            "the row must show the choice the card shows, not a node that never voted"
        );
        assert_eq!(
            screen.tray_counts(),
            TrayCounts {
                transactions: 0,
                rechecks: 1,
            },
            "the tray keeps the vote submittable without counting a transaction"
        );

        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1000.0, 800.0))
            .build_ui(move |ui| {
                screen.show_confirm_step(ui);
            });
        harness.run();
        for label in [
            "1 vote is already shown as cast. Dash Evo Tool checks it again first and sends nothing if the node still holds this choice.",
            "Check 1 vote",
        ] {
            assert!(
                harness.query_by_label(label).is_some(),
                "Missing confirm detail: {label}"
            );
        }
        assert!(
            harness.query_by_label_contains("transaction").is_none(),
            "a batch that sends nothing must not show a transaction sentence"
        );
        for label in ["Cast 1 vote", "Cast 0 votes"] {
            assert!(
                harness.query_by_label(label).is_none(),
                "the confirm step must not promise a transaction: {label}"
            );
        }
    }

    /// A node with no changes left is not offered by the tray. The confirm
    /// step, which Enter opens regardless of the tray, must agree: stale proof
    /// of the staged choice does not turn that node into a vote to check.
    #[test]
    fn a_node_with_no_changes_left_is_neither_a_vote_nor_a_check() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        let (voter, poll) = stage_lock_on_alpha_card(&mut screen);
        age_lock_proof(&mut screen, voter, poll);
        assert_eq!(
            screen.tray_counts(),
            TrayCounts {
                transactions: 0,
                rechecks: 1,
            },
            "control: with changes left the node is offered as a check"
        );

        let node = &mut screen.cards[0].nodes[0];
        node.changes = ChangesLeft::Known(0);
        node.status = NodeContestStatus::classify(
            DpnsCurrentVoteState::Available(Some(ResourceVoteChoice::Lock)),
            None,
            node.changes,
        );
        assert_eq!(
            node.status,
            NodeContestStatus::NoChangesLeft(ResourceVoteChoice::Lock)
        );

        assert_eq!(screen.tray_counts(), TrayCounts::default());
        let plan = screen.build_review_plan().unwrap();
        assert_eq!(plan.effective_count(), 0);
        assert_eq!(plan.recheck_count(), 0);
        assert_eq!(
            plan.aggregate.skipped_by_reason(),
            BTreeMap::from([(SkipReason::NoChangesLeft, 1)])
        );
    }

    /// A node set to "when voting is about to end" must use the lead time the
    /// confirm step shows, and be labelled with it, after the lead time changes.
    #[test]
    fn a_node_set_to_before_the_end_follows_a_changed_lead_time() {
        let (mut screen, _dir) = voting_ui_review_fixture();
        let voter = screen.voting_identities[0].identity.id();
        let now = Utc::now();
        let end = now.timestamp_millis() as u64 + 24 * 3_600_000;
        screen.selected_votes[0].end_time = Some(end);
        screen.confirm_timing = ConfirmTiming::Now;
        screen.node_overrides.insert(
            voter,
            NodeTiming::Override(BatchTiming::BeforeEnd(screen.relative_preset)),
        );

        let lead = std::time::Duration::from_secs(90 * 60);
        assert_ne!(screen.relative_preset, lead);
        screen.set_relative_preset(lead);

        assert_eq!(
            screen.node_overrides.get(&voter),
            Some(&NodeTiming::Override(BatchTiming::BeforeEnd(lead)))
        );
        let plan = screen.build_review_plan_at(now).unwrap();
        assert_eq!(
            plan.aggregate.targets[0].timing,
            VoteTiming::Scheduled(end - 90 * 60_000)
        );
        let operation = AppContext::new_dpns_vote_operation(plan.aggregate.targets);
        let labels = screen
            .relative_schedule_labels_for(&operation)
            .expect("the node placed before the end is labelled relative to the end");
        assert_eq!(labels.preset, lead);
        assert_eq!(
            labels.targets,
            BTreeSet::from([operation.targets[0].target.key.clone()])
        );

        screen
            .node_overrides
            .insert(voter, NodeTiming::Override(BatchTiming::Now));
        screen.confirm_timing = ConfirmTiming::BeforeEnd;
        assert_eq!(
            screen.relative_schedule_labels_for(&operation),
            None,
            "a node told to vote now is not labelled relative to the end"
        );
    }

    /// The confirm step must expand every node × contest pair, suppress the
    /// targets that already hold the requested choice, and count what it dropped.
    #[tokio::test]
    async fn review_plan_expands_every_node_and_contest_and_suppresses_no_ops() {
        let (ctx, _temp_dir) = kv_ctx();
        let alpha = ctx.dpns_vote_poll_id("alpha").expect("alpha poll id");
        let beta = ctx.dpns_vote_poll_id("beta").expect("beta poll id");
        let first = masternode_identity(1, "node-one", true, ctx.network());
        let second = masternode_identity(2, "node-two", true, ctx.network());
        ctx.seed_proved_dpns_votes_for_test(
            first.identity.id(),
            std::collections::BTreeMap::from([(alpha.to_buffer(), ResourceVoteChoice::Lock)]),
        )
        .await
        .expect("seed first node's complete proved votes");
        ctx.seed_proved_dpns_votes_for_test(
            second.identity.id(),
            std::collections::BTreeMap::from([(beta.to_buffer(), ResourceVoteChoice::Abstain)]),
        )
        .await
        .expect("seed second node's complete proved votes");

        let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
        screen.voting_identities = vec![first.clone(), second.clone()];
        screen.rebuild_cards();
        screen.relative_preset = std::time::Duration::from_secs(10 * 60);
        screen.node_overrides.insert(
            second.identity.id(),
            NodeTiming::Override(BatchTiming::BeforeEnd(screen.relative_preset)),
        );
        let end = now_ms() + 24 * 3_600_000;
        screen.selected_votes = vec![
            SelectedVote {
                contested_name: "alpha".to_owned(),
                vote_choice: ResourceVoteChoice::Lock,
                end_time: Some(end),
            },
            SelectedVote {
                contested_name: "beta".to_owned(),
                vote_choice: ResourceVoteChoice::Abstain,
                end_time: Some(end),
            },
        ];
        screen.vote_state = DpnsVoteStateSnapshot::load(
            &ctx,
            &[first.identity.id(), second.identity.id()],
            &[alpha, beta],
        )
        .expect("load proved vote state");

        let plan = screen.build_review_plan().expect("review plan");

        assert_eq!(plan.effective_count(), 2);
        assert_eq!(
            plan.aggregate.skipped_by_reason(),
            BTreeMap::from([(SkipReason::AlreadyVoted, 2)]),
            "two nodes across two contests, two already as requested"
        );
        assert_eq!(plan.node_count(), 2);
        assert!(plan.has_scheduled());
        let retained = plan
            .targets()
            .iter()
            .map(|target| {
                (
                    target.voter_alias.clone(),
                    target.contested_name.clone(),
                    target.timing,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            retained,
            vec![
                (
                    Some("node-two".to_owned()),
                    "alpha".to_owned(),
                    VoteTiming::Scheduled(end - 10 * 60_000)
                ),
                (
                    Some("node-one".to_owned()),
                    "beta".to_owned(),
                    VoteTiming::Now
                ),
            ]
        );
        assert_eq!(plan.decisions.len(), 2);
        assert!(plan.decisions.iter().all(|(_, nodes)| *nodes == 1));
    }

    /// A review whose every target is a no-op must submit nothing.
    #[test]
    fn review_plan_reports_an_all_no_op_selection_as_nothing_to_submit() {
        let (ctx, _temp_dir) = kv_ctx();
        let alpha = ctx.dpns_vote_poll_id("alpha").expect("alpha poll id");
        let node = masternode_identity(3, "node-three", true, ctx.network());
        ctx.cache_confirmed_dpns_vote(node.identity.id(), alpha, ResourceVoteChoice::Lock)
            .expect("seed proved vote");

        let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
        screen.voting_identities = vec![node.clone()];
        screen.rebuild_cards();
        screen.selected_votes = vec![SelectedVote {
            contested_name: "alpha".to_owned(),
            vote_choice: ResourceVoteChoice::Lock,
            end_time: None,
        }];
        screen.vote_state = DpnsVoteStateSnapshot::load(&ctx, &[node.identity.id()], &[alpha])
            .expect("load proved vote state");

        let plan = screen.build_review_plan().expect("review plan");

        assert_eq!(plan.effective_count(), 0);
        assert_eq!(
            plan.aggregate.skipped_by_reason(),
            BTreeMap::from([(SkipReason::AlreadyVoted, 1)])
        );
        assert_eq!(plan.node_count(), 0);
    }

    /// A node that already voted differently keeps its proved choice on the
    /// review line, so the operator sees what the vote replaces.
    #[test]
    fn review_plan_carries_the_proved_choice_a_target_replaces() {
        let (ctx, _temp_dir) = kv_ctx();
        let alpha = ctx.dpns_vote_poll_id("alpha").expect("alpha poll id");
        let node = masternode_identity(4, "node-four", true, ctx.network());
        ctx.cache_confirmed_dpns_vote(node.identity.id(), alpha, ResourceVoteChoice::Lock)
            .expect("seed proved vote");

        let mut screen = DPNSScreen::new(&ctx, VotesView::ToDecide);
        screen.voting_identities = vec![node.clone()];
        screen.rebuild_cards();
        screen.selected_votes = vec![SelectedVote {
            contested_name: "alpha".to_owned(),
            vote_choice: ResourceVoteChoice::Abstain,
            end_time: None,
        }];
        screen.vote_state = DpnsVoteStateSnapshot::load(&ctx, &[node.identity.id()], &[alpha])
            .expect("load proved vote state");

        let plan = screen.build_review_plan().expect("review plan");

        assert_eq!(plan.effective_count(), 1);
        assert_eq!(
            plan.targets().first().map(|target| target.current_choice),
            Some(Some(ResourceVoteChoice::Lock))
        );
        assert_eq!(
            review_current_choice_label(Some(ResourceVoteChoice::Lock), None),
            "Lock name"
        );
    }

    /// The composer words its own refusals; the confirm step and the
    /// submission banner show them unchanged.
    #[test]
    fn composer_refusals_reach_the_operator_word_for_word() {
        let ended = ComposeError::VotingEnded {
            contested_name: "alpha".to_owned(),
        };
        let outlasts = ComposeError::ScheduleOutlastsContest {
            contested_name: "alpha".to_owned(),
        };
        assert_eq!(
            VoteSubmissionError::from(ReviewPlanError::from(ended)).to_string(),
            "Voting has ended for alpha.dash. Clear it from your decisions."
        );
        assert_eq!(
            VoteSubmissionError::from(ReviewPlanError::from(outlasts)).to_string(),
            "Choose a future time before the contest ends for alpha.dash."
        );
    }

    #[test]
    fn review_labels_previous_choices() {
        assert_eq!(
            review_current_choice_label(Some(ResourceVoteChoice::Abstain), None),
            "Abstain"
        );
        assert_eq!(review_current_choice_label(None, None), "Not voted yet");
    }

    /// Removing a scheduled vote must clear its row. The journal cancellation is
    /// durable, so the row cannot come back with a Remove button that does nothing.
    #[test]
    fn removing_a_scheduled_vote_drops_its_row_from_the_table() {
        let (ctx, _temp_dir) = kv_ctx();
        let voter_id = Identifier::from([23; 32]);
        let key = DpnsVoteTargetKey {
            network: ctx.network(),
            voter_id,
            vote_poll_id: Identifier::from([24; 32]),
        };
        let mut operation = AppContext::new_dpns_vote_operation(vec![DpnsVoteTarget {
            key: key.clone(),
            voter_alias: None,
            contested_name: "remove-me".to_owned(),
            requested_choice: ResourceVoteChoice::Lock,
            current_choice: None,
            timing: VoteTiming::Scheduled(42),
        }]);
        ctx.insert_dpns_vote_operation(&mut operation, None)
            .expect("insert scheduled operation");
        let mut screen = DPNSScreen::new(&ctx, VotesView::Scheduled);
        assert_eq!(screen.scheduled_votes.lock_recover().len(), 1);

        ctx.cancel_scheduled_dpns_vote_target(operation.id, &key)
            .expect("remove the scheduled vote");
        screen.display_task_result(BackendTaskSuccessResult::DpnsVoteOperationUpdated {
            network: ctx.network(),
            operation_id: operation.id,
        });

        assert!(
            screen.scheduled_votes.lock_recover().is_empty(),
            "a removed schedule must not return to the table"
        );
    }

    /// VOTE-TC-067: a "before the end" schedule shows its preset next to the
    /// absolute local time; without a stored label only the absolute time shows.
    #[test]
    fn relative_schedule_shows_its_preset_and_absolute_time() {
        use egui_kittest::kittest::Queryable;
        let (ctx, _temp_dir) = kv_ctx();
        let voter_id = Identifier::from([25; 32]);
        let key = DpnsVoteTargetKey {
            network: ctx.network(),
            voter_id,
            vote_poll_id: Identifier::from([26; 32]),
        };
        let at = 1_900_000_000_000;
        let mut operation = AppContext::new_dpns_vote_operation(vec![DpnsVoteTarget {
            key: key.clone(),
            voter_alias: None,
            contested_name: "later".to_owned(),
            requested_choice: ResourceVoteChoice::Lock,
            current_choice: None,
            timing: VoteTiming::Scheduled(at),
        }]);
        operation.targets[0].relative_schedule_preset_ms = Some(6 * 3600 * 1000);
        ctx.insert_dpns_vote_operation(&mut operation, None)
            .expect("insert scheduled operation");
        let mut screen = DPNSScreen::new(&ctx, VotesView::Scheduled);
        let expected = relative_schedule_label(
            std::time::Duration::from_secs(6 * 3600),
            &datetime::local_date_time_from_unix_millis(at),
        );
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1400.0, 800.0))
            .build_ui(move |ui| {
                screen.ui(ui);
            });
        harness.run();
        assert!(
            harness.query_by_label(&expected).is_some(),
            "missing {expected}"
        );
    }

    #[test]
    fn clear_all_result_rebuilds_scheduled_rows_immediately() {
        let (ctx, _temp_dir) = kv_ctx();
        let voter_id = Identifier::from([21; 32]);
        let mut operation = AppContext::new_dpns_vote_operation(vec![DpnsVoteTarget {
            key: DpnsVoteTargetKey {
                network: ctx.network(),
                voter_id,
                vote_poll_id: Identifier::from([22; 32]),
            },
            voter_alias: None,
            contested_name: "clear-me".to_owned(),
            requested_choice: ResourceVoteChoice::Lock,
            current_choice: None,
            timing: VoteTiming::Scheduled(42),
        }]);
        ctx.insert_dpns_vote_operation(&mut operation, None)
            .expect("insert scheduled operation");
        let mut screen = DPNSScreen::new(&ctx, VotesView::Scheduled);
        assert_eq!(screen.scheduled_votes.lock_recover().len(), 1);

        let outcomes = ctx
            .clear_all_scheduled_dpns_votes()
            .expect("clear scheduled votes");
        screen.display_task_result(BackendTaskSuccessResult::ScheduledVotesCleared(outcomes));

        assert!(screen.scheduled_votes.lock_recover().is_empty());
    }
}
