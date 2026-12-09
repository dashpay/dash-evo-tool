//! Masternode/evonode detail view (FR-5).
//!
//! Section order (header, actions, keys, danger zone, votes) is fixed by
//! design; everything above the vote rows stays pinned and only the rows scroll.
//! Each action pushes an existing screen — no parallel MN-specific
//! reimplementation (NFR-1). See `docs/ai-design/2026-07-09-masternode-page-design/`.

use crate::ui::components::styled::reveal_on_focus;
use std::sync::Arc;

use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
#[cfg(test)]
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::platform::Identifier;
use eframe::egui::collapsing_header::paint_default_icon;
use eframe::egui::{self, Color32, RichText, Ui};

#[cfg(test)]
use std::collections::BTreeMap;

use crate::app::AppAction;
use crate::backend_task::error::TaskError;
use crate::backend_task::identity::{IdentityInputToLoad, IdentityLoadMode, IdentityTask};
use crate::backend_task::{BackendTask, BackendTaskContext, BackendTaskSuccessResult};
use crate::context::AppContext;
use crate::context::identity_load_registry::{IdentityLoadPhase, IdentityLoadToken};
use crate::model::dpns_voting::operator::{ListMembership, NodeVoteRow, node_weight, time_left};
use crate::model::fee_estimation::format_credits_as_dash;
use crate::model::legacy_recovery::RecoveryItem;
use crate::model::qualified_identity::{IdentityType, MasternodeKeyPresence, QualifiedIdentity};
use crate::model::secret::Secret;
use crate::ui::components::MessageBanner;
use crate::ui::components::component_trait::Component;
use crate::ui::components::confirmation_dialog::{ConfirmationDialog, ConfirmationStatus};
use crate::ui::components::legacy_recovery_section::host_offer;
use crate::ui::components::password_input::PasswordInput;
use crate::ui::dpns::copy::{
    NOT_IN_MASTERNODE_LIST, NOT_VOTED_YET, changes_left_label, ends_in_label, voting_weight_label,
};
use crate::ui::identity::identity_picker_card::draw_type_badge;
use crate::ui::identity::identity_pill::shorten_id;
use crate::ui::identity::keys::key_info_screen::KeyInfoScreen;
use crate::ui::masternodes::card::{
    PLATFORM_IDENTITY_STATUS_TOOLTIP, platform_identity_status_label,
};
use crate::ui::masternodes::{KeyVocabulary, identity_keys, key_status_tokens, manage_keys_labels};
use crate::ui::state::legacy_recovery::LegacyRecoveryState;
use crate::ui::theme::{ComponentStyles, DashColors, ResponseExt};
use crate::ui::tokens::claim_tokens_screen::ClaimTokensScreen;
use crate::ui::tokens::tokens_screen::IdentityTokenBasicInfo;
use crate::ui::{MessageType, Screen, ScreenType};
use crate::utils::time::now_ms;
use crate::wallet_backend::IdentityKeyView;
use crate::wallet_backend::secret_seam::SecretScheme;

const REMOVE_MASTERNODE_CONFIRMATION: &str = "This removes the node and its voting identity, including their private keys, from this device. To load the node again, you need its ProTxHash and a backup of its private keys.";
const DANGER_ZONE_NOTE: &str =
    "This action affects this device only. The masternode stays on the network.";
const MISSING_VOTING_KEY_SUMMARY: &str = "This node has no voting key loaded. Open Keys to add it.";
const MISSING_VOTING_KEY: &str =
    "This node has no voting key loaded. Add its voting private key to cast votes.";
const PROTECTION_UNAVAILABLE: &str = "Key protection status is unavailable. Refresh to try again.";

/// Share of the panel the pinned area may take when the votes below it need
/// more than the rest; with fewer votes it may also take the room they leave.
const PINNED_MAX_SHARE: f32 = 0.6;

fn remove_node_action(identity_id: Identifier) -> AppAction {
    AppAction::BackendTask(BackendTask::IdentityTask(IdentityTask::RemoveIdentity {
        identity_id,
    }))
}
/// The fixed top→bottom section order. Actions must precede Keys (TC-FR5-01).
pub const SECTION_ORDER: [&str; 5] = ["Header", "Actions", "Keys", "Danger zone", "Votes"];

/// At-rest protection posture of a node's vault keys, reduced to what the detail
/// view needs: the tier label and whether an `Add password protection…` action
/// applies (only when there are unprotected vault keys to seal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtectionTier {
    /// No vault-stored keys (read-only node or resident-plaintext only).
    NoVaultKeys,
    /// At least one unprotected (Tier-1) vault key, none protected.
    Unprotected,
    /// Every vault key is password-protected (Tier-2), or a mix.
    Protected,
}

impl ProtectionTier {
    fn label(self) -> &'static str {
        match self {
            ProtectionTier::Protected => "Password protected",
            // A read-only node has nothing sealed either — "not password
            // protected" is the accurate, non-alarming description of it.
            _ => "Not password protected",
        }
    }

    /// `Add password protection…` is offered only when there are Tier-1 keys to
    /// seal (§FR-8 / NFR-4).
    fn offers_add_protection(self) -> bool {
        matches!(self, ProtectionTier::Unprotected)
    }
}

/// Outcome of rendering the detail view for one frame.
pub enum DetailOutcome {
    /// No terminal interaction this frame.
    None,
    /// Return to the card list (`‹ All masternodes`).
    Back,
    /// Push a reused screen / navigate. Boxed because `AppAction` is large.
    Forward(Box<AppAction>),
    /// Open Votes with this node as the session's node set (VOTE-FR-076).
    VoteWithNode(Identifier),
}

enum KeyInfoOpenMode {
    Normal,
    WithProtectionPrompt,
}

/// Masternode/evonode detail view state.
pub struct MasternodeDetailView {
    app_context: Arc<AppContext>,
    identity: QualifiedIdentity,
    node_id_hex_full: String,
    node_id_short: String,
    key_presence: MasternodeKeyPresence,
    remove_dialog: Option<ConfirmationDialog>,
    /// Never remembered beyond this view, so every visit to the node starts with
    /// Remove out of reach.
    danger_zone_open: bool,
    /// Height the votes section (heading and rows) needed last frame, which
    /// decides how much room the pinned area above it may take.
    votes_height: Option<f32>,
    /// Height of the votes heading above the rows, measured last frame.
    votes_heading_height: Option<f32>,
    voter_key_prompt: Option<PasswordInput>,
    /// The `Add voting key` merge this view dispatched and has not yet seen
    /// finish. Gates Save so a re-click cannot discard the key typed into a
    /// prompt the first Save already cleared, and so the wait is visible
    /// instead of arriving as an `IdentityLoadInProgress` banner.
    ///
    /// The token names that one load: a later load of this node, dispatched
    /// from anywhere, can never be mistaken for it. `None` when there is
    /// nothing to gate — including a node another caller is already loading,
    /// whose load owns the record and whose rejection the banner explains.
    pending_voter_key_load: Option<IdentityLoadToken>,
    /// The offer to restore keys this node left behind in the previous
    /// version's saved data (issue #889).
    recovery: LegacyRecoveryState,
    /// Open contests with this node's choice, reloaded with stored screen data;
    /// `None` when they could not be read.
    node_votes: Option<Vec<NodeVoteRow>>,
}

#[cfg(test)]
impl MasternodeDetailView {
    /// Open the `Add voting key` prompt on a key, as typing into it would.
    pub(crate) fn set_voter_key_prompt_for_test(&mut self, value: &str) {
        let mut prompt = PasswordInput::new();
        prompt.set_text(value);
        self.voter_key_prompt = Some(prompt);
    }

    /// Whether the `Add voting key` prompt is open — and thus holding a key.
    pub(crate) fn has_voter_key_prompt_for_test(&self) -> bool {
        self.voter_key_prompt.is_some()
    }

    /// Whether a recovery offer is currently on screen for this node.
    pub(crate) fn has_recovery_offer_for_test(&self) -> bool {
        self.recovery.has_offer()
    }

    /// Put a detected plan on offer, as the check's own result does — without
    /// the egui context [`Self::absorb_recovery_result`] needs to report one.
    pub(crate) fn set_recovery_plan(
        &mut self,
        identity_id: dash_sdk::platform::Identifier,
        plan: crate::model::legacy_recovery::RecoveryPlan,
    ) {
        self.recovery.offered(identity_id, plan);
    }

    /// The key roles this view believes the node holds.
    pub(crate) fn key_presence_for_test(&self) -> MasternodeKeyPresence {
        self.key_presence
    }

    /// Dispatch this node's restore, as pressing Restore does, and report
    /// whether it went out.
    pub(crate) fn start_recovery_restore_for_test(&mut self) -> bool {
        self.recovery.restore(vec![]).is_some()
    }

    /// Whether a restore is still in flight, so the Restore button stays
    /// disabled.
    pub(crate) fn is_restoring_for_test(&self) -> bool {
        self.recovery.is_restoring()
    }

    /// Dispatch a recovery check only when no check or offer is outstanding.
    pub(crate) fn start_recovery_check_for_test(&mut self) -> bool {
        self.recovery.ensure_checked().is_some()
    }

    pub(crate) fn recovery_context_for_test(&self) -> BackendTaskContext {
        self.recovery.pending_context_for_test()
    }
}

/// A bordered section, open while `open` holds. Its header toggles it;
/// `summary` renders beside the header while collapsed. A `danger` section turns
/// its border and title red while open. Returns the body's output when open.
fn collapsible_section<R>(
    ui: &mut Ui,
    open: &mut bool,
    title: &str,
    danger: bool,
    summary: impl FnOnce(&mut Ui),
    body: impl FnOnce(&mut Ui) -> R,
) -> Option<R> {
    let dark_mode = ui.style().visuals.dark_mode;
    let (stroke, title_color) = if danger && *open {
        (DashColors::ERROR, DashColors::error_color(dark_mode))
    } else {
        (
            DashColors::border(dark_mode),
            DashColors::text_primary(dark_mode),
        )
    };
    let was_open = *open;
    let shown = egui::Frame::group(ui.style())
        .fill(DashColors::surface(dark_mode))
        .stroke(egui::Stroke::new(1.0, stroke))
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                section_header(ui, title, title_color, open);
                if !*open {
                    summary(ui);
                }
            });
            open.then(|| {
                ui.add_space(4.0);
                body(ui)
            })
        });
    if *open && !was_open {
        // The pinned area scrolls to a section just opened, so its controls do
        // not open below the area's edge.
        ui.scroll_to_rect(shown.response.rect, None);
    }
    shown.inner
}

/// A section header: arrow and title as one control — one keyboard stop, named
/// by the title, reporting whether the section is expanded.
fn section_header(ui: &mut Ui, title: &str, color: Color32, open: &mut bool) {
    let galley = egui::WidgetText::from(RichText::new(title).strong().color(color)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Button,
    );
    let padding = ui.spacing().button_padding;
    let indent = ui.spacing().indent;
    let size = egui::vec2(
        indent + galley.size().x + padding.x,
        galley.size().y + 2.0 * padding.y,
    )
    .max(ui.spacing().interact_size);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let response = reveal_on_focus(response.on_hover_cursor(egui::CursorIcon::PointingHand));
    if response.clicked() {
        *open = !*open;
    }
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::DisclosureTriangle,
            ui.is_enabled(),
            galley.text(),
        )
    });
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.set_expanded(*open));
    if ui.is_rect_visible(rect) {
        let dark_mode = ui.style().visuals.dark_mode;
        if response.has_focus() {
            ui.painter().rect_stroke(
                rect,
                egui::CornerRadius::same(4),
                ComponentStyles::focus_stroke(dark_mode),
                egui::StrokeKind::Inside,
            );
        }
        let (mut icon_rect, _) = ui.spacing().icon_rectangles(rect);
        icon_rect.set_center(egui::pos2(rect.left() + indent / 2.0, rect.center().y));
        let openness = if *open { 1.0 } else { 0.0 };
        paint_default_icon(ui, openness, &response.clone().with_new_rect(icon_rect));
        let text_pos = egui::pos2(
            rect.left() + indent,
            rect.center().y - galley.size().y / 2.0,
        );
        ui.painter().galley(text_pos, galley, color);
    }
}

/// `Roles:` and the V/O/P presence letters (glyph, not colour-only — NFR-6).
fn render_roles(ui: &mut Ui, presence: MasternodeKeyPresence, dark_mode: bool) {
    ui.label(RichText::new("Roles:").color(DashColors::text_secondary(dark_mode)))
        .info_tooltip(
            "Shows which of this node's keys are loaded: V is the voting key, O is the \
             owner key, and P is the payout address key.",
        );
    // Each letter explains its own role on hover, so a user who hovers `V` is
    // told about the voting key rather than having to read the whole legend.
    for token in key_status_tokens(presence) {
        let text = if token.present {
            RichText::new(token.letter)
                .strong()
                .color(DashColors::text_primary(dark_mode))
        } else {
            RichText::new("·").color(DashColors::text_secondary(dark_mode))
        };
        ui.label(text).info_tooltip(token.tooltip);
    }
}

/// The protection tier, or why it is unknown.
fn render_protection_tier(ui: &mut Ui, tier: Option<ProtectionTier>, dark_mode: bool) {
    let text = tier.map_or(PROTECTION_UNAVAILABLE, ProtectionTier::label);
    ui.label(RichText::new(text).color(DashColors::text_secondary(dark_mode)));
}

/// The choice cell of a node vote row.
fn node_vote_choice_label(row: &NodeVoteRow) -> String {
    match (row.state_known, row.choice) {
        (false, _) => "Vote state unavailable".to_owned(),
        (true, None) => NOT_VOTED_YET.to_owned(),
        (true, Some(choice)) => {
            crate::ui::dpns::copy::vote_choice_label(choice, row.contender_name.as_deref())
        }
    }
}

impl MasternodeDetailView {
    pub(crate) fn accepts_recovery_result(
        &self,
        context: &BackendTaskContext,
        completed: bool,
    ) -> bool {
        self.recovery.accepts_result(context, completed)
    }

    pub fn new(app_context: &Arc<AppContext>, identity: QualifiedIdentity) -> Self {
        let node_id_hex_full = identity.identity.id().to_string(Encoding::Hex);
        let node_id_short =
            crate::model::identity_name::masternode_label(identity.identity.id(), None);
        let key_presence = identity.masternode_key_presence();
        let identity_id = identity.identity.id();
        let recovery = LegacyRecoveryState::new(app_context, identity.identity.id());
        Self {
            app_context: app_context.clone(),
            identity,
            node_id_hex_full,
            node_id_short,
            key_presence,
            remove_dialog: None,
            danger_zone_open: false,
            votes_height: None,
            votes_heading_height: None,
            voter_key_prompt: None,
            pending_voter_key_load: None,
            recovery,
            node_votes: app_context
                .dpns_node_votes(identity_id)
                .inspect_err(|error| {
                    tracing::debug!(?error, "Could not list this node's votes");
                })
                .ok(),
        }
    }

    /// The outstanding `Add voting key` merge, so a rebuilt view can keep
    /// gating it. Every backend result rebuilds this view; without carrying the
    /// gate across, a load still in flight would silently re-offer Save.
    pub(crate) fn pending_voter_key_load(&self) -> Option<IdentityLoadToken> {
        self.pending_voter_key_load
    }

    /// Adopt the gate of the view this one replaces, for the same node.
    pub(crate) fn adopt_pending_voter_key_load(&mut self, token: Option<IdentityLoadToken>) {
        self.pending_voter_key_load = token;
    }

    /// Release the gate once the merge's own task reports it finished. Only the
    /// phase decides: the load is outstanding from the moment it is dispatched,
    /// before its task claims the identity, so neither a result arriving nor the
    /// store having changed is a sound proxy.
    fn reconcile_voter_key_load(&mut self) {
        let Some(token) = self.pending_voter_key_load else {
            return;
        };
        let phase = self
            .app_context
            .identity_load_phase(&self.identity.identity.id(), token);
        if !phase.is_some_and(IdentityLoadPhase::is_outstanding) {
            self.pending_voter_key_load = None;
        }
    }

    /// Route a finished backend task into this node's recovery offer, reporting
    /// whether this node's own restore finished.
    pub(crate) fn absorb_recovery_result(
        &mut self,
        ctx: &egui::Context,
        result: &BackendTaskSuccessResult,
    ) -> bool {
        self.recovery.absorb_result(ctx, result)
    }

    /// Refresh stored data while preserving prompts and recovery state.
    pub(crate) fn refresh_from_store(&mut self) {
        let node_id = self.identity.identity.id();
        self.refresh_votes_from_store();
        if let Ok(identities) = self.app_context.load_local_masternode_identities()
            && let Some(identity) = identities
                .into_iter()
                .find(|qi| qi.identity.id() == node_id)
        {
            self.key_presence = identity.masternode_key_presence();
            self.identity = identity;
        }
    }

    pub(crate) fn refresh_votes_from_store(&mut self) {
        self.node_votes = self
            .app_context
            .dpns_node_votes(self.identity.identity.id())
            .inspect_err(|error| tracing::debug!(?error, "Could not reload node votes"))
            .ok();
    }

    /// Re-check recovery on arrival because a pushed Key Info screen may have restored keys.
    pub(crate) fn refresh_on_arrival(&mut self) {
        self.refresh_from_store();
        self.recovery.refresh_on_arrival();
    }

    /// End this view's recovery operation when the failure that arrived is that
    /// operation's own — every error reaches whichever screen is visible.
    pub(crate) fn absorb_recovery_error(&mut self, context: &BackendTaskContext) {
        self.recovery.absorb_error(context);
    }

    /// Build the network re-fetch dispatched by the detail Refresh button:
    /// refresh this node's identity. The result refreshes stored identity and vote rows.
    fn refresh_from_network(&self) -> AppAction {
        let tasks = vec![BackendTask::IdentityTask(IdentityTask::RefreshIdentity(
            self.identity.clone(),
        ))];
        AppAction::BackendTasks(tasks, crate::app::BackendTasksExecutionMode::Concurrent)
    }

    /// The node's identity id — used by the list screen to match the open node.
    pub fn node_id(&self) -> dash_sdk::platform::Identifier {
        self.identity.identity.id()
    }

    fn is_evonode(&self) -> bool {
        self.identity.identity_type == IdentityType::Evonode
    }

    /// Build an `AddScreen` action for a reused screen type, scoped to this node.
    fn push(&self, screen_type: ScreenType) -> AppAction {
        AppAction::AddScreen(screen_type.create_screen(&self.app_context))
    }

    fn badge_label(&self) -> &'static str {
        if self.is_evonode() {
            "Evonode"
        } else {
            "Masternode"
        }
    }

    /// Probe the at-rest protection posture of this node's vault keys.
    fn protection_tier(&self) -> Result<ProtectionTier, TaskError> {
        let backend = self.app_context.wallet_backend()?;
        let view = IdentityKeyView::new(
            backend.secret_store(),
            self.identity.identity.id().to_buffer(),
        );
        let (mut protected, mut unprotected) = (0usize, 0usize);
        let mut placements = self.identity.private_keys.keys_set();
        placements.extend(
            self.app_context
                .retained_identity_import_keys(&self.identity.identity.id())?,
        );
        for (target, key_id) in placements {
            match view.scheme(&target, key_id)? {
                SecretScheme::Protected => protected += 1,
                SecretScheme::Unprotected => unprotected += 1,
                SecretScheme::Absent => {}
            }
        }
        // TODO: a mixed state (some Tier-1, some Tier-2) currently maps to
        // Protected, so the aggregate "Add password protection…" CTA is hidden
        // even though unprotected keys remain. This is mitigated by the per-key
        // Manage-keys list (each unprotected key can still be sealed from its
        // KeyInfoScreen); a dedicated "partially protected" tier could re-offer
        // the aggregate CTA.
        Ok(match (protected, unprotected) {
            (0, 0) => ProtectionTier::NoVaultKeys,
            (0, _) => ProtectionTier::Unprotected,
            _ => ProtectionTier::Protected,
        })
    }

    pub fn show(&mut self, ui: &mut Ui, network_accent: Color32) -> DetailOutcome {
        let dark_mode = ui.style().visuals.dark_mode;
        let mut outcome = DetailOutcome::None;

        // Back row + Refresh (content-panel, not the global header). FR-7.
        ui.horizontal(|ui| {
            if ui
                .selectable_label(false, RichText::new("‹ All masternodes"))
                .clicked()
            {
                outcome = DetailOutcome::Back;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ComponentStyles::add_toolbar_button(ui, "Refresh", network_accent).clicked() {
                    outcome = DetailOutcome::Forward(Box::new(self.refresh_from_network()));
                }
            });
        });
        ui.separator();

        // Pinned above the vote rows, taking the height its content needs. The
        // votes keep what they need up to the share the pinned area leaves
        // them; beyond its limit the pinned area scrolls on its own.
        let available = ui.available_height();
        // However short the window, the heading and one vote row stay on screen.
        let one_row = self.votes_heading_height.unwrap_or(0.0)
            + ui.text_style_height(&egui::TextStyle::Body)
            + ui.spacing().item_spacing.y;
        let votes_reserve = self
            .votes_height
            .unwrap_or(f32::INFINITY)
            .min((available * (1.0 - PINNED_MAX_SHARE)).max(one_row))
            .min(available)
            .max(0.0);
        let pinned = egui::ScrollArea::vertical()
            .id_salt("masternode_detail_pinned")
            .max_height((available - votes_reserve).max(0.0))
            .auto_shrink([false, true])
            .show(ui, |ui| {
                self.render_header(ui, dark_mode);
                ui.add_space(12.0);
                if let Some(action) = self.render_actions_row(ui, dark_mode) {
                    outcome = DetailOutcome::Forward(Box::new(action));
                }
                ui.add_space(12.0);
                if let Some(action) = self.render_keys_section(ui, dark_mode) {
                    outcome = DetailOutcome::Forward(Box::new(action));
                }
                // Outside the collapsible Keys section, so an offer to restore
                // keys is never hidden behind it.
                if let Some(approved) = self.render_recovery_section(ui)
                    && let Some((task, context)) = self.recovery.restore(approved)
                {
                    outcome = DetailOutcome::Forward(Box::new(AppAction::BackendTaskWithContext {
                        task,
                        context,
                    }));
                }
                ui.add_space(8.0);
                self.render_danger_zone(ui, dark_mode);
            });
        // From the auto-shrunk edge, so the spacing after it counts too.
        let votes_top =
            pinned.inner_rect.top() + pinned.inner_rect.height().min(pinned.content_size.y);
        ui.add_space(12.0);
        if let Some(node) = self.render_votes_heading(ui, dark_mode) {
            outcome = DetailOutcome::VoteWithNode(node);
        }
        ui.add_space(6.0);
        let rows_top = ui.cursor().top();
        self.votes_heading_height = Some(rows_top - votes_top);
        let votes_height = rows_top - votes_top + self.render_vote_rows(ui);
        if self
            .votes_height
            .is_none_or(|last| (last - votes_height).abs() > 0.5)
        {
            // The pinned area was sized from the previous measurement.
            self.votes_height = Some(votes_height);
            ui.ctx().request_repaint();
        }
        if let Some(action) = self.show_remove_dialog(ui) {
            outcome = DetailOutcome::Forward(Box::new(action));
        }

        // Passive detection, dispatched once per opened view. It never competes
        // with a click made this frame: the click already owns the outcome, and
        // the check simply goes out on the next frame instead.
        if matches!(outcome, DetailOutcome::None)
            && let Some((task, context)) = self.recovery.ensure_checked()
        {
            outcome = DetailOutcome::Forward(Box::new(AppAction::BackendTaskWithContext {
                task,
                context,
            }));
        }

        outcome
    }

    fn render_header(&self, ui: &mut Ui, dark_mode: bool) {
        // Conditional alias line — omitted entirely when unset (TC-FR5-02).
        if let Some(alias) = self
            .identity
            .alias
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            ui.label(
                RichText::new(alias)
                    .size(20.0)
                    .strong()
                    .color(DashColors::text_primary(dark_mode)),
            );
        }
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(&self.node_id_short)
                    .monospace()
                    .color(DashColors::text_secondary(dark_mode)),
            );
            // Copy the FULL ProTxHash, not the shortened display string (TC-FR5-03).
            // `small_button` is text-height, so it stays vertically centered with
            // the monospace hash and the badge; a full-size button towers over them.
            if reveal_on_focus(ui.small_button("Copy"))
                .on_hover_text("Copy ProTxHash")
                .clicked()
            {
                ui.ctx().copy_text(self.node_id_hex_full.clone());
            }
            draw_type_badge(ui, self.badge_label(), dark_mode);
            let weight = node_weight(self.identity.identity_type.into());
            ui.label(
                RichText::new(voting_weight_label(weight))
                    .color(DashColors::text_secondary(dark_mode)),
            );
        });
        let balance = format_credits_as_dash(self.identity.identity.balance());
        ui.label(
            RichText::new(format!("Balance: {balance}"))
                .monospace()
                .strong()
                .size(14.0)
                .color(DashColors::text_primary(dark_mode)),
        );
        ui.horizontal(|ui| {
            let (rect, _) =
                ui.allocate_exact_size(egui::Vec2::new(10.0, 10.0), egui::Sense::hover());
            ui.painter()
                .circle_filled(rect.center(), 4.0, Color32::from(self.identity.status));
            ui.add_space(4.0);
            ui.label(
                RichText::new(platform_identity_status_label(self.identity.status))
                    .color(DashColors::text_primary(dark_mode)),
            );
        })
        .response
        .on_hover_text(PLATFORM_IDENTITY_STATUS_TOOLTIP);
    }

    fn render_actions_row(&self, ui: &mut Ui, dark_mode: bool) -> Option<AppAction> {
        let mut action = None;
        ui.label(
            RichText::new("Actions")
                .strong()
                .color(DashColors::text_primary(dark_mode)),
        );
        ui.horizontal_wrapped(|ui| {
            // The withdrawal screen is reused, scoped to THIS node (FR-9).
            if reveal_on_focus(ui.button("Withdraw")).clicked() {
                action = Some(self.push(ScreenType::WithdrawalScreen(self.identity.clone())));
            }
            // Evonode-only token-rewards cross-link (FR-11); absent for a plain
            // masternode (TC-FR11-02).
            if self.is_evonode()
                && reveal_on_focus(ui.button("Claim token rewards ›"))
                    .on_hover_text("Claim this evonode's token rewards.")
                    .clicked()
            {
                action = Some(self.claim_token_rewards_action(ui.ctx()));
            }
        });
        action
    }

    /// Route the evonode "Claim token rewards" CTA (FR-11). When this
    /// evonode holds exactly one token in the local registry, push a
    /// `ClaimTokensScreen` scoped to it (the real claim flow). With zero or
    /// several tokens the correct target is ambiguous, so fall back to the My
    /// Tokens area where the user picks the token to claim.
    fn claim_token_rewards_action(&self, ctx: &egui::Context) -> AppAction {
        let fallback =
            AppAction::SetMainScreen(crate::ui::RootScreenType::RootScreenMyTokenBalances);
        let node_id = self.identity.identity.id();
        let mut mine: Vec<_> = self
            .app_context
            .identity_token_balances()
            .unwrap_or_default()
            .into_iter()
            .filter(|(key, _)| key.identity_id == node_id)
            .map(|(_, balance)| balance)
            .collect();
        if mine.len() != 1 {
            return fallback;
        }
        let itb = mine.remove(0);
        match self.app_context.get_contract_by_token_id(&itb.token_id) {
            Ok(Some(contract)) => {
                let basic = IdentityTokenBasicInfo {
                    token_id: itb.token_id,
                    token_alias: itb.token_alias.clone(),
                    identity_id: itb.identity_id,
                    contract_id: itb.data_contract_id,
                    token_position: itb.token_position,
                };
                AppAction::AddScreen(Screen::ClaimTokensScreen(ClaimTokensScreen::new(
                    basic,
                    contract,
                    itb.token_config,
                    &self.app_context,
                )))
            }
            _ => {
                MessageBanner::set_global(
                    ctx,
                    "This token's details aren't available yet. Open My Tokens to claim.",
                    MessageType::Info,
                );
                fallback
            }
        }
    }

    /// The collapsible Keys section: a one-line summary while collapsed, the key
    /// details and the per-key Manage keys buttons when open.
    fn render_keys_section(&mut self, ui: &mut Ui, dark_mode: bool) -> Option<AppAction> {
        let tier = match self.protection_tier() {
            Ok(tier) => Some(tier),
            Err(error) => {
                MessageBanner::set_global(ui.ctx(), PROTECTION_UNAVAILABLE, MessageType::Warning)
                    .with_details(error);
                None
            }
        };
        let missing_voter = !self.identity.can_cast_masternode_vote();
        let presence = MasternodeKeyPresence {
            voting: !missing_voter,
            ..self.key_presence
        };
        // Remembered per node, unlike the Danger zone: an open Keys section
        // exposes nothing destructive.
        let id = egui::Id::unique("masternode_detail_keys").with(self.identity.identity.id());
        let mut open = ui.data_mut(|data| data.get_persisted::<bool>(id).unwrap_or(false));
        let action = collapsible_section(
            ui,
            &mut open,
            "Keys",
            false,
            |ui| {
                render_roles(ui, presence, dark_mode);
                ui.separator();
                render_protection_tier(ui, tier, dark_mode);
                if missing_voter {
                    ui.separator();
                    ui.label(
                        RichText::new(MISSING_VOTING_KEY_SUMMARY)
                            .color(DashColors::warning_color(dark_mode)),
                    );
                }
            },
            |ui| self.render_keys_body(ui, dark_mode, tier),
        )
        .flatten();
        ui.data_mut(|data| data.insert_persisted(id, open));
        action
    }

    fn render_keys_body(
        &mut self,
        ui: &mut Ui,
        dark_mode: bool,
        tier: Option<ProtectionTier>,
    ) -> Option<AppAction> {
        let mut action = None;
        ui.columns_const(|[details, manage]| {
            details.horizontal(|ui| render_roles(ui, self.key_presence, dark_mode));
            // Copyable voter-identity id, when a voter identity is loaded.
            if let Some((voter, _)) = self.identity.associated_voter_identity.as_ref() {
                let voter_full = voter.id().to_string(Encoding::Base58);
                details.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Voter identity: {voter}",
                            voter = shorten_id(&voter_full)
                        ))
                        .color(DashColors::text_secondary(dark_mode)),
                    );
                    // `small_button` keeps the copy affordance text-height and
                    // vertically centered with the voter-identity label.
                    if reveal_on_focus(ui.small_button("Copy"))
                        .clickable_tooltip("Copy voter identity ID")
                        .clicked()
                    {
                        ui.ctx().copy_text(voter_full.clone());
                    }
                });
            }
            // Protection tier + conditional Add-protection (FR-8 / NFR-4). The
            // seal form (password entry → `IdentityTask::ProtectIdentityKeys`,
            // which seals the whole identity) lives inside `KeyInfoScreen`; open
            // the first held key so the user lands directly on it.
            render_protection_tier(details, tier, dark_mode);
            if tier.is_some_and(ProtectionTier::offers_add_protection)
                && let Some(key) = self.first_protectable_key()
                && reveal_on_focus(details.button("Add password protection…")).clicked()
            {
                action = Some(self.open_key_info_with_protection_prompt(&key));
            }

            // Per-key "Manage keys" list. Each key opens its own `KeyInfoScreen`,
            // the interactive per-key screen with view/sign/seal actions. This
            // mirrors `identities_screen.rs` and the identity keys list: one
            // button per key, each pushing `Screen::KeyInfoScreen` with the
            // target the row found the material at.
            manage.label(
                RichText::new("Manage keys")
                    .strong()
                    .color(DashColors::text_primary(dark_mode)),
            );
            let keys = identity_keys(&self.identity);
            // This page only ever shows masternode and evonode identities.
            let labels =
                manage_keys_labels(KeyVocabulary::from(self.identity.identity_type), &keys);
            manage.horizontal_wrapped(|ui| {
                for ((_, key), (label, tip)) in keys.into_iter().zip(labels) {
                    let button = reveal_on_focus(ui.button(format!("{label} ›")));
                    let button = match tip {
                        Some(tip) => button.clickable_tooltip(tip),
                        None => button,
                    };
                    if button.clicked() {
                        action = Some(self.open_key_info(&key));
                    }
                }
            });
        });

        if !self.identity.can_cast_masternode_vote()
            && let Some(key_action) = self.render_missing_voter(ui, dark_mode)
        {
            action = Some(key_action);
        }
        action
    }

    fn render_missing_voter(&mut self, ui: &mut Ui, dark_mode: bool) -> Option<AppAction> {
        let mut action = None;
        ui.add_space(8.0);
        ui.label(RichText::new(MISSING_VOTING_KEY).color(DashColors::warning_color(dark_mode)));

        self.reconcile_voter_key_load();
        if self.pending_voter_key_load.is_some() {
            // Show the wait rather than re-offering Save: the key that went out
            // with the first Save is still being applied.
            ui.horizontal(|ui| {
                ui.spinner();
                ui.add_enabled(false, egui::Button::new("Adding voting key…"));
            });
            return None;
        }

        match self.voter_key_prompt.as_mut() {
            None => {
                if reveal_on_focus(ui.button("Add voting key")).clicked() {
                    // Node context is already bound (`self.identity`) — the
                    // prompt only asks for the voting key, no ProTxHash re-entry.
                    self.voter_key_prompt = Some(
                        PasswordInput::new()
                            .with_hint_text("Voting private key (WIF or hex)")
                            .with_monospace(),
                    );
                }
            }
            Some(prompt) => {
                prompt.show(ui);
                ui.horizontal(|ui| {
                    if reveal_on_focus(ui.button("Cancel")).clicked() {
                        self.voter_key_prompt = None;
                    }
                    let has_key = !self
                        .voter_key_prompt
                        .as_ref()
                        .map(PasswordInput::is_empty)
                        .unwrap_or(true);
                    if reveal_on_focus(ui.add_enabled(has_key, egui::Button::new("Save"))).clicked()
                    {
                        action = self.submit_voter_key();
                    }
                });
            }
        }
        action
    }

    /// Close the `Add voting key` prompt, zeroizing the key typed into it. Called
    /// when the Masternodes tab is left: the tab is a root screen that outlives
    /// navigation, and an unsubmitted key must not.
    pub fn clear_secrets(&mut self) {
        self.voter_key_prompt = None;
    }

    /// Merge a voting key into this node without replacing its other keys.
    fn submit_voter_key(&mut self) -> Option<AppAction> {
        let voting_key = self.voter_key_prompt.as_mut()?.take_secret();
        self.voter_key_prompt = None;
        // Mark the dispatch before the task runs: the merge is outstanding from
        // here, and until its task claims the identity nothing else records that.
        self.pending_voter_key_load = self
            .app_context
            .mark_identity_load_submitted(self.identity.identity.id());
        let input = IdentityInputToLoad {
            identity_id_input: self.node_id_hex_full.clone(),
            identity_type: self.identity.identity_type,
            alias_input: self.identity.alias.clone().unwrap_or_default(),
            voting_private_key_input: voting_key,
            owner_private_key_input: Secret::default(),
            payout_address_private_key_input: Secret::default(),
            keys_input: vec![],
            derive_keys_from_wallets: false,
            selected_wallet_seed_hash: None,
            encryption_password: None,
            // The backend preserves existing keys and their protection tier.
            load_mode: IdentityLoadMode::MergeIntoExisting,
            // Send the token with the load, so the task claims the record this
            // view is waiting on — and so no other load can claim it.
            load_token: self.pending_voter_key_load,
        };
        Some(AppAction::BackendTask(BackendTask::IdentityTask(
            IdentityTask::LoadIdentity(input),
        )))
    }

    /// Render the offer below the keys section, returning the items the user
    /// approved this frame.
    fn render_recovery_section(&self, ui: &mut Ui) -> Option<Vec<RecoveryItem>> {
        if !self.recovery.has_offer() {
            return None;
        }
        ui.add_space(8.0);
        // This page only ever shows masternode and evonode identities.
        host_offer(
            &self.recovery,
            KeyVocabulary::from(self.identity.identity_type),
            ui,
        )
    }

    /// The first key whose private material this node actually holds — the only
    /// keys that can be sealed. Used to route the Add-protection CTA straight
    /// into an interactive `KeyInfoScreen` seal flow.
    ///
    /// Resolves "held" through `candidates()`, the same rule every other
    /// resolution site on this identity uses — a structural `(target, key_id)`
    /// probe would miss material filed under a target other than the one
    /// `identity_keys` structurally pairs the key with (e.g. a main-identity
    /// voting key filed under the voter placement by an older build), and could
    /// match a different key that merely shares the id. `candidates()` only
    /// checks presence, so no raw key bytes are cloned out of the vault here —
    /// unlike `open_key_info_with_mode`, which needs the actual secret and thus
    /// pays for the clone.
    fn first_protectable_key(&self) -> Option<dash_sdk::platform::IdentityPublicKey> {
        identity_keys(&self.identity)
            .into_iter()
            // Presence only: this gates a button, it never acts on the
            // placement, so which of several placements is the liveliest one
            // makes no difference to the answer.
            .find(|(_, key)| self.identity.private_keys.candidates(key).next().is_some())
            .map(|(_, key)| key)
    }

    /// Build the `AddScreen` action that opens `KeyInfoScreen` for one key,
    /// carrying its held private-key data if any. Mirrors the
    /// per-key push in `identities_screen.rs`.
    fn open_key_info(&self, key: &dash_sdk::platform::IdentityPublicKey) -> AppAction {
        self.open_key_info_with_mode(key, KeyInfoOpenMode::Normal)
    }

    /// Open `KeyInfoScreen` directly in the add-protection confirmation flow.
    fn open_key_info_with_protection_prompt(
        &self,
        key: &dash_sdk::platform::IdentityPublicKey,
    ) -> AppAction {
        self.open_key_info_with_mode(key, KeyInfoOpenMode::WithProtectionPrompt)
    }

    fn open_key_info_with_mode(
        &self,
        key: &dash_sdk::platform::IdentityPublicKey,
        mode: KeyInfoOpenMode,
    ) -> AppAction {
        // Where this key's private half actually is, by the one rule every
        // surface uses. A structural target alone would miss material filed under
        // the retired purpose-derived convention — a main-identity voting key
        // entered by hand — and report a key as unheld here while the identity
        // keys list shows it as saved on this device.
        let holding = self.identity.private_keys.held_private_key_data(key);
        let identity = self.identity.clone();
        let key = key.clone();
        let screen = match mode {
            KeyInfoOpenMode::Normal => {
                KeyInfoScreen::new(identity, key, holding, &self.app_context)
            }
            KeyInfoOpenMode::WithProtectionPrompt => {
                KeyInfoScreen::new_with_protection_prompt(identity, key, holding, &self.app_context)
            }
        };
        // No target is handed over: the screen resolves the placement itself, so
        // there is nothing for this caller to get wrong or for the `ScreenType`
        // round trip to drop.
        AppAction::AddScreen(Screen::KeyInfoScreen(screen.with_masternode_origin()))
    }

    /// `This node's votes`, its masternode-list status and `Vote with this
    /// node` (VOTE-FR-076) — the pinned heading of the vote rows. Returns the
    /// node to vote with when clicked.
    fn render_votes_heading(&self, ui: &mut Ui, dark_mode: bool) -> Option<Identifier> {
        let node = self.identity.identity.id();
        let membership = match self.app_context.masternode_list_membership(node) {
            ListMembership::Listed => "In the masternode list.",
            ListMembership::NotListed => NOT_IN_MASTERNODE_LIST,
            ListMembership::Unknown => "Masternode list membership unknown.",
        };
        let can_vote = self.identity.can_cast_masternode_vote();
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new("This node's votes").strong());
                ui.label(RichText::new(membership).color(DashColors::text_secondary(dark_mode)));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_enabled(
                    can_vote,
                    ComponentStyles::secondary_button("Vote with this node", dark_mode),
                )
                .disabled_tooltip("Add a voting key to vote with this node.")
                .clicked()
                .then_some(node)
            })
            .inner
        })
        .inner
    }

    /// The node's vote rows, in their own scroll area below the pinned heading.
    /// Returns the height the rows need.
    fn render_vote_rows(&self, ui: &mut Ui) -> f32 {
        let node = self.identity.identity.id();
        egui::ScrollArea::vertical()
            .id_salt("masternode_detail_vote_rows")
            .min_scrolled_height(0.0)
            .auto_shrink([false, false])
            .show(ui, |ui| match &self.node_votes {
                None => {
                    ui.label("This node's votes could not be read. Refresh to try again.");
                }
                Some(rows) if rows.is_empty() => {
                    ui.label("There are no open name contests right now.");
                }
                Some(rows) => {
                    // Text rows, not controls: they keep a text line's height.
                    ui.spacing_mut().interact_size.y = ui.text_style_height(&egui::TextStyle::Body);
                    let now = now_ms();
                    let column_width =
                        ((ui.available_width() - 3.0 * ui.spacing().item_spacing.x) / 4.0).max(0.0);
                    egui::Grid::new(("node_votes", node))
                        .num_columns(4)
                        .min_col_width(column_width)
                        .max_col_width(column_width)
                        .striped(true)
                        .show(ui, |ui| {
                            for row in rows {
                                ui.label(format!("{name}.dash", name = row.contested_name));
                                ui.label(node_vote_choice_label(row));
                                ui.label(if row.choice.is_some() {
                                    changes_left_label(row.changes)
                                } else {
                                    String::new()
                                });
                                ui.label(match row.end_time {
                                    Some(end) => ends_in_label(time_left(end, now)),
                                    None => String::new(),
                                });
                                ui.end_row();
                            }
                        });
                }
            })
            .content_size
            .y
    }

    /// Hide destructive controls when leaving the Nodes segment.
    pub(super) fn collapse_danger_zone(&mut self) {
        self.danger_zone_open = false;
    }

    /// The collapsible Danger zone holding `Remove masternode`, which opens the
    /// removal confirmation.
    fn render_danger_zone(&mut self, ui: &mut Ui, dark_mode: bool) {
        let migration_in_progress = self.app_context.migration_status().state().is_in_progress();
        let remove_clicked = collapsible_section(
            ui,
            &mut self.danger_zone_open,
            "Danger zone",
            true,
            |ui| {
                ui.label(
                    RichText::new("Remove masternode").color(DashColors::text_secondary(dark_mode)),
                );
            },
            |ui| {
                ui.label(
                    RichText::new(DANGER_ZONE_NOTE).color(DashColors::text_secondary(dark_mode)),
                );
                ui.add_space(6.0);
                reveal_on_focus(ui.add_enabled(
                    !migration_in_progress,
                    ComponentStyles::danger_button("Remove masternode"),
                ))
                .disabled_tooltip(
                    "Wait for the storage update to finish before removing this masternode.",
                )
                .clicked()
            },
        );
        if remove_clicked == Some(true) {
            self.remove_dialog = Some(
                ConfirmationDialog::new("Remove masternode", REMOVE_MASTERNODE_CONFIRMATION)
                    .danger_mode(true)
                    // §7 confirm verb (TC-US4-02).
                    .confirm_text(Some("Remove masternode")),
            );
        }
    }

    /// The open removal confirmation, kept outside the Danger zone so closing
    /// that section never hides a pending answer.
    fn show_remove_dialog(&mut self, ui: &mut Ui) -> Option<AppAction> {
        let dialog = self.remove_dialog.as_mut()?;
        let status = dialog.show(ui).inner.dialog_response?;
        self.remove_dialog = None;
        (status == ConfirmationStatus::Confirmed)
            .then(|| remove_node_action(self.identity.identity.id()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::secret::Secret;

    /// A masternode with no voting key loaded — the state that puts the
    /// `Add voting key` section on screen. Alias is fixed so the merge input's
    /// carried alias is assertable.
    fn voteless_masternode(ctx: &Arc<AppContext>, byte: u8) -> QualifiedIdentity {
        use crate::model::qualified_identity::{IdentityStatus, encrypted_key_storage::KeyStorage};
        use dash_sdk::dpp::identity::Identity;
        use dash_sdk::dpp::version::PlatformVersion;
        QualifiedIdentity {
            identity: Identity::create_basic_identity(
                Identifier::from([byte; 32]),
                PlatformVersion::latest(),
            )
            .unwrap(),
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::Masternode,
            alias: Some("my-node".into()),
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

    #[tokio::test]
    async fn blocker_node_detail_refresh_reloads_vote_rows_without_resetting_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(dir.path());
        ctx.set_det_kv_override_for_test(crate::wallet_backend::DetKv::from_store(Arc::new(
            crate::wallet_backend::kv_test_support::InMemoryKv::default(),
        )));
        let (sender, _events) = tokio::sync::mpsc::channel(16);
        ctx.ensure_wallet_backend(crate::utils::egui_mpsc::SenderAsync::new(
            sender,
            ctx.egui_ctx().clone(),
        ))
        .await
        .unwrap();
        let identity = voteless_masternode(&ctx, 43);
        let voter = identity.identity.id();
        ctx.insert_local_qualified_identity(&identity, &None)
            .unwrap();
        ctx.seed_dpns_contest_for_test("alice", None, false);
        let poll = ctx.dpns_vote_poll_id("alice").unwrap();
        ctx.seed_proved_dpns_votes_for_test(voter, BTreeMap::new())
            .await
            .unwrap();
        let mut detail = MasternodeDetailView::new(&ctx, identity);
        assert_eq!(detail.node_votes.as_ref().unwrap()[0].choice, None);
        detail.set_voter_key_prompt_for_test("test-only-input");
        ctx.seed_proved_dpns_votes_for_test(
            voter,
            BTreeMap::from([(
                poll.to_buffer(),
                dash_sdk::dpp::voting::vote_choices::resource_vote_choice::ResourceVoteChoice::Lock,
            )]),
        )
        .await
        .unwrap();
        detail.refresh_from_store();
        assert_eq!(
            detail.node_votes.as_ref().unwrap()[0].choice,
            Some(
                dash_sdk::dpp::voting::vote_choices::resource_vote_choice::ResourceVoteChoice::Lock
            )
        );
        assert!(detail.has_voter_key_prompt_for_test());
    }

    #[test]
    fn voting_ui_scoped_key_update_merges_into_the_current_node() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let id = Identifier::from([0x47; 32]);
        let mut detail = MasternodeDetailView::new(&ctx, voteless_masternode(&ctx, 0x47));
        detail.set_voter_key_prompt_for_test("test-only-input");
        let Some(AppAction::BackendTask(BackendTask::IdentityTask(IdentityTask::LoadIdentity(
            input,
        )))) = detail.submit_voter_key()
        else {
            panic!("scoped identity merge");
        };
        assert_eq!(input.identity_id_input, id.to_string(Encoding::Hex));
        assert_eq!(input.load_mode, IdentityLoadMode::MergeIntoExisting);
        assert_eq!(input.alias_input, "my-node");
        assert!(!input.voting_private_key_input.is_blank());
        assert!(input.owner_private_key_input.is_blank());
        assert!(input.payout_address_private_key_input.is_blank());
        assert!(input.encryption_password.is_none());
        assert!(!detail.has_voter_key_prompt_for_test());
        assert_eq!(
            input.load_token,
            detail.pending_voter_key_load(),
            "the merge must travel under the token this view gates on",
        );
        assert!(
            detail.submit_voter_key().is_none(),
            "a repeated Save cannot dispatch another load"
        );
    }

    /// A second Save, while the first merge is still running, must be refused by
    /// a disabled control rather than by discarding the key and reporting
    /// `IdentityLoadInProgress`. Save clears the prompt as it dispatches, so an
    /// offer to press it again is an offer to lose whatever was typed next.
    #[test]
    fn a_voting_key_merge_in_flight_gates_a_second_save() {
        use egui_kittest::kittest::Queryable;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let mut detail = MasternodeDetailView::new(&ctx, voteless_masternode(&ctx, 0x48));

        let dispatched = Arc::new(AtomicUsize::new(0));
        let observed = dispatched.clone();
        detail.set_voter_key_prompt_for_test("test-only-input");
        let mut harness = egui_kittest::Harness::builder().build_ui(move |ui| {
            if matches!(
                detail.render_missing_voter(ui, false),
                Some(AppAction::BackendTask(BackendTask::IdentityTask(
                    IdentityTask::LoadIdentity(_)
                )))
            ) {
                observed.fetch_add(1, Ordering::Relaxed);
            }
        });
        harness.run();
        let position = harness.get_by_label("Save").rect().center();
        harness.get_by_label("Save").click();
        // Stepped, not `run`: the gate's spinner repaints forever by design, so
        // `run` would never see the UI settle. One step applies the click and
        // dispatches, the next renders the gated section.
        harness.step();
        harness.step();

        assert!(
            harness.query_by_label("Save").is_none(),
            "the dispatched merge must take Save off screen"
        );
        assert!(
            harness.query_by_label("Add voting key").is_none(),
            "re-offering the prompt invites a submit the backend would reject"
        );
        assert!(
            harness.query_by_label("Adding voting key…").is_some(),
            "the wait must be visible while the merge runs"
        );
        for pressed in [true, false] {
            harness.event(egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
        }
        harness.step();
        assert_eq!(
            dispatched.load(Ordering::Relaxed),
            1,
            "repeated clicks at Save must dispatch only one load"
        );
    }

    /// The gate is held by the merge's reported phase, and released by it —
    /// never by a guess. A failed merge returns the node to an offer the user
    /// can act on, rather than stranding it behind a spinner for the session.
    #[test]
    fn a_finished_voting_key_merge_releases_the_gate() {
        use egui_kittest::kittest::Queryable;
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let node_id = Identifier::from([0x49; 32]);
        let mut detail = MasternodeDetailView::new(&ctx, voteless_masternode(&ctx, 0x49));
        detail.set_voter_key_prompt_for_test("test-only-input");
        detail.submit_voter_key().expect("the merge dispatches");

        let token = detail
            .pending_voter_key_load()
            .expect("the merge is gated while outstanding");
        let guard = ctx
            .begin_identity_load(node_id, Some(token))
            .expect("the task claims the load it was dispatched under");
        detail.reconcile_voter_key_load();
        assert!(
            detail.pending_voter_key_load().is_some(),
            "a claimed, still-running merge keeps the gate"
        );

        // Dropping the guard without `loaded()` is how a failed load reports.
        drop(guard);
        detail.reconcile_voter_key_load();
        assert!(
            detail.pending_voter_key_load().is_none(),
            "a finished merge must release the gate"
        );

        let mut harness = egui_kittest::Harness::builder()
            .build_ui(move |ui| _ = detail.render_missing_voter(ui, false));
        harness.run();
        assert!(
            harness.query_by_label("Add voting key").is_some(),
            "a released gate must let the user try again"
        );
    }

    #[test]
    fn masternode_removal_dispatches_the_identity_backend_task() {
        let identity_id = Identifier::from([0x42; 32]);

        let AppAction::BackendTask(BackendTask::IdentityTask(IdentityTask::RemoveIdentity {
            identity_id: dispatched_id,
        })) = remove_node_action(identity_id)
        else {
            panic!("masternode removal must run through the identity backend task");
        };

        assert_eq!(dispatched_id, identity_id);
    }

    #[test]
    fn masternode_removal_confirmation_requires_a_key_backup() {
        assert!(REMOVE_MASTERNODE_CONFIRMATION.contains("private keys"));
        assert!(REMOVE_MASTERNODE_CONFIRMATION.contains("backup"));
        assert!(
            !REMOVE_MASTERNODE_CONFIRMATION.contains("again later with its ProTxHash"),
            "the confirmation must not imply that the public ProTxHash restores deleted keys"
        );
    }

    #[test]
    fn tc_fr5_01_actions_render_before_keys() {
        let actions = SECTION_ORDER.iter().position(|s| *s == "Actions").unwrap();
        let keys = SECTION_ORDER.iter().position(|s| *s == "Keys").unwrap();
        assert!(
            actions < keys,
            "Actions must render before Keys (TC-FR5-01)"
        );
    }

    #[test]
    fn section_order_is_header_actions_keys_danger_zone_votes() {
        assert_eq!(
            SECTION_ORDER,
            ["Header", "Actions", "Keys", "Danger zone", "Votes"]
        );
    }

    #[test]
    fn protection_tier_label_and_add_gate() {
        assert_eq!(
            ProtectionTier::Unprotected.label(),
            "Not password protected"
        );
        assert_eq!(ProtectionTier::Protected.label(), "Password protected");
        assert_eq!(
            ProtectionTier::NoVaultKeys.label(),
            "Not password protected"
        );
        assert!(ProtectionTier::Unprotected.offers_add_protection());
        assert!(!ProtectionTier::Protected.offers_add_protection());
        assert!(!ProtectionTier::NoVaultKeys.offers_add_protection());
    }

    /// TC-FR8-07 — a load-time / after-load Tier-2 seal is reflected by
    /// `protection_tier()`: an unsealed keyed node reports `Unprotected`, and
    /// once its keys are sealed under a password it reports `Protected` (so the
    /// detail view shows "Password protected" and stops offering
    /// Add-protection). Drives the real `IdentityKeyView` scheme path on an
    /// offline wired `AppContext` — no network I/O.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tc_fr8_07_protection_tier_reflects_tier2_seal() {
        use crate::app::TaskResult;
        use crate::app_dir::ensure_env_file;
        use crate::context::connection_status::ConnectionStatus;
        use crate::database::test_helpers::create_database_at_path;
        use crate::model::qualified_identity::IdentityStatus;
        use crate::model::qualified_identity::PrivateKeyTarget;
        use crate::model::qualified_identity::encrypted_key_storage::{KeyStorage, PrivateKeyData};
        use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
        use crate::utils::egui_mpsc::SenderAsync;
        use crate::utils::tasks::TaskManager;
        use dash_sdk::dpp::dashcore::Network;
        use dash_sdk::dpp::identity::Identity;
        use dash_sdk::dpp::version::PlatformVersion;
        use dash_sdk::platform::{Identifier, IdentityPublicKey};
        let secret_a0 = crate::test_support::keys::secret_bytes();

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

        // A masternode-shaped identity carrying one owner key on the main
        // identity — enough for `protection_tier` to have a key to inspect.
        let pv = PlatformVersion::latest();
        let owner = IdentityPublicKey::random_key(1, Some(1), pv);
        let mut ks = KeyStorage::default();
        ks.insert_at(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, owner.id()),
            (
                QualifiedIdentityPublicKey::from(owner),
                PrivateKeyData::Clear(secret_a0),
            ),
        );
        let identity =
            Identity::create_basic_identity(Identifier::random(), pv).expect("basic identity");
        let qi = QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::Masternode,
            alias: None,
            private_keys: ks,
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: BTreeMap::new(),
            status: IdentityStatus::Active,
            network: Network::Testnet,
        };
        let identity_id = qi.identity.id();
        ctx.insert_local_qualified_identity(&qi, &None)
            .expect("insert masternode identity");

        // Before sealing: the key is keyless (Tier-1) → Unprotected.
        let view = MasternodeDetailView::new(&ctx, qi.clone());
        assert_eq!(
            view.protection_tier().unwrap(),
            ProtectionTier::Unprotected,
            "an unsealed keyed node must report Unprotected",
        );
        assert!(
            view.protection_tier().unwrap().offers_add_protection(),
            "an unsealed node must offer Add-protection",
        );

        // Seal the node's keys Tier-2 via the real backend task (the same task
        // the FR-8 seal flow dispatches).
        ctx.run_backend_task(
            BackendTask::IdentityTask(IdentityTask::ProtectIdentityKeys {
                identity_id,
                password: Secret::new("one-identity-password"),
                hint: None,
            }),
            SenderAsync::new(
                tokio::sync::mpsc::channel::<TaskResult>(4).0,
                ctx.egui_ctx().clone(),
            ),
        )
        .await
        .expect("seal task must succeed");

        // After sealing: the detail view reports Protected and stops offering
        // Add-protection. Rebuild the view to re-read the vault scheme.
        let view = MasternodeDetailView::new(&ctx, qi.clone());
        assert_eq!(
            view.protection_tier().unwrap(),
            ProtectionTier::Protected,
            "a Tier-2 sealed node must report Protected",
        );
        assert!(
            !view.protection_tier().unwrap().offers_add_protection(),
            "a sealed node must not re-offer Add-protection",
        );

        let mut retained_only = qi.clone();
        let lock = ctx.identity_record_lock(identity_id);
        {
            let _guard = lock.lock().unwrap();
            ctx.record_identity_import_keys(&identity_id, &qi.private_keys.keys_set())
                .unwrap();
        }
        retained_only.private_keys = KeyStorage::default();
        let retained_view = MasternodeDetailView::new(&ctx, retained_only);
        assert_eq!(
            retained_view.protection_tier().unwrap(),
            ProtectionTier::Protected,
            "retained protected keys must determine the displayed tier"
        );

        ctx.det_kv()
            .unwrap()
            .put(
                crate::wallet_backend::DetScope::Global,
                &format!(
                    "det:identity_import_keys:v1:{}",
                    identity_id.to_string(Encoding::Base58)
                ),
                &1u8,
            )
            .unwrap();
        for checked_view in [&view, &retained_view] {
            assert!(matches!(
                checked_view.protection_tier(),
                Err(TaskError::IdentityStorage {
                    source: crate::wallet_backend::KvAdapterError::Decode(_),
                })
            ));
        }

        ctx.wallet_backend().expect("backend").shutdown().await;
    }
}
