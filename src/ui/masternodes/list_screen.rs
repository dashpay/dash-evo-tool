//! The Masternodes list root screen (FR-2 empty state, FR-3 card grid, FR-7
//! refresh). Reuses the identity onboarding empty-state pattern and the
//! identity-picker card visual language via [`MasternodeCard`]; a card click
//! opens the detail view.

use std::collections::BTreeSet;
use std::sync::Arc;

use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::platform::Identifier;
use eframe::egui::{self, RichText};

use crate::app::{AppAction, BackendTasksExecutionMode};
use crate::backend_task::contested_names::{ContestedResourceTask, DpnsVotingPreference};
use crate::backend_task::identity::IdentityTask;
use crate::backend_task::{BackendTask, BackendTaskSuccessResult};
use crate::context::AppContext;
use crate::context::identity_load_registry::{IdentityLoadPhase, IdentityLoadToken};
use crate::model::contested_name::MasternodeContestSummary;
use crate::model::dpns_voting::operator::{
    MasternodesSegment, background_refresh_due, opening_masternodes_segment,
};
use crate::model::masternode_input::decode_identity_id;
use crate::model::qualified_identity::{IdentityStatus, IdentityType, MasternodeKeyPresence};
use crate::model::user_role::UserRole;
use crate::model::wallet_association::WalletAssociation;
use crate::ui::components::MessageBanner;
use crate::ui::components::global_nav_switcher::GlobalNavEffect;
use crate::ui::components::left_panel::add_left_panel;
use crate::ui::components::legacy_recovery_section::completion_message;
use crate::ui::components::styled::island_central_panel;
use crate::ui::components::top_panel::add_top_panel_with_global_nav_capturing;
use crate::ui::dpns::VotesView;
use crate::ui::dpns::dpns_contested_names_screen::DPNSScreen;
use crate::ui::identity::picker::compute_column_count;
use crate::ui::masternodes::card::{MasternodeCard, card_heading};
use crate::ui::masternodes::detail_screen::{DetailOutcome, MasternodeDetailView};
use crate::ui::masternodes::emergency_switches::{EmergencySwitchesView, NodeRequest};
use crate::ui::masternodes::load_form::{LoadFormOutcome, MasternodeLoadForm};
use crate::ui::state::global_nav::PageNavSpec;
use crate::ui::state::masternodes_view::{masternodes_page_nav_spec, node_pill_item};
use crate::ui::theme::{ComponentStyles, DashColors};
use crate::ui::{MessageType, RootScreenType, ScreenLike};

/// Minimum time since a completed refresh, also since dispatch for background arrivals.
const ARRIVAL_REFRESH_MIN_GAP: std::time::Duration = std::time::Duration::from_secs(60);

/// Minimum horizontal gap between cards in the grid (matches the identity
/// picker grid).
const GRID_GAP: f32 = 16.0;

/// Pre-resolved display data for one masternode/evonode card. Computed at
/// reload time so the per-frame render never touches the database.
struct NodeCardData {
    node_id: Identifier,
    node_id_short: String,
    alias: Option<String>,
    balance_credits: u64,
    node_type: IdentityType,
    key_presence: MasternodeKeyPresence,
    has_voter_id: bool,
    contest_summary: MasternodeContestSummary,
    status: IdentityStatus,
}

/// Which sub-view of the Masternodes section is showing. The detail view (B5a)
/// and the page-scoped view-state machine (B7) extend this enum.
enum MasternodesView {
    /// Empty state or card grid.
    List,
    /// The masternode/evonode load form (FR-4).
    Load(Box<MasternodeLoadForm>),
    /// A node's detail / voting view (FR-5).
    Detail(Box<MasternodeDetailView>),
}

/// A load this screen dispatched and has not yet seen finish. The token names
/// that one load, so a later load of the same node — dispatched from anywhere —
/// can never be mistaken for it.
#[derive(Debug, Clone, Copy)]
struct PendingLoad {
    identity_id: Identifier,
    token: IdentityLoadToken,
}

/// Root screen for the Masternodes section.
pub struct MasternodesScreen {
    pub app_context: Arc<AppContext>,
    /// Cached card data for the active network, refreshed on arrival, on
    /// `refresh`, and on the Refresh button.
    nodes: Vec<NodeCardData>,
    /// The active sub-view (list / load / detail).
    view: MasternodesView,
    /// The load this screen dispatched and has not yet seen finish, identified by
    /// the ProTxHash that was *submitted* — never re-read from the form, whose
    /// fields stay editable while the load runs. Gates the load entry points
    /// (`+ Load`, the empty-state CTA, the form's submit button) so a load cannot
    /// be dispatched twice.
    ///
    /// Cleared by [`reconcile_pending_load`](Self::reconcile_pending_load) once
    /// the load's own task reports it finished — never on a guess from the store
    /// or from which callbacks happened to fire. `None` when there is nothing to
    /// gate: a submitted ProTxHash that did not parse (the backend rejects such a
    /// load before touching the store), or a node another caller is already
    /// loading (that load owns the record, and this screen's dispatch is rejected
    /// with a message rather than gating on someone else's work).
    ///
    /// This gate is the UX layer — it keeps the buttons honest. The exclusion
    /// that actually protects the store is the load task's own claim on the
    /// identity, so a duplicate dispatch that slips through fails closed with
    /// [`TaskError::IdentityLoadInProgress`](crate::backend_task::error::TaskError::IdentityLoadInProgress)
    /// instead of racing.
    pending_load: Option<PendingLoad>,
    /// Identity removals dispatched by this screen whose results have not arrived.
    pending_removals: BTreeSet<Identifier>,
    /// The visible segment of the page: Votes, Nodes or Emergency switches.
    segment: MasternodesSegment,
    /// The single voting workspace (Masternodes ▸ Votes). Receives every vote
    /// result whether or not its segment is showing.
    votes: DPNSScreen,
    /// Masternodes ▸ Emergency switches. Receives its own results whether or
    /// not its segment is showing.
    emergency_switches: EmergencySwitchesView,
    /// Arrival arms a contest refresh on the next idle frame.
    contests_arrival_refresh: bool,
    /// The segment to persist through the backend once no user action is out.
    pending_segment_save: Option<MasternodesSegment>,
}

#[cfg(test)]
impl MasternodesScreen {
    /// Return card headings in the same order shown by the grid and node pill.
    pub(crate) fn node_headings_for_test(&self) -> Vec<String> {
        self.nodes
            .iter()
            .map(|node| card_heading(node.alias.as_deref(), &node.node_id_short))
            .collect()
    }

    /// Return each card's rendered DPNS status line, in grid order.
    pub(crate) fn dpns_status_lines_for_test(&self) -> Vec<String> {
        self.nodes
            .iter()
            .map(|node| crate::ui::masternodes::card::dpns_status_line(node.contest_summary))
            .collect()
    }
}

impl MasternodesScreen {
    /// Construct the Masternodes screen. Follows the project convention:
    /// constructors handle errors internally and return `Self` (degraded to an
    /// empty list if the read fails; the empty state renders).
    pub fn new(app_context: &Arc<AppContext>) -> Self {
        let mut screen = Self {
            app_context: app_context.clone(),
            nodes: Vec::new(),
            view: MasternodesView::List,
            pending_load: None,
            pending_removals: BTreeSet::new(),
            segment: opening_masternodes_segment(
                0,
                app_context.masternodes_last_segment().unwrap_or_default(),
            ),
            votes: DPNSScreen::new(app_context, VotesView::ToDecide),
            emergency_switches: EmergencySwitchesView::new(app_context),
            contests_arrival_refresh: false,
            pending_segment_save: None,
        };
        screen.reload();
        screen
    }

    /// The visible segment.
    pub fn segment(&self) -> MasternodesSegment {
        self.segment
    }

    /// The voting workspace, for routing vote results while this screen is hidden.
    pub fn votes_mut(&mut self) -> &mut DPNSScreen {
        &mut self.votes
    }

    /// Show `segment` and remember it as the last-used one on this network.
    pub fn select_segment(&mut self, segment: MasternodesSegment) {
        if segment == MasternodesSegment::Votes && self.segment != segment {
            self.votes.refresh_on_arrival();
            self.contests_arrival_refresh = true;
        }
        if segment == MasternodesSegment::EmergencySwitches && self.segment != segment {
            self.emergency_switches.arrive();
        }
        if segment != self.segment {
            if self.segment == MasternodesSegment::Nodes
                && let MasternodesView::Detail(detail) = &mut self.view
            {
                detail.collapse_danger_zone();
            }
            self.votes.release_list_focus();
        }
        self.segment = segment;
        self.pending_segment_save = Some(segment);
    }

    /// Open Masternodes ▸ Votes on `view`.
    pub fn open_votes(&mut self, view: VotesView) {
        self.select_segment(MasternodesSegment::Votes);
        self.votes.view = view;
    }

    /// Contests needing a decision plus unresolved targets, for the nav badge
    /// and the opening segment.
    fn attention_count(&self) -> usize {
        self.app_context.dpns_vote_attention().badge_count()
    }

    fn render_segment_header(&mut self, ui: &mut egui::Ui) {
        let attention = self.attention_count();
        ui.horizontal(|ui| {
            let votes_label = if attention > 0 {
                format!("Votes ({attention})")
            } else {
                "Votes".to_owned()
            };
            // Features paused or off, from a fresh read only; no count when
            // there is none, so a fresh zero reads differently from unknown.
            let switches_label = match self
                .emergency_switches
                .incident_count(crate::utils::time::now_ms())
            {
                Some(stopped) => format!("Emergency switches ({stopped})"),
                None => "Emergency switches".to_owned(),
            };
            for (segment, label) in [
                (MasternodesSegment::Votes, votes_label),
                (MasternodesSegment::Nodes, "Nodes".to_owned()),
                (MasternodesSegment::EmergencySwitches, switches_label),
            ] {
                if ui
                    .selectable_label(self.segment == segment, label)
                    .clicked()
                    && self.segment != segment
                {
                    self.select_segment(segment);
                }
            }
        });
        ui.add_space(8.0);
    }

    /// Re-read the loaded masternode/evonode identities and their DPNS contest
    /// summaries from the local store. A read failure degrades to an empty list
    /// rather than surfacing a technical error — the empty state is a safe,
    /// meaningful fallback.
    fn reload(&mut self) {
        let identities = self
            .app_context
            .load_local_masternode_identities()
            .unwrap_or_default();

        self.nodes = identities
            .into_iter()
            .map(|qi| {
                let node_id = qi.identity.id();
                let node_id_short = crate::model::identity_name::masternode_label(node_id, None);
                NodeCardData {
                    node_id,
                    node_id_short,
                    alias: qi.alias.clone(),
                    balance_credits: qi.identity.balance(),
                    node_type: qi.identity_type,
                    key_presence: qi.masternode_key_presence(),
                    has_voter_id: qi.associated_voter_identity.is_some(),
                    contest_summary: MasternodeContestSummary::default(),
                    status: qi.status,
                }
            })
            .collect();
        self.nodes.sort_by_key(|node| {
            card_heading(node.alias.as_deref(), &node.node_id_short).to_lowercase()
        });
        self.refresh_contest_summaries();
    }

    /// Votes are cached under the node's ProTxHash. Read all eligible cards in one batch.
    fn refresh_contest_summaries(&mut self) {
        let ids = self
            .nodes
            .iter()
            .filter(|node| node.has_voter_id)
            .map(|node| node.node_id)
            .collect::<Vec<_>>();
        let summaries = self
            .app_context
            .masternode_contest_summaries(&ids)
            .unwrap_or_default();
        for node in self.nodes.iter_mut().filter(|node| node.has_voter_id) {
            node.contest_summary = summaries
                .get(&node.node_id)
                .copied()
                .unwrap_or_else(MasternodeContestSummary::unavailable);
        }
    }

    /// Settle the submitted load against the phase its own task reported, and
    /// release the gate once that load is finished. The single place this screen
    /// decides a load is over — the load is not a dispatched task, so its result
    /// and error callbacks fire only while this is the visible screen (see
    /// `app/request_routing.rs`), and a load that ran while the user was
    /// elsewhere is settled here, on the next arrival.
    ///
    /// Only the phase decides. Neither of the tempting proxies is sound: a load is
    /// outstanding from the moment it is dispatched, before its task claims the
    /// identity, and a *persisted node* does not mean success — the load inserts
    /// the node before sealing its keys, so a failed seal leaves the node stored
    /// by a load that errored. A failed load therefore keeps its form, and every
    /// field in it, ready for a corrected resubmit; the error was already shown as
    /// a global banner wherever it landed.
    fn reconcile_pending_load(&mut self) {
        let Some(pending) = self.pending_load else {
            return;
        };
        let phase = self
            .app_context
            .identity_load_phase(&pending.identity_id, pending.token);
        if phase.is_some_and(IdentityLoadPhase::is_outstanding) {
            return;
        }
        self.pending_load = None;
        if phase == Some(IdentityLoadPhase::Loaded) && matches!(self.view, MasternodesView::Load(_))
        {
            self.view = MasternodesView::List;
        }
    }

    fn capture_removal_dispatch(&mut self, action: &AppAction) {
        if let AppAction::BackendTask(BackendTask::IdentityTask(IdentityTask::RemoveIdentity {
            identity_id,
        })) = action
        {
            self.pending_removals.insert(*identity_id);
        }
    }

    /// Reset the screen after a network switch. A load form or detail
    /// view left open belongs to the previous network's node — keeping it
    /// actionable would let the user submit a cross-network operation. Drop back
    /// to the List view and reload from the now-active network's local store.
    pub fn reset_for_network_change(&mut self) {
        self.view = MasternodesView::List;
        self.pending_load = None;
        self.pending_removals.clear();
        self.votes.app_context = self.app_context.clone();
        self.votes.reset_for_network_switch();
        self.emergency_switches
            .reset_for_network_change(&self.app_context);
        self.segment = opening_masternodes_segment(
            0,
            self.app_context
                .masternodes_last_segment()
                .unwrap_or_default(),
        );
        self.reload();
    }

    /// Open the node loader with the identifier and type confirmed during import.
    pub fn open_prefilled_load(&mut self, id: Identifier, node_type: IdentityType) {
        self.select_segment(MasternodesSegment::Nodes);
        self.view =
            MasternodesView::Load(Box::new(MasternodeLoadForm::new().with_node(id, node_type)));
    }

    /// Build a fresh load form, attaching the Testnet Fill-Random fixture only
    /// on Testnet (loaded once here, not per frame).
    fn new_load_form(&self) -> Box<MasternodeLoadForm> {
        let fixture = if self.app_context.network == dash_sdk::dpp::dashcore::Network::Testnet {
            crate::ui::masternodes::testnet_fixture::load_testnet_nodes()
        } else {
            None
        };
        Box::new(MasternodeLoadForm::new().with_testnet_fixture(fixture))
    }

    /// Render the centered empty state (FR-2). Returns the action produced by
    /// the primary CTA.
    fn render_empty_state(&mut self, ui: &mut egui::Ui) -> AppAction {
        let dark_mode = ui.style().visuals.dark_mode;

        ui.vertical_centered(|ui| {
            ui.add_space(48.0);
            ui.label(
                RichText::new("No masternodes loaded")
                    .size(22.0)
                    .strong()
                    .color(DashColors::text_primary(dark_mode)),
            );
            ui.add_space(12.0);
            ui.label(
                RichText::new(
                    "Load a masternode or evonode to vote on DPNS name contests and manage its \
                     owner and payout keys.",
                )
                .size(14.0)
                .color(DashColors::text_secondary(dark_mode)),
            );
            ui.add_space(20.0);
            // Gate the CTA while a load is in flight.
            if self.pending_load.is_some() {
                ui.spinner();
                ui.add_enabled(false, egui::Button::new("Loading…"));
            } else if ComponentStyles::add_primary_button(ui, "Load a masternode").clicked() {
                self.view = MasternodesView::Load(self.new_load_form());
            }
            ui.add_space(12.0);
            ui.label(
                RichText::new(
                    "Have your node's ProTxHash to hand. Keys are optional — a node loads \
                     read-only without them.",
                )
                .size(12.0)
                .color(DashColors::text_secondary(dark_mode)),
            );
            ui.add_space(48.0);
        });

        AppAction::None
    }

    /// Render the responsive card grid (FR-3). Sets `selected_node` when a card
    /// is clicked (routed to the detail view in B5a/B7).
    fn render_card_grid(&mut self, ui: &mut egui::Ui) -> AppAction {
        let available_width = ui.available_width();
        let columns = compute_column_count(available_width).max(1);
        let count = self.nodes.len();
        // Capture the clicked node id locally so the render loop only borrows
        // `self.nodes` immutably; `selected_node` is written after the loop.
        let mut clicked: Option<Identifier> = None;

        // The list takes the whole panel, not just the width of its cards: it
        // scrolls, and shows its scroll bar at the panel's edge, wherever in
        // the panel the pointer is.
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for row_start in (0..count).step_by(columns) {
                    ui.horizontal(|ui| {
                        for idx in row_start..(row_start + columns).min(count) {
                            if idx > row_start {
                                ui.add_space(GRID_GAP);
                            }
                            let node = &self.nodes[idx];
                            let card = MasternodeCard::new(
                                node.node_id.to_string(Encoding::Hex),
                                node.node_id_short.clone(),
                                node.node_type,
                                node.key_presence,
                                node.contest_summary,
                                node.status,
                            )
                            .with_alias(node.alias.clone())
                            .with_balance_credits(node.balance_credits);
                            if card.show(ui).clicked {
                                clicked = Some(node.node_id);
                            }
                        }
                    });
                    ui.add_space(GRID_GAP);
                }
            });

        if let Some(node_id) = clicked {
            self.open_detail(node_id);
        }

        AppAction::None
    }

    /// The node the page currently operates on — the one whose detail view is
    /// open. The list and load views operate on no single node.
    fn selected_node_id(&self) -> Option<Identifier> {
        match &self.view {
            MasternodesView::Detail(detail) => Some(detail.node_id()),
            MasternodesView::List | MasternodesView::Load(_) => None,
        }
    }

    /// The page's global-nav spec: a read-only wallet indicator plus a node pill
    /// listing every loaded node and showing the one in view. Derived from the
    /// page's own state each frame, which is what keeps the pill and the card
    /// grid two-way bound (FR-GLOBAL-NAV-3).
    fn nav_spec(&self) -> PageNavSpec {
        let items = self
            .nodes
            .iter()
            .map(|node| {
                node_pill_item(
                    node.node_id,
                    node.alias.as_deref(),
                    &node.node_id_short,
                    node.node_type,
                )
            })
            .collect();
        masternodes_page_nav_spec(items, self.selected_node_id(), self.wallet_association())
    }

    /// The wallet association shown for the node in view. Masternodes and
    /// evonodes are loaded from raw owner/voting/payout keys, never derived from
    /// an HD wallet on this device, so none has an owning wallet hash. Resolved
    /// through [`WalletAssociation::resolve`] so the indicator stays correct if a
    /// wallet-derived node type is ever added.
    fn wallet_association(&self) -> WalletAssociation {
        WalletAssociation::resolve(None, &[])
    }

    /// Consume the global-nav effect this page is bound to: a node picked from
    /// the node pill opens its detail view, in Nodes, whichever segment was
    /// showing. Every other effect (segment-1 navigation, a wallet switch) is
    /// already applied by the shared applier.
    fn apply_nav_effect(&mut self, effect: GlobalNavEffect) {
        if let GlobalNavEffect::SelectPageObject(node_id) = effect {
            self.open_detail(node_id);
            if self.selected_node_id() == Some(node_id) && self.segment != MasternodesSegment::Nodes
            {
                self.select_segment(MasternodesSegment::Nodes);
            }
        }
    }

    /// Whether `node_id` names something this page is currently showing: the
    /// open detail view's node, or one of the cards in the list.
    ///
    /// The attribution rule for a backend result that reaches this screen only
    /// because it is the visible one. An identity nothing on screen names —
    /// another node, or a `User` identity from the Identities section — has no
    /// row here to update and no story to tell here.
    fn shows_node(&self, node_id: Identifier) -> bool {
        match &self.view {
            MasternodesView::Detail(detail) => detail.node_id() == node_id,
            _ => self.nodes.iter().any(|node| node.node_id == node_id),
        }
    }

    /// Open the detail view for `node_id`. Loads the node's full
    /// `QualifiedIdentity` from the local store; a lookup miss leaves the list
    /// view unchanged.
    ///
    /// Returns whether the node opened: `false` when the store could not be
    /// read or holds no such node, which leaves any open view as it was.
    fn open_detail(&mut self, node_id: Identifier) -> bool {
        let Ok(identities) = self.app_context.load_local_masternode_identities() else {
            return false;
        };
        if let Some(identity) = identities
            .into_iter()
            .find(|qi| qi.identity.id() == node_id)
        {
            // An Add-voting-key merge outstanding on this same node must keep
            // gating Save across the rebuild; the fresh view cannot know of it.
            let pending_voter_key_load = match &self.view {
                MasternodesView::Detail(detail) if detail.node_id() == node_id => {
                    detail.pending_voter_key_load()
                }
                _ => None,
            };
            let mut detail = Box::new(MasternodeDetailView::new(&self.app_context, identity));
            detail.adopt_pending_voter_key_load(pending_voter_key_load);
            self.view = MasternodesView::Detail(detail);
            return true;
        }
        false
    }

    /// Render the detail view; map its outcome to navigation / a reused screen.
    fn render_detail_view(
        &mut self,
        ui: &mut egui::Ui,
        network_accent: egui::Color32,
    ) -> AppAction {
        let outcome = match &mut self.view {
            MasternodesView::Detail(detail) => detail.show(ui, network_accent),
            _ => return AppAction::None,
        };
        let action = match outcome {
            DetailOutcome::None => AppAction::None,
            DetailOutcome::Back => {
                self.view = MasternodesView::List;
                AppAction::None
            }
            DetailOutcome::Forward(action) => *action,
            DetailOutcome::VoteWithNode(node) => {
                self.view = MasternodesView::List;
                self.votes.vote_with_node(node);
                self.select_segment(MasternodesSegment::Votes);
                AppAction::None
            }
        };
        self.capture_removal_dispatch(&action);
        action
    }

    /// Render the list view: toolbar (`+ Load`, `Refresh`) + empty state or grid.
    fn render_list_view(&mut self, ui: &mut egui::Ui, network_accent: egui::Color32) -> AppAction {
        let mut inner = AppAction::None;

        // Top-right toolbar: `+ Load` (FR-4 entry) + `Refresh` (FR-7).
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ComponentStyles::add_toolbar_button(ui, "Refresh", network_accent).clicked() {
                    // Re-read the local cache immediately (optimistic) AND
                    // dispatch a network re-fetch of every loaded node plus the
                    // DPNS contests — Refresh must reach the network,
                    // not just re-read the store.
                    self.reload();
                    inner = self.refresh_from_network();
                }
                ui.add_space(8.0);
                // Gate re-entry into the load form while a load is in flight
                //, and surface a spinner so the wait is visible.
                if self.pending_load.is_some() {
                    ui.spinner();
                    ui.add_enabled(false, egui::Button::new("Loading…"));
                } else if ComponentStyles::add_toolbar_button(ui, "+ Load", network_accent)
                    .clicked()
                {
                    self.view = MasternodesView::Load(self.new_load_form());
                }
            });
        });
        ui.add_space(8.0);

        if self.nodes.is_empty() {
            inner |= self.render_empty_state(ui);
        } else {
            inner |= self.render_card_grid(ui);
        }
        inner
    }

    /// Build the network re-fetch dispatched by the list Refresh button:
    /// one `RefreshIdentity` per loaded node, plus a DPNS contests
    /// re-query so vote counts refresh too. Returns `None` when no node is
    /// loaded (nothing to refresh).
    fn refresh_from_network(&self) -> AppAction {
        let identities = self
            .app_context
            .load_local_masternode_identities()
            .unwrap_or_default();
        if identities.is_empty() {
            return AppAction::None;
        }
        let mut tasks: Vec<BackendTask> = identities
            .into_iter()
            .map(|qi| BackendTask::IdentityTask(IdentityTask::RefreshIdentity(qi)))
            .collect();
        tasks.push(BackendTask::ContestedResourceTask(
            ContestedResourceTask::QueryDPNSContests,
        ));
        AppAction::BackendTasks(tasks, BackendTasksExecutionMode::Concurrent)
    }

    /// Render the load form; map its outcome to a backend load task and return
    /// to the list on cancel or submit.
    fn render_load_view(&mut self, ui: &mut egui::Ui) -> AppAction {
        let dev_mode = self.app_context.user_role().at_least(UserRole::Power);
        let submitting = self.pending_load.is_some();
        let outcome = match &mut self.view {
            MasternodesView::Load(form) => form.show(ui, dev_mode, submitting),
            _ => return AppAction::None,
        };
        self.apply_load_outcome(outcome)
    }

    /// Apply one frame's load-form outcome: cancel returns to the list, submit
    /// dispatches the backend load.
    fn apply_load_outcome(&mut self, outcome: LoadFormOutcome) -> AppAction {
        match outcome {
            LoadFormOutcome::None => AppAction::None,
            LoadFormOutcome::Cancel => {
                // Cancel dismisses the form, not the load: a dispatched load has
                // no cooperative cancellation and keeps running. Hold the gate so
                // reopening the form cannot submit that same node a second time;
                // it clears once the load is seen to finish.
                self.view = MasternodesView::List;
                AppAction::None
            }
            LoadFormOutcome::Submit(mut input) => {
                // Gate on the identity actually submitted, not on what the form
                // shows later: every field but the Load button stays editable
                // while the load runs.
                //
                // Mark the dispatch before the task runs: a load is outstanding
                // from here, and until its task claims the identity nothing else
                // records that. Keep the form open with its fields intact
                // meanwhile — `reconcile_pending_load` settles it against the phase
                // the task reports, closing it only on a load that fully applied.
                //
                // No token means another caller is already loading this node: that
                // load owns the record, so gate on nothing and let the dispatch come
                // back with `IdentityLoadInProgress` for the banner to explain.
                self.pending_load =
                    decode_identity_id(&input.identity_id_input)
                        .ok()
                        .and_then(|identity_id| {
                            self.app_context
                                .mark_identity_load_submitted(identity_id)
                                .map(|token| PendingLoad { identity_id, token })
                        });
                // Send the token with the load, so the task claims the record this
                // screen is waiting on — and so no other load can claim it.
                input.load_token = self.pending_load.map(|pending| pending.token);
                AppAction::BackendTask(BackendTask::IdentityTask(IdentityTask::LoadIdentity(
                    *input,
                )))
            }
        }
    }
}

impl ScreenLike for MasternodesScreen {
    fn observe_backend_result(
        &mut self,
        context: &crate::backend_task::BackendTaskContext,
        result: &BackendTaskSuccessResult,
    ) {
        if crate::ui::dpns::dpns_contested_names_screen::DPNSScreen::handles_result(result) {
            self.votes
                .display_backend_task_result(context, result.clone());
        }
        // A node removed from another screen may be the one open here.
        if let BackendTaskSuccessResult::RemovedIdentities { .. } = result {
            self.apply_node_result(result.clone());
        }
    }
    fn observe_backend_error(
        &mut self,
        context: &crate::backend_task::BackendTaskContext,
        error: &crate::backend_task::error::TaskError,
    ) {
        if context.is_dpns_vote_task() {
            self.votes.display_backend_task_error(context, error);
            self.votes.display_task_error(error);
        }
    }
    fn cached_data_changed(&mut self, update: crate::backend_task::CacheUpdate) {
        use crate::backend_task::CacheDomain;
        if update.network != self.app_context.network {
            return;
        }
        if matches!(update.domain, CacheDomain::Identities | CacheDomain::All) {
            self.reload();
            self.emergency_switches.reload_nodes();
        } else if update.domain == CacheDomain::Dpns {
            self.refresh_contest_summaries();
        }
        if matches!(update.domain, CacheDomain::Dpns | CacheDomain::All) {
            self.votes.refresh();
            if let MasternodesView::Detail(detail) = &mut self.view {
                if update.domain == CacheDomain::All {
                    detail.refresh_from_store();
                } else {
                    detail.refresh_votes_from_store();
                }
            }
        }
    }
    fn accepts_legacy_recovery_result(
        &self,
        context: &crate::backend_task::BackendTaskContext,
        completed: bool,
    ) -> bool {
        match &self.view {
            MasternodesView::Detail(detail) => detail.accepts_recovery_result(context, completed),
            _ => {
                completed
                    && context.legacy_recovery_network() == Some(self.app_context.network)
                    && context
                        .legacy_recovery_identity()
                        .is_some_and(|identity_id| self.shows_node(identity_id))
            }
        }
    }
    fn refresh(&mut self) {
        self.reload();
        self.votes.refresh();
    }

    fn refresh_on_arrival(&mut self) {
        self.contests_arrival_refresh |= self.segment == MasternodesSegment::Nodes;
        self.reload();
        self.reconcile_pending_load();
        if let MasternodesView::Detail(detail) = &mut self.view {
            detail.refresh_on_arrival();
        }
        self.votes.refresh_on_arrival();
        if self.segment == MasternodesSegment::EmergencySwitches {
            self.emergency_switches.arrive();
        }
    }

    fn reset_to_root_view(&mut self) {
        if !matches!(self.view, MasternodesView::Load(_)) {
            self.view = MasternodesView::List;
        }
        self.segment = opening_masternodes_segment(
            self.attention_count(),
            self.app_context
                .masternodes_last_segment()
                .unwrap_or_default(),
        );
        self.contests_arrival_refresh |= self.segment == MasternodesSegment::Votes;
    }

    fn display_message(&mut self, message: &str, message_type: MessageType) {
        self.votes.display_message(message, message_type);
    }

    fn display_backend_task_result(
        &mut self,
        context: &crate::backend_task::BackendTaskContext,
        result: BackendTaskSuccessResult,
    ) {
        self.emergency_switches.absorb_result(context, &result);
        // Emergency switch results change no local identity or contest.
        if matches!(
            &result,
            BackendTaskSuccessResult::EmergencySwitchesRead(_)
                | BackendTaskSuccessResult::EmergencySwitchOwnVote { .. }
                | BackendTaskSuccessResult::EmergencySwitchVoted { .. }
        ) {
            return;
        }
        self.votes
            .display_backend_task_result(context, result.clone());
        self.apply_node_result(result);
    }

    /// A read of an evonode's own vote that a refresh or a vote replaced fails
    /// quietly: the read that replaced it reports.
    fn should_suppress_backend_task_error(
        &self,
        context: &crate::backend_task::BackendTaskContext,
        _error: &crate::backend_task::error::TaskError,
    ) -> bool {
        self.emergency_switches.is_superseded(context)
    }

    /// Drop every secret the open view holds — the load form's keys and
    /// encryption password, the detail view's unsubmitted voting key. This screen
    /// is a root screen: it lives for the whole process, so nothing else would
    /// ever zeroize them, and a failed load deliberately keeps its form (and its
    /// fields) for a corrected resubmit.
    ///
    /// Unconditional, in-flight load or not. The load's own copy of the submitted
    /// input already travelled with the task, and a load that fails while the user
    /// is elsewhere is exactly the case that would otherwise strand plaintext keys
    /// on a screen nobody is looking at. What survives is what is tedious to
    /// re-enter and secret to nobody: ProTxHash, alias, node type.
    fn on_leave(&mut self) {
        match &mut self.view {
            MasternodesView::Load(form) => form.clear_secrets(),
            MasternodesView::Detail(detail) => detail.clear_secrets(),
            MasternodesView::List => {}
        }
    }

    fn display_task_result(&mut self, result: crate::backend_task::BackendTaskSuccessResult) {
        self.votes.display_task_result(result.clone());
        self.apply_node_result(result);
    }

    fn display_task_error(&mut self, error: &crate::backend_task::error::TaskError) -> bool {
        // A failing load reports `Failed` before its error reaches the UI, so
        // settling here re-enables the still-open form's submit button (the Load
        // view is untouched, so every entered field survives for correction).
        // An error from some other task — a detail-view vote, a refresh — leaves
        // this load's phase outstanding and the gate held. The voting panel
        // decides whether the global banner is suppressed.
        self.reconcile_pending_load();
        self.votes.display_task_error(error)
    }

    /// End the open detail view's recovery operation only when the failure is
    /// that operation's own. A failed restore returns to its offer so the user
    /// can correct a mistyped identity password and press Restore again; any
    /// other task's error — which reaches this screen simply because it is
    /// visible — must leave a running restore in flight.
    fn display_backend_task_error(
        &mut self,
        context: &crate::backend_task::BackendTaskContext,
        error: &crate::backend_task::error::TaskError,
    ) {
        self.emergency_switches.absorb_error(context);
        self.votes.display_backend_task_error(context, error);
        if let MasternodesView::Detail(detail) = &mut self.view {
            detail.absorb_recovery_error(context);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> AppAction {
        let (mut action, effect) =
            add_top_panel_with_global_nav_capturing(ui, &self.app_context, self.nav_spec(), vec![]);
        self.apply_nav_effect(effect);

        action |= add_left_panel(ui, &self.app_context, RootScreenType::RootScreenMasternodes);

        let network_accent =
            DashColors::network_accent(self.app_context.network, ui.style().visuals.dark_mode);
        // A click in the top or left panel this frame, such as navigation,
        // must not be replaced by an automatic read of the switches.
        let no_panel_action = action == AppAction::None;

        action |= island_central_panel(ui, |ui| {
            ui.set_min_width(ui.available_width());
            self.render_segment_header(ui);
            if self.segment == MasternodesSegment::Votes {
                return self.votes.ui(ui);
            }
            if self.segment == MasternodesSegment::EmergencySwitches {
                return self.emergency_switches.ui(ui, no_panel_action);
            }
            let mut action = AppAction::None;
            match self.view {
                MasternodesView::Load(_) => action |= self.render_load_view(ui),
                MasternodesView::Detail(_) => action |= self.render_detail_view(ui, network_accent),
                MasternodesView::List => action |= self.render_list_view(ui, network_accent),
            }
            action
        });
        // Never displace a user action; a refresh deferred here runs next frame.
        if action == AppAction::None && self.contests_arrival_refresh {
            let now = crate::utils::time::now_ms();
            let completed_at = self.app_context.dpns_contests_refreshed_at_ms();
            if self.segment == MasternodesSegment::Votes {
                self.contests_arrival_refresh = false;
                if background_refresh_due(completed_at, None, now, ARRIVAL_REFRESH_MIN_GAP) {
                    action = AppAction::BackendTask(BackendTask::ContestedResourceTask(
                        ContestedResourceTask::QueryDPNSContests,
                    ));
                }
            } else if !self.app_context.dpns_contest_refresh_running()
                && background_refresh_due(
                    completed_at,
                    self.app_context.dpns_refresh_dispatched_at_ms(),
                    now,
                    ARRIVAL_REFRESH_MIN_GAP,
                )
            {
                self.contests_arrival_refresh = false;
                self.app_context.mark_dpns_refresh_dispatched(now);
                action = AppAction::BackendTaskWithContext {
                    task: BackendTask::ContestedResourceTask(
                        ContestedResourceTask::RefreshContestsInBackground,
                    ),
                    context: crate::backend_task::BackendTaskContext::DpnsBackgroundRefresh {
                        network: self.app_context.network,
                    },
                };
            } else {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_secs(1));
            }
        }
        if self.votes.take_load_node_request() {
            self.select_segment(MasternodesSegment::Nodes);
            if self.pending_load.is_none() {
                self.view = MasternodesView::Load(self.new_load_form());
            }
        }
        if let Some(request) = self.emergency_switches.take_node_request() {
            self.apply_emergency_node_request(request);
        }
        if action == AppAction::None
            && let Some(segment) = self.pending_segment_save.take()
        {
            action = AppAction::BackendTask(BackendTask::ContestedResourceTask(
                ContestedResourceTask::SaveDpnsVotingPreference(
                    DpnsVotingPreference::MasternodesSegment(segment),
                ),
            ));
        }

        action
    }
}

impl MasternodesScreen {
    /// Act on what the Emergency switches segment asked of Nodes.
    fn apply_emergency_node_request(&mut self, request: NodeRequest) {
        match request {
            NodeRequest::LoadEvonode => {
                self.select_segment(MasternodesSegment::Nodes);
                if self.pending_load.is_none() {
                    let form = *self.new_load_form();
                    self.view =
                        MasternodesView::Load(Box::new(form.with_node_type(IdentityType::Evonode)));
                }
            }
            NodeRequest::AddVotingKey(node_id) => {
                // Move to Nodes only when this request opened the node there;
                // otherwise say so and stay on Emergency switches. A detail
                // view of the same node left open earlier does not count.
                if self.open_detail(node_id) {
                    self.select_segment(MasternodesSegment::Nodes);
                } else {
                    MessageBanner::set_global(
                        self.app_context.egui_ctx(),
                        "Could not open this evonode. Try again, and restart Dash Evo Tool if this keeps happening.",
                        MessageType::Error,
                    );
                }
            }
        }
    }

    /// Apply a task result to the node list and the open detail view.
    fn apply_node_result(&mut self, result: BackendTaskSuccessResult) {
        match result {
            // A recovery preview changed nothing in the store, so it is routed
            // into the open detail view instead of reloading and re-opening it.
            // Re-opening would rebuild the view, re-dispatch its check, and
            // never settle.
            BackendTaskSuccessResult::LegacyRecoveryCandidates { .. } => {
                let ctx = self.app_context.egui_ctx().clone();
                if let MasternodesView::Detail(detail) = &mut self.view {
                    detail.absorb_recovery_result(&ctx, &result);
                }
                return;
            }
            // Only this node's completed restore re-arms recovery and refreshes its data.
            BackendTaskSuccessResult::LegacyRecoveryCompleted {
                identity_id,
                ref applied,
                ..
            } => {
                if !self.shows_node(identity_id) {
                    return;
                }
                let ctx = self.app_context.egui_ctx();
                if let MasternodesView::Detail(detail) = &mut self.view {
                    detail.absorb_recovery_result(ctx, &result);
                } else {
                    MessageBanner::set_global(
                        ctx,
                        completion_message(!applied.is_empty()),
                        MessageType::Success,
                    );
                }
            }
            BackendTaskSuccessResult::RemovedIdentities {
                network,
                identity_ids,
                ..
            } => {
                if network != self.app_context.network {
                    return;
                }
                let removes_open_node = matches!(
                    &self.view,
                    MasternodesView::Detail(detail) if identity_ids.contains(&detail.node_id())
                );
                let answers_this_screen = identity_ids
                    .iter()
                    .any(|identity_id| self.pending_removals.contains(identity_id));
                self.pending_removals
                    .retain(|id| !identity_ids.contains(id));
                if !removes_open_node && !answers_this_screen {
                    return;
                }

                if removes_open_node {
                    self.view = MasternodesView::List;
                }
                self.reload();
                return;
            }
            _ => {}
        }
        self.reload();
        // Settle the submitted load against the phase its task reported. This
        // screen also receives detail-view results (voting, RefreshIdentity) and
        // another screen's load result, so the gate must never turn on "a result
        // arrived" — only on this load's own reported outcome.
        self.reconcile_pending_load();
        // An open detail view was built from records a finished task may have
        // rewritten, so re-read it — in place. Re-opening it would rebuild it,
        // and undispatched results reach whichever screen is visible: a result
        // this page never asked for would then take away an `Add voting key` prompt the
        // user is still typing into, along with the key in it.
        if let MasternodesView::Detail(detail) = &mut self.view {
            detail.refresh_from_store();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::TaskResult;
    use crate::app_dir::ensure_env_file;
    use crate::backend_task::BackendTaskContext;
    use crate::backend_task::identity::IdentityInputToLoad;
    use crate::context::connection_status::ConnectionStatus;
    use crate::context::test_support::identity_public_key;
    use crate::database::test_helpers::create_database_at_path;
    use crate::model::qualified_identity::QualifiedIdentity;
    use crate::model::qualified_identity::encrypted_key_storage::KeyStorage;
    use crate::utils::egui_mpsc::SenderAsync;
    use crate::utils::tasks::TaskManager;
    use dash_sdk::dpp::dashcore::Network;
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::dpp::voting::vote_choices::resource_vote_choice::ResourceVoteChoice;
    use dash_sdk::platform::Identifier;
    use std::collections::BTreeMap;

    /// Build an offline, wallet-backend-wired `AppContext` (no network I/O).
    async fn offline_ctx() -> (Arc<AppContext>, tempfile::TempDir) {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let data_dir = temp_dir.path().to_path_buf();
        ensure_env_file(&data_dir).expect("write .env");
        let db = Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("db"));
        let app_kv = AppContext::open_app_kv(&data_dir).expect("app kv");
        let secret_store = AppContext::open_secret_store(&data_dir).expect("secret store");
        let ctx = AppContext::new(
            data_dir,
            Network::Testnet,
            db,
            Arc::new(TaskManager::new()),
            Arc::new(ConnectionStatus::new()),
            egui::Context::default(),
            app_kv,
            secret_store,
            crate::model::user_role::UserRoleCell::default(),
        )
        .expect("offline testnet AppContext::new");
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
        ctx.ensure_wallet_backend(sender)
            .await
            .expect("wire wallet backend offline");
        (ctx, temp_dir)
    }

    fn seed_masternode(ctx: &Arc<AppContext>, byte: u8, alias: Option<&str>) {
        let pv = PlatformVersion::latest();
        let identity = Identity::create_basic_identity(Identifier::from([byte; 32]), pv)
            .expect("basic identity");
        let qi = QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::Masternode,
            alias: alias.map(str::to_owned),
            private_keys: KeyStorage::default(),
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: BTreeMap::new(),
            status: IdentityStatus::PendingCreation,
            network: ctx.network(),
        };
        ctx.insert_local_qualified_identity(&qi, &None)
            .expect("seed masternode");
    }

    /// Seed a masternode carrying an associated voter identity — the state that
    /// lets it cast a DPNS vote. Returns the node's own id, which is also the
    /// ProTxHash its votes are published and cached under.
    fn seed_masternode_with_voter(ctx: &Arc<AppContext>, byte: u8, alias: &str) -> Identifier {
        let pv = PlatformVersion::latest();
        let node_id = Identifier::from([byte; 32]);
        let voter_identity =
            Identity::create_basic_identity(Identifier::from([byte ^ 0xFF; 32]), pv)
                .expect("voter identity");
        let voter_key = dash_sdk::platform::IdentityPublicKey::random_key(1, Some(1), pv);
        let qi = QualifiedIdentity {
            identity: Identity::create_basic_identity(node_id, pv).expect("basic identity"),
            associated_voter_identity: Some((voter_identity, voter_key)),
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::Masternode,
            alias: Some(alias.to_owned()),
            private_keys: KeyStorage::default(),
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: BTreeMap::new(),
            status: IdentityStatus::PendingCreation,
            network: ctx.network(),
        };
        ctx.insert_local_qualified_identity(&qi, &None)
            .expect("seed masternode with voter");
        node_id
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn votes_arrivals_keep_visible_refresh_and_completion_only_throttle() {
        let (ctx, _tmp) = offline_ctx().await;
        let mut harness = crate::test_support::harness_builder_with_app_fonts()
            .with_size(egui::vec2(1280.0, 800.0))
            .build_ui_state(
                |ui, state: &mut (MasternodesScreen, usize)| {
                    if matches!(
                        state.0.ui(ui),
                        AppAction::BackendTask(BackendTask::ContestedResourceTask(
                            ContestedResourceTask::QueryDPNSContests
                        ))
                    ) {
                        state.1 += 1;
                    }
                },
                (MasternodesScreen::new(&ctx), 0),
            );
        // A recent background attempt must not throttle the visible Votes refresh.
        ctx.mark_dpns_refresh_dispatched(crate::utils::time::now_ms());
        harness
            .state_mut()
            .0
            .select_segment(MasternodesSegment::Votes);
        harness.run_steps(3);
        assert_eq!(
            harness.state().1,
            1,
            "switching to Votes must dispatch a visible refresh"
        );
        harness.state_mut().0.refresh_on_arrival();
        harness.run_steps(3);
        assert_eq!(
            harness.state().1,
            1,
            "returning from a pushed screen does not start a visible Votes refresh"
        );
        ctx.set_masternodes_last_segment(MasternodesSegment::Votes)
            .unwrap();
        harness.state_mut().0.reset_to_root_view();
        harness.state_mut().0.refresh_on_arrival();
        harness.run_steps(3);
        assert_eq!(harness.state().1, 2, "root navigation refreshes Votes");
        ctx.mark_dpns_contests_refreshed();
        harness.state_mut().0.reset_to_root_view();
        harness.state_mut().0.refresh_on_arrival();
        harness.run_steps(3);
        assert_eq!(
            harness.state().1,
            2,
            "a recent completion must throttle Votes arrivals"
        );
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn contest_arrival_throttle_expires_and_resets_for_a_new_network() {
        let (ctx, _tmp) = offline_ctx().await;
        let mut harness = crate::test_support::harness_builder_with_app_fonts()
            .with_size(egui::vec2(1280.0, 800.0))
            .build_ui_state(
                |ui, state: &mut (MasternodesScreen, usize)| {
                    if matches!(
                        state.0.ui(ui),
                        AppAction::BackendTaskWithContext {
                            task: BackendTask::ContestedResourceTask(
                                ContestedResourceTask::RefreshContestsInBackground
                            ),
                            ..
                        }
                    ) {
                        state.1 += 1;
                    }
                },
                (MasternodesScreen::new(&ctx), 0),
            );
        harness.state_mut().0.refresh_on_arrival();
        harness.run_steps(3);
        assert_eq!(harness.state().1, 1, "never fetched: refresh immediately");

        harness.state_mut().0.refresh_on_arrival();
        harness.run_steps(3);
        assert_eq!(harness.state().1, 1, "defer this arrival during cooldown");
        ctx.mark_dpns_refresh_dispatched(crate::utils::time::now_ms() - 60_001);
        harness.run_steps(3);
        assert_eq!(
            harness.state().1,
            2,
            "an old attempt must not delay arrival"
        );

        ctx.mark_dpns_contests_refreshed();
        harness.state_mut().0.refresh_on_arrival();
        harness.run_steps(3);
        assert_eq!(harness.state().1, 2, "reuse a recently completed refresh");

        let (next_ctx, _next_tmp) = offline_ctx().await;
        harness.state_mut().0.app_context = next_ctx.clone();
        harness.state_mut().0.reset_for_network_change();
        harness.state_mut().0.refresh_on_arrival();
        harness.run_steps(3);
        assert_eq!(
            harness.state().1,
            3,
            "another network must not inherit the throttle"
        );
        ctx.wallet_backend().unwrap().shutdown().await;
        next_ctx.wallet_backend().unwrap().shutdown().await;
    }

    /// A vote a node cast resolves on that node's own card.
    ///
    /// The card reads the proved-vote cache, which is keyed by the id the vote
    /// was published under — the node's ProTxHash, never the separate
    /// `associated_voter_identity` record. The vote is written here through the
    /// production writer, so this asserts reader/writer agreement rather than
    /// restating either side: keying the read on anything else can only miss,
    /// and a miss is reported as the permanent "Checking" line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cast_vote_resolves_on_the_card_of_the_node_that_cast_it() {
        let (ctx, _tmp) = offline_ctx().await;
        let node_id = seed_masternode_with_voter(&ctx, 0x55, "voting-node");
        ctx.seed_dpns_contest_for_test("alpha", None, false);
        let poll_id = ctx.dpns_vote_poll_id("alpha").expect("DPNS vote poll id");
        ctx.cache_confirmed_dpns_vote(node_id, poll_id, ResourceVoteChoice::Lock)
            .expect("cache the confirmed vote");

        let screen = MasternodesScreen::new(&ctx);

        assert_eq!(
            screen.dpns_status_lines_for_test(),
            vec!["Votes cast in all active contests".to_string()],
            "the card must report the vote this node cast, not stay on \"Checking\"",
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dpns_cache_refresh_updates_existing_node_cards() {
        let (ctx, _tmp) = offline_ctx().await;
        let node = seed_masternode_with_voter(&ctx, 0x55, "voting-node");
        let mut screen = MasternodesScreen::new(&ctx);
        assert_eq!(screen.dpns_status_lines_for_test(), ["No open contests"]);
        ctx.seed_dpns_contest_for_test("alpha", None, false);
        let poll = ctx.dpns_vote_poll_id("alpha").unwrap();
        ctx.cache_confirmed_dpns_vote(node, poll, ResourceVoteChoice::Lock)
            .unwrap();
        screen.cached_data_changed(crate::backend_task::CacheUpdate {
            network: ctx.network,
            domain: crate::backend_task::CacheDomain::Dpns,
        });
        assert_eq!(
            screen.dpns_status_lines_for_test(),
            ["Votes cast in all active contests"]
        );
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    /// Picking a segment never writes storage from the UI: the choice is
    /// persisted through a backend task once no user action is pending.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn segment_choice_is_saved_through_a_backend_task() {
        let (ctx, _tmp) = offline_ctx().await;
        let mut screen = MasternodesScreen::new(&ctx);
        let before = ctx.masternodes_last_segment().unwrap();
        let other = if before == Some(MasternodesSegment::Votes) {
            MasternodesSegment::Nodes
        } else {
            MasternodesSegment::Votes
        };
        screen.select_segment(other);
        assert_eq!(ctx.masternodes_last_segment().unwrap(), before);
        assert_eq!(screen.pending_segment_save, Some(other));
        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// A node with no voting key can vote in nothing, so its card carries the
    /// empty summary instead of a contest count it could never act on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_node_without_a_voting_key_gets_the_empty_dpns_summary() {
        let (ctx, _tmp) = offline_ctx().await;
        seed_masternode(&ctx, 0x66, Some("read-only-node"));
        ctx.seed_dpns_contest_for_test("alpha", None, false);

        let screen = MasternodesScreen::new(&ctx);

        assert_eq!(
            screen.dpns_status_lines_for_test(),
            vec!["No open contests".to_string()],
            "a node that cannot vote must not be summarised against open contests",
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nodes_are_sorted_case_insensitively_by_display_heading() {
        let (ctx, _tmp) = offline_ctx().await;
        seed_masternode(&ctx, 0x11, Some("Zulu"));
        seed_masternode(&ctx, 0x22, Some("alpha"));
        seed_masternode(&ctx, 0x44, None);

        let fallback_heading =
            crate::model::identity_name::masternode_label(Identifier::from([0x44; 32]), None);
        let screen = MasternodesScreen::new(&ctx);

        assert_eq!(
            screen.node_headings_for_test(),
            vec![fallback_heading, "alpha".to_string(), "Zulu".to_string()]
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// The list Refresh builds one `RefreshIdentity` per loaded node plus a
    /// single trailing `QueryDPNSContests`, and yields `None` when no node is
    /// loaded (nothing to refresh).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_from_network_builds_per_node_refresh_plus_contest_requery() {
        let (ctx, _tmp) = offline_ctx().await;

        // No nodes loaded → nothing to refresh.
        let screen = MasternodesScreen::new(&ctx);
        assert!(
            matches!(screen.refresh_from_network(), AppAction::None),
            "an empty node list must produce no refresh task"
        );

        // Two nodes loaded → two RefreshIdentity + one trailing QueryDPNSContests.
        seed_masternode(&ctx, 0x11, None);
        seed_masternode(&ctx, 0x22, None);
        let screen = MasternodesScreen::new(&ctx);
        let AppAction::BackendTasks(tasks, mode) = screen.refresh_from_network() else {
            panic!("expected BackendTasks");
        };
        assert!(matches!(mode, BackendTasksExecutionMode::Concurrent));
        assert_eq!(tasks.len(), 3, "two node refreshes + one contest re-query");
        let refreshes = tasks
            .iter()
            .filter(|t| {
                matches!(
                    t,
                    BackendTask::IdentityTask(IdentityTask::RefreshIdentity(_))
                )
            })
            .count();
        assert_eq!(refreshes, 2, "one RefreshIdentity per loaded node");
        assert!(
            matches!(
                tasks.last(),
                Some(BackendTask::ContestedResourceTask(
                    ContestedResourceTask::QueryDPNSContests
                ))
            ),
            "the contest re-query must be the trailing task",
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// FR-GLOBAL-NAV-3 — the node pill is two-way bound with the page: opening a
    /// node (what a card click does) puts it on the pill, and picking a node
    /// from the pill opens its detail view. The pill lists every loaded node.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn node_pill_is_two_way_bound_with_the_detail_view() {
        let (ctx, _tmp) = offline_ctx().await;
        seed_masternode(&ctx, 0x11, None);
        seed_masternode(&ctx, 0x22, None);
        let mut screen = MasternodesScreen::new(&ctx);

        // On the grid, no node is in view: the pill offers both, selects none.
        let (scope, consumption) = screen
            .nav_spec()
            .identity_pill()
            .cloned()
            .expect("node pill");
        assert!(consumption.is_consumed(), "the node pill is interactive");
        assert!(scope.is_page_scoped(), "a node is never the app identity");
        assert_eq!(scope.page_scoped_selection(), None);

        // Grid → pill: opening a node's detail view puts it on the pill.
        let node = Identifier::from([0x22; 32]);
        screen.open_detail(node);
        assert!(matches!(screen.view, MasternodesView::Detail(_)));
        assert_eq!(
            screen
                .nav_spec()
                .identity_pill()
                .expect("node pill")
                .0
                .page_scoped_selection(),
            Some(node),
            "the node in view must show on the pill",
        );

        // Pill → grid: picking the other node opens that node's detail view,
        // in Nodes even while another segment is showing.
        screen.select_segment(MasternodesSegment::EmergencySwitches);
        let other = Identifier::from([0x11; 32]);
        screen.apply_nav_effect(GlobalNavEffect::SelectPageObject(other));
        let MasternodesView::Detail(detail) = &screen.view else {
            panic!("picking a node from the pill must open its detail view");
        };
        assert_eq!(detail.node_id(), other);
        assert_eq!(
            screen.segment(),
            MasternodesSegment::Nodes,
            "the picked node's detail view must be the one in view"
        );

        // A wallet switch is the shared applier's business — it must not move
        // the page off the node in view.
        screen.apply_nav_effect(GlobalNavEffect::SwitchWallet([0u8; 32]));
        assert_eq!(screen.selected_node_id(), Some(other));

        // Leaving the detail view clears the pill's selection.
        screen.view = MasternodesView::List;
        assert_eq!(screen.selected_node_id(), None);

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// "Add its current voting key" moves to Nodes only when it opened the
    /// node: a detail view of that node left open earlier, with the node no
    /// longer readable, keeps the operator on Emergency switches.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adding_a_voting_key_moves_to_nodes_only_when_the_node_opens() {
        let (ctx, _tmp) = offline_ctx().await;
        seed_masternode(&ctx, 0x11, None);
        seed_masternode(&ctx, 0x22, None);
        let mut screen = MasternodesScreen::new(&ctx);
        let gone = Identifier::from([0x22; 32]);
        assert!(screen.open_detail(gone));
        ctx.delete_local_qualified_identity(&gone)
            .expect("remove the node");
        screen.select_segment(MasternodesSegment::EmergencySwitches);

        screen.apply_emergency_node_request(NodeRequest::AddVotingKey(gone));
        assert_eq!(
            screen.segment(),
            MasternodesSegment::EmergencySwitches,
            "a node that did not open keeps the operator where they were"
        );

        let present = Identifier::from([0x11; 32]);
        screen.apply_emergency_node_request(NodeRequest::AddVotingKey(present));
        assert_eq!(screen.segment(), MasternodesSegment::Nodes);
        assert_eq!(screen.selected_node_id(), Some(present));

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn segment_round_trip_keeps_the_pending_voter_key_load() {
        let (ctx, _tmp) = offline_ctx().await;
        seed_masternode(&ctx, 0x23, Some("pending-node"));
        let node = Identifier::from([0x23; 32]);
        let mut screen = MasternodesScreen::new(&ctx);
        screen.open_detail(node);
        let token = ctx
            .mark_identity_load_submitted(node)
            .expect("pending load");
        let MasternodesView::Detail(detail) = &mut screen.view else {
            panic!("node detail");
        };
        detail.adopt_pending_voter_key_load(Some(token));
        screen.select_segment(MasternodesSegment::Votes);
        screen.select_segment(MasternodesSegment::Nodes);
        assert_eq!(screen.selected_node_id(), Some(node));
        let MasternodesView::Detail(detail) = &screen.view else {
            panic!("keep the detail");
        };
        assert_eq!(detail.pending_voter_key_load(), Some(token));
        assert_eq!(
            ctx.identity_load_phase(&node, token),
            Some(IdentityLoadPhase::Submitted)
        );
        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn masternode_removal_result_returns_the_screen_to_the_list() {
        let (ctx, _tmp) = offline_ctx().await;
        let node = Identifier::from([0x33; 32]);
        seed_masternode(&ctx, 0x33, None);
        let mut screen = MasternodesScreen::new(&ctx);
        screen.open_detail(node);
        assert!(matches!(screen.view, MasternodesView::Detail(_)));

        ctx.delete_local_qualified_identity(&node)
            .expect("the backend task removed the node before returning its result");
        screen.display_task_result(BackendTaskSuccessResult::RemovedIdentities {
            network: ctx.network,
            identity_ids: vec![node],
            associated_cleanup_failed: false,
            local_data_cleanup_failed: false,
            cleanup_deferred: false,
        });

        assert!(
            matches!(screen.view, MasternodesView::List),
            "a completed removal must close the now-stale detail view"
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn masternode_removal_result_for_another_identity_leaves_the_open_node_unchanged() {
        let (ctx, _tmp) = offline_ctx().await;
        let node = Identifier::from([0x33; 32]);
        seed_masternode(&ctx, 0x33, None);
        let mut screen = MasternodesScreen::new(&ctx);
        screen.open_detail(node);

        screen.display_task_result(BackendTaskSuccessResult::RemovedIdentities {
            network: ctx.network,
            identity_ids: vec![Identifier::from([0x77; 32])],
            associated_cleanup_failed: false,
            local_data_cleanup_failed: false,
            cleanup_deferred: false,
        });

        let MasternodesView::Detail(detail) = &screen.view else {
            panic!("another identity's removal must not close this node");
        };
        assert_eq!(detail.node_id(), node);

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn masternode_removal_result_from_another_network_preserves_the_open_node() {
        let (ctx, _tmp) = offline_ctx().await;
        let node = Identifier::from([0x33; 32]);
        seed_masternode(&ctx, 0x33, None);
        let mut screen = MasternodesScreen::new(&ctx);
        screen.open_detail(node);
        screen.display_task_result(BackendTaskSuccessResult::RemovedIdentities {
            network: Network::Mainnet,
            identity_ids: vec![node],
            associated_cleanup_failed: false,
            local_data_cleanup_failed: true,
            cleanup_deferred: true,
        });
        assert!(matches!(screen.view, MasternodesView::Detail(_)));
        assert!(ctx.is_identity_listed(&node).unwrap());
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn masternode_removal_delivery_updates_hidden_roots_and_reports_every_outcome() {
        use crate::ui::Screen;
        use crate::ui::components::message_banner::global_banner_texts;
        let (ctx, _tmp) = offline_ctx().await;
        for flags in 0..8 {
            let node = Identifier::from([0x30 + flags; 32]);
            seed_masternode(&ctx, 0x30 + flags, None);
            let mut screen = MasternodesScreen::new(&ctx);
            screen.open_detail(node);
            screen.pending_removals.insert(node);
            ctx.set_selected_identity(Some(node));
            let mut roots = BTreeMap::from([
                (
                    RootScreenType::RootScreenMasternodes,
                    Screen::MasternodesScreen(screen),
                ),
                (
                    RootScreenType::RootScreenIdentityHub,
                    Screen::IdentityHubScreen(
                        crate::ui::identity::hub_screen::IdentityHubScreen::new(&ctx),
                    ),
                ),
            ]);
            ctx.delete_local_qualified_identity(&node).unwrap();
            MessageBanner::clear_all_global(ctx.egui_ctx());
            let result = BackendTaskSuccessResult::RemovedIdentities {
                network: ctx.network,
                identity_ids: vec![node],
                associated_cleanup_failed: flags & 1 != 0,
                cleanup_deferred: flags & 2 != 0,
                local_data_cleanup_failed: flags & 4 != 0,
            };
            // Hidden roots observe the removal; the identity feedback owns the banner.
            for root in roots.values_mut() {
                root.observe_backend_result(&BackendTaskContext::Unknown, &result);
            }
            let banner = crate::ui::identity::task_feedback::show(ctx.egui_ctx(), &result).unwrap();
            let Screen::MasternodesScreen(screen) = &roots[&RootScreenType::RootScreenMasternodes]
            else {
                unreachable!()
            };
            assert!(matches!(screen.view, MasternodesView::List));
            assert!(screen.nodes.is_empty());
            assert!(screen.pending_removals.is_empty());
            assert_eq!(ctx.selected_identity_id(), None);
            let (expected, _) = crate::ui::identity::removed_identities_banner(
                flags & 1 != 0,
                flags & 2 != 0,
                flags & 4 != 0,
            );
            assert!(banner.text().unwrap().contains(expected));
            assert!(banner.text().unwrap().contains("Testnet"));
            assert_eq!(
                global_banner_texts(ctx.egui_ctx()).len(),
                1,
                "only the app publishes the outcome"
            );
        }
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn masternode_removal_delivery_reports_inactive_network_without_mutating_roots() {
        use crate::ui::Screen;
        let (ctx, _tmp) = offline_ctx().await;
        let node = Identifier::from([0x33; 32]);
        seed_masternode(&ctx, 0x33, None);
        let mut screen = MasternodesScreen::new(&ctx);
        screen.open_detail(node);
        ctx.set_selected_identity(Some(node));
        let mut roots = BTreeMap::from([
            (
                RootScreenType::RootScreenMasternodes,
                Screen::MasternodesScreen(screen),
            ),
            (
                RootScreenType::RootScreenIdentityHub,
                Screen::IdentityHubScreen(crate::ui::identity::hub_screen::IdentityHubScreen::new(
                    &ctx,
                )),
            ),
        ]);
        let result = BackendTaskSuccessResult::RemovedIdentities {
            network: Network::Mainnet,
            identity_ids: vec![node],
            associated_cleanup_failed: false,
            local_data_cleanup_failed: true,
            cleanup_deferred: true,
        };
        for root in roots.values_mut() {
            root.observe_backend_result(&BackendTaskContext::Unknown, &result);
        }
        let banner = crate::ui::identity::task_feedback::show(ctx.egui_ctx(), &result).unwrap();
        assert!(banner.text().unwrap().contains("Mainnet"));
        let Screen::MasternodesScreen(screen) = &roots[&RootScreenType::RootScreenMasternodes]
        else {
            unreachable!()
        };
        assert!(matches!(screen.view, MasternodesView::Detail(_)));
        assert_eq!(ctx.selected_identity_id(), Some(node));
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn masternode_removal_result_refreshes_after_navigating_back_to_the_list() {
        let (ctx, _tmp) = offline_ctx().await;
        let node = Identifier::from([0x33; 32]);
        seed_masternode(&ctx, 0x33, None);
        let mut screen = MasternodesScreen::new(&ctx);
        screen.open_detail(node);
        let action =
            AppAction::BackendTask(BackendTask::IdentityTask(IdentityTask::RemoveIdentity {
                identity_id: node,
            }));
        screen.capture_removal_dispatch(&action);

        screen.view = MasternodesView::List;
        ctx.delete_local_qualified_identity(&node)
            .expect("the backend task removed the node before returning its result");
        screen.display_task_result(BackendTaskSuccessResult::RemovedIdentities {
            network: ctx.network,
            identity_ids: vec![node],
            associated_cleanup_failed: false,
            local_data_cleanup_failed: false,
            cleanup_deferred: false,
        });

        assert!(screen.nodes.is_empty(), "the removed card must disappear");
        assert!(
            screen.pending_removals.is_empty(),
            "the completed removal must no longer be tracked"
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// A restore run from the pushed Key Info screen never reaches this screen —
    /// the pushed screen is on top, so it takes the result. Coming back must
    /// therefore re-read the node and re-arm its check, or the page keeps
    /// offering keys that are already back and keeps warning about a voting key
    /// it now holds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn arrival_re_reads_the_open_node_and_re_arms_its_recovery_offer() {
        use crate::model::legacy_recovery::{RecoveryItem, RecoveryItemDescriptor, RecoveryPlan};

        let (ctx, _tmp) = offline_ctx().await;
        let node = Identifier::from([0x33; 32]);
        seed_masternode(&ctx, 0x33, None);
        let mut screen = MasternodesScreen::new(&ctx);
        screen.open_detail(node);

        // The offer the node page was showing before the user opened a key.
        let MasternodesView::Detail(detail) = &mut screen.view else {
            panic!("the detail view must be open");
        };
        detail.set_recovery_plan(
            node,
            RecoveryPlan {
                items: vec![RecoveryItemDescriptor {
                    item: RecoveryItem::VoterAssociation,
                    purpose: None,
                }],
                excluded: vec![],
            },
        );
        assert!(detail.has_recovery_offer_for_test());
        assert!(
            !detail.key_presence_for_test().voting,
            "the node starts with no voting key",
        );

        // What the pushed Key Info screen's restore wrote while this screen was
        // not the one receiving results.
        store_restored_voter_association(&ctx, node);

        screen.refresh_on_arrival();

        let MasternodesView::Detail(detail) = &screen.view else {
            panic!("the detail view must still be open");
        };
        assert!(
            !detail.has_recovery_offer_for_test(),
            "the stale offer must be retired on arrival, not re-shown",
        );
        assert!(
            detail.key_presence_for_test().voting,
            "the node page must show the voting key it now holds",
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// Write the voter association a completed restore stores for `node`.
    fn store_restored_voter_association(ctx: &Arc<AppContext>, node: Identifier) {
        let mut restored = ctx
            .get_local_qualified_identity(&node)
            .expect("read the node")
            .expect("node stored");
        restored.associated_voter_identity = Some((
            Identity::create_basic_identity(
                Identifier::from([0x44; 32]),
                PlatformVersion::latest(),
            )
            .expect("voter identity"),
            identity_public_key(
                0,
                dash_sdk::dpp::identity::Purpose::VOTING,
                dash_sdk::dpp::identity::SecurityLevel::HIGH,
                dash_sdk::dpp::identity::KeyType::ECDSA_HASH160,
                dash_sdk::dpp::platform_value::BinaryData::new(vec![7u8; 20]),
            ),
        ));
        ctx.update_local_qualified_identity(&restored)
            .expect("the restore's write");
    }

    /// A restore finished for the node this page is showing reaches the list
    /// screen's `LegacyRecoveryCompleted` arm, which falls through to the
    /// in-place re-read: the open detail view must show the restored voting key
    /// without the user navigating away and back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn completed_restore_refreshes_the_open_node_in_place() {
        let (ctx, _tmp) = offline_ctx().await;
        let node = Identifier::from([0x34; 32]);
        seed_masternode(&ctx, 0x34, None);
        let mut screen = MasternodesScreen::new(&ctx);
        screen.open_detail(node);
        let MasternodesView::Detail(detail) = &screen.view else {
            panic!("the detail view must be open");
        };
        assert!(!detail.key_presence_for_test().voting);

        store_restored_voter_association(&ctx, node);
        screen.display_task_result(BackendTaskSuccessResult::LegacyRecoveryCompleted {
            identity_id: node,
            applied: vec![],
            skipped_stale: vec![],
            excluded: vec![],
        });

        let MasternodesView::Detail(detail) = &screen.view else {
            panic!("the detail view must still be open");
        };
        assert!(
            detail.key_presence_for_test().voting,
            "the node page must show the voting key its restore just wrote",
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// A restore for an identity this page is not showing lands here whenever
    /// this screen happens to be the visible one — the Key Info screen that
    /// dispatched it may have been dismissed long since. Acting on it would
    /// confirm someone else's restore over the node in view and rebuild that
    /// node's detail from a store nothing changed in.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_completion_for_a_node_not_on_screen_is_ignored() {
        use crate::model::legacy_recovery::{RecoveryItem, RecoveryItemDescriptor, RecoveryPlan};

        let (ctx, _tmp) = offline_ctx().await;
        let node = Identifier::from([0x33; 32]);
        seed_masternode(&ctx, 0x33, None);
        let mut screen = MasternodesScreen::new(&ctx);
        screen.open_detail(node);

        // The offer the node in view is showing, which its own re-open would
        // retire — so a wrongly-attributed reload is observable.
        let MasternodesView::Detail(detail) = &mut screen.view else {
            panic!("the detail view must be open");
        };
        detail.set_recovery_plan(
            node,
            RecoveryPlan {
                items: vec![RecoveryItemDescriptor {
                    item: RecoveryItem::VoterAssociation,
                    purpose: None,
                }],
                excluded: vec![],
            },
        );

        screen.display_task_result(BackendTaskSuccessResult::LegacyRecoveryCompleted {
            identity_id: Identifier::from([0x77; 32]),
            applied: vec![],
            skipped_stale: vec![],
            excluded: vec![],
        });

        let MasternodesView::Detail(detail) = &screen.view else {
            panic!("the detail view must still be open");
        };
        assert_eq!(detail.node_id(), node);
        assert!(
            detail.has_recovery_offer_for_test(),
            "another identity's completion must leave this node's offer alone",
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unrelated_success_preserves_recovery_offer_restore_and_check() {
        use crate::model::legacy_recovery::{RecoveryItem, RecoveryItemDescriptor, RecoveryPlan};

        let (ctx, _tmp) = offline_ctx().await;
        let node = Identifier::from([0x33; 32]);
        seed_masternode(&ctx, 0x33, None);
        let mut screen = MasternodesScreen::new(&ctx);
        screen.open_detail(node);
        screen.display_task_result(BackendTaskSuccessResult::LegacyRecoveryCandidates {
            identity_id: node,
            plan: RecoveryPlan {
                items: vec![RecoveryItemDescriptor {
                    item: RecoveryItem::VoterAssociation,
                    purpose: None,
                }],
                excluded: vec![],
            },
        });

        let progress = || BackendTaskSuccessResult::Progress {
            message: "Searching identities".to_string(),
            current: 1,
            total: 2,
        };
        screen.display_task_result(progress());
        let MasternodesView::Detail(detail) = &mut screen.view else {
            panic!("the detail view must remain open");
        };
        assert!(detail.has_recovery_offer_for_test());
        assert!(!detail.start_recovery_check_for_test());
        assert!(detail.start_recovery_restore_for_test());

        screen.display_task_result(progress());
        let MasternodesView::Detail(detail) = &mut screen.view else {
            panic!("the detail view must remain open");
        };
        assert!(detail.is_restoring_for_test());
        assert!(!detail.start_recovery_restore_for_test());
        assert!(!detail.start_recovery_check_for_test());

        screen.display_task_result(BackendTaskSuccessResult::LegacyRecoveryCompleted {
            identity_id: node,
            applied: vec![],
            skipped_stale: vec![],
            excluded: vec![],
        });
        let MasternodesView::Detail(detail) = &mut screen.view else {
            panic!("the detail view must remain open");
        };
        assert!(!detail.is_restoring_for_test());
        assert!(!detail.has_recovery_offer_for_test());
        assert!(detail.start_recovery_check_for_test());

        screen.display_task_result(progress());
        let MasternodesView::Detail(detail) = &mut screen.view else {
            panic!("the detail view must remain open");
        };
        assert!(!detail.start_recovery_check_for_test());

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// Regression: this screen used to end the open node's restore on ANY task
    /// error that reached it — a vote, a refresh, another node's restore. The
    /// original task still held the identity, so re-enabling Restore only led
    /// the user to an "already in progress" error. Only this node's own
    /// recovery failure may return its offer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_this_nodes_own_recovery_failure_ends_its_restore() {
        use crate::backend_task::BackendTaskContext;
        use crate::backend_task::error::TaskError;
        use crate::model::legacy_recovery::{RecoveryItem, RecoveryItemDescriptor, RecoveryPlan};

        let (ctx, _tmp) = offline_ctx().await;
        let node = Identifier::from([0x33; 32]);
        seed_masternode(&ctx, 0x33, None);
        let mut screen = MasternodesScreen::new(&ctx);
        screen.open_detail(node);

        let MasternodesView::Detail(detail) = &mut screen.view else {
            panic!("the detail view must be open");
        };
        detail.set_recovery_plan(
            node,
            RecoveryPlan {
                items: vec![RecoveryItemDescriptor {
                    item: RecoveryItem::VoterAssociation,
                    purpose: None,
                }],
                excluded: vec![],
            },
        );
        assert!(
            detail.start_recovery_restore_for_test(),
            "the offer must be restorable, or this proves nothing",
        );

        screen.refresh_on_arrival();

        let error = TaskError::IdentityNotFoundLocally;
        for unrelated in [
            BackendTaskContext::Other,
            BackendTaskContext::LegacyRecoveryRestore(Identifier::from([0x77; 32])),
        ] {
            screen.display_backend_task_error(&unrelated, &error);
            screen.display_task_error(&error);
            let MasternodesView::Detail(detail) = &screen.view else {
                panic!("the detail view must still be open");
            };
            assert!(
                detail.is_restoring_for_test(),
                "{unrelated:?} is not this node's restore, so it must stay in flight",
            );
        }

        let MasternodesView::Detail(detail) = &screen.view else {
            panic!("open detail")
        };
        let own_context = detail.recovery_context_for_test();
        screen.display_backend_task_error(&own_context, &error);
        screen.refresh_on_arrival();
        let MasternodesView::Detail(detail) = &screen.view else {
            panic!("the detail view must still be open");
        };
        assert!(
            !detail.is_restoring_for_test(),
            "this node's own restore failure must return the offer so it can be retried",
        );
        assert!(
            detail.has_recovery_offer_for_test(),
            "and the offer must survive for the retry",
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recovery_delivery_settles_hidden_operations_on_their_own_network() {
        use crate::app::deliver_legacy_recovery_result;
        use crate::backend_task::BackendTaskContext;
        use crate::backend_task::error::TaskError;
        use crate::model::legacy_recovery::{RecoveryItem, RecoveryItemDescriptor, RecoveryPlan};
        use crate::ui::Screen;

        let (ctx, _tmp) = offline_ctx().await;
        let node = Identifier::from([0x33; 32]);
        seed_masternode(&ctx, 0x33, None);
        let mut screen = MasternodesScreen::new(&ctx);
        screen.open_detail(node);
        let mut roots = BTreeMap::from([(
            RootScreenType::RootScreenMasternodes,
            Screen::MasternodesScreen(screen),
        )]);
        let mut stack = Vec::new();
        let restore = BackendTask::IdentityTask(IdentityTask::RecoverLegacyIdentityData {
            identity_id: node,
            approved: vec![],
        });
        let plan = RecoveryPlan {
            items: vec![RecoveryItemDescriptor {
                item: RecoveryItem::VoterAssociation,
                purpose: None,
            }],
            excluded: vec![],
        };

        recovery_detail(&mut roots).set_recovery_plan(node, plan.clone());
        roots
            .get_mut(&RootScreenType::RootScreenMasternodes)
            .unwrap()
            .refresh_on_arrival();
        assert!(recovery_detail(&mut roots).start_recovery_check_for_test());
        let mut candidates = TaskResult::Success {
            context: recovery_detail(&mut roots).recovery_context_for_test(),
            result: Box::new(BackendTaskSuccessResult::LegacyRecoveryCandidates {
                identity_id: node,
                plan: plan.clone(),
            }),
        };
        assert!(deliver_legacy_recovery_result(
            &mut roots,
            &mut stack,
            &candidates
        ));
        assert!(recovery_detail(&mut roots).start_recovery_restore_for_test());

        let mut second_host =
            crate::ui::state::legacy_recovery::LegacyRecoveryState::new(&ctx, node);
        second_host.offered(node, plan);
        let (_, second_context) = second_host.restore(vec![]).expect("second host restore");
        let second_error = TaskResult::Error {
            context: second_context.clone(),
            error: TaskError::IdentityNotFoundLocally,
        };
        assert!(deliver_legacy_recovery_result(
            &mut roots,
            &mut stack,
            &second_error
        ));
        assert!(recovery_detail(&mut roots).is_restoring_for_test());
        assert!(second_host.absorb_error(&second_context));
        assert!(!second_host.is_restoring());
        assert!(second_host.has_offer());

        let foreign_error = TaskResult::Error {
            context: BackendTaskContext::for_task_on(&restore, Network::Mainnet),
            error: TaskError::IdentityNotFoundLocally,
        };
        assert!(deliver_legacy_recovery_result(
            &mut roots,
            &mut stack,
            &foreign_error
        ));
        assert!(recovery_detail(&mut roots).is_restoring_for_test());

        let error = TaskResult::Error {
            context: recovery_detail(&mut roots).recovery_context_for_test(),
            error: TaskError::IdentityNotFoundLocally,
        };
        assert!(deliver_legacy_recovery_result(
            &mut roots, &mut stack, &error
        ));
        roots
            .get_mut(&RootScreenType::RootScreenMasternodes)
            .unwrap()
            .refresh_on_arrival();
        assert!(!recovery_detail(&mut roots).is_restoring_for_test());
        assert!(recovery_detail(&mut roots).has_recovery_offer_for_test());
        assert!(recovery_detail(&mut roots).start_recovery_restore_for_test());

        let mut completed = TaskResult::Success {
            context: BackendTaskContext::for_task_on(&restore, Network::Mainnet),
            result: Box::new(BackendTaskSuccessResult::LegacyRecoveryCompleted {
                identity_id: node,
                applied: vec![],
                skipped_stale: vec![],
                excluded: vec![],
            }),
        };
        assert!(deliver_legacy_recovery_result(
            &mut roots, &mut stack, &completed
        ));
        assert!(recovery_detail(&mut roots).is_restoring_for_test());
        if let TaskResult::Success { context, .. } = &mut completed {
            *context = recovery_detail(&mut roots).recovery_context_for_test();
        }
        assert!(deliver_legacy_recovery_result(
            &mut roots, &mut stack, &completed
        ));
        assert!(!recovery_detail(&mut roots).is_restoring_for_test());
        assert!(recovery_detail(&mut roots).start_recovery_check_for_test());
        roots
            .get_mut(&RootScreenType::RootScreenMasternodes)
            .unwrap()
            .refresh_on_arrival();
        assert!(!recovery_detail(&mut roots).start_recovery_check_for_test());
        if let TaskResult::Success { context, .. } = &mut candidates {
            *context = recovery_detail(&mut roots).recovery_context_for_test();
        }
        assert!(deliver_legacy_recovery_result(
            &mut roots,
            &mut stack,
            &candidates
        ));
        assert!(recovery_detail(&mut roots).has_recovery_offer_for_test());

        let Screen::MasternodesScreen(screen) = roots
            .get_mut(&RootScreenType::RootScreenMasternodes)
            .unwrap()
        else {
            panic!("masternode root")
        };
        screen.view = MasternodesView::List;
        let TaskResult::Success { context, .. } = &completed else {
            panic!("completion")
        };
        assert!(screen.accepts_legacy_recovery_result(context, true));
        assert!(deliver_legacy_recovery_result(
            &mut roots, &mut stack, &completed
        ));

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    fn recovery_detail(
        roots: &mut BTreeMap<RootScreenType, crate::ui::Screen>,
    ) -> &mut MasternodeDetailView {
        let crate::ui::Screen::MasternodesScreen(screen) = roots
            .get_mut(&RootScreenType::RootScreenMasternodes)
            .unwrap()
        else {
            panic!("masternode root");
        };
        let MasternodesView::Detail(detail) = &mut screen.view else {
            panic!("open detail");
        };
        detail
    }

    impl MasternodesScreen {
        /// The identity of the load being gated on, if any.
        fn pending_identity(&self) -> Option<Identifier> {
            self.pending_load.map(|pending| pending.identity_id)
        }
    }

    /// Drive the real submit path: open the form on `target` and apply the
    /// outcome a Load click produces, exactly as `render_load_view` would.
    fn submit_load(screen: &mut MasternodesScreen, target: Identifier) {
        let mut form = screen.new_load_form();
        form.set_pro_tx_hash_for_test(target.to_string(Encoding::Base58));
        let outcome = form.submit_for_test();
        screen.view = MasternodesView::Load(form);
        screen.apply_load_outcome(outcome);
    }

    /// Claim the identity for the load this screen dispatched, exactly as its own
    /// task does: under the token the screen is waiting on. A claim taken under any
    /// other token is a *foreign* load — the registry rejects it while this one is
    /// outstanding, and it could never report into this screen's record.
    fn claim_dispatched_load(
        ctx: &Arc<AppContext>,
        screen: &MasternodesScreen,
    ) -> crate::context::identity_load_registry::IdentityLoadGuard {
        let pending = screen.pending_load.expect("the screen dispatched a load");
        ctx.begin_identity_load(pending.identity_id, Some(pending.token))
            .expect("claim the load")
    }

    /// Point the open form at another node — every field but the Load button
    /// stays editable while a load runs.
    fn retarget_open_form(screen: &mut MasternodesScreen, target: Identifier) {
        let MasternodesView::Load(form) = &mut screen.view else {
            panic!("the load form must be open");
        };
        form.set_pro_tx_hash_for_test(target.to_string(Encoding::Base58));
    }

    fn masternode_identity(ctx: &Arc<AppContext>, id: Identifier) -> QualifiedIdentity {
        let identity =
            Identity::create_basic_identity(id, PlatformVersion::latest()).expect("basic identity");
        QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::Masternode,
            alias: None,
            private_keys: KeyStorage::default(),
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: BTreeMap::new(),
            status: IdentityStatus::PendingCreation,
            network: ctx.network(),
        }
    }

    /// Submitting gates on the identity that was submitted, and a failed load
    /// keeps the form open (fields intact) and re-enables submit; only a
    /// successful load closes the form and returns to the list.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn load_error_keeps_form_open_success_closes_it() {
        use crate::backend_task::BackendTaskSuccessResult;
        use crate::backend_task::error::TaskError;

        let (ctx, _tmp) = offline_ctx().await;
        let mut screen = MasternodesScreen::new(&ctx);

        let target = Identifier::from([0x33; 32]);
        submit_load(&mut screen, target);
        assert_eq!(
            screen.pending_identity(),
            Some(target),
            "the gate must record the submitted identity"
        );

        // The task ran and failed; it reported `Failed` before its error reached
        // the UI. The screen defers to the global banner, keeps the form open, and
        // re-enables submit.
        drop(claim_dispatched_load(&ctx, &screen));
        let handled = screen.display_task_error(&TaskError::MalformedProTxHash {
            input: "not-a-hash".to_string(),
        });
        assert!(
            !handled,
            "the global banner renders the error, not the screen"
        );
        assert!(
            matches!(screen.view, MasternodesView::Load(_)),
            "the form must stay open on error so fields can be corrected"
        );
        assert!(
            screen.pending_load.is_none(),
            "submit must re-enable after a failed load"
        );

        screen.reset_to_root_view();
        assert!(
            matches!(screen.view, MasternodesView::Load(_)),
            "root navigation must preserve a failed load form for correction"
        );

        // Resubmit, then succeed: the form closes and drops back to the list.
        submit_load(&mut screen, target);
        claim_dispatched_load(&ctx, &screen).loaded();
        screen.display_task_result(BackendTaskSuccessResult::LoadedIdentity {
            identity: masternode_identity(&ctx, target),
            warning: None,
        });
        assert!(
            matches!(screen.view, MasternodesView::List),
            "a successful load must close the form and return to the list"
        );
        assert!(
            screen.pending_load.is_none(),
            "the in-flight gate must clear on success"
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// Another screen's load result must not release this screen's gate: it
    /// belongs to a different identity, and this screen's own load is still
    /// running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn another_identitys_load_result_leaves_the_gate_locked() {
        use crate::backend_task::BackendTaskSuccessResult;

        let (ctx, _tmp) = offline_ctx().await;
        let mut screen = MasternodesScreen::new(&ctx);

        let target = Identifier::from([0x33; 32]);
        submit_load(&mut screen, target);

        screen.display_task_result(BackendTaskSuccessResult::LoadedIdentity {
            identity: masternode_identity(&ctx, Identifier::from([0x99; 32])),
            warning: None,
        });

        assert_eq!(
            screen.pending_identity(),
            Some(target),
            "only the submitted identity's own result releases the gate"
        );
        assert!(
            matches!(screen.view, MasternodesView::Load(_)),
            "the form must stay open while its own load runs"
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// Regression: a load whose result was delivered to another visible screen
    /// (task results reach only the visible screen) must still close the form on
    /// return to the tab. The load is no longer running and its node is in the
    /// store, so the form closes and the gate clears — without ever routing the
    /// result through this screen's callbacks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn arrival_reconciles_form_when_load_finished_while_away() {
        let (ctx, _tmp) = offline_ctx().await;
        let mut screen = MasternodesScreen::new(&ctx);

        let target = Identifier::from([0x33; 32]);
        submit_load(&mut screen, target);

        // The load fully applied while another screen was visible: the node landed
        // in the store and the task reported success, but this screen's
        // `display_task_result` never fired.
        let running = claim_dispatched_load(&ctx, &screen);
        seed_masternode(&ctx, 0x33, None);
        running.loaded();

        screen.refresh_on_arrival();
        assert!(
            matches!(screen.view, MasternodesView::List),
            "a load that finished while away must close the form on return"
        );
        assert!(
            screen.pending_load.is_none(),
            "the gate must clear once the loaded node is in the store"
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// Regression: while the submitted load is still running, revisiting the tab
    /// must NOT unlock the form — a second concurrent load of the same node would
    /// race the first past the duplicate check.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn arrival_keeps_form_locked_while_load_still_pending() {
        let (ctx, _tmp) = offline_ctx().await;
        let mut screen = MasternodesScreen::new(&ctx);

        let target = Identifier::from([0x44; 32]);
        submit_load(&mut screen, target);
        // The load task is running: it holds the identity's claim.
        let _running = claim_dispatched_load(&ctx, &screen);

        screen.refresh_on_arrival();
        assert!(
            matches!(screen.view, MasternodesView::Load(_)),
            "a still-pending load must keep the form open"
        );
        assert_eq!(
            screen.pending_identity(),
            Some(target),
            "the gate must stay locked so a second concurrent load cannot be submitted"
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// Regression: reconciliation must track the identity that was submitted, not
    /// whatever the still-editable form points at now. Retargeting the open form
    /// at an already-loaded node must not read as "the submitted load finished" —
    /// that would unlock the form and let the submitted node be loaded a second
    /// time, concurrently.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn arrival_tracks_the_submitted_load_not_the_edited_form() {
        let (ctx, _tmp) = offline_ctx().await;

        // `other` is already loaded; `submitted` is the node whose load is running.
        seed_masternode(&ctx, 0x66, None);
        let other = Identifier::from([0x66; 32]);
        let submitted = Identifier::from([0x55; 32]);
        let mut screen = MasternodesScreen::new(&ctx);

        submit_load(&mut screen, submitted);
        let _running = claim_dispatched_load(&ctx, &screen);
        retarget_open_form(&mut screen, other);

        screen.refresh_on_arrival();

        assert_eq!(
            screen.pending_identity(),
            Some(submitted),
            "the submitted load is still running: the gate must stay locked"
        );
        assert!(
            matches!(screen.view, MasternodesView::Load(_)),
            "retargeting the form must not close it"
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// Regression: Cancel dismisses the form, not the backend task — loads have no
    /// cooperative cancellation, so the dispatched load keeps running. Releasing
    /// the gate would let the user reopen the form and submit the same node again,
    /// racing the first load's duplicate check.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_keeps_the_gate_while_the_submitted_load_still_runs() {
        let (ctx, _tmp) = offline_ctx().await;
        let mut screen = MasternodesScreen::new(&ctx);

        let target = Identifier::from([0x77; 32]);
        submit_load(&mut screen, target);
        let _running = claim_dispatched_load(&ctx, &screen);

        screen.apply_load_outcome(LoadFormOutcome::Cancel);

        assert!(
            matches!(screen.view, MasternodesView::List),
            "Cancel must dismiss the form"
        );
        assert_eq!(
            screen.pending_identity(),
            Some(target),
            "Cancel does not cancel the task: the gate must hold until the load finishes"
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// A load that FAILED while another screen was visible leaves no trace in the
    /// store, so the store alone cannot tell it from a load still in progress. The
    /// phase the task reports can: the load is finished, so the gate releases and
    /// the form stays open with its fields intact for a corrected resubmit.
    /// Without this, the load entry points would stay disabled for the rest of the
    /// session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn arrival_releases_the_gate_when_the_load_failed_while_away() {
        let (ctx, _tmp) = offline_ctx().await;
        let mut screen = MasternodesScreen::new(&ctx);

        let target = Identifier::from([0x88; 32]);
        submit_load(&mut screen, target);

        // The load ran and failed while away; the node never landed.
        drop(claim_dispatched_load(&ctx, &screen));
        screen.refresh_on_arrival();

        assert!(
            screen.pending_load.is_none(),
            "a finished load must release the gate, whichever screen saw its error"
        );
        assert!(
            matches!(screen.view, MasternodesView::Load(_)),
            "the form stays open with its fields intact so the user can resubmit"
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// Regression: a dispatched load is outstanding from the moment it is
    /// submitted — the task only reaches its claim after it starts and validates
    /// its input. Arriving inside that window must not read "no claim yet" as
    /// "finished": releasing the gate there strands the real load, whose success
    /// can then no longer close the form.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn arrival_holds_the_gate_before_the_task_claims_the_load() {
        let (ctx, _tmp) = offline_ctx().await;
        let mut screen = MasternodesScreen::new(&ctx);

        let target = Identifier::from([0xa1; 32]);
        submit_load(&mut screen, target);

        // The task has been dispatched but has not reached its claim yet.
        screen.refresh_on_arrival();

        assert_eq!(
            screen.pending_identity(),
            Some(target),
            "a submitted load is outstanding before its task claims it"
        );
        assert!(
            matches!(screen.view, MasternodesView::Load(_)),
            "the form must stay open while the submitted load is outstanding"
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// Regression: a terminated load is not a successful one. `load_identity`
    /// inserts the node BEFORE sealing its keys, so a seal failure leaves the node
    /// in the store while the load errored. Treating "the node is present" as
    /// success closes the form and discards the user's retry state even though the
    /// keys may be unprotected or partially protected.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn arrival_does_not_read_a_persisted_node_as_a_successful_load() {
        let (ctx, _tmp) = offline_ctx().await;
        let mut screen = MasternodesScreen::new(&ctx);

        let target = Identifier::from([0xb2; 32]);
        submit_load(&mut screen, target);

        // The task ran, inserted the node, then failed while sealing its keys.
        let running = claim_dispatched_load(&ctx, &screen);
        seed_masternode(&ctx, 0xb2, None);
        drop(running);

        screen.refresh_on_arrival();

        assert!(
            screen.pending_load.is_none(),
            "a finished load must release the gate"
        );
        assert!(
            matches!(screen.view, MasternodesView::Load(_)),
            "a failed load keeps its form open for a retry, even though the node was persisted"
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// Open the load form on `target` with every secret field filled.
    fn open_form_with_secrets(screen: &mut MasternodesScreen, target: Identifier, secret: &str) {
        let mut form = screen.new_load_form();
        form.set_pro_tx_hash_for_test(target.to_string(Encoding::Base58));
        form.set_secrets_for_test(secret);
        screen.view = MasternodesView::Load(form);
    }

    /// What the open form would submit right now — the values it still holds.
    fn form_input(screen: &MasternodesScreen) -> Box<IdentityInputToLoad> {
        let MasternodesView::Load(form) = &screen.view else {
            panic!("the load form must still be open");
        };
        let LoadFormOutcome::Submit(input) = form.submit_for_test() else {
            panic!("a form holding a ProTxHash must still submit");
        };
        input
    }

    fn assert_holds_no_secrets(screen: &MasternodesScreen) {
        let input = form_input(screen);
        assert!(
            input.voting_private_key_input.is_blank(),
            "the voting key must not outlive the tab"
        );
        assert!(
            input.owner_private_key_input.is_blank(),
            "the owner key must not outlive the tab"
        );
        assert!(
            input.payout_address_private_key_input.is_blank(),
            "the payout key must not outlive the tab"
        );
        assert!(
            input.encryption_password.is_none(),
            "the encryption password must not outlive the tab"
        );
    }

    /// SEC — the Masternodes tab is a root screen: it outlives navigation. The
    /// plaintext V/O/P keys and the at-load encryption password entered into its
    /// load form must not stay resident once the user leaves the tab. The fields
    /// that are tedious to re-enter and carry no secret — ProTxHash, alias, node
    /// type — survive, so the load can be resumed on return.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn leaving_the_tab_zeroizes_the_load_forms_secrets() {
        let (ctx, _tmp) = offline_ctx().await;
        let mut screen = MasternodesScreen::new(&ctx);

        let target = Identifier::from([0xc3; 32]);
        open_form_with_secrets(&mut screen, target, "wif");

        screen.on_leave();

        assert_holds_no_secrets(&screen);
        assert_eq!(
            form_input(&screen).identity_id_input,
            target.to_string(Encoding::Base58),
            "the non-secret fields survive so the load can be resumed",
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn voting_ui_leaving_detail_clears_the_scoped_voting_key_prompt() {
        let (ctx, _tmp) = offline_ctx().await;
        let mut screen = MasternodesScreen::new(&ctx);
        let mut detail = MasternodeDetailView::new(
            &ctx,
            masternode_identity(&ctx, Identifier::from([0x45; 32])),
        );
        detail.set_voter_key_prompt_for_test("unsubmitted-test-input");
        assert!(detail.has_voter_key_prompt_for_test());
        screen.view = MasternodesView::Detail(Box::new(detail));
        screen.on_leave();
        let MasternodesView::Detail(detail) = &screen.view else {
            panic!("detail");
        };
        assert!(!detail.has_voter_key_prompt_for_test());
        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// SEC — the reported case: the user submits, navigates away while the load
    /// runs, and the load fails behind their back. The form is kept open for a
    /// corrected resubmit, so nothing else would ever drop its secrets. Leaving
    /// clears them even with the load still outstanding — the gate is unaffected,
    /// and the backend already holds its own copy of the submitted input.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn leaving_the_tab_zeroizes_secrets_of_an_outstanding_load() {
        let (ctx, _tmp) = offline_ctx().await;
        let mut screen = MasternodesScreen::new(&ctx);

        let target = Identifier::from([0xc4; 32]);
        open_form_with_secrets(&mut screen, target, "wif");
        let outcome = form_input(&screen);
        screen.apply_load_outcome(LoadFormOutcome::Submit(outcome));
        let _running = claim_dispatched_load(&ctx, &screen);

        screen.on_leave();

        assert_holds_no_secrets(&screen);
        assert_eq!(
            screen.pending_identity(),
            Some(target),
            "leaving the tab does not cancel the load: the gate must still hold",
        );

        ctx.wallet_backend().expect("backend").shutdown().await;
    }

    /// A screen with no node loaded and no detail view open has nothing to
    /// select: the pill falls back to its placeholder rather than naming a node
    /// the page is not showing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn empty_page_offers_no_nodes_on_the_pill() {
        let (ctx, _tmp) = offline_ctx().await;
        let screen = MasternodesScreen::new(&ctx);

        let (scope, _) = screen
            .nav_spec()
            .identity_pill()
            .cloned()
            .expect("node pill");
        assert_eq!(scope.page_scoped_selection(), None);

        ctx.wallet_backend().expect("backend").shutdown().await;
    }
}
