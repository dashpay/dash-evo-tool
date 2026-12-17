//! Masternodes ▸ Emergency switches: every switch Platform has, where each one
//! stands at the latest block, and the vote of a loaded evonode.
//!
//! The list is the SDK's: a newer SDK brings its new switches here with no
//! change. What each state means and what a vote would change come from the
//! model ([`crate::model::emergency_switch`]), which asks DPP. Before a vote is
//! sent, a confirmation says in plain words what it does to the network and at
//! which share of the evonodes it takes effect.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::platform::Identifier;
use eframe::egui::{self, Color32, RichText, Ui};

use crate::app::AppAction;
use crate::backend_task::emergency_switches::EmergencySwitchTask;
use crate::backend_task::error::TaskError;
use crate::backend_task::{BackendTask, BackendTaskContext, BackendTaskSuccessResult};
use crate::context::AppContext;
use crate::model::datetime::local_date_time_from_unix_millis;
use crate::model::emergency_switch::{
    EmergencySwitch, EmergencySwitchEffect, EmergencySwitchFlip, EmergencySwitchSnapshot,
    EmergencySwitchSnapshotEntry, EmergencySwitchesRead, FlipConsequence, Incidents, StepOutcome,
    SwitchStep, VoteOffer, counted_evonodes, effect_badge, effect_sentence,
    entries_incidents_first, flip_change_limit, flip_consequence, flip_consequence_sentence,
    own_vote_sentence, share_label, snapshot_platform_version, switch_copy, switch_steps,
    tally_sentence, technical_name, vote_offer, withdraw_consequence_sentence,
};
use crate::model::identity_name::shorten_id;
use crate::model::qualified_identity::IdentityType;
use crate::ui::MessageType;
use crate::ui::components::MessageBanner;
use crate::ui::components::component_trait::Component;
use crate::ui::components::confirmation_dialog::{
    ConfirmationDialog, ConfirmationStatus, ConfirmationSummary,
};
use crate::ui::components::inline_notice::InlineNotice;
use crate::ui::components::pill::accent_pill;
use crate::ui::state::pending_request::PendingRequest;
use crate::ui::theme::{ComponentStyles, DashColors, ResponseExt, Spacing};

/// How long a read stays fresh while the segment is in view.
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// The text the operator types to confirm a vote that turns a feature off, or
/// that this tool cannot rule out turns it off.
const TURN_OFF_CONFIRMATION_TEXT: &str = "OFF";
const TURNS_OFF_PROMPT: &str = "Your vote turns this feature off for good. Type OFF to confirm.";
const MAY_TURN_OFF_PROMPT: &str = "This tool cannot rule out that your vote turns this feature off for good. Type OFF to confirm.";

/// What the operator asked of the Nodes segment from the vote section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeRequest {
    /// Open the load form for an evonode.
    LoadEvonode,
    /// Open this loaded evonode, whose voting key is missing, so its key can
    /// be added.
    AddVotingKey(Identifier),
}

/// How a node is named where it votes: its alias with its shortened
/// ProTxHash, since two nodes may share an alias, or the shortened ProTxHash
/// alone.
fn voter_label(id: Identifier, alias: Option<&str>) -> String {
    let short = shorten_id(&id.to_string(Encoding::Hex));
    match alias.map(str::trim).filter(|alias| !alias.is_empty()) {
        Some(alias) => format!("{alias} ({short})"),
        None => short,
    }
}

/// A loaded masternode or evonode, as the vote section lists it.
#[derive(Debug, Clone, PartialEq)]
struct LoadedNode {
    id: Identifier,
    label: String,
    identity_type: IdentityType,
    /// Holds an enabled voting key whose private half is on this device.
    can_vote: bool,
}

/// One vote: which evonode votes on which switch, and which way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VoteSubject {
    switch: EmergencySwitch,
    evonode_id: Identifier,
    flip: bool,
}

/// What a vote's confirmation says, before it becomes a dialog.
#[derive(Debug, Clone)]
struct VoteConfirmation {
    title: &'static str,
    message: String,
    /// What the vote changes, as the summary's "After your vote" row says it.
    consequence: String,
    summary: ConfirmationSummary,
    confirm: &'static str,
    /// A flip is shown as a destructive action.
    danger: bool,
    /// The text the operator must type first, for a vote that turns a feature
    /// off for good.
    typed: Option<(&'static str, &'static str)>,
}

impl VoteConfirmation {
    /// What the operator reviewed: the vote's consequence and whether it must
    /// be typed out. A confirmation whose review changed is shown again.
    fn reviewed(&self) -> (String, Option<(&'static str, &'static str)>) {
        (self.consequence.clone(), self.typed)
    }

    fn into_dialog(self) -> ConfirmationDialog {
        let dialog = ConfirmationDialog::new(self.title, self.message)
            .with_summary(self.summary)
            .confirm_text(Some(self.confirm))
            .danger_mode(self.danger)
            .blocks_input(true);
        match self.typed {
            Some((expected, prompt)) => dialog.require_confirmation_text(expected, prompt),
            None => dialog,
        }
    }
}

/// A vote waiting for the operator's answer in its confirmation.
struct PendingConfirmation {
    subject: VoteSubject,
    dialog: ConfirmationDialog,
    /// What the dialog shows, compared with the latest read on confirm.
    reviewed: (String, Option<(&'static str, &'static str)>),
}

/// The Emergency switches segment of the Masternodes page.
pub struct EmergencySwitchesView {
    app_context: Arc<AppContext>,
    /// The last read that answered.
    read: Option<EmergencySwitchesRead>,
    /// The last read failed; the answer before it, if any, is still shown.
    read_failed: bool,
    /// When the last read was sent, device time.
    last_read_sent_ms: Option<u64>,
    /// When the last read answered, device time.
    last_answer_ms: Option<u64>,
    read_request: PendingRequest,
    /// The switch open in detail.
    open: Option<EmergencySwitch>,
    /// The loaded masternodes and evonodes, refreshed from the store.
    nodes: Vec<LoadedNode>,
    /// The evonode that votes.
    voter: Option<Identifier>,
    /// Each evonode's own vote per switch, as last read, with the read of the
    /// switches it belongs to: an older one is read again, and shown meanwhile.
    own_votes: BTreeMap<(EmergencySwitch, Identifier), (u64, Option<EmergencySwitchFlip>)>,
    /// Counts the reads of the switches sent, so an own vote read before the
    /// latest one is read again.
    read_generation: u64,
    /// Own-vote reads that failed, with the read of the switches they belonged
    /// to. A failure stands until a read of that vote succeeds: a later read of
    /// the switches retries it, but the vote read before the failure is not
    /// offered meanwhile.
    own_vote_failed: BTreeMap<(EmergencySwitch, Identifier), u64>,
    own_vote_request: PendingRequest<(EmergencySwitch, Identifier, u64)>,
    confirmation: Option<PendingConfirmation>,
    /// A confirmed vote was not sent because the switch or the evonode's vote
    /// no longer allowed it.
    confirmation_expired: Option<VoteSubject>,
    /// Own-vote reads a refresh or a vote replaced before they answered. Their
    /// answers are dropped, and their failures raise no banner.
    superseded_own_vote_reads: Vec<BackendTaskContext>,
    vote_request: PendingRequest<VoteSubject>,
    /// A read is due on the next frame that sends nothing else.
    read_due: bool,
    /// What the operator asked of the Nodes segment.
    node_request: Option<NodeRequest>,
    /// The loaded nodes have been read, or their read failed for good. They
    /// are read when the segment is first drawn, not when it is built, as the
    /// store may not be ready yet when the app starts.
    nodes_loaded: bool,
    /// The last read of the loaded nodes failed; the nodes read before it are
    /// kept, and no vote is offered until a read succeeds.
    nodes_read_failed: bool,
}

impl EmergencySwitchesView {
    /// The segment for `app_context`'s network, with nothing read yet.
    pub fn new(app_context: &Arc<AppContext>) -> Self {
        Self {
            app_context: app_context.clone(),
            read: None,
            read_failed: false,
            last_read_sent_ms: None,
            last_answer_ms: None,
            read_request: PendingRequest::default(),
            open: None,
            nodes: Vec::new(),
            voter: None,
            own_votes: BTreeMap::new(),
            read_generation: 0,
            own_vote_failed: Default::default(),
            own_vote_request: PendingRequest::default(),
            confirmation: None,
            confirmation_expired: None,
            superseded_own_vote_reads: Vec::new(),
            vote_request: PendingRequest::default(),
            read_due: false,
            node_request: None,
            nodes_loaded: false,
            nodes_read_failed: false,
        }
    }

    /// Start over on the network `app_context` now names: nothing read on the
    /// previous network may be shown or voted on.
    pub fn reset_for_network_change(&mut self, app_context: &Arc<AppContext>) {
        *self = Self::new(app_context);
    }

    /// The segment came into view: read the switches unless a fresh read is in.
    pub fn arrive(&mut self) {
        self.reload_nodes();
        let fresh = self.last_read_sent_ms.is_some_and(|sent| {
            crate::utils::time::now_ms().saturating_sub(sent) < REFRESH_INTERVAL.as_millis() as u64
        });
        // A read already out, such as one sent while the segment was hidden,
        // answers the arrival.
        if !self.read_request.is_pending() && (!fresh || self.read.is_none() || self.read_failed) {
            self.read_due = true;
        }
    }

    /// How many switches stop their feature, by the last read, while that read
    /// is fresh. `None` when nothing is read or the read is older than two
    /// refreshes: the switches are read only while their segment shows, so an
    /// old count is not offered as the current one.
    pub fn incident_count(&self, now_ms: u64) -> Option<usize> {
        let fresh = self.last_answer_ms.is_some_and(|answered| {
            now_ms.saturating_sub(answered) < 2 * REFRESH_INTERVAL.as_millis() as u64
        });
        match &self.read {
            Some(EmergencySwitchesRead::Active(snapshot)) if fresh => {
                Some(Incidents::of(snapshot).count())
            }
            _ => None,
        }
    }

    /// What the operator asked of the Nodes segment, once; asking again needs a
    /// new click.
    pub fn take_node_request(&mut self) -> Option<NodeRequest> {
        self.node_request.take()
    }

    /// Re-read the loaded nodes from the store. The chosen evonode stays chosen
    /// while it can still vote; otherwise the first one that can is chosen. A
    /// failed read keeps the nodes and the choice it had, and is reported.
    pub fn reload_nodes(&mut self) {
        let identities = match self.app_context.load_local_masternode_identities() {
            Ok(identities) => identities,
            // The store opens shortly after the app starts: read again later,
            // with nothing to report.
            Err(TaskError::WalletBackendNotYetWired) => return,
            Err(error) => {
                self.nodes_loaded = true;
                self.nodes_read_failed = true;
                MessageBanner::set_global(
                    self.app_context.egui_ctx(),
                    "Could not read the masternodes loaded on this device. Try again, and restart Dash Evo Tool if this keeps happening.",
                    MessageType::Error,
                )
                .with_details(error);
                return;
            }
        };
        self.nodes_loaded = true;
        self.nodes_read_failed = false;
        let mut nodes: Vec<LoadedNode> = identities
            .into_iter()
            .map(|identity| LoadedNode {
                id: identity.identity.id(),
                label: voter_label(identity.identity.id(), identity.alias.as_deref()),
                identity_type: identity.identity_type,
                can_vote: identity.can_cast_masternode_vote(),
            })
            .collect();
        nodes.sort_by_key(|node| node.label.to_lowercase());
        self.nodes = nodes;
        let still_votes = self
            .voter
            .is_some_and(|voter| self.voting_evonodes().any(|node| node.id == voter));
        if !still_votes {
            let first = self.voting_evonodes().next().map(|node| node.id);
            self.voter = first;
        }
    }

    /// The loaded evonodes that can vote.
    fn voting_evonodes(&self) -> impl Iterator<Item = &LoadedNode> {
        self.nodes
            .iter()
            .filter(|node| node.identity_type == IdentityType::Evonode && node.can_vote)
    }

    fn node_label(&self, id: Identifier) -> String {
        self.nodes
            .iter()
            .find(|node| node.id == id)
            .map(|node| node.label.clone())
            .unwrap_or_else(|| voter_label(id, None))
    }

    /// Take a result this view asked for. Others are left alone.
    pub fn absorb_result(
        &mut self,
        context: &BackendTaskContext,
        result: &BackendTaskSuccessResult,
    ) {
        match result {
            BackendTaskSuccessResult::EmergencySwitchesRead(read)
                if self.read_request.settle(context).is_some() =>
            {
                self.read = Some(read.clone());
                self.read_failed = false;
                self.last_answer_ms = Some(crate::utils::time::now_ms());
            }
            BackendTaskSuccessResult::EmergencySwitchOwnVote {
                switch,
                evonode_id,
                own,
            } => {
                self.forget_superseded(context);
                if let Some((_, _, generation)) = self.own_vote_request.settle(context) {
                    self.own_vote_failed.remove(&(*switch, *evonode_id));
                    self.own_votes
                        .insert((*switch, *evonode_id), (generation, *own));
                }
            }
            BackendTaskSuccessResult::EmergencySwitchVoted { .. } => {
                if let Some(subject) = self.vote_request.settle(context) {
                    // The vote is recorded; its count moves at the next block.
                    // Read both again so the screen does not keep the old vote.
                    self.own_votes.remove(&(subject.switch, subject.evonode_id));
                    self.read_due = true;
                }
            }
            _ => {}
        }
    }

    /// Take the failure of a task this view asked for. The error itself is
    /// shown by the app's banner.
    pub fn absorb_error(&mut self, context: &BackendTaskContext) {
        self.forget_superseded(context);
        if self.read_request.settle(context).is_some() {
            self.read_failed = true;
        }
        if let Some((switch, evonode_id, generation)) = self.own_vote_request.settle(context) {
            self.own_vote_failed
                .insert((switch, evonode_id), generation);
        }
        if let Some(subject) = self.vote_request.settle(context) {
            // Whatever the network did, the evonode's vote is read again.
            self.own_votes.remove(&(subject.switch, subject.evonode_id));
        }
    }

    /// Render the segment. `background_allowed` is false when the page already
    /// has an action this frame, such as navigation, which an automatic read
    /// must not replace.
    pub fn ui(&mut self, ui: &mut Ui, background_allowed: bool) -> AppAction {
        if !self.nodes_loaded {
            self.reload_nodes();
        }
        let mut action = AppAction::None;
        let network_accent =
            DashColors::network_accent(self.app_context.network, ui.visuals().dark_mode);

        let refresh_clicked = self.show_header(ui, network_accent);
        if refresh_clicked {
            self.read_due = true;
        }

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                match self.read.clone() {
                    None => self.show_unread(ui),
                    Some(EmergencySwitchesRead::NotActive { protocol_version }) => {
                        show_not_active(ui, protocol_version)
                    }
                    Some(EmergencySwitchesRead::Active(snapshot)) => match self.open {
                        Some(switch) => self.show_detail(ui, &snapshot, switch),
                        None => self.show_list(ui, &snapshot),
                    },
                }
            });

        if let Some(confirmed) = self.show_confirmation(ui) {
            self.confirmation_expired = None;
            // A read of the evonode's vote sent before this vote would answer
            // with the vote this one replaces.
            self.supersede_own_vote_read();
            action = self.vote_request.dispatch_on_with(
                BackendTask::EmergencySwitchTask(EmergencySwitchTask::Vote {
                    switch: confirmed.switch,
                    evonode_id: confirmed.evonode_id,
                    flip: confirmed.flip,
                }),
                self.app_context.network,
                confirmed,
            );
        }

        if action == AppAction::None && background_allowed {
            action = self.next_read();
        }
        ui.ctx().request_repaint_after(Duration::from_secs(5));
        action
    }

    /// A read of the switches is being sent: the evonode's own vote is read
    /// again with it. An own-vote read still out was sent before this one, so
    /// its answer or failure is dropped. A failure before it is retried, and
    /// stands until that retry succeeds.
    fn start_read_generation(&mut self) {
        self.read_generation += 1;
        self.supersede_own_vote_read();
    }

    /// Whether the switches were read recently enough to vote from: the last
    /// read answered less than two refreshes ago and no read failed since.
    fn switch_read_usable(&self, now_ms: u64) -> bool {
        !self.read_failed
            && self.last_answer_ms.is_some_and(|answered| {
                now_ms.saturating_sub(answered) < 2 * REFRESH_INTERVAL.as_millis() as u64
            })
    }

    /// Whether the switches can be voted from now: read recently, with no read
    /// out and none due. The one test for showing the vote buttons, opening a
    /// confirmation and sending a vote, so none of them works from a read that
    /// is about to be replaced.
    fn switches_settled(&self, now_ms: u64) -> bool {
        !self.read_request.is_pending()
            && !self.refresh_due(now_ms)
            && self.switch_read_usable(now_ms)
    }

    /// Whether a read of the switches is due and not yet sent: asked for, or a
    /// refresh interval past the last one sent.
    fn refresh_due(&self, now_ms: u64) -> bool {
        self.read_due
            || self.last_read_sent_ms.is_none_or(|sent| {
                now_ms.saturating_sub(sent) >= REFRESH_INTERVAL.as_millis() as u64
            })
    }

    /// Whether the "nothing was sent" notice belongs on `switch`: the vote that
    /// was not sent was this switch's, by the evonode now chosen.
    fn shows_expired_notice(&self, switch: EmergencySwitch) -> bool {
        self.confirmation_expired.is_some_and(|expired| {
            expired.switch == switch && Some(expired.evonode_id) == self.voter
        })
    }

    /// Stop waiting on the own-vote read still out, remembering it so its
    /// late failure stays quiet.
    fn supersede_own_vote_read(&mut self) {
        if let Some(context) = self.own_vote_request.context().cloned() {
            self.superseded_own_vote_reads.push(context);
        }
        self.own_vote_request.clear();
    }

    /// Whether `context` is an own-vote read a refresh or a vote replaced. Its
    /// failure is not the operator's to see: the read that replaced it
    /// reports.
    pub fn is_superseded(&self, context: &BackendTaskContext) -> bool {
        self.superseded_own_vote_reads.contains(context)
    }

    /// Forget a replaced read once it has answered or failed.
    fn forget_superseded(&mut self, context: &BackendTaskContext) {
        self.superseded_own_vote_reads
            .retain(|read| read != context);
    }

    /// The evonode's own vote on the switch, when a vote can be offered from
    /// it: read, not failed since, and the loaded nodes read. `None` while
    /// no vote can be offered.
    fn actionable_own_vote(
        &self,
        key: (EmergencySwitch, Identifier),
    ) -> Option<Option<EmergencySwitchFlip>> {
        self.usable_own_vote(key, true)
    }

    /// The evonode's own vote as last read, unless its read failed or the
    /// loaded nodes are not read. With `require_current`, only a vote read
    /// with the latest read of the switches: one read before it is being
    /// checked again.
    fn usable_own_vote(
        &self,
        key: (EmergencySwitch, Identifier),
        require_current: bool,
    ) -> Option<Option<EmergencySwitchFlip>> {
        if !self.nodes_loaded || self.nodes_read_failed || self.own_vote_failed.contains_key(&key) {
            return None;
        }
        if require_current && !self.own_vote_current(key) {
            return None;
        }
        self.own_votes.get(&key).map(|(_, own)| *own)
    }

    /// Whether the evonode's own vote was read with the latest read of the
    /// switches.
    fn own_vote_current(&self, key: (EmergencySwitch, Identifier)) -> bool {
        self.own_votes
            .get(&key)
            .is_some_and(|(generation, _)| *generation >= self.read_generation)
    }

    /// The read to send this frame, if one is due and none is out.
    fn next_read(&mut self) -> AppAction {
        let now = crate::utils::time::now_ms();
        let stale = self
            .last_read_sent_ms
            .is_none_or(|sent| now.saturating_sub(sent) >= REFRESH_INTERVAL.as_millis() as u64);
        if !self.read_request.is_pending() && (self.read_due || stale) {
            self.read_due = false;
            self.last_read_sent_ms = Some(now);
            self.start_read_generation();
            return self.read_request.dispatch_on_with(
                BackendTask::EmergencySwitchTask(EmergencySwitchTask::ReadSwitches),
                self.app_context.network,
                (),
            );
        }
        // The open switch's own vote, once the switches are read. A feature
        // that is off takes no vote, so its votes are not read.
        if let (Some(switch), Some(voter), Some(EmergencySwitchesRead::Active(snapshot))) =
            (self.open, self.voter, &self.read)
        {
            let key = (switch, voter);
            let open_is_off = snapshot.switches().iter().any(|entry| {
                entry.switch() == switch
                    && matches!(entry.effect(), EmergencySwitchEffect::Off { .. })
            });
            let current = self.own_vote_current(key);
            // A read that failed in this read of the switches waits for the
            // operator's Try again or the next refresh.
            let failed_now = self
                .own_vote_failed
                .get(&key)
                .is_some_and(|generation| *generation >= self.read_generation);
            // Only once the switches read has settled, so the vote read is
            // never older than the snapshot it is tagged with.
            if !open_is_off
                && !self.read_request.is_pending()
                && !current
                && !failed_now
                && !self.own_vote_request.is_pending()
                && !self.vote_request.is_pending()
            {
                return self.own_vote_request.dispatch_on_with(
                    BackendTask::EmergencySwitchTask(EmergencySwitchTask::ReadOwnVote {
                        switch,
                        evonode_id: voter,
                    }),
                    self.app_context.network,
                    (switch, voter, self.read_generation),
                );
            }
        }
        AppAction::None
    }

    /// Title, what the page is for, the block the read answered at and
    /// Refresh. Returns whether Refresh was clicked.
    fn show_header(&mut self, ui: &mut Ui, network_accent: Color32) -> bool {
        let dark_mode = ui.visuals().dark_mode;
        let mut refresh_clicked = false;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Emergency switches")
                    .size(20.0)
                    .strong()
                    .color(DashColors::text_primary(dark_mode)),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.read_request.is_pending() {
                    ui.spinner();
                } else if ComponentStyles::add_toolbar_button(ui, "Refresh", network_accent)
                    .clicked()
                {
                    refresh_clicked = true;
                }
            });
        });
        ui.label(
            RichText::new(
                "Evonodes can vote to pause a part of Dash Platform for a while, or to turn it off for good, when something is found broken. What happens depends on the share of all evonodes that have flipped a switch.",
            )
            .color(DashColors::text_secondary(dark_mode)),
        );
        if let Some(EmergencySwitchesRead::Active(snapshot)) = &self.read {
            ui.label(
                RichText::new(format!(
                    "As of block {height}, {time}, protocol version {version}.",
                    height = snapshot.block_height(),
                    time = local_date_time_from_unix_millis(snapshot.block_time_ms()),
                    version = snapshot.protocol_version(),
                ))
                .color(DashColors::text_secondary(dark_mode)),
            );
        }
        if self.read_failed && self.read.is_some() {
            ui.add_space(Spacing::XS);
            let notice = InlineNotice::new(
                MessageType::Warning,
                "Could not refresh the switches. What you see is from the last answer.",
            )
            .with_link("Try again")
            .show(ui);
            if notice.clicked == Some(0) {
                refresh_clicked = true;
            }
        }
        ui.add_space(Spacing::SM);
        refresh_clicked
    }

    /// Nothing read yet: reading, or the first read failed.
    fn show_unread(&mut self, ui: &mut Ui) {
        if self.read_failed {
            let notice = InlineNotice::new(
                MessageType::Error,
                "Could not read the emergency switches. Check your connection, then try again.",
            )
            .with_link("Try again")
            .show(ui);
            if notice.clicked == Some(0) {
                self.read_due = true;
            }
        } else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading the emergency switches…");
            });
        }
    }

    /// Every switch, the incidents first, with the summary and the voter above.
    fn show_list(&mut self, ui: &mut Ui, snapshot: &EmergencySwitchSnapshot) {
        let incidents = Incidents::of(snapshot);
        let kind = if !incidents.off.is_empty() {
            MessageType::Error
        } else if !incidents.paused.is_empty() {
            MessageType::Warning
        } else {
            MessageType::Success
        };
        let summary = incidents.sentences(snapshot.switches().len()).join(" ");
        InlineNotice::new(kind, &summary).show(ui);
        ui.add_space(Spacing::SM);
        self.show_voter_choice(ui);
        ui.add_space(Spacing::SM);

        for entry in entries_incidents_first(snapshot) {
            if show_switch_row(ui, entry, self.voter.is_some()) {
                self.open = Some(entry.switch());
            }
            ui.add_space(Spacing::SM);
        }
    }

    /// Which evonode votes, or why none can. Returns whether a vote can be
    /// offered.
    fn show_voter_choice(&mut self, ui: &mut Ui) -> bool {
        if !self.nodes_loaded {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading the nodes loaded on this device…");
            });
            return false;
        }
        if self.nodes_read_failed {
            let notice = InlineNotice::new(
                MessageType::Warning,
                "Could not read the nodes loaded on this device, so no vote is offered.",
            )
            .with_link("Try again")
            .show(ui);
            if notice.clicked == Some(0) {
                self.reload_nodes();
            }
            return false;
        }
        let evonodes: Vec<(Identifier, String)> = self
            .voting_evonodes()
            .map(|node| (node.id, node.label.clone()))
            .collect();
        if evonodes.is_empty() {
            // An evonode already loaded needs only its voting key, added from
            // its own page; loading it again would be refused.
            let keyless = self
                .nodes
                .iter()
                .find(|node| node.identity_type == IdentityType::Evonode)
                .map(|node| (node.id, node.label.clone()));
            let (text, link, request) = match keyless {
                Some((id, label)) => (
                    format!(
                        "Your evonode {label} has no active voting key on this device. Add its current voting key to vote."
                    ),
                    "Add its current voting key",
                    NodeRequest::AddVotingKey(id),
                ),
                None if self
                    .nodes
                    .iter()
                    .any(|node| node.identity_type == IdentityType::Masternode) =>
                {
                    (
                        "Only evonodes can vote on emergency switches. To vote, load an evonode with its voting key.".to_owned(),
                        "Load an evonode",
                        NodeRequest::LoadEvonode,
                    )
                }
                None => (
                    "To vote, load an evonode with its voting key.".to_owned(),
                    "Load an evonode",
                    NodeRequest::LoadEvonode,
                ),
            };
            let notice = InlineNotice::new(MessageType::Info, &text)
                .with_link(link)
                .show(ui);
            if notice.clicked == Some(0) {
                self.node_request = Some(request);
            }
            return false;
        }
        ui.horizontal(|ui| {
            ui.label("Voting evonode:");
            let selected = self
                .voter
                .map(|voter| self.node_label(voter))
                .unwrap_or_default();
            egui::ComboBox::from_id_salt("emergency_switch_voter")
                .selected_text(selected)
                .show_ui(ui, |ui| {
                    for (id, label) in &evonodes {
                        ui.selectable_value(&mut self.voter, Some(*id), label);
                    }
                })
                .response
                .accessible_name("Voting evonode");
        });
        true
    }

    /// One switch in full: what it stops, where it stands, its steps, and the
    /// chosen evonode's vote.
    fn show_detail(
        &mut self,
        ui: &mut Ui,
        snapshot: &EmergencySwitchSnapshot,
        switch: EmergencySwitch,
    ) {
        let dark_mode = ui.visuals().dark_mode;
        if ui
            .link("‹ All switches")
            .clickable_tooltip("Back to every emergency switch")
            .clicked()
        {
            self.open = None;
            return;
        }
        let Some(entry) = snapshot
            .switches()
            .iter()
            .find(|entry| entry.switch() == switch)
        else {
            InlineNotice::new(
                MessageType::Warning,
                "The network no longer lists this switch. Go back to the list to see every switch it has.",
            )
            .show(ui);
            return;
        };
        let copy = switch_copy(switch);
        let effect = entry.effect();
        ui.add_space(Spacing::XS);
        ui.horizontal_wrapped(|ui| {
            accent_pill(
                ui,
                effect_badge(effect),
                effect_color(effect, dark_mode),
                None,
            );
            ui.label(
                RichText::new(copy.title.as_ref())
                    .size(18.0)
                    .strong()
                    .color(DashColors::text_primary(dark_mode)),
            );
        });
        ui.label(
            RichText::new(format!(
                "Technical name: {name}",
                name = technical_name(switch)
            ))
            .monospace()
            .color(DashColors::text_secondary(dark_mode)),
        );
        ui.add_space(Spacing::XS);
        ui.label(copy.stops.as_ref());
        if let Some(warning) = copy.off_warning {
            ui.label(RichText::new(warning).color(DashColors::text_secondary(dark_mode)));
        }
        ui.add_space(Spacing::SM);

        let state = format!(
            "{effect} {tally}",
            effect = effect_sentence(effect),
            tally = tally_sentence(entry.status())
        );
        InlineNotice::new(effect_notice_kind(effect), &state).show(ui);
        ui.add_space(Spacing::SM);

        let platform_version = snapshot_platform_version(snapshot);
        match switch_steps(
            entry.status(),
            counted_evonodes(snapshot),
            snapshot.block_time_ms(),
            platform_version,
        ) {
            Ok(steps) => show_steps(ui, &steps),
            Err(error) => {
                tracing::debug!(?error, "Could not list the steps of an emergency switch");
            }
        }
        ui.add_space(Spacing::MD);

        self.show_vote_section(ui, snapshot, entry);
    }

    /// The chosen evonode's vote on `entry` and the buttons to change it.
    fn show_vote_section(
        &mut self,
        ui: &mut Ui,
        snapshot: &EmergencySwitchSnapshot,
        entry: &EmergencySwitchSnapshotEntry,
    ) {
        let dark_mode = ui.visuals().dark_mode;
        ui.label(
            RichText::new("Your vote")
                .size(16.0)
                .strong()
                .color(DashColors::text_primary(dark_mode)),
        );
        ui.add_space(Spacing::XS);
        if self.shows_expired_notice(entry.switch()) {
            InlineNotice::new(
                MessageType::Warning,
                "Nothing was sent: the switch or your evonode's vote changed while the confirmation was open. Review it and vote again.",
            )
            .show(ui);
            ui.add_space(Spacing::XS);
        }
        let effect = entry.effect();
        if matches!(effect, EmergencySwitchEffect::Off { .. }) {
            ui.label("This feature is off for good. No vote changes it.");
            return;
        }
        if !self.show_voter_choice(ui) {
            return;
        }
        let Some(voter) = self.voter else {
            return;
        };
        let switch = entry.switch();
        let key = (switch, voter);
        let limit = flip_change_limit(snapshot_platform_version(snapshot));
        ui.add_space(Spacing::XS);
        // No vote is offered from switches that could not be read again: what
        // the vote does is told from them.
        if !self.switch_read_usable(crate::utils::time::now_ms()) {
            let notice = InlineNotice::new(
                MessageType::Warning,
                "The switches could not be read again, so no vote is offered. Try again once they are read.",
            )
            .with_link("Try again")
            .show(ui);
            if notice.clicked == Some(0) {
                self.read_due = true;
            }
            return;
        }
        // Nor while the switches are being read again: what is shown is about
        // to be replaced.
        if !self.switches_settled(crate::utils::time::now_ms()) {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading the switches again…");
            });
            return;
        }
        // No vote is offered before the evonode's own vote is read: the
        // offer is the opposite of it. The same test the confirmation makes
        // before it sends.
        let retrying = self
            .own_vote_request
            .subject()
            .is_some_and(|(switch, evonode_id, _)| (*switch, *evonode_id) == key);
        let own = match self.actionable_own_vote(key) {
            Some(own) => own,
            None if self.own_vote_failed.contains_key(&key) && !retrying => {
                let notice = InlineNotice::new(
                    MessageType::Warning,
                    "Could not read this evonode's vote on this switch, so no vote is offered yet.",
                )
                .with_link("Try again")
                .show(ui);
                // Retried with a fresh read of the switches; the failure
                // stands until a read of this vote succeeds.
                if notice.clicked == Some(0) {
                    self.read_due = true;
                }
                return;
            }
            None => {
                // A vote read before the latest read of the switches is shown
                // while it is checked again, and offers nothing until then.
                match self.own_votes.get(&key) {
                    Some((_, earlier)) => {
                        ui.label(own_vote_sentence(*earlier, limit));
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Checking this evonode's vote again…");
                        });
                    }
                    None => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Reading this evonode's vote…");
                        });
                    }
                }
                return;
            }
        };
        ui.label(own_vote_sentence(own, limit));

        let offer = vote_offer(effect, own);
        if matches!(effect, EmergencySwitchEffect::Paused { .. }) && offer == VoteOffer::Withdraw {
            ui.label(
                RichText::new(
                    "While the feature is paused, the network does not accept withdrawing a flip.",
                )
                .color(DashColors::text_secondary(dark_mode)),
            );
        }
        ui.add_space(Spacing::SM);

        if self.vote_request.is_pending() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Sending the vote and waiting for the network to confirm it…");
            });
            return;
        }
        let mut chosen: Option<bool> = None;
        ui.horizontal(|ui| match offer {
            VoteOffer::NoVote => {
                ui.label("This feature is off for good. No vote changes it.");
            }
            VoteOffer::Flip => {
                if ComponentStyles::add_danger_button(ui, "Flip this switch…").clicked() {
                    chosen = Some(true);
                }
            }
            VoteOffer::Withdraw => {
                if ComponentStyles::add_secondary_button(ui, "Withdraw my flip…", dark_mode)
                    .clicked()
                {
                    chosen = Some(false);
                }
            }
        });
        if let Some(flip) = chosen {
            let subject = VoteSubject {
                switch,
                evonode_id: voter,
                flip,
            };
            self.confirmation_expired = None;
            if let Some(confirmation) = self.current_confirmation(subject) {
                self.confirmation = Some(PendingConfirmation {
                    subject,
                    reviewed: confirmation.reviewed(),
                    dialog: confirmation.into_dialog(),
                });
            }
        }
    }

    /// The confirmation of `subject` from the latest read, when the switches
    /// are settled ([`Self::switches_settled`]) and the read offers the vote
    /// ([`Self::offered_confirmation`]).
    fn current_confirmation(&self, subject: VoteSubject) -> Option<VoteConfirmation> {
        if !self.switches_settled(crate::utils::time::now_ms()) {
            return None;
        }
        self.offered_confirmation(subject, true)
    }

    /// The confirmation of `subject` from the latest read, or `None` when that
    /// read no longer offers this vote: the switch is gone or off, the
    /// evonode can no longer vote here, its vote is not known or its last read
    /// failed, or it now asks for the other vote. The same test as the vote
    /// section's, so a confirmation never sends what the section would not
    /// offer.
    /// With `require_current`, the evonode's vote must be one read with the
    /// latest read of the switches; without, a vote being checked again
    /// tells what the confirmation shows while it waits.
    fn offered_confirmation(
        &self,
        subject: VoteSubject,
        require_current: bool,
    ) -> Option<VoteConfirmation> {
        let Some(EmergencySwitchesRead::Active(snapshot)) = &self.read else {
            return None;
        };
        let entry = snapshot
            .switches()
            .iter()
            .find(|entry| entry.switch() == subject.switch)?;
        if !self
            .voting_evonodes()
            .any(|node| node.id == subject.evonode_id)
        {
            return None;
        }
        let own = &self.usable_own_vote((subject.switch, subject.evonode_id), require_current)?;
        let offered = match vote_offer(entry.effect(), *own) {
            VoteOffer::Flip => true,
            VoteOffer::Withdraw => false,
            VoteOffer::NoVote => return None,
        };
        if offered != subject.flip {
            return None;
        }
        let limit = flip_change_limit(snapshot_platform_version(snapshot));
        Some(self.vote_confirmation(snapshot, entry, subject, *own, limit))
    }

    /// The confirmation of `subject`: what the vote does to the network, and at
    /// which share of the evonodes it takes effect.
    fn vote_confirmation(
        &self,
        snapshot: &EmergencySwitchSnapshot,
        entry: &EmergencySwitchSnapshotEntry,
        subject: VoteSubject,
        own: Option<EmergencySwitchFlip>,
        limit: u16,
    ) -> VoteConfirmation {
        let copy = switch_copy(subject.switch);
        let title = copy.title.as_ref();
        let node = self.node_label(subject.evonode_id);
        let status = entry.status();
        let now = format!(
            "{effect} {tally}",
            effect = effect_sentence(entry.effect()),
            tally = tally_sentence(status)
        );
        let platform_version = snapshot_platform_version(snapshot);
        let block_time_ms = snapshot.block_time_ms();
        let counted = counted_evonodes(snapshot);
        let switch_label = format!("{title} ({name})", name = technical_name(subject.switch));
        let steps = switch_steps(status, counted, block_time_ms, platform_version)
            .map(|steps| steps_sentence(&steps))
            .unwrap_or_default();
        let changes_note = match own {
            Some(flip) => format!(
                "An evonode can change its vote on a switch at most {limit} times, its first flip included. This evonode has used {used} of them.",
                used = flip.changes()
            ),
            _ => format!(
                "An evonode can change its vote on a switch at most {limit} times, its first flip included."
            ),
        };
        let free_note = "The vote is free. The network counts it at the start of the next block, and only while your evonode is not banned.".to_owned();

        if subject.flip {
            let consequence = flip_consequence(status, counted, block_time_ms, platform_version)
                .unwrap_or(FlipConsequence::CountUnknown);
            let mut notes = vec![
                free_note,
                changes_note,
                "The network does not accept withdrawing a flip while the feature is paused."
                    .to_owned(),
            ];
            if let Some(warning) = copy.off_warning {
                notes.push(warning.to_owned());
            }
            // A switch the network has not counted may hold flips recorded in
            // the last block and not counted yet, so what the vote does cannot
            // be told from the counts alone.
            let uncounted = status.total_evonodes() == 0;
            if uncounted && counted.is_some() {
                notes.push(
                    "The network has not counted this switch yet, so flips recorded in the last block are not in the numbers above."
                        .to_owned(),
                );
            }
            // A vote that turns the feature off, or that this tool cannot tell
            // does not, must be typed out.
            let typed_prompt = match consequence {
                FlipConsequence::TurnsOff { .. } => Some(TURNS_OFF_PROMPT),
                FlipConsequence::CountUnknown => Some(MAY_TURN_OFF_PROMPT),
                _ if uncounted => Some(MAY_TURN_OFF_PROMPT),
                _ => None,
            };
            let after = flip_consequence_sentence(consequence, title, block_time_ms);
            // The dialog shows its summary in place of its message, so the
            // message is also the summary's first row.
            let message = format!(
                "Your evonode {node} votes to stop this feature for every user of Dash Platform: {title}. The network acts only when a large enough share of all evonodes has flipped this switch."
            );
            VoteConfirmation {
                title: "Flip this emergency switch?",
                message: message.clone(),
                consequence: after.clone(),
                summary: ConfirmationSummary {
                    rows: vec![
                        ("Your vote", message),
                        ("Switch", switch_label),
                        ("What it stops", copy.stops.clone().into_owned()),
                        ("Now", now),
                        ("After your vote", after),
                        ("Steps", steps),
                    ],
                    notes,
                },
                confirm: "Flip switch",
                danger: true,
                typed: typed_prompt.map(|prompt| (TURN_OFF_CONFIRMATION_TEXT, prompt)),
            }
        } else {
            let mut notes = vec![free_note, changes_note];
            if matches!(entry.effect(), EmergencySwitchEffect::Paused { .. }) {
                notes.push(
                    "The feature is paused now, and the network does not accept withdrawing a flip while it is. It will refuse this vote until the pause ends."
                        .to_owned(),
                );
            }
            let message =
                format!("Your evonode {node} withdraws its flip of this switch: {title}.");
            let after = withdraw_consequence_sentence(status, entry.effect());
            VoteConfirmation {
                title: "Withdraw your flip?",
                message: message.clone(),
                consequence: after.clone(),
                summary: ConfirmationSummary {
                    rows: vec![
                        ("Your vote", message),
                        ("Switch", switch_label),
                        ("Now", now),
                        ("After your vote", after),
                        ("Steps", steps),
                    ],
                    notes,
                },
                confirm: "Withdraw flip",
                danger: false,
                typed: None,
            }
        }
    }

    /// The open confirmation. Returns the vote once the operator confirms it
    /// and the latest read still says what they reviewed. When a read since
    /// changed the vote's consequence, the updated confirmation is shown
    /// instead; when it no longer offers the vote, nothing is sent.
    fn show_confirmation(&mut self, ui: &mut Ui) -> Option<VoteSubject> {
        let pending = self.confirmation.as_mut()?;
        let status = pending.dialog.show(ui).inner.dialog_response?;
        self.answer_confirmation(status)
    }

    /// Settle the open confirmation with the operator's `status`.
    fn answer_confirmation(&mut self, status: ConfirmationStatus) -> Option<VoteSubject> {
        let pending = self.confirmation.as_ref()?;
        let subject = pending.subject;
        let reviewed = pending.reviewed.clone();
        self.confirmation = None;
        if status != ConfirmationStatus::Confirmed || self.vote_request.is_pending() {
            return None;
        }
        // A vote is sent only from switches read recently, with no read out
        // and none due, and from the evonode's vote read with them: otherwise
        // the reads go out and the confirmation is shown again, to be
        // confirmed once they have landed.
        let now = crate::utils::time::now_ms();
        let switches_stale = self.refresh_due(now) || !self.switch_read_usable(now);
        if self.read_request.is_pending()
            || switches_stale
            || !self.own_vote_current((subject.switch, subject.evonode_id))
        {
            if switches_stale && !self.read_request.is_pending() {
                self.read_due = true;
            }
            let Some(mut again) = self.offered_confirmation(subject, false) else {
                self.confirmation_expired = Some(subject);
                return None;
            };
            again.summary.notes.insert(
                0,
                "Nothing was sent yet: the switches and your evonode's vote are being read again. Confirm again once they have been read."
                    .to_owned(),
            );
            self.confirmation = Some(PendingConfirmation {
                subject,
                reviewed: again.reviewed(),
                dialog: again.into_dialog(),
            });
            return None;
        }
        let Some(mut current) = self.current_confirmation(subject) else {
            self.confirmation_expired = Some(subject);
            return None;
        };
        if current.reviewed() == reviewed {
            return Some(subject);
        }
        current.summary.notes.insert(
            0,
            "The switch changed while this was open. Check what your vote does now, then confirm again."
                .to_owned(),
        );
        self.confirmation = Some(PendingConfirmation {
            subject,
            reviewed: current.reviewed(),
            dialog: current.into_dialog(),
        });
        None
    }
}

/// The segment on a network below protocol version 16.
fn show_not_active(ui: &mut Ui, protocol_version: u32) {
    let text = format!(
        "Emergency switches are not active on this network. They start with protocol version 16, and this network runs protocol version {protocol_version}. There is nothing to vote on here."
    );
    InlineNotice::new(MessageType::Info, &text).show(ui);
}

/// One switch in the list. Returns whether it was opened.
fn show_switch_row(ui: &mut Ui, entry: &EmergencySwitchSnapshotEntry, can_vote: bool) -> bool {
    let dark_mode = ui.visuals().dark_mode;
    let effect = entry.effect();
    let copy = switch_copy(entry.switch());
    let accent = effect_color(effect, dark_mode);
    let stroke = match effect {
        EmergencySwitchEffect::Allowed => {
            egui::Stroke::new(1.0, DashColors::border_light(dark_mode))
        }
        _ => egui::Stroke::new(2.0, accent),
    };
    let mut opened = false;
    egui::Frame::group(ui.style())
        .stroke(stroke)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                accent_pill(ui, effect_badge(effect), accent, None);
                ui.label(
                    RichText::new(copy.title.as_ref())
                        .strong()
                        .color(DashColors::text_primary(dark_mode)),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if can_vote {
                        "Details and vote"
                    } else {
                        "Details"
                    };
                    if ComponentStyles::add_secondary_button(ui, label, dark_mode).clicked() {
                        opened = true;
                    }
                });
            });
            if !matches!(effect, EmergencySwitchEffect::Allowed) {
                ui.label(RichText::new(effect_sentence(effect)).color(accent));
            }
            ui.label(
                RichText::new(tally_sentence(entry.status()))
                    .color(DashColors::text_secondary(dark_mode)),
            );
        });
    opened
}

/// The steps of a switch as a table: share, evonodes needed, what happens, and
/// whether it is taken.
fn show_steps(ui: &mut Ui, steps: &[SwitchStep]) {
    let dark_mode = ui.visuals().dark_mode;
    egui::Grid::new("emergency_switch_steps")
        .num_columns(4)
        .striped(true)
        .spacing([Spacing::MD, Spacing::XS])
        .show(ui, |ui| {
            for header in [
                "Share of evonodes",
                "Evonodes needed",
                "What happens",
                "Status",
            ] {
                ui.label(RichText::new(header).strong());
            }
            ui.end_row();
            for step in steps {
                ui.label(share_label(step.numerator, step.denominator));
                match step.evonodes_needed {
                    Some(needed) => ui.label(needed.to_string()),
                    None => ui.label("Not counted yet").info_tooltip(
                        "The network has not counted the evonodes for any switch yet. It counts a switch from the block after its first flip.",
                    ),
                };
                ui.label(step.outcome.label());
                if step.taken {
                    ui.label(
                        RichText::new("Reached").color(DashColors::warning_color(dark_mode)),
                    );
                } else {
                    ui.label(RichText::new("Not reached").color(DashColors::text_secondary(dark_mode)));
                }
                ui.end_row();
            }
        });
    ui.label(
        RichText::new(
            "Each pause happens at most once for a switch. A vote is counted at the start of the next block.",
        )
        .color(DashColors::text_secondary(dark_mode)),
    );
}

/// The steps as one line for a confirmation.
fn steps_sentence(steps: &[SwitchStep]) -> String {
    steps
        .iter()
        .map(|step| {
            let share = share_label(step.numerator, step.denominator);
            match step.outcome {
                StepOutcome::Pause { .. } => format!(
                    "At {share} of evonodes: {outcome}.",
                    outcome = step.outcome.label().to_lowercase()
                ),
                StepOutcome::Off => format!("At {share} of evonodes: off for good."),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn effect_color(effect: EmergencySwitchEffect, dark_mode: bool) -> Color32 {
    match effect {
        EmergencySwitchEffect::Allowed => DashColors::success_color(dark_mode),
        EmergencySwitchEffect::Paused { .. } => DashColors::warning_color(dark_mode),
        EmergencySwitchEffect::Off { .. } => DashColors::error_color(dark_mode),
    }
}

fn effect_notice_kind(effect: EmergencySwitchEffect) -> MessageType {
    match effect {
        EmergencySwitchEffect::Allowed => MessageType::Success,
        EmergencySwitchEffect::Paused { .. } => MessageType::Warning,
        EmergencySwitchEffect::Off { .. } => MessageType::Error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::emergency_switch::EmergencySwitchStatus;
    use dash_sdk::dapi_grpc::platform::v0::ResponseMetadata;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::emergency_switches::EmergencySwitchStatuses;

    const NOW: u64 = 1_800_000_000_000;

    fn snapshot(
        statuses: Vec<(EmergencySwitch, EmergencySwitchStatus)>,
    ) -> EmergencySwitchSnapshot {
        EmergencySwitchSnapshot::new(
            Some(EmergencySwitchStatuses(statuses.into_iter().collect())),
            &ResponseMetadata {
                height: 10,
                time_ms: NOW,
                protocol_version: PlatformVersion::latest().protocol_version,
                ..Default::default()
            },
        )
        .expect("snapshot")
    }

    fn advanced(flipped: u32, total: u32) -> EmergencySwitchStatus {
        EmergencySwitchStatus::default()
            .advance(flipped, total, NOW, PlatformVersion::latest())
            .expect("advances")
    }

    fn view() -> (EmergencySwitchesView, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let context = crate::context::test_support::test_app_context(dir.path());
        (EmergencySwitchesView::new(&context), dir)
    }

    fn subject(flip: bool) -> VoteSubject {
        VoteSubject {
            switch: EmergencySwitch::ShieldedPools,
            evonode_id: Identifier::new([5; 32]),
            flip,
        }
    }

    fn entry(snapshot: &EmergencySwitchSnapshot) -> &EmergencySwitchSnapshotEntry {
        snapshot
            .switches()
            .iter()
            .find(|entry| entry.switch() == EmergencySwitch::ShieldedPools)
            .expect("listed")
    }

    /// The flip confirmation says what the vote does to the network and at
    /// which share it takes effect.
    #[test]
    fn the_flip_confirmation_names_the_consequence_and_the_share() {
        let (view, _dir) = view();
        let snapshot = snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(10, 100))]);
        let confirmation =
            view.vote_confirmation(&snapshot, entry(&snapshot), subject(true), None, 4);
        assert!(
            confirmation
                .message
                .contains("stop this feature for every user of Dash Platform: Shielded pools")
        );
        assert!(confirmation.danger);
        let summary = confirmation.summary.to_string();
        assert!(
            summary.contains("14 more flips are needed to reach 1/4 of the evonodes, where it becomes: paused for 1 hour"),
            "{summary}"
        );
        assert!(
            summary.contains("At 3/4 of evonodes: off for good."),
            "{summary}"
        );
        assert!(summary.contains("ShieldedPools"), "{summary}");
        assert_eq!(confirmation.typed, None);
    }

    /// A vote that would turn the feature off must be typed out.
    #[test]
    fn a_vote_that_turns_the_feature_off_must_be_typed_out() {
        let (view, _dir) = view();
        let snapshot = snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(74, 100))]);
        let confirmation =
            view.vote_confirmation(&snapshot, entry(&snapshot), subject(true), None, 4);
        assert_eq!(
            confirmation.typed,
            Some((TURN_OFF_CONFIRMATION_TEXT, TURNS_OFF_PROMPT))
        );
        assert!(
            confirmation
                .summary
                .to_string()
                .contains("turns off for good")
        );
    }

    #[test]
    fn the_withdrawal_confirmation_warns_while_the_feature_is_paused() {
        let (view, _dir) = view();
        let snapshot = snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(25, 100))]);
        let confirmation = view.vote_confirmation(
            &snapshot,
            entry(&snapshot),
            subject(false),
            Some(EmergencySwitchFlip::new(true, 1)),
            4,
        );
        assert!(!confirmation.danger);
        let summary = confirmation.summary.to_string();
        assert!(
            summary.contains(
                "Your withdrawal would not reduce the current count of 25 of 100 evonodes."
            ),
            "{summary}"
        );
        assert!(
            summary.contains("It will refuse this vote until the pause ends."),
            "{summary}"
        );
        assert!(
            summary.contains("This evonode has used 1 of them."),
            "{summary}"
        );
    }

    /// A flip on a switch the network has not counted is always typed out.
    /// With no switch counted anywhere, the tool cannot tell what it does;
    /// when another switch tells the evonode count, the numbers come from it,
    /// but flips of this switch recorded in the last block may not be counted
    /// yet, so it is typed out all the same. A switch counted on its own is
    /// told from its own count.
    #[test]
    fn a_flip_on_an_uncounted_switch_is_typed_out() {
        let (view, _dir) = view();
        let uncounted = snapshot(vec![]);
        let confirmation =
            view.vote_confirmation(&uncounted, entry(&uncounted), subject(true), None, 4);
        assert_eq!(
            confirmation.typed,
            Some((TURN_OFF_CONFIRMATION_TEXT, MAY_TURN_OFF_PROMPT))
        );
        let counted = snapshot(vec![(
            EmergencySwitch::StopTransfersToCore,
            advanced(3, 480),
        )]);
        let confirmation =
            view.vote_confirmation(&counted, entry(&counted), subject(true), None, 4);
        // The borrowed count tells the numbers, but flips recorded in the last
        // block may not be in them, so it is still typed out.
        assert!(
            confirmation
                .consequence
                .starts_with("1 of 480 evonodes will have flipped it."),
            "{}",
            confirmation.consequence
        );
        assert_eq!(
            confirmation.typed,
            Some((TURN_OFF_CONFIRMATION_TEXT, MAY_TURN_OFF_PROMPT))
        );
        assert!(
            confirmation
                .summary
                .to_string()
                .contains("flips recorded in the last block are not in the numbers above")
        );
        // A switch the network counts is told from its own count.
        let own = snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(3, 480))]);
        let confirmation = view.vote_confirmation(&own, entry(&own), subject(true), None, 4);
        assert_eq!(confirmation.typed, None);
    }

    /// Confirming while the switches are being read again sends nothing: the
    /// confirmation is shown again, and goes once the read has landed.
    #[test]
    fn a_confirmation_waits_for_a_read_of_the_switches_in_flight() {
        let (mut view, _dir) = view();
        open_with_voter(&mut view);
        let status = snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(10, 100))]);
        answer_read(&mut view, status.clone());
        answer_own_vote(&mut view, None);
        let confirmation = view.current_confirmation(subject(true)).expect("a flip");
        view.confirmation = Some(PendingConfirmation {
            subject: subject(true),
            reviewed: confirmation.reviewed(),
            dialog: confirmation.into_dialog(),
        });
        view.read_due = true;
        let AppAction::BackendTaskWithContext { context, .. } = view.next_read() else {
            panic!("a refresh goes out");
        };

        assert_eq!(
            view.answer_confirmation(ConfirmationStatus::Confirmed),
            None
        );
        assert!(view.confirmation.is_some(), "shown again, not dropped");
        assert_eq!(view.confirmation_expired, None);

        view.absorb_result(
            &context,
            &BackendTaskSuccessResult::EmergencySwitchesRead(EmergencySwitchesRead::Active(status)),
        );
        answer_own_vote(&mut view, None);
        assert_eq!(
            view.answer_confirmation(ConfirmationStatus::Confirmed),
            Some(subject(true))
        );
    }

    /// Confirming in the frame a refresh comes due, before it is sent, sends
    /// nothing: the refresh goes out and the confirmation is shown again.
    #[test]
    fn a_confirmation_waits_for_a_refresh_that_is_due() {
        for due_by in ["asked", "interval"] {
            let (mut view, _dir) = view();
            open_with_voter(&mut view);
            let status = snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(10, 100))]);
            answer_read(&mut view, status.clone());
            answer_own_vote(&mut view, None);
            let confirmation = view.current_confirmation(subject(true)).expect("a flip");
            view.confirmation = Some(PendingConfirmation {
                subject: subject(true),
                reviewed: confirmation.reviewed(),
                dialog: confirmation.into_dialog(),
            });
            match due_by {
                "asked" => view.read_due = true,
                _ => {
                    // The last read was sent a refresh ago, and answered since:
                    // still usable, but due again.
                    let sent = view.last_read_sent_ms.expect("sent");
                    view.last_read_sent_ms =
                        Some(sent.saturating_sub(REFRESH_INTERVAL.as_millis() as u64));
                }
            }
            assert!(!view.read_request.is_pending(), "{due_by}: not sent yet");

            assert_eq!(
                view.answer_confirmation(ConfirmationStatus::Confirmed),
                None,
                "{due_by}: nothing is sent"
            );
            assert!(view.confirmation.is_some(), "{due_by}: shown again");
            let AppAction::BackendTaskWithContext { context, .. } = view.next_read() else {
                panic!("{due_by}: the due refresh goes out");
            };
            view.absorb_result(
                &context,
                &BackendTaskSuccessResult::EmergencySwitchesRead(EmergencySwitchesRead::Active(
                    status,
                )),
            );
            answer_own_vote(&mut view, None);
            assert_eq!(
                view.answer_confirmation(ConfirmationStatus::Confirmed),
                Some(subject(true)),
                "{due_by}: goes once the refresh has landed"
            );
        }
    }

    /// Confirming once the switches are read again, but before the evonode's
    /// vote is, sends nothing: the confirmation waits for that read.
    #[test]
    fn a_confirmation_waits_for_the_evonodes_vote_to_be_read_again() {
        let (mut view, _dir) = view();
        open_with_voter(&mut view);
        let status = snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(10, 100))]);
        answer_read(&mut view, status.clone());
        answer_own_vote(&mut view, None);
        let confirmation = view.current_confirmation(subject(true)).expect("a flip");
        view.confirmation = Some(PendingConfirmation {
            subject: subject(true),
            reviewed: confirmation.reviewed(),
            dialog: confirmation.into_dialog(),
        });
        view.read_due = true;
        answer_read(&mut view, status);

        assert_eq!(
            view.answer_confirmation(ConfirmationStatus::Confirmed),
            None
        );
        assert!(view.confirmation.is_some(), "it waits, it does not expire");
        assert_eq!(view.confirmation_expired, None);
        answer_own_vote(&mut view, None);
        assert_eq!(
            view.answer_confirmation(ConfirmationStatus::Confirmed),
            Some(subject(true))
        );
    }

    /// No confirmation opens while the switches are being read again, or a
    /// refresh is due: it would show numbers about to be replaced.
    #[test]
    fn no_confirmation_opens_while_the_switches_are_read_again() {
        let (mut view, _dir) = view();
        open_with_voter(&mut view);
        let status = snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(10, 100))]);
        answer_read(&mut view, status.clone());
        answer_own_vote(&mut view, None);
        assert!(view.current_confirmation(subject(true)).is_some());

        view.read_due = true;
        assert!(
            view.current_confirmation(subject(true)).is_none(),
            "a refresh is due"
        );
        let AppAction::BackendTaskWithContext { context, .. } = view.next_read() else {
            panic!("the refresh goes out");
        };
        assert!(
            view.current_confirmation(subject(true)).is_none(),
            "a refresh is out"
        );
        view.absorb_result(
            &context,
            &BackendTaskSuccessResult::EmergencySwitchesRead(EmergencySwitchesRead::Active(status)),
        );
        answer_own_vote(&mut view, None);
        assert!(view.current_confirmation(subject(true)).is_some());
    }

    /// No vote is offered from switches whose last read failed.
    #[test]
    fn no_vote_is_offered_from_a_failed_read_of_the_switches() {
        let (mut view, _dir) = view();
        open_with_voter(&mut view);
        answer_read(
            &mut view,
            snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(10, 100))]),
        );
        answer_own_vote(&mut view, None);
        assert!(view.current_confirmation(subject(true)).is_some());
        view.read_due = true;
        let AppAction::BackendTaskWithContext { context, .. } = view.next_read() else {
            panic!("a refresh goes out");
        };
        view.absorb_error(&context);
        assert!(view.current_confirmation(subject(true)).is_none());
    }

    /// Answer a dispatched read of the switches with `snapshot`.
    fn answer_read(view: &mut EmergencySwitchesView, snapshot: EmergencySwitchSnapshot) {
        let AppAction::BackendTaskWithContext { context, task } = view.next_read() else {
            panic!("a read of the switches is due");
        };
        assert_eq!(
            task,
            BackendTask::EmergencySwitchTask(EmergencySwitchTask::ReadSwitches)
        );
        view.absorb_result(
            &context,
            &BackendTaskSuccessResult::EmergencySwitchesRead(EmergencySwitchesRead::Active(
                snapshot,
            )),
        );
    }

    /// Answer the dispatched read of the evonode's own vote with `own`.
    fn answer_own_vote(view: &mut EmergencySwitchesView, own: Option<EmergencySwitchFlip>) {
        let AppAction::BackendTaskWithContext { context, .. } = view.next_read() else {
            panic!("a read of the evonode's vote is due");
        };
        let subject = subject(true);
        view.absorb_result(
            &context,
            &BackendTaskSuccessResult::EmergencySwitchOwnVote {
                switch: subject.switch,
                evonode_id: subject.evonode_id,
                own,
            },
        );
    }

    /// Open the ShieldedPools switch with a loaded evonode that can vote.
    fn open_with_voter(view: &mut EmergencySwitchesView) {
        view.nodes_loaded = true;
        view.nodes.push(LoadedNode {
            id: subject(true).evonode_id,
            label: "evo".to_owned(),
            identity_type: IdentityType::Evonode,
            can_vote: true,
        });
        view.open = Some(EmergencySwitch::ShieldedPools);
        view.voter = Some(subject(true).evonode_id);
    }

    /// Every read of the switches reads the evonode's vote again, so a vote
    /// cast elsewhere shows up; the last one read stays offered meanwhile.
    #[test]
    fn a_refresh_reads_the_evonodes_vote_again() {
        let (mut view, _dir) = view();
        open_with_voter(&mut view);
        let status = snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(10, 100))]);
        answer_read(&mut view, status.clone());
        answer_own_vote(&mut view, None);
        assert_eq!(view.next_read(), AppAction::None, "nothing more is due");

        view.read_due = true;
        answer_read(&mut view, status);
        let key = (subject(true).switch, subject(true).evonode_id);
        assert_eq!(
            view.own_votes.get(&key).map(|(_, own)| *own),
            Some(None),
            "the last vote read stays shown while it is read again"
        );
        assert_eq!(
            view.actionable_own_vote(key),
            None,
            "but offers nothing until it is read with the new snapshot"
        );
        answer_own_vote(&mut view, Some(EmergencySwitchFlip::new(true, 1)));
        assert_eq!(
            view.own_votes.get(&key).map(|(_, own)| *own),
            Some(Some(EmergencySwitchFlip::new(true, 1)))
        );
    }

    /// An own-vote read sent before a refresh is dropped with it: neither its
    /// late answer nor its late failure is kept, and the vote is read again.
    #[test]
    fn an_own_vote_read_from_before_a_refresh_is_dropped() {
        let key = (subject(true).switch, subject(true).evonode_id);
        let status = snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(10, 100))]);
        for fails in [false, true] {
            let (mut view, _dir) = view();
            open_with_voter(&mut view);
            answer_read(&mut view, status.clone());
            let AppAction::BackendTaskWithContext { context: old, .. } = view.next_read() else {
                panic!("the evonode's vote is read");
            };
            // A refresh goes out while that read is still out.
            view.read_due = true;
            let AppAction::BackendTaskWithContext {
                context: refresh, ..
            } = view.next_read()
            else {
                panic!("the refresh is sent");
            };
            if fails {
                view.absorb_error(&old);
                assert!(
                    !view.own_vote_failed.contains_key(&key),
                    "a late failure must not block the new read"
                );
            } else {
                view.absorb_result(
                    &old,
                    &BackendTaskSuccessResult::EmergencySwitchOwnVote {
                        switch: key.0,
                        evonode_id: key.1,
                        own: None,
                    },
                );
                assert!(
                    !view.own_votes.contains_key(&key),
                    "a late answer is dropped"
                );
            }
            view.absorb_result(
                &refresh,
                &BackendTaskSuccessResult::EmergencySwitchesRead(EmergencySwitchesRead::Active(
                    status.clone(),
                )),
            );
            answer_own_vote(&mut view, Some(EmergencySwitchFlip::new(true, 1)));
            assert_eq!(
                view.own_votes.get(&key).map(|(_, own)| *own),
                Some(Some(EmergencySwitchFlip::new(true, 1))),
                "the vote read after the refresh is the one kept"
            );
        }
    }

    /// A confirmation left open while the evonode's vote fails to read again
    /// sends nothing, as the vote section offers nothing then.
    #[test]
    fn a_confirmation_sends_nothing_after_the_evonodes_vote_fails_to_read() {
        let (mut view, _dir) = view();
        open_with_voter(&mut view);
        let status = snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(10, 100))]);
        answer_read(&mut view, status.clone());
        answer_own_vote(&mut view, None);
        let confirmation = view.current_confirmation(subject(true)).expect("a flip");
        view.confirmation = Some(PendingConfirmation {
            subject: subject(true),
            reviewed: confirmation.reviewed(),
            dialog: confirmation.into_dialog(),
        });
        // A refresh, and its read of the evonode's vote fails.
        view.read_due = true;
        answer_read(&mut view, status);
        let AppAction::BackendTaskWithContext { context, .. } = view.next_read() else {
            panic!("the evonode's vote is read again");
        };
        view.absorb_error(&context);
        // The next refresh retries the read; until it succeeds, the vote read
        // before the failure is still not offered.
        view.read_due = true;
        answer_read(
            &mut view,
            snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(10, 100))]),
        );
        let AppAction::BackendTaskWithContext { .. } = view.next_read() else {
            panic!("the next refresh reads the evonode's vote again");
        };
        let key = (subject(true).switch, subject(true).evonode_id);
        assert_eq!(view.actionable_own_vote(key), None);

        assert_eq!(
            view.answer_confirmation(ConfirmationStatus::Confirmed),
            None
        );
        assert_eq!(view.confirmation_expired, Some(subject(true)));

        // Its notice shows on that switch for that evonode only.
        assert!(view.shows_expired_notice(EmergencySwitch::ShieldedPools));
        assert!(!view.shows_expired_notice(EmergencySwitch::StopTransfersToCore));
        view.voter = Some(Identifier::new([6; 32]));
        assert!(
            !view.shows_expired_notice(EmergencySwitch::ShieldedPools),
            "another evonode on that switch is not told of it"
        );
    }

    /// An own-vote read a refresh replaced fails without a banner; the read
    /// that replaced it is reported as usual.
    #[test]
    fn a_replaced_own_vote_read_fails_quietly() {
        let (mut view, _dir) = view();
        open_with_voter(&mut view);
        let status = snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(10, 100))]);
        answer_read(&mut view, status);
        let AppAction::BackendTaskWithContext {
            context: replaced, ..
        } = view.next_read()
        else {
            panic!("the evonode's vote is read");
        };
        assert!(!view.is_superseded(&replaced));
        view.read_due = true;
        let AppAction::BackendTaskWithContext { .. } = view.next_read() else {
            panic!("the refresh is sent");
        };
        assert!(view.is_superseded(&replaced), "its failure must stay quiet");
        view.absorb_error(&replaced);
        assert!(!view.is_superseded(&replaced), "forgotten once it ended");
    }

    /// A read that changes what a vote does, while its confirmation is open,
    /// shows the new confirmation instead of sending the vote.
    #[test]
    fn a_confirmation_is_shown_again_when_the_vote_now_does_something_else() {
        let (mut view, _dir) = view();
        open_with_voter(&mut view);
        answer_read(
            &mut view,
            snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(73, 100))]),
        );
        answer_own_vote(&mut view, None);
        let confirmation = view.current_confirmation(subject(true)).expect("a flip");
        assert_eq!(
            confirmation.typed, None,
            "74 of 100 pauses, it does not turn off"
        );
        view.confirmation = Some(PendingConfirmation {
            subject: subject(true),
            reviewed: confirmation.reviewed(),
            dialog: confirmation.into_dialog(),
        });

        // A later read: one more evonode flipped, so this flip turns it off.
        view.read = Some(EmergencySwitchesRead::Active(snapshot(vec![(
            EmergencySwitch::ShieldedPools,
            advanced(74, 100),
        )])));
        assert_eq!(
            view.answer_confirmation(ConfirmationStatus::Confirmed),
            None
        );
        let reshown = view.confirmation.as_ref().expect("shown again");
        assert_eq!(
            reshown.reviewed.1,
            Some((TURN_OFF_CONFIRMATION_TEXT, TURNS_OFF_PROMPT))
        );

        // Confirmed again with nothing changed, the vote goes.
        assert_eq!(
            view.answer_confirmation(ConfirmationStatus::Confirmed),
            Some(subject(true))
        );
        assert!(view.confirmation.is_none());
    }

    /// When the latest read no longer offers the vote, nothing is sent.
    #[test]
    fn a_confirmation_the_read_no_longer_offers_sends_nothing() {
        let (mut view, _dir) = view();
        open_with_voter(&mut view);
        answer_read(
            &mut view,
            snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(10, 100))]),
        );
        answer_own_vote(&mut view, None);
        let confirmation = view.current_confirmation(subject(true)).expect("a flip");
        view.confirmation = Some(PendingConfirmation {
            subject: subject(true),
            reviewed: confirmation.reviewed(),
            dialog: confirmation.into_dialog(),
        });
        view.read = Some(EmergencySwitchesRead::Active(snapshot(vec![(
            EmergencySwitch::ShieldedPools,
            advanced(75, 100),
        )])));
        assert_eq!(
            view.answer_confirmation(ConfirmationStatus::Confirmed),
            None
        );
        assert!(view.confirmation.is_none());
        assert_eq!(
            view.confirmation_expired,
            Some(subject(true)),
            "the notice belongs to the vote that was not sent, on its switch"
        );
    }

    /// Two evonodes may share an alias, so a voter is always named with its
    /// shortened ProTxHash too.
    #[test]
    fn a_voter_is_named_with_its_protxhash() {
        let id = Identifier::new([0xAB; 32]);
        let short = shorten_id(&id.to_string(Encoding::Hex));
        assert_eq!(voter_label(id, Some("evo-1")), format!("evo-1 ({short})"));
        assert_eq!(voter_label(id, Some("  ")), short);
        assert_eq!(voter_label(id, None), short);
    }

    /// The segment label counts stopped features only from a fresh read: the
    /// switches are read only while their segment shows.
    #[test]
    fn the_incident_count_is_offered_only_while_fresh() {
        let (mut view, _dir) = view();
        assert_eq!(view.incident_count(crate::utils::time::now_ms()), None);
        answer_read(
            &mut view,
            snapshot(vec![(EmergencySwitch::ShieldedPools, advanced(25, 100))]),
        );
        let answered = view.last_answer_ms.expect("the read answered");
        assert_eq!(view.incident_count(answered), Some(1));
        let stale = answered + 2 * REFRESH_INTERVAL.as_millis() as u64;
        assert_eq!(
            view.incident_count(stale),
            None,
            "an old count is not shown"
        );
    }

    /// A result or error another dispatch is waiting on is not this view's.
    #[test]
    fn only_its_own_dispatches_settle_the_view() {
        let (mut view, _dir) = view();
        let action = view.next_read();
        let AppAction::BackendTaskWithContext { context, .. } = action else {
            panic!("the first frame reads the switches, got {action:?}");
        };
        let foreign = BackendTaskContext::for_dispatch(&BackendTask::EmergencySwitchTask(
            EmergencySwitchTask::ReadSwitches,
        ));
        let read = EmergencySwitchesRead::NotActive {
            protocol_version: 15,
        };
        view.absorb_result(
            &foreign,
            &BackendTaskSuccessResult::EmergencySwitchesRead(read.clone()),
        );
        assert!(view.read.is_none(), "another dispatch's read is not shown");
        view.absorb_error(&foreign);
        assert!(!view.read_failed);
        assert!(view.read_request.is_pending());

        view.absorb_result(
            &context,
            &BackendTaskSuccessResult::EmergencySwitchesRead(read.clone()),
        );
        assert_eq!(view.read, Some(read));
        assert!(!view.read_request.is_pending());
    }

    /// On a network below protocol version 16 the view reads the version and
    /// asks for nothing else, and offers no vote.
    #[test]
    fn below_protocol_version_16_nothing_else_is_asked() {
        let (mut view, _dir) = view();
        let AppAction::BackendTaskWithContext { context, .. } = view.next_read() else {
            panic!("reads the switches");
        };
        view.absorb_result(
            &context,
            &BackendTaskSuccessResult::EmergencySwitchesRead(EmergencySwitchesRead::NotActive {
                protocol_version: 15,
            }),
        );
        view.open = Some(EmergencySwitch::ShieldedPools);
        view.voter = Some(Identifier::new([5; 32]));
        assert_eq!(view.next_read(), AppAction::None);
    }
}
