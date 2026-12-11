use crate::model::fee_estimation::format_credits_as_dash;
use crate::model::identity_key_usability::{KeyCaveat, SigningScope, key_caveats, now_ms};
use crate::ui::components::styled::styled_text_edit_singleline;
use crate::ui::theme::ResponseExt;
use std::sync::Arc;

// Re-export from the model layer so existing callers don't break.
pub use crate::model::address::is_platform_address_string;

#[derive(Clone, Default)]
pub(crate) struct ModalOpeningGuard {
    skip_outside_click_once: bool,
}

impl ModalOpeningGuard {
    pub(crate) fn armed() -> Self {
        Self {
            skip_outside_click_once: true,
        }
    }

    pub(crate) fn arm(&mut self) {
        self.skip_outside_click_once = true;
    }

    fn consume(&mut self) -> bool {
        std::mem::take(&mut self.skip_outside_click_once)
    }
}

/// Returns true if the user left-clicked outside the given window rect this frame.
/// Use after painting a modal overlay and showing the dialog window.
pub fn clicked_outside_window(ctx: &egui::Context, window_rect: egui::Rect) -> bool {
    ctx.input(|i| {
        i.pointer.primary_pressed()
            && i.pointer
                .interact_pos()
                .is_some_and(|pos| !window_rect.contains(pos))
    })
}

/// Ignores the opening frame once, then delegates to [`clicked_outside_window`].
pub(crate) fn clicked_outside_window_after_open(
    ctx: &egui::Context,
    window_rect: egui::Rect,
    opening_guard: &mut ModalOpeningGuard,
) -> bool {
    !opening_guard.consume() && clicked_outside_window(ctx, window_rect)
}

/// Opening-frame–safe outside-click check for modals that are **value-constructed
/// every frame** (e.g. `InfoPopup`, `SelectionDialog`), where a persistent
/// [`ModalOpeningGuard`] field cannot survive across frames.
///
/// Uses egui temp memory keyed by `id` to record the pass on which the modal
/// last rendered. The modal is on its opening frame when it did **not** render
/// on the immediately-preceding pass — the frame its own opening click is still
/// live — so the outside-click check is skipped that frame only. Because the
/// arming is derived from a gap in rendering, it re-arms automatically however
/// the modal was previously dismissed and needs no explicit teardown.
///
/// `id` must be stable across frames and unique to the modal instance so one
/// modal's render history cannot disarm another modal's opening-frame guard.
pub(crate) fn clicked_outside_window_after_open_by_id(
    ctx: &egui::Context,
    window_rect: egui::Rect,
    id: egui::Id,
) -> bool {
    let this_pass = ctx.cumulative_pass_nr();
    let last_pass: Option<u64> = ctx.data(|d| d.get_temp(id));
    ctx.data_mut(|d| d.insert_temp(id, this_pass));
    let is_opening_frame = last_pass != Some(this_pass.wrapping_sub(1));
    !is_opening_frame && clicked_outside_window(ctx, window_rect)
}

use crate::{
    app::AppAction,
    context::AppContext,
    model::{
        qualified_contract::QualifiedContract, qualified_identity::QualifiedIdentity,
        user_role::UserRole,
    },
    ui::contracts_documents::group_actions_screen::GroupActionsScreen,
    ui::theme::DashColors,
    ui::{RootScreenType, Screen, identity::keys::add_key_screen::AddKeyScreen},
};
use arboard::Clipboard;
use dash_sdk::{
    dpp::{
        data_contract::{
            GroupContractPosition,
            accessors::v0::DataContractV0Getters,
            accessors::v1::DataContractV1Getters,
            associated_token::token_configuration::accessors::v0::TokenConfigurationV0Getters,
            change_control_rules::authorized_action_takers::AuthorizedActionTakers,
            document_type::{DocumentType, accessors::DocumentTypeV0Getters},
            group::{Group, accessors::v0::GroupV0Getters},
        },
        identity::{
            KeyType, Purpose, SecurityLevel, TimestampMillis, accessors::IdentityGettersV0,
            identity_public_key::accessors::v0::IdentityPublicKeyGettersV0,
        },
        platform_value::string_encoding::Encoding,
    },
    platform::{Identifier, IdentityPublicKey},
};
use egui::{Color32, ComboBox, Response, Ui};

use super::tokens::tokens_screen::IdentityTokenInfo;

/// Formats a key label for display in combo boxes and lists.
/// Returns a string like "Key 0 | AUTHENTICATION | CRITICAL | ECDSA_SECP256K1"
pub fn format_key_label(key: &IdentityPublicKey) -> String {
    format!(
        "Key {key_id} | {purpose} | {security_level} | {key_type}",
        key_id = key.id(),
        purpose = key.purpose(),
        security_level = key.security_level(),
        key_type = key.key_type()
    )
}

/// Formats a key label with a [DEV] suffix for dev mode display.
pub fn format_key_label_dev(key: &IdentityPublicKey) -> String {
    format!(
        "Key {key_id} | {purpose} | {security_level} | {key_type} [DEV]",
        key_id = key.id(),
        purpose = key.purpose(),
        security_level = key.security_level(),
        key_type = key.key_type()
    )
}

/// Returns the profile, username, or shortened identifier label.
pub fn identity_display_label(app_context: &AppContext, identity: &QualifiedIdentity) -> String {
    app_context.identity_display_label(identity)
}

/// Returns the display label for a QualifiedContract (alias or Base58 ID).
pub fn contract_display_label(contract: &QualifiedContract) -> String {
    contract
        .alias
        .clone()
        .unwrap_or_else(|| contract.contract.id().to_string(Encoding::Base58))
}

/// Computes the allowed security levels for a given transaction type and optional document type.
/// This centralizes the logic that was previously duplicated in multiple places.
pub fn compute_allowed_security_levels(
    transaction_type: TransactionType,
    document_type: Option<&DocumentType>,
) -> Vec<SecurityLevel> {
    match (transaction_type, document_type) {
        (
            TransactionType::DocumentAction | TransactionType::UsernameRegistration,
            Some(doc_type),
        ) => crate::model::identity_key_usability::document_security_levels(doc_type.as_ref()),
        _ => transaction_type.allowed_security_levels(),
    }
}

/// Result of checking token action authorization.
/// Contains the group if applicable and any error message.
pub struct TokenAuthorizationResult {
    pub group: Option<(GroupContractPosition, Group)>,
    pub error_message: Option<String>,
    pub is_unilateral_group_member: bool,
}

/// Checks if the given identity is authorized to perform a token action.
/// This centralizes the authorization checking logic used across token screens (mint, burn, pause, etc.).
///
/// # Arguments
/// * `action_takers` - The authorized action takers for the operation
/// * `identity_token_info` - The token and identity information
/// * `action_name` - Human-readable name of the action (e.g., "mint", "burn")
///
/// # Returns
/// A `TokenAuthorizationResult` containing the group (if applicable), any error message,
/// and whether the user is a unilateral group member.
pub fn check_token_authorization(
    action_takers: &AuthorizedActionTakers,
    identity_token_info: &IdentityTokenInfo,
    action_name: &str,
) -> TokenAuthorizationResult {
    let mut error_message = None;

    let group = match action_takers {
        AuthorizedActionTakers::NoOne => {
            error_message = Some(format!("{action_name} is not allowed on this token"));
            None
        }
        AuthorizedActionTakers::ContractOwner => {
            if identity_token_info.data_contract.contract.owner_id()
                != identity_token_info.identity.identity.id()
            {
                error_message = Some(format!(
                    "You are not allowed to {action} this token. Only the contract owner is.",
                    action = action_name.to_lowercase()
                ));
            }
            None
        }
        AuthorizedActionTakers::Identity(identifier) => {
            if identifier != &identity_token_info.identity.identity.id() {
                error_message = Some(format!(
                    "You are not allowed to {action} this token",
                    action = action_name.to_lowercase()
                ));
            }
            None
        }
        AuthorizedActionTakers::MainGroup => {
            match identity_token_info.token_config.main_control_group() {
                None => {
                    error_message = Some(
                        "Invalid contract: No main control group, though one should exist"
                            .to_string(),
                    );
                    None
                }
                Some(group_pos) => {
                    match identity_token_info
                        .data_contract
                        .contract
                        .expected_group(group_pos)
                    {
                        Ok(group) => Some((group_pos, group.clone())),
                        Err(error) => {
                            tracing::debug!(?error, "Main token control group lookup failed");
                            error_message = Some(
                                "The token contract does not contain its main control group. Refresh the token and try again."
                                    .to_string(),
                            );
                            None
                        }
                    }
                }
            }
        }
        AuthorizedActionTakers::Group(group_pos) => {
            match identity_token_info
                .data_contract
                .contract
                .expected_group(*group_pos)
            {
                Ok(group) => Some((*group_pos, group.clone())),
                Err(error) => {
                    tracing::debug!(?error, "Token control group lookup failed");
                    error_message = Some(
                        "The token contract does not contain the required control group. Refresh the token and try again."
                            .to_string(),
                    );
                    None
                }
            }
        }
    };

    let is_unilateral_group_member = if let Some((_, ref g)) = group {
        g.members()
            .get(&identity_token_info.identity.identity.id())
            .map(|power| *power >= g.required_power())
            .unwrap_or(false)
    } else {
        false
    };

    TokenAuthorizationResult {
        group,
        error_message,
        is_unilateral_group_member,
    }
}

/// Helper function to create a styled info icon button with a circle and "i"
/// Returns a Response that can be checked for .clicked() to show an info popup
pub fn info_icon_button(ui: &mut egui::Ui, hover_text: &str) -> Response {
    let size = 16.0;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());

    if ui.is_rect_visible(rect) {
        let is_hovered = response.hovered();
        let color = if is_hovered {
            Color32::from_rgb(100, 180, 255) // Brighter blue on hover
        } else {
            Color32::from_rgb(70, 130, 180) // Steel blue
        };

        let center = rect.center();
        let radius = size / 2.0 - 1.0;

        // Draw circle outline
        ui.painter()
            .circle_stroke(center, radius, egui::Stroke::new(1.5, color));

        // Draw "i" text in the center
        ui.painter().text(
            center,
            egui::Align2::CENTER_CENTER,
            "i",
            egui::FontId::proportional(11.0),
            color,
        );
    }

    // Screen readers get a short button name; the explanation is its description.
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::accesskit::Role::Button,
            ui.is_enabled(),
            "More information",
        )
    });
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.set_description(hover_text));

    response.clickable_tooltip(hover_text)
}

pub fn copy_text_to_clipboard(text: &str) -> Result<(), String> {
    let mut clipboard = Clipboard::new().map_err(|e| e.to_string())?;
    clipboard
        .set_text(text.to_string())
        .map_err(|e| e.to_string())
}

/// Transaction types that require specific key filtering
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TransactionType {
    /// Register a new data contract - requires Authentication keys with High or Critical security level
    RegisterContract,
    /// Update an existing data contract - requires Authentication keys with Critical security level only
    UpdateContract,
    /// Transfer credits - requires Transfer purpose keys
    Transfer,
    /// Withdraw from identity - requires Transfer or Owner purpose keys
    Withdraw,
    /// Generic document creation/update - security level depends on document type
    DocumentAction,
    /// Token actions such as minting - requires Critical Authentication keys
    TokenAction,
    /// Token action of transferring tokens
    TokenTransfer,
    /// Token action of claiming
    TokenClaim,
    /// DashPay contact request - requires Authentication keys for signing (ENCRYPTION key for ECDH is auto-selected)
    ContactRequest,
    /// DPNS username registration - requires ECDSA Authentication keys; security level depends on the document type
    UsernameRegistration,
}

impl TransactionType {
    /// Returns the allowed purposes for this transaction type
    pub fn allowed_purposes(&self) -> Vec<Purpose> {
        match self {
            TransactionType::RegisterContract | TransactionType::UpdateContract => {
                vec![Purpose::AUTHENTICATION]
            }
            TransactionType::Transfer => vec![Purpose::TRANSFER],
            TransactionType::Withdraw => vec![Purpose::TRANSFER, Purpose::OWNER], // Owner keys handled separately
            TransactionType::DocumentAction | TransactionType::TokenAction => {
                vec![Purpose::AUTHENTICATION]
            }
            TransactionType::TokenTransfer | TransactionType::TokenClaim => {
                vec![Purpose::TRANSFER, Purpose::AUTHENTICATION]
            }
            TransactionType::ContactRequest | TransactionType::UsernameRegistration => {
                vec![Purpose::AUTHENTICATION]
            }
        }
    }

    /// The key types this transaction type is signed with, or `None` when
    /// every key type is accepted: the ones its automatic key choice takes.
    /// Never a type Platform refuses.
    pub fn allowed_key_types(&self) -> Option<&'static [KeyType]> {
        match self {
            TransactionType::ContactRequest => {
                Some(crate::model::qualified_identity::DASHPAY_SIGNING_KEY_TYPES)
            }
            TransactionType::UsernameRegistration => {
                Some(crate::model::dpns_usernames::DPNS_SIGNING_KEY_TYPES)
            }
            TransactionType::TokenTransfer
            | TransactionType::TokenClaim
            | TransactionType::RegisterContract
            | TransactionType::UpdateContract
            | TransactionType::Transfer
            | TransactionType::Withdraw
            | TransactionType::DocumentAction
            | TransactionType::TokenAction => {
                Some(crate::model::identity_key_usability::PLATFORM_SIGNING_KEY_TYPES)
            }
        }
    }

    /// Returns the allowed security levels for this transaction type
    pub fn allowed_security_levels(&self) -> Vec<SecurityLevel> {
        match self {
            TransactionType::RegisterContract => vec![SecurityLevel::CRITICAL, SecurityLevel::HIGH],
            TransactionType::UpdateContract => vec![SecurityLevel::CRITICAL],
            TransactionType::Transfer => vec![SecurityLevel::CRITICAL],
            TransactionType::Withdraw => vec![SecurityLevel::CRITICAL],
            TransactionType::DocumentAction => vec![
                SecurityLevel::CRITICAL,
                SecurityLevel::HIGH,
                SecurityLevel::MEDIUM,
            ],
            TransactionType::TokenAction
            | TransactionType::TokenTransfer
            | TransactionType::TokenClaim => vec![SecurityLevel::CRITICAL],
            TransactionType::ContactRequest | TransactionType::UsernameRegistration => {
                vec![SecurityLevel::CRITICAL, SecurityLevel::HIGH]
            }
        }
    }

    /// Returns a descriptive label for the transaction type
    pub fn label(&self) -> &'static str {
        match self {
            TransactionType::RegisterContract => "Register Contract",
            TransactionType::UpdateContract => "Update Contract",
            TransactionType::Transfer => "Transfer",
            TransactionType::Withdraw => "Withdraw",
            TransactionType::DocumentAction => "Document Action",
            TransactionType::TokenAction => "Token Action",
            TransactionType::TokenTransfer => "Token Send",
            TransactionType::TokenClaim => "Token Claim",
            TransactionType::ContactRequest => "Contact Request",
            TransactionType::UsernameRegistration => "Username Registration",
        }
    }
}

/// `identity`'s current copy of `key`, while this device holds its private
/// half and it can sign in `scope` now.
pub(crate) fn signable_key_now<'a>(
    identity: &'a QualifiedIdentity,
    key: &IdentityPublicKey,
    scope: SigningScope<'_>,
) -> Option<&'a IdentityPublicKey> {
    identity.current_public_key(key).filter(|live| {
        identity.holds_obtainable_key(live)
            && !key_caveats(live, scope, now_ms())
                .iter()
                .any(KeyCaveat::blocks_signing)
    })
}

/// Re-evaluate a contract key when the network confirms or changes its rules.
/// A manually selected key is retained while the identity still holds it and
/// the active protocol permits its limits.
pub(crate) fn refresh_contract_signing_key(
    app_context: &AppContext,
    identity: Option<&QualifiedIdentity>,
    selected_key: &mut Option<IdentityPublicKey>,
    security_levels: &[SecurityLevel],
) -> bool {
    let scope = app_context.contract_signing_scope();
    let next = identity.and_then(|identity| {
        selected_key
            .as_ref()
            .and_then(|key| signable_key_now(identity, key, scope))
            .or_else(|| {
                identity.signing_key_now(
                    crate::model::identity_key_usability::KeyRequirements::new(
                        Purpose::AUTHENTICATION,
                        security_levels,
                        scope,
                    ),
                )
            })
    });
    if selected_key.as_ref() == next {
        return false;
    }
    *selected_key = next.cloned();
    true
}

/// Explain why contract signing cannot proceed before the network is known.
pub(crate) fn contract_signing_key_notice(
    app_context: &AppContext,
    identity: Option<&QualifiedIdentity>,
    security_levels: &[SecurityLevel],
) -> &'static str {
    if app_context
        .protocol_version_info()
        .verified_version
        .is_none()
        && identity.is_some_and(|identity| {
            identity
                .signing_key_now(crate::model::identity_key_usability::KeyRequirements::new(
                    Purpose::AUTHENTICATION,
                    security_levels,
                    SigningScope::DataContract {
                        protocol_version: Some(14),
                    },
                ))
                .is_some()
        })
    {
        "The network's signing rules are not confirmed yet. Wait for the connection to refresh and try again."
    } else {
        "This identity has no key on this device that can sign this action. Add or load a suitable key from the identity's keys, or select another identity."
    }
}

/// What a key chooser offers for one transaction: the purposes, security
/// levels and key types the transaction accepts, and the scope its key signs
/// in. The "no eligible key" gate and the list entries both judge keys by it,
/// so the gate never opens onto an empty list.
#[derive(Debug, Clone, Copy)]
struct KeyFilter<'a> {
    purposes: &'a [Purpose],
    security_levels: &'a [SecurityLevel],
    /// `None` accepts every key type.
    key_types: Option<&'a [KeyType]>,
    scope: SigningScope<'a>,
}

impl<'a> KeyFilter<'a> {
    /// The filter for `transaction_type` within `scope`, at
    /// `security_levels` (see [`compute_allowed_security_levels`]).
    fn new(
        transaction_type: TransactionType,
        purposes: &'a [Purpose],
        security_levels: &'a [SecurityLevel],
        scope: SigningScope<'a>,
        protocol_version: Option<u32>,
    ) -> Self {
        Self {
            purposes,
            security_levels,
            key_types: transaction_type.allowed_key_types(),
            scope: match transaction_type {
                TransactionType::RegisterContract | TransactionType::UpdateContract => {
                    SigningScope::DataContract { protocol_version }
                }
                _ => scope,
            },
        }
    }

    /// Whether `key` has a purpose, security level and key type the
    /// transaction accepts. Developer mode lists keys failing this, tagged.
    fn accepts(&self, key: &IdentityPublicKey) -> bool {
        self.purposes.contains(&key.purpose())
            && self.security_levels.contains(&key.security_level())
            && self
                .key_types
                .is_none_or(|types| types.contains(&key.key_type()))
    }

    /// Whether `key` is ever listed: Platform refuses a disabled key, and a
    /// key bound to another contract or document type, so no mode offers
    /// them.
    fn may_sign(&self, key: &IdentityPublicKey, now: TimestampMillis) -> bool {
        let caveats = key_caveats(key, self.scope, now);
        !key.is_disabled()
            && offered_for_manual_choice(&caveats)
            && (!matches!(self.scope, SigningScope::DataContract { .. })
                || !caveats.iter().any(KeyCaveat::blocks_signing))
    }

    /// Whether `key` is listed outside developer mode.
    fn offers(&self, key: &IdentityPublicKey, now: TimestampMillis) -> bool {
        self.accepts(key) && self.may_sign(key, now)
    }
}

/// The keys `identity`'s chooser lists under `filter`, each as the identity
/// holds it now: filed keys whose private half this device can obtain and
/// that Platform may accept here. Outside developer mode also only keys of a
/// purpose, security level and key type the transaction accepts.
fn listed_keys<'a>(
    identity: &'a QualifiedIdentity,
    filter: KeyFilter<'a>,
    is_dev_mode: bool,
    now: TimestampMillis,
) -> impl Iterator<Item = &'a IdentityPublicKey> + 'a {
    identity
        .private_keys
        .identity_public_keys()
        .into_iter()
        // The stored copy may predate a limits raise: judge, label and hand
        // on the key as the identity holds it now, skipping one it no longer
        // holds.
        .filter_map(|key_ref| identity.current_public_key(&key_ref.1.identity_public_key))
        // Platform rejects signing with a disabled key or a key bound
        // elsewhere, and no signer here can produce a private half this
        // device cannot obtain, so never offer one — not even in dev mode,
        // where the override only relaxes purpose, security-level and key
        // type filters, not signability.
        .filter(move |key| filter.may_sign(key, now) && identity.holds_obtainable_key(key))
        .filter(move |key| is_dev_mode || filter.accepts(key))
}

/// Whether `identity` has (a) a key the chooser lists outside developer mode
/// and (b) a public key `filter` offers whose private half this device cannot
/// obtain: not loaded, kept in the legacy encrypted form, or derived from a
/// wallet that is not here. Keys are judged as the identity holds them now,
/// as the list judges them.
fn key_eligibility(
    identity: &QualifiedIdentity,
    filter: &KeyFilter<'_>,
    now: TimestampMillis,
) -> (bool, bool) {
    let has_suitable_keys_with_private =
        listed_keys(identity, *filter, false, now).next().is_some();

    let has_eligible_public_keys_without_private = identity
        .identity
        .public_keys()
        .values()
        .any(|pub_key| filter.offers(pub_key, now) && !identity.holds_obtainable_key(pub_key));

    (
        has_suitable_keys_with_private,
        has_eligible_public_keys_without_private,
    )
}

/// Renders the "no eligible key" notice plus an "Add New Key" button for `identity`.
fn render_no_eligible_key_group(
    ui: &mut Ui,
    app_context: &Arc<AppContext>,
    identity: &QualifiedIdentity,
    transaction_type: TransactionType,
    has_eligible_public_keys_without_private: bool,
) -> AppAction {
    let mut action = AppAction::None;
    ui.group(|ui| {
        ui.set_min_width(220.0);
        ui.vertical(|ui| {
            ui.label("No eligible key. This transaction type requires:");
            ui.label(format!("{transaction_type} key", transaction_type = transaction_type.label()));

            if has_eligible_public_keys_without_private {
                ui.label(
                    "This identity has an eligible public key, but its private key isn't loaded into Dash Evo Tool yet.",
                );
                ui.label(
                    "Load the private key from the Identities screen, or add a new key with the button below.",
                );
            }

            ui.add_space(5.0);

            if ui.button("Add New Key to Identity").clicked() {
                action = AppAction::AddScreen(Screen::AddKeyScreen(AddKeyScreen::new(
                    identity.clone(),
                    app_context,
                )));
            }
        });
    });
    action
}

/// Renders a ComboBox listing `identity`'s loaded private keys `filter` offers.
///
/// With `identity` `None`, prompts the user to pick an identity first. Developer mode also
/// lists keys of another purpose, security level or key type, tagged via
/// [`format_key_label_dev`]. `label_id` is the label that names the combo box.
#[allow(clippy::too_many_arguments)]
fn render_key_combo(
    ui: &mut Ui,
    label_id: egui::Id,
    combo_id: &str,
    width: f32,
    identity: Option<&QualifiedIdentity>,
    selected_key: &mut Option<IdentityPublicKey>,
    filter: &KeyFilter<'_>,
    is_dev_mode: bool,
) -> bool {
    let now = now_ms();
    let mut picked = false;
    ComboBox::from_id_salt(combo_id)
        .width(width)
        .selected_text(
            selected_key
                .as_ref()
                .map(format_key_label)
                .unwrap_or_else(|| "Select Key…".into()),
        )
        .show_ui(ui, |kui| {
            let Some(qi) = identity else {
                kui.label("Pick an identity first");
                return;
            };
            for key in listed_keys(qi, *filter, is_dev_mode, now) {
                let is_dev_override = !filter.accepts(key);
                let label = if is_dev_override {
                    format_key_label_dev(key)
                } else {
                    format_key_label(key)
                };
                // A key Platform may refuse stays selectable (the user may know
                // better, e.g. a contract group that covers this contract), but
                // its entry says why it may not work.
                let label = key_entry_label(&label, key_caveats(key, filter.scope, now).first());

                if kui
                    .selectable_label(selected_key.as_ref() == Some(key), label)
                    .clicked()
                {
                    *selected_key = Some(key.clone());
                    picked = true;
                }
            }
        })
        .response
        .labelled_by(label_id);

    if let (Some(qi), Some(selected)) = (identity, selected_key.as_ref()) {
        let live = qi.live_public_key(selected);
        if live != selected {
            *selected_key = Some(live.clone());
        }
    }
    if let Some(key) = selected_key.as_ref() {
        render_key_caveats(ui, &key_caveats(key, filter.scope, now));
    }
    picked
}

/// Whether the key's caveats permit an explicit choice. Callers also
/// enforce disabled-key and operation-specific signing rules.
pub(crate) fn offered_for_manual_choice(caveats: &[KeyCaveat]) -> bool {
    !caveats.iter().any(|caveat| {
        matches!(
            caveat,
            KeyCaveat::OutOfBounds | KeyCaveat::ContractRequiresUnlimitedKey
        )
    })
}

/// A key list entry for the key labelled `label`, naming its most severe
/// caveat. Each entry is one complete template, so it translates as a unit.
fn key_entry_label(label: &str, caveat: Option<&KeyCaveat>) -> String {
    match caveat {
        Some(KeyCaveat::Expired { .. }) => format!("{label} (expired)"),
        Some(KeyCaveat::ContractGroupBound { .. }) => format!("{label} (contract group)"),
        Some(KeyCaveat::Budgeted { .. }) => format!("{label} (spending limit)"),
        Some(KeyCaveat::Expiring { .. }) => format!("{label} (expires)"),
        // Disabled keys and keys bound to another contract or document type
        // are never listed, so no entry names them.
        Some(
            KeyCaveat::Disabled | KeyCaveat::OutOfBounds | KeyCaveat::ContractRequiresUnlimitedKey,
        )
        | None => label.to_string(),
    }
}

/// The user-facing explanation of a key caveat: what it means and what to do.
pub(crate) fn key_caveat_message(caveat: &KeyCaveat) -> String {
    match caveat {
        KeyCaveat::ContractRequiresUnlimitedKey => "This key has a spending limit or an expiry date, so it cannot create or update contracts. Choose a key without either restriction.".to_string(),
        KeyCaveat::Disabled => "This key is disabled, so the network will reject anything signed with it. Choose another key.".to_string(),
        KeyCaveat::Expired { expired_at } => format!(
            "This key expired on {date}, so the network will reject anything signed with it. Choose another key.",
            date = crate::model::datetime::local_date_time_from_unix_millis(*expired_at)
        ),
        KeyCaveat::OutOfBounds => "This key can only sign for a different contract or document type, so the network will reject this action. Choose another key.".to_string(),
        KeyCaveat::ContractGroupBound { group_id } => format!(
            "This key can only sign for the contracts in contract group {group_id}. If this contract is not in that group, the network rejects the action. Choose another key if you are not sure.",
            group_id = group_id.to_string(Encoding::Base58)
        ),
        KeyCaveat::Budgeted { total_budget } => format!(
            "This key has a lifetime spending limit of {amount}. Once the limit is used up, the network rejects actions signed with it. Its details page shows how much is left.",
            amount = format_credits_as_dash(*total_budget)
        ),
        KeyCaveat::Expiring { expires_at } => format!(
            "This key stops working on {date}.",
            date = crate::model::datetime::local_date_time_from_unix_millis(*expires_at)
        ),
    }
}

/// Renders the caveats of the selected signing key under a key chooser.
fn render_key_caveats(ui: &mut Ui, caveats: &[KeyCaveat]) {
    let dark_mode = ui.style().visuals.dark_mode;
    for caveat in caveats {
        let color = if caveat.blocks_signing() {
            DashColors::error_color(dark_mode)
        } else {
            DashColors::warning_color(dark_mode)
        };
        ui.label(egui::RichText::new(key_caveat_message(caveat)).color(color));
    }
}

/// Renders a centered title + description block (used above success-screen buttons).
fn render_info_section(ui: &mut Ui, title: &str, description: &str) {
    ui.add_space(24.0);
    let description_width = 500.0_f32.min(ui.available_width() - 40.0);
    ui.allocate_ui_with_layout(
        egui::Vec2::new(description_width, 0.0),
        egui::Layout::top_down(egui::Align::Center),
        |ui| {
            let dark_mode = ui.style().visuals.dark_mode;
            ui.label(
                egui::RichText::new(title)
                    .size(16.0)
                    .strong()
                    .color(DashColors::text_primary(dark_mode)),
            );
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(description)
                    .size(14.0)
                    .color(DashColors::text_secondary(dark_mode)),
            );
        },
    );
}

/// `scope` is what the chosen key will sign, for the contract-bounds warning
/// under the chooser.
pub fn add_key_chooser(
    ui: &mut Ui,
    app_context: &Arc<AppContext>,
    identity: &QualifiedIdentity,
    selected_key: &mut Option<IdentityPublicKey>,
    transaction_type: TransactionType,
    scope: SigningScope<'_>,
) -> AppAction {
    add_key_chooser_with_doc_type(
        ui,
        app_context,
        identity,
        selected_key,
        transaction_type,
        None,
        scope,
    )
}

/// Key chooser that filters keys based on transaction type, document type and dev mode.
/// Use this when you already have a specific identity and just need to select a key.
pub fn add_key_chooser_with_doc_type(
    ui: &mut Ui,
    app_context: &Arc<AppContext>,
    identity: &QualifiedIdentity,
    selected_key: &mut Option<IdentityPublicKey>,
    transaction_type: TransactionType,
    document_type: Option<&DocumentType>,
    scope: SigningScope<'_>,
) -> AppAction {
    let allowed_security_levels = compute_allowed_security_levels(transaction_type, document_type);
    add_key_chooser_with_security_levels(
        ui,
        app_context,
        identity,
        selected_key,
        transaction_type,
        &allowed_security_levels,
        scope,
    )
}

/// Key chooser offering keys at `allowed_security_levels` only, for a
/// transaction whose accepted levels no single document type decides (a
/// username registration signs both DPNS preorder and domain documents).
/// Otherwise as [`add_key_chooser_with_doc_type`].
pub fn add_key_chooser_with_security_levels(
    ui: &mut Ui,
    app_context: &Arc<AppContext>,
    identity: &QualifiedIdentity,
    selected_key: &mut Option<IdentityPublicKey>,
    transaction_type: TransactionType,
    allowed_security_levels: &[SecurityLevel],
    scope: SigningScope<'_>,
) -> AppAction {
    add_key_chooser_with_selection(
        ui,
        app_context,
        identity,
        selected_key,
        transaction_type,
        allowed_security_levels,
        scope,
    )
    .0
}

/// Reports an explicit pick, including a click on the key already selected.
pub(crate) fn add_key_chooser_with_selection(
    ui: &mut Ui,
    app_context: &Arc<AppContext>,
    identity: &QualifiedIdentity,
    selected_key: &mut Option<IdentityPublicKey>,
    transaction_type: TransactionType,
    allowed_security_levels: &[SecurityLevel],
    scope: SigningScope<'_>,
) -> (AppAction, bool) {
    let is_dev_mode = app_context.user_role().at_least(UserRole::Developer);
    let allowed_purposes = transaction_type.allowed_purposes();
    let filter = KeyFilter::new(
        transaction_type,
        &allowed_purposes,
        allowed_security_levels,
        scope,
        app_context.protocol_version_info().verified_version,
    );

    let (has_suitable_keys_with_private, has_eligible_public_keys_without_private) =
        key_eligibility(identity, &filter, now_ms());

    if !is_dev_mode && !has_suitable_keys_with_private {
        return (
            render_no_eligible_key_group(
                ui,
                app_context,
                identity,
                transaction_type,
                has_eligible_public_keys_without_private,
            ),
            false,
        );
    }

    let picked = ui.horizontal(|ui| {
        let label = ui
            .vertical(|ui| {
                ui.add_space(15.0);
                ui.label("Key:")
            })
            .inner;
        render_key_combo(
            ui,
            label.id,
            "key_chooser_combo",
            300.0,
            Some(identity),
            selected_key,
            &filter,
            is_dev_mode,
        )
    });
    (AppAction::None, picked.inner)
}

/// Identity key chooser that filters keys based on transaction type and dev mode
pub fn add_identity_key_chooser<'a, T>(
    ui: &mut Ui,
    app_context: &Arc<AppContext>,
    identities: T,
    selected_identity: &mut Option<QualifiedIdentity>,
    selected_key: &mut Option<IdentityPublicKey>,
    transaction_type: TransactionType,
    scope: SigningScope<'_>,
) -> AppAction
where
    T: Iterator<Item = &'a QualifiedIdentity>,
{
    add_identity_key_chooser_with_doc_type(
        ui,
        app_context,
        identities,
        selected_identity,
        selected_key,
        transaction_type,
        None,
        scope,
    )
}

/// Identity key chooser that filters keys based on transaction type, document type and dev mode
#[allow(clippy::too_many_arguments)]
pub fn add_identity_key_chooser_with_doc_type<'a, T>(
    ui: &mut Ui,
    app_context: &Arc<AppContext>,
    identities: T,
    selected_identity: &mut Option<QualifiedIdentity>,
    selected_key: &mut Option<IdentityPublicKey>,
    transaction_type: TransactionType,
    document_type: Option<&DocumentType>,
    scope: SigningScope<'_>,
) -> AppAction
where
    T: Iterator<Item = &'a QualifiedIdentity>,
{
    let is_dev_mode = app_context.user_role().at_least(UserRole::Developer);
    let mut action = AppAction::None;

    egui::Grid::new("identity_key_chooser_grid")
        .num_columns(2)
        .spacing([10.0, 5.0])
        .striped(false)
        .show(ui, |ui| {
            let identity_label = ui.label("Identity:");
            ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                ComboBox::from_id_salt("identity_combo")
                    .width(220.0)
                    .selected_text(
                        selected_identity
                            .as_ref()
                            .map(|qi| identity_display_label(app_context, qi))
                            .unwrap_or_else(|| "Select Identity…".into()),
                    )
                    .show_ui(ui, |iui| {
                        for qi in identities {
                            let label = identity_display_label(app_context, qi);
                            if iui
                                .selectable_label(selected_identity.as_ref() == Some(qi), label)
                                .clicked()
                            {
                                *selected_identity = Some(qi.clone());
                                *selected_key = None; // Clear key selection when identity changes
                            }
                        }
                    })
                    .response
                    .labelled_by(identity_label.id);
            });

            ui.end_row();

            let key_label = ui.label("Key:");

            ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                let allowed_purposes = transaction_type.allowed_purposes();
                let allowed_security_levels =
                    compute_allowed_security_levels(transaction_type, document_type);
                let filter = KeyFilter::new(
                    transaction_type,
                    &allowed_purposes,
                    &allowed_security_levels,
                    scope,
                    app_context.protocol_version_info().verified_version,
                );

                // Show the "no eligible key" notice instead of the combo when the selected
                // identity has no loaded eligible key (outside developer mode).
                let mut show_combo = true;
                if let Some(qi) = selected_identity.as_ref() {
                    let (has_suitable_keys_with_private, has_eligible_public_keys_without_private) =
                        key_eligibility(qi, &filter, now_ms());
                    if !is_dev_mode && !has_suitable_keys_with_private {
                        show_combo = false;
                        action = render_no_eligible_key_group(
                            ui,
                            app_context,
                            qi,
                            transaction_type,
                            has_eligible_public_keys_without_private,
                        );
                    }
                }

                if show_combo {
                    render_key_combo(
                        ui,
                        key_label.id,
                        "key_combo",
                        220.0,
                        selected_identity.as_ref(),
                        selected_key,
                        &filter,
                        is_dev_mode,
                    );
                }
            });
            ui.end_row();
        });

    action
}

pub fn add_contract_doc_type_chooser_with_filtering(
    ui: &mut Ui,
    search_term: &mut String,
    app_context: &Arc<AppContext>,
    selected_contract: &mut Option<QualifiedContract>,
    selected_doc_type: &mut Option<DocumentType>,
) {
    let contracts = app_context.get_contracts().unwrap_or_default();
    let search_term_lowercase = search_term.to_lowercase();
    let filtered = contracts.iter().filter(|qc| {
        contract_display_label(qc)
            .to_lowercase()
            .contains(&search_term_lowercase)
    });

    add_contract_doc_type_chooser_pre_filtered(
        ui,
        search_term,
        filtered,
        selected_contract,
        selected_doc_type,
    );
}

/// Selects `contract` in the contract/document-type chooser and drops a
/// document type that belongs to another contract.
fn select_contract(
    selected_contract: &mut Option<QualifiedContract>,
    selected_doc_type: &mut Option<DocumentType>,
    contract: &QualifiedContract,
) {
    if selected_doc_type
        .as_ref()
        .is_some_and(|doc_type| doc_type.data_contract_id() != contract.contract.id())
    {
        *selected_doc_type = None;
    }
    *selected_contract = Some(contract.clone());
}

/// Extremely compact chooser: just two combo-boxes (Contract ▸ Doc-Type)
///
/// * No collapsible tree.
/// * Optional search box on top.
/// * Emits `ContractTask::RemoveContract` via a small “🗑” button next to the contract picker.
pub fn add_contract_doc_type_chooser_pre_filtered<'a, T>(
    ui: &mut Ui,
    search_term: &mut String,
    filtered_contracts: T,
    selected_contract: &mut Option<QualifiedContract>,
    selected_doc_type: &mut Option<DocumentType>,
) where
    T: Iterator<Item = &'a QualifiedContract>,
{
    egui::Grid::new("contract_doc_type_grid")
        .num_columns(2)
        .spacing([10.0, 5.0])
        .striped(false)
        .show(ui, |ui| {
            let filter_label = ui.label("Filter contracts:");
            ui.add(styled_text_edit_singleline(search_term))
                .labelled_by(filter_label.id);
            ui.end_row();

            let contract_label = ui.label("Contract:");
            ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                ComboBox::from_id_salt("contract_combo")
                    .width(220.0)
                    .selected_text(
                        selected_contract
                            .as_ref()
                            .map(contract_display_label)
                            .unwrap_or_else(|| "Select Contract…".into()),
                    )
                    .show_ui(ui, |cui| {
                        for qc in filtered_contracts {
                            let label = contract_display_label(qc);
                            if cui
                                .selectable_label(selected_contract.as_ref() == Some(qc), label)
                                .clicked()
                            {
                                select_contract(selected_contract, selected_doc_type, qc);
                            }
                        }
                    })
                    .response
                    .labelled_by(contract_label.id);
            });

            ui.end_row();

            let doc_type_label = ui.label("Doc Type:");
            ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                ComboBox::from_id_salt("doctype_combo")
                    .width(220.0)
                    .selected_text(
                        selected_doc_type
                            .as_ref()
                            .map(|d| d.name().to_owned())
                            .unwrap_or_else(|| "Select Doc Type…".into()),
                    )
                    .show_ui(ui, |dui| {
                        if let Some(qc) = selected_contract {
                            for name in qc.contract.document_types().keys() {
                                if dui
                                    .selectable_label(
                                        selected_doc_type
                                            .as_ref()
                                            .map(|cur| cur.name() == name)
                                            .unwrap_or(false),
                                        name,
                                    )
                                    .clicked()
                                {
                                    *selected_doc_type =
                                        qc.contract.document_type_cloned_for_name(name).ok();
                                }
                            }
                        } else {
                            dui.label("Pick a contract first");
                        }
                    })
                    .response
                    .labelled_by(doc_type_label.id);
            });
            ui.end_row();
        });
}

/// Extremely compact chooser: just two combo-boxes (Contract ▸ Doc-Type)
///
/// * No collapsible tree.
/// * Optional search box on top.
pub fn add_contract_chooser_pre_filtered<'a, T>(
    ui: &mut Ui,
    search_term: &mut String,
    filtered_contracts: T,
    selected_contract: &mut Option<QualifiedContract>,
) where
    T: Iterator<Item = &'a QualifiedContract>,
{
    egui::Grid::new("contract_doc_type_grid")
        .num_columns(2)
        .spacing([10.0, 5.0])
        .striped(false)
        .show(ui, |ui| {
            let filter_label = ui.label("Filter contracts:");
            ui.add(styled_text_edit_singleline(search_term))
                .labelled_by(filter_label.id);
            ui.end_row();

            let contract_label = ui.label("Contract:");
            ComboBox::from_id_salt("contract_chooser")
                .width(220.0)
                .selected_text(
                    selected_contract
                        .as_ref()
                        .map(contract_display_label)
                        .unwrap_or_else(|| "Select Contract…".into()),
                )
                .show_ui(ui, |cui| {
                    for qc in filtered_contracts {
                        let label = contract_display_label(qc);
                        if cui
                            .selectable_label(selected_contract.as_ref() == Some(qc), label)
                            .clicked()
                        {
                            *selected_contract = Some(qc.clone());
                        }
                    }
                })
                .response
                .labelled_by(contract_label.id);

            ui.end_row();
        });
}

pub fn render_group_action_text(
    ui: &mut Ui,
    group: &Option<(u16, Group)>,
    identity_token_info: &IdentityTokenInfo,
    group_action_type_str: &str,
    group_action_id: &Option<Identifier>,
) -> String {
    if let Some(group_action_id) = group_action_id {
        ui.add_space(20.0);
        ui.add(egui::Label::new(
            egui::RichText::new("This is a group action.")
                .heading()
                .color(egui::Color32::DARK_RED),
        ));

        ui.add_space(10.0);
        ui.label(format!(
            "You are signing an active {action_type} group action (Action ID {action_id})",
            action_type = group_action_type_str,
            action_id = group_action_id.to_string(Encoding::Base58)
        ));
        format!("Sign {group_action_type_str}")
    } else if let Some((_, group)) = group.as_ref() {
        let your_power = group
            .members()
            .get(&identity_token_info.identity.identity.id());

        ui.add_space(20.0);
        ui.add(egui::Label::new(
            egui::RichText::new("This is a group action.")
                .heading()
                .color(egui::Color32::DARK_RED),
        ));

        if your_power.is_none() {
            ui.add_space(10.0);
            ui.colored_label(
                Color32::DARK_RED,
                format!(
                    "You are not a valid group member for {action_type} on this token",
                    action_type = group_action_type_str
                ),
            );
            return format!("Test {group_action_type_str} (Should fail)");
        }

        ui.add_space(10.0);
        if let Some(your_power) = your_power {
            if *your_power >= group.required_power() {
                ui.label("You are a unilateral group member.\nYou do not need other group members to sign off on this action for it to process.".to_string());
                group_action_type_str.to_string()
            } else {
                ui.label(format!("You are not a unilateral group member.\nYou can initiate the {group_action_type_str} action but will need other group members to sign off on it for it to process.\nThis action requires a total power of {required_power}.\nYour power is {your_power}.", required_power = group.required_power()));

                ui.add_space(10.0);
                ui.label(format!(
                    "Other group members are: \n{members}",
                    members = group
                        .members()
                        .iter()
                        .filter_map(|(member, power)| {
                            if member != &identity_token_info.identity.identity.id() {
                                Some(format!(" - {member} with power {power}"))
                            } else {
                                None
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", \n")
                ));
                format!("Initiate Group {group_action_type_str}")
            }
        } else {
            format!("Test {group_action_type_str} (It should fail)")
        }
    } else {
        group_action_type_str.to_string()
    }
}

pub fn show_success_screen(
    ui: &mut Ui,
    success_message: String,
    action_buttons: Vec<(String, AppAction)>,
) -> AppAction {
    show_success_screen_with_info(ui, success_message, action_buttons, None)
}

/// Shows a success screen with an optional info section above the buttons.
/// The info section takes a title and description that will be displayed in a centered box.
pub fn show_success_screen_with_info(
    ui: &mut Ui,
    success_message: String,
    action_buttons: Vec<(String, AppAction)>,
    info_section: Option<(&str, &str)>,
) -> AppAction {
    let mut action = AppAction::None;

    ui.vertical_centered(|ui| {
        ui.add_space(if info_section.is_some() { 60.0 } else { 100.0 });
        ui.heading("🎉");
        ui.heading(success_message);

        // Optional info section (above buttons)
        if let Some((title, description)) = info_section {
            render_info_section(ui, title, description);
        }

        ui.add_space(20.0);
        for button in action_buttons {
            if ui.button(button.0).clicked() {
                action = button.1;
            }
        }

        ui.add_space(if info_section.is_some() { 60.0 } else { 100.0 });
    });
    action
}

/// Shows a success screen for group token actions (mint, burn, pause, resume, freeze, unfreeze, etc.)
/// Handles the three cases:
/// 1. Group action signing (group_action_id is Some) - shows "Back to Group Actions" and "Back to Tokens"
/// 2. Group action initiated (has_group && !is_unilateral) - shows "Back to Tokens" and "Go to Group Actions"
/// 3. Normal action - shows just "Back to Tokens"
pub fn show_group_token_success_screen(
    ui: &mut Ui,
    action_name: &str,
    is_group_action_signing: bool,
    is_unilateral_group_member: bool,
    has_group: bool,
    app_context: &Arc<AppContext>,
) -> AppAction {
    show_group_token_success_screen_with_fee(
        ui,
        action_name,
        is_group_action_signing,
        is_unilateral_group_member,
        has_group,
        app_context,
        None,
    )
}

/// Shows a success screen for group token actions with optional fee info display.
/// Handles the three cases:
/// 1. Group action signing (group_action_id is Some) - shows "Back to Group Actions" and "Back to Tokens"
/// 2. Group action initiated (has_group && !is_unilateral) - shows "Back to Tokens" and "Go to Group Actions"
/// 3. Normal action - shows just "Back to Tokens"
pub fn show_group_token_success_screen_with_fee(
    ui: &mut Ui,
    action_name: &str,
    is_group_action_signing: bool,
    is_unilateral_group_member: bool,
    has_group: bool,
    app_context: &Arc<AppContext>,
    fee_info: Option<(&str, &str)>,
) -> AppAction {
    let mut action = AppAction::None;

    ui.vertical_centered(|ui| {
        ui.add_space(if fee_info.is_some() { 60.0 } else { 100.0 });
        ui.heading("🎉");

        // Determine the success message based on the action type
        if is_group_action_signing {
            ui.heading(format!("Group {action_name} Signing Successful."));
        } else if !is_unilateral_group_member && has_group {
            ui.heading(format!("Group {action_name} Initiated."));
        } else {
            ui.heading(format!("{action_name} Successful."));
        }

        // Optional fee info section
        if let Some((title, description)) = fee_info {
            render_info_section(ui, title, description);
        }

        ui.add_space(20.0);

        // Show appropriate buttons based on the action type
        if is_group_action_signing {
            if ui.button("Back to Group Actions").clicked() {
                action = AppAction::PopScreenAndRefresh;
            }
            if ui.button("Back to Tokens").clicked() {
                action = AppAction::SetMainScreenThenGoToMainScreen(
                    RootScreenType::RootScreenMyTokenBalances,
                );
            }
        } else {
            if ui.button("Back to Tokens").clicked() {
                action = AppAction::PopScreenAndRefresh;
            }

            if !is_unilateral_group_member
                && has_group
                && ui.button("Go to Group Actions").clicked()
            {
                action = AppAction::PopThenAddScreenToMainScreen(
                    RootScreenType::RootScreenDocumentQuery,
                    Screen::GroupActionsScreen(GroupActionsScreen::new(app_context)),
                );
            }
        }
        ui.add_space(if fee_info.is_some() { 60.0 } else { 100.0 });
    });
    action
}

#[cfg(test)]
mod tests {

    #[test]
    fn interop_contract_manual_choice_does_not_offer_expired_keys_on_protocol14() {
        use crate::context::test_support::{auth_key, identity_holding};
        let expired = auth_key(1, SecurityLevel::CRITICAL).with_limits(None, Some(1));
        let identity = identity_holding(&[expired]);
        for action in [
            TransactionType::RegisterContract,
            TransactionType::UpdateContract,
        ] {
            let purposes = action.allowed_purposes();
            let levels = action.allowed_security_levels();
            let filter =
                KeyFilter::new(action, &purposes, &levels, SigningScope::NonBatch, Some(14));
            for dev in [false, true] {
                assert_eq!(listed_keys(&identity, filter, dev, 2).count(), 0);
            }
        }
    }
    #[test]
    fn interop_contract_key_choice_tracks_verified_protocol_changes() {
        use crate::context::test_support::{
            auth_key, identity_holding, prove_protocol_version, test_app_context,
        };
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_app_context(dir.path());
        let key =
            auth_key(1, SecurityLevel::CRITICAL).with_limits(Some(200_000_000_000), Some(u64::MAX));
        let identity = identity_holding(&[key]);
        let mut selected = None;
        let levels = [SecurityLevel::CRITICAL];
        assert!(!refresh_contract_signing_key(
            &ctx,
            Some(&identity),
            &mut selected,
            &levels
        ));
        assert!(selected.is_none(), "a seed is not network confirmation");
        prove_protocol_version(&ctx, 14);
        assert!(refresh_contract_signing_key(
            &ctx,
            Some(&identity),
            &mut selected,
            &levels
        ));
        assert_eq!(selected.as_ref().map(|key| key.id()), Some(1));
        for action in [
            TransactionType::RegisterContract,
            TransactionType::UpdateContract,
        ] {
            let purposes = action.allowed_purposes();
            let levels = action.allowed_security_levels();
            for (version, expected) in [(None, 0), (Some(14), 1), (Some(15), 0)] {
                let filter =
                    KeyFilter::new(action, &purposes, &levels, SigningScope::NonBatch, version);
                for dev in [false, true] {
                    assert_eq!(listed_keys(&identity, filter, dev, 1).count(), expected);
                }
            }
        }
        prove_protocol_version(&ctx, 15);
        assert!(refresh_contract_signing_key(
            &ctx,
            Some(&identity),
            &mut selected,
            &levels
        ));
        assert!(
            selected.is_none(),
            "activation invalidates a previous limited choice"
        );
    }

    /// A kept contract key must still be the identity's key and signable on
    /// this device; otherwise the automatic choice replaces it.
    #[test]
    fn contract_key_refresh_drops_a_key_this_device_cannot_sign_with() {
        use crate::context::test_support::{
            auth_key, hold_as_legacy_encrypted, identity_holding, test_app_context,
        };
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_app_context(dir.path());
        let levels = [SecurityLevel::CRITICAL];
        let mut identity = identity_holding(&[auth_key(1, SecurityLevel::CRITICAL)]);
        identity
            .identity
            .add_public_key(auth_key(2, SecurityLevel::CRITICAL));
        hold_as_legacy_encrypted(&mut identity, 2);
        for stale in [
            auth_key(2, SecurityLevel::CRITICAL),
            auth_key(3, SecurityLevel::CRITICAL),
        ] {
            let mut selected = Some(stale);
            assert!(refresh_contract_signing_key(
                &ctx,
                Some(&identity),
                &mut selected,
                &levels
            ));
            assert_eq!(selected.as_ref().map(|key| key.id()), Some(1));
        }
    }

    #[test]
    fn pv15_contract_manual_chooser_rejects_any_limits() {
        use crate::context::test_support::{auth_key, identity_holding};
        for action in [
            TransactionType::RegisterContract,
            TransactionType::UpdateContract,
        ] {
            let purposes = action.allowed_purposes();
            let levels = action.allowed_security_levels();
            let filter =
                KeyFilter::new(action, &purposes, &levels, SigningScope::NonBatch, Some(15));
            for (budget, expiry) in [
                (Some(0), None),
                (Some(1_000), None),
                (None, Some(u64::MAX)),
                (Some(1_000), Some(u64::MAX)),
            ] {
                let limited = auth_key(1, SecurityLevel::CRITICAL).with_limits(budget, expiry);
                let identity = identity_holding(&[limited, auth_key(2, SecurityLevel::CRITICAL)]);
                for dev_mode in [false, true] {
                    let ids: Vec<_> = listed_keys(&identity, filter, dev_mode, 1)
                        .map(|key| key.id())
                        .collect();
                    assert_eq!(
                        ids,
                        vec![2],
                        "{action:?}, dev={dev_mode}, budget={budget:?}, expiry={expiry:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn pv15_limited_document_key_remains_usable_automatically_and_manually() {
        use crate::context::test_support::{auth_key, identity_holding};
        use crate::model::identity_key_usability::{KeyRequirements, select_identity_signing_key};
        let limited = auth_key(1, SecurityLevel::CRITICAL).with_limits(Some(1_000), Some(u64::MAX));
        let identity = identity_holding(&[limited]);
        let scope = SigningScope::Document {
            contract_id: Identifier::new([1; 32]),
            document_type_name: "note",
        };
        let action = TransactionType::DocumentAction;
        let purposes = action.allowed_purposes();
        let levels = action.allowed_security_levels();
        let filter = KeyFilter::new(action, &purposes, &levels, scope, Some(15));
        assert_eq!(
            listed_keys(&identity, filter, false, 1)
                .map(|key| key.id())
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(
            select_identity_signing_key(
                &identity.identity,
                KeyRequirements::new(Purpose::AUTHENTICATION, &levels, scope),
                1,
                |_| true
            )
            .map(|key| key.id()),
            Some(1)
        );
    }

    /// Regression: a key bound to another contract or document type was
    /// offered, though its bounds prove Platform refuses it here. Expired and
    /// limited keys stay on offer (IDN-024), with their warning.
    #[test]
    fn the_manual_chooser_leaves_out_keys_bound_elsewhere() {
        use super::{KeyCaveat, offered_for_manual_choice};
        assert!(!offered_for_manual_choice(&[KeyCaveat::OutOfBounds]));
        assert!(!offered_for_manual_choice(&[
            KeyCaveat::Expired { expired_at: 1 },
            KeyCaveat::OutOfBounds,
        ]));
        for kept in [
            KeyCaveat::Expired { expired_at: 1 },
            KeyCaveat::Budgeted { total_budget: 5 },
            KeyCaveat::Expiring { expires_at: 9 },
            KeyCaveat::ContractGroupBound {
                group_id: dash_sdk::platform::Identifier::new([3; 32]),
            },
        ] {
            assert!(
                offered_for_manual_choice(std::slice::from_ref(&kept)),
                "{kept:?}"
            );
        }
        assert!(offered_for_manual_choice(&[]));
    }

    use super::*;

    /// The filter the contact-request chooser applies, within DashPay's
    /// contactRequest document type.
    fn contact_request_filter<'a>(
        purposes: &'a [Purpose],
        levels: &'a [SecurityLevel],
        dashpay: Identifier,
    ) -> KeyFilter<'a> {
        KeyFilter {
            purposes,
            security_levels: levels,
            key_types: TransactionType::ContactRequest.allowed_key_types(),
            scope: SigningScope::Document {
                contract_id: dashpay,
                document_type_name: "contactRequest",
            },
        }
    }

    /// Regression: the chooser gate counted any filed key of the right purpose
    /// and level, while the list left out disabled keys and keys bound
    /// elsewhere, so an identity holding only such a key got an empty list
    /// instead of the no-usable-key guidance. Both now apply one predicate,
    /// to the key as the identity holds it now.
    #[test]
    fn the_chooser_gate_counts_only_keys_the_list_offers() {
        use crate::context::test_support::{auth_key, bound_to, identity_holding};
        use dash_sdk::dpp::identity::KeyType;
        use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
        use dash_sdk::dpp::identity::identity_public_key::contract_bounds::ContractBounds;

        let dashpay = Identifier::new([0xDA; 32]);
        let purposes = TransactionType::ContactRequest.allowed_purposes();
        let levels = TransactionType::ContactRequest.allowed_security_levels();
        let filter = contact_request_filter(&purposes, &levels, dashpay);
        let high = |id| auth_key(id, SecurityLevel::HIGH);
        let now = 1_000;

        let usable = identity_holding(&[high(1)]);
        assert_eq!(key_eligibility(&usable, &filter, now), (true, false));

        let elsewhere = identity_holding(&[bound_to(
            high(1),
            ContractBounds::SingleContract {
                id: Identifier::new([9; 32]),
            },
        )]);
        assert_eq!(key_eligibility(&elsewhere, &filter, now), (false, false));

        let mut bls = high(1);
        bls.set_key_type(KeyType::BLS12_381);
        assert_eq!(
            key_eligibility(&identity_holding(&[bls]), &filter, now),
            (false, false),
            "a DashPay document is signed with an ECDSA key"
        );

        // Filed while enabled, disabled on the network since.
        let mut disabled_live = identity_holding(&[high(1)]);
        let mut disabled = high(1);
        disabled.set_disabled_at(1);
        disabled_live
            .identity
            .set_public_keys(std::collections::BTreeMap::from([(1, disabled)]));
        assert_eq!(
            key_eligibility(&disabled_live, &filter, now),
            (false, false)
        );

        // Published only: guidance to load it, unless it could not sign anyway.
        let mut public_only = identity_holding(&[]);
        public_only
            .identity
            .set_public_keys(std::collections::BTreeMap::from([(1, high(1))]));
        assert_eq!(key_eligibility(&public_only, &filter, now), (false, true));
        public_only
            .identity
            .set_public_keys(std::collections::BTreeMap::from([(
                1,
                bound_to(
                    high(1),
                    ContractBounds::SingleContract {
                        id: Identifier::new([9; 32]),
                    },
                ),
            )]));
        assert_eq!(key_eligibility(&public_only, &filter, now), (false, false));
    }

    /// Regression: the chooser gate and its list counted a filed key whose
    /// private half this device cannot obtain (kept in the legacy encrypted
    /// form, or as a reference into a wallet not on this device), so the form
    /// opened onto a key that cannot sign. Such a key is offered nowhere, and
    /// the gate gives the guidance for a key whose private half is missing.
    #[test]
    fn the_chooser_gate_and_list_skip_keys_this_device_cannot_obtain() {
        use crate::context::test_support::{
            auth_key, hold_as_legacy_encrypted, hold_as_wallet_reference, identity_holding,
        };

        let dashpay = Identifier::new([0xDA; 32]);
        let purposes = TransactionType::ContactRequest.allowed_purposes();
        let levels = TransactionType::ContactRequest.allowed_security_levels();
        let filter = contact_request_filter(&purposes, &levels, dashpay);
        let now = 1_000;

        let mut legacy = identity_holding(&[auth_key(1, SecurityLevel::HIGH)]);
        hold_as_legacy_encrypted(&mut legacy, 1);
        let mut walletless = identity_holding(&[auth_key(1, SecurityLevel::HIGH)]);
        hold_as_wallet_reference(&mut walletless, 1, [0x5A; 32]);

        for (case, identity) in [("legacy encrypted", legacy), ("wallet missing", walletless)] {
            assert_eq!(
                key_eligibility(&identity, &filter, now),
                (false, true),
                "{case}"
            );
            assert_eq!(
                listed_keys(&identity, filter, true, now).count(),
                0,
                "{case}: not listed, not even in developer mode"
            );
        }
    }

    /// Regression: a filed key the identity no longer holds, removed or
    /// replaced under the same id, was listed by its stored copy, though
    /// Platform verifies against the identity's current key.
    #[test]
    fn the_chooser_lists_no_key_the_identity_no_longer_holds() {
        use crate::context::test_support::{auth_key, identity_holding};
        use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;

        let dashpay = Identifier::new([0xDA; 32]);
        let purposes = TransactionType::ContactRequest.allowed_purposes();
        let levels = TransactionType::ContactRequest.allowed_security_levels();
        let filter = contact_request_filter(&purposes, &levels, dashpay);
        let now = 1_000;

        let mut removed = identity_holding(&[auth_key(1, SecurityLevel::HIGH)]);
        removed
            .identity
            .set_public_keys(std::collections::BTreeMap::new());
        let mut replaced = identity_holding(&[auth_key(1, SecurityLevel::HIGH)]);
        let mut other = auth_key(1, SecurityLevel::HIGH);
        other.set_data(vec![3; 33].into());
        replaced
            .identity
            .set_public_keys(std::collections::BTreeMap::from([(1, other)]));

        for (case, identity) in [("removed", removed), ("replaced", replaced)] {
            assert_eq!(
                listed_keys(&identity, filter, true, now).count(),
                0,
                "{case}"
            );
            assert!(!key_eligibility(&identity, &filter, now).0, "{case}");
        }
    }

    /// DashPay and username registration choosers offer the key types their
    /// automatic choice takes; other transactions the types Platform verifies.
    #[test]
    fn document_choosers_offer_the_key_types_their_writes_sign_with() {
        use crate::model::dpns_usernames::DPNS_SIGNING_KEY_TYPES;
        use crate::model::qualified_identity::DASHPAY_SIGNING_KEY_TYPES;
        assert_eq!(
            TransactionType::ContactRequest.allowed_key_types(),
            Some(DASHPAY_SIGNING_KEY_TYPES)
        );
        assert_eq!(
            TransactionType::UsernameRegistration.allowed_key_types(),
            Some(DPNS_SIGNING_KEY_TYPES)
        );
        assert_eq!(
            TransactionType::DocumentAction.allowed_key_types(),
            Some(crate::model::identity_key_usability::PLATFORM_SIGNING_KEY_TYPES)
        );
        for token in [TransactionType::TokenTransfer, TransactionType::TokenClaim] {
            assert_eq!(
                token.allowed_key_types(),
                Some(crate::model::identity_key_usability::PLATFORM_SIGNING_KEY_TYPES),
                "{token:?}"
            );
        }
        assert_eq!(
            TransactionType::UsernameRegistration.allowed_purposes(),
            vec![Purpose::AUTHENTICATION]
        );
    }

    /// Regression: every chooser except the token, DashPay and username ones
    /// offered keys of any type, including EdDSA and BIP13 keys Platform
    /// refuses for every identity-signed transition.
    #[test]
    fn no_chooser_offers_a_key_type_platform_refuses() {
        for transaction_type in [
            TransactionType::RegisterContract,
            TransactionType::UpdateContract,
            TransactionType::Transfer,
            TransactionType::Withdraw,
            TransactionType::DocumentAction,
            TransactionType::TokenAction,
            TransactionType::TokenTransfer,
            TransactionType::TokenClaim,
            TransactionType::ContactRequest,
            TransactionType::UsernameRegistration,
        ] {
            let types = transaction_type
                .allowed_key_types()
                .unwrap_or_else(|| panic!("{transaction_type:?} accepts every key type"));
            for refused in [KeyType::EDDSA_25519_HASH160, KeyType::BIP13_SCRIPT_HASH] {
                assert!(
                    !types.contains(&refused),
                    "{transaction_type:?}: {refused:?}"
                );
            }
        }
    }

    /// Screen readers announce the info icon as a button with a short name,
    /// and its explanation as the description.
    #[test]
    fn info_icon_is_a_named_button_described_by_its_explanation() {
        use egui::accesskit::Role;
        use egui_kittest::Harness;
        use egui_kittest::kittest::{NodeT, Queryable};

        const EXPLANATION: &str = "Explains what this option does.";
        let harness = Harness::new_ui(|ui| {
            info_icon_button(ui, EXPLANATION);
        });
        let icon = harness.get_by_role_and_label(Role::Button, "More information");
        assert_eq!(
            icon.accesskit_node().description().as_deref(),
            Some(EXPLANATION)
        );
    }

    /// Switching contract drops a document type of the previous contract, so
    /// no action pairs one contract with another contract's type; a type of
    /// the newly selected contract stays selected.
    #[test]
    fn selecting_a_contract_drops_another_contracts_document_type() {
        use dash_sdk::dpp::system_data_contracts::{SystemDataContract, load_system_data_contract};
        use dash_sdk::dpp::version::PlatformVersion;

        let load = |c| QualifiedContract {
            contract: load_system_data_contract(c, PlatformVersion::latest()).expect("contract"),
            alias: None,
        };
        let dpns = load(SystemDataContract::DPNS);
        let dashpay = load(SystemDataContract::Dashpay);
        let domain = dpns.contract.document_type_cloned_for_name("domain").ok();

        let mut contract = Some(dpns.clone());
        let mut doc_type = domain.clone();
        select_contract(&mut contract, &mut doc_type, &dpns);
        assert_eq!(doc_type, domain, "a type of the selected contract stays");

        select_contract(&mut contract, &mut doc_type, &dashpay);
        assert_eq!(contract, Some(dashpay));
        assert!(
            doc_type.is_none(),
            "the previous contract's type is dropped"
        );
    }

    fn outside_press() -> egui::RawInput {
        let outside_pos = egui::pos2(0.0, 0.0);
        egui::RawInput {
            events: vec![
                egui::Event::PointerMoved(outside_pos),
                egui::Event::PointerButton {
                    pos: outside_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        }
    }

    /// A value-constructed modal must survive its own opening click: the first
    /// pass it renders (its opening frame) skips the outside-click check, and a
    /// later pass then honours a genuine outside click.
    #[test]
    fn by_id_skips_opening_frame_then_closes_on_a_later_outside_click() {
        let ctx = egui::Context::default();
        let window_rect =
            egui::Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(200.0, 100.0));
        let id = egui::Id::unique("test_modal_outside_click_pass");

        // Opening frame (first render): the outside press must be ignored.
        let mut closed = true;
        ctx.run_ui(outside_press(), |ui| {
            closed = clicked_outside_window_after_open_by_id(ui.ctx(), window_rect, id);
        })
        .drop_without_applying_deltas();
        assert!(!closed, "the modal must survive its opening click");

        // Continuation frame: the same outside press now closes it.
        ctx.run_ui(outside_press(), |ui| {
            closed = clicked_outside_window_after_open_by_id(ui.ctx(), window_rect, id);
        })
        .drop_without_applying_deltas();
        assert!(
            closed,
            "an outside click after opening must close the modal"
        );
    }

    /// A gap in rendering (the modal was dismissed and later reopened) re-arms
    /// the guard, so the reopening click is ignored too — no teardown needed.
    #[test]
    fn by_id_rearms_after_a_render_gap() {
        let ctx = egui::Context::default();
        let window_rect =
            egui::Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(200.0, 100.0));
        let id = egui::Id::unique("test_modal_rearm_pass");

        // First open + a continuation pass so the guard is disarmed.
        ctx.run_ui(outside_press(), |ui| {
            clicked_outside_window_after_open_by_id(ui.ctx(), window_rect, id);
        })
        .drop_without_applying_deltas();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            clicked_outside_window_after_open_by_id(ui.ctx(), window_rect, id);
        })
        .drop_without_applying_deltas();

        // A pass where the modal does NOT render (no call), creating a gap.
        ctx.run_ui(egui::RawInput::default(), |_ui| {})
            .drop_without_applying_deltas();

        // Reopening frame: the guard must be re-armed and ignore the click.
        let mut closed = true;
        ctx.run_ui(outside_press(), |ui| {
            closed = clicked_outside_window_after_open_by_id(ui.ctx(), window_rect, id);
        })
        .drop_without_applying_deltas();
        assert!(!closed, "reopening after a render gap must skip the click");
    }
}
