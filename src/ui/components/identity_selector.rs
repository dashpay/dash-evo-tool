use crate::ui::components::styled::styled_text_edit_singleline;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::context::AppContext;
use crate::model::qualified_identity::QualifiedIdentity;
use dash_sdk::dpp::{
    identity::accessors::IdentityGettersV0, platform_value::string_encoding::Encoding,
};
use dash_sdk::platform::Identifier;
use egui::{ComboBox, Response, Ui, Widget, WidgetText};

/// A reusable identity selector widget that combines a ComboBox dropdown of available identities
/// with a text edit field for manual entry. Implements the egui `Widget` trait for idiomatic usage.
///
/// The widget includes an "Other" option in the dropdown that allows users to manually enter
/// identity addresses. When a known identity ID is entered in the text field, the corresponding
/// identity is automatically selected in the dropdown.
///
/// # Example
/// ```rust
/// use dash_evo_tool::ui::components::identity_selector::IdentitySelector;
/// use dash_sdk::query_types::IndexMap;
/// use dash_sdk::platform::Identifier;
/// use dash_evo_tool::model::qualified_identity::QualifiedIdentity;
/// use egui::{RichText, Color32};
///
/// // This example shows the API usage, but cannot be run in doctest
/// // due to complex dependencies
/// fn example_usage(ui: &mut egui::Ui, identities: &[QualifiedIdentity]) {
///     let mut identity_str = String::new();
///     let exclude_list = vec![/* some identifiers */];
///
///     // Basic usage with string label
///     let response1 = ui.add(IdentitySelector::new(
///         "my_selector1",
///         &mut identity_str,
///         identities
///     )
///     .width(250.0)
///     .label("Select Identity:")               // accepts &str
///     .exclude(&exclude_list));
///
///     // Advanced usage with styled RichText label
///     let response2 = ui.add(IdentitySelector::new(
///         "my_selector2",
///         &mut identity_str,
///         identities
///     )
///     .width(300.0)
///     .label(RichText::new("Styled Label").color(Color32::RED).strong()) // accepts RichText
///     .exclude(&exclude_list));
///
///     if response1.changed() || response2.changed() {
///         // Identity was changed via dropdown selection, "Other" selection, or text input
///     }
/// }
/// ```
pub struct IdentitySelector<'a> {
    /// A unique ID for this selector (used for egui's ID system)
    id: String,
    /// Width of the ComboBox
    width: f32,
    /// Mutable reference to the current identity string
    identity_str: &'a mut String,
    /// Selected identity, if any
    identity: Option<&'a mut Option<QualifiedIdentity>>,
    /// Map of available identities to choose from
    identities: BTreeMap<Identifier, &'a QualifiedIdentity>,
    /// Slice of identity strings to exclude from dropdown (can be empty)
    exclude_identities: &'a [Identifier],
    /// Optional label to display before the selector
    label: Option<WidgetText>,
    other_option: bool,
    /// When set, seed the (empty) buffer from the app-scoped selected identity.
    /// Opt-in — owner/operate-as pickers only; never recipient/target pickers.
    app_default: Option<&'a Arc<AppContext>>,
    profile_context: Option<&'a AppContext>,
    /// When set, write the chosen identity back to the app-scoped selection on
    /// a user change. Opt-in — owner/operate-as pickers only.
    sync_target: Option<Arc<AppContext>>,
}

impl<'a> IdentitySelector<'a> {
    /// Create a new IdentitySelector with the given ID and required parameters
    pub fn new<I: AsRef<QualifiedIdentity>>(
        id: impl Into<String>,
        identity_str: &'a mut String,
        identities: &'a [I],
    ) -> Self {
        Self {
            id: id.into(),
            width: 200.0,
            identity_str,
            identity: None,
            identities: identities
                .iter()
                .map(|q| {
                    let id = q.as_ref();
                    (id.identity.id(), id)
                })
                .collect(),
            exclude_identities: &[],
            label: None,
            other_option: true, // Default to showing "Other" option
            app_default: None,
            profile_context: None,
            sync_target: None,
        }
    }

    /// Read profile display names from this network's cached context.
    pub fn with_context(mut self, app_context: &'a AppContext) -> Self {
        self.profile_context = Some(app_context);
        self
    }

    fn identity_label(&self, identity: &QualifiedIdentity) -> String {
        self.profile_context
            .or(self.app_default.map(Arc::as_ref))
            .or(self.sync_target.as_deref())
            .map_or_else(
                || identity.display_string(),
                |ctx| ctx.identity_display_label(identity),
            )
    }

    /// Seed the initial selection from the app-scoped identity when the buffer
    /// is empty. Opt-in; default behaviour (not called) is byte-identical to
    /// before. Owner/operate-as pickers only — never recipient/target pickers.
    pub fn with_app_default(mut self, app_context: &'a Arc<AppContext>) -> Self {
        self.app_default = Some(app_context);
        self
    }

    /// Write the chosen identity back to the app-scoped selection on a user
    /// change. Opt-in; default behaviour (not called) is byte-identical to
    /// before. Owner/operate-as pickers only — never recipient/target pickers.
    pub fn syncing_global(mut self, app_context: Arc<AppContext>) -> Self {
        self.sync_target = Some(app_context);
        self
    }

    /// This method creates a selector that can update a mutable reference to the selected identity
    /// based on user input. This is useful when you want to allow users to select from existing identities
    /// or enter a new one, while keeping track of the selected identity in a mutable reference.
    ///
    /// `selected_identity` will be set to:
    /// * `Some(qualified_identity)` if a known identity is selected from the dropdown
    /// * `None` if the "Other" option is selected or the text input is empty or invalid
    pub fn selected_identity(
        mut self,
        selected_identity: &'a mut Option<QualifiedIdentity>,
    ) -> Result<Self, String> {
        self.identity = Some(selected_identity);
        // trigger change handling to initialize the state

        Ok(self)
    }

    /// Enable or disable the "Other" option in the dropdown
    pub fn other_option(mut self, other_option: bool) -> Self {
        self.other_option = other_option;

        self
    }

    /// Set the width of the ComboBox
    pub fn width(mut self, width: f32) -> Self {
        self.width = width;
        self
    }

    /// Set the identities to exclude from the dropdown
    pub fn exclude(mut self, exclude_identities: &'a [Identifier]) -> Self {
        self.exclude_identities = exclude_identities;
        self
    }

    /// Set an optional label to display before the selector. It also names the
    /// selector for screen readers, which otherwise hear "Identity".
    pub fn label(mut self, label: impl Into<WidgetText>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Validate the given identity string and return the corresponding identity if valid.
    fn get_identity(&self, identity_str: &str) -> Option<&'a QualifiedIdentity> {
        let identifier = Identifier::from_string_unknown_encoding(identity_str).ok()?;

        if self.exclude_identities.contains(&identifier) {
            return None;
        }

        self.identities.get(&identifier).copied()
    }

    /// Handle changes to the identity selector
    fn on_change(&mut self) {
        let selected_identity = self.get_identity(self.identity_str);
        if let Some(self_identity) = &mut self.identity {
            if let Some(new_identity) = selected_identity {
                self_identity.replace(new_identity.clone());
            } else {
                self_identity.take();
            };
        }
    }

    /// The app-scoped identity to seed the empty buffer with, if `with_app_default`
    /// is set, the buffer is empty, and the selection is one of our options.
    fn app_default_seed(&self) -> Option<String> {
        let ctx = self.app_default?;
        if !self.identity_str.is_empty() {
            return None;
        }
        let id = ctx.selected_identity_id()?;
        self.identities
            .contains_key(&id)
            .then(|| id.to_string(Encoding::Base58))
    }

    /// Write the current selection back to the app-scoped global on a user
    /// change, when `syncing_global` is set and a real identity is resolved.
    fn sync_to_global(&self) {
        if let Some(ctx) = &self.sync_target
            && let Some(qi) = self.get_identity(self.identity_str)
        {
            ctx.set_selected_identity(Some(qi.identity.id()));
        }
    }
}

impl<'a> Widget for IdentitySelector<'a> {
    /// Render the identity selector widget
    ///
    /// ## Panics
    ///
    /// This method will panic if there are no identities available to select from
    /// and no "Other" option is enabled. It requires at least one identity to function
    /// correctly, as it needs to provide a default selection.
    fn ui(mut self, ui: &mut Ui) -> Response {
        ui.horizontal(|ui| {
            // Display label if present, with centered vertical alignment
            let label_id = self.label.as_ref().map(|label| {
                ui.vertical(|ui| {
                    // FIXME we add space because vertical alignment is not working as expected
                    ui.add_space(15.0);
                    ui.add(egui::Label::new(label.clone())).id
                })
                .inner
            });

            // Seed from the app-scoped selection (opt-in) before the
            // first-identity fallback, so the user's active identity wins.
            if let Some(seed) = self.app_default_seed() {
                *self.identity_str = seed;
                self.on_change();
            }

            // If the "Other" option is disabled, we automatically select first identity
            if !self.other_option
                && self.identity_str.is_empty()
                && let Some(first_identity) = self
                    .identities
                    .keys()
                    .find(|id| !self.exclude_identities.contains(id))
            {
                *self.identity_str = first_identity.to_string(Encoding::Base58);
                // trigger change handling to update the selected identity
                self.on_change();
            }

            // Check if current identity_str matches any existing identity; current_identity = None means
            // no identity is selected or the input is empty.
            let current_identity = self.get_identity(self.identity_str);

            let has_matching_identity = current_identity.is_some();

            let current_identity_combo_label = current_identity
                .map(|q| self.identity_label(q))
                .unwrap_or_else(|| {
                    if self.other_option {
                        "Other".to_string()
                    } else {
                        "No identities found".to_string()
                    }
                });

            // ComboBox for selecting existing identities
            let combo_response = ComboBox::from_id_salt(&self.id)
                .width(self.width)
                .selected_text(current_identity_combo_label)
                .show_ui(ui, |ui| {
                    let mut combo_changed = false;

                    // Add existing identities to the dropdown
                    for (identifier, qualified_identity) in self.identities.iter() {
                        // Filter out excluded identities
                        if self.exclude_identities.contains(identifier) {
                            continue;
                        }
                        let id_str = identifier.to_string(Encoding::Base58);
                        let checked = current_identity.is_some_and(|x| qualified_identity.eq(&x));

                        if ui
                            .selectable_label(checked, self.identity_label(qualified_identity))
                            .clicked()
                        {
                            combo_changed = true;
                            *self.identity_str = id_str;
                        }
                    }

                    // Add "Other" option
                    if self.other_option
                        && ui
                            .selectable_label(!has_matching_identity, "Other")
                            .clicked()
                    {
                        self.identity_str.clear();
                        combo_changed = true;
                    }

                    combo_changed
                });
            match label_id {
                Some(label_id) => combo_response.response.labelled_by(label_id),
                None => combo_response.response.accessible_name("Identity"),
            };

            // Text edit field for manual entry (only show if other_option is enabled)
            let text_response = if self.other_option {
                ui.vertical(|ui| {
                    ui.add_space(13.0);
                    styled_text_edit_singleline(self.identity_str)
                        .ui(ui)
                        .accessible_name("Identity ID")
                })
                .inner
            } else {
                // Create a dummy response that never changes when other_option is disabled
                ui.allocate_response(egui::Vec2::ZERO, egui::Sense::hover())
            };

            // Handle identity selection updates after combo box and text input
            let combo_changed = combo_response.inner.unwrap_or(false);
            if combo_changed || text_response.changed() {
                self.on_change();
                // Operate-as write-back, only when `syncing_global` opted in.
                self.sync_to_global();
            }

            // Return a response that indicates if anything changed
            let mut response = text_response;
            if combo_changed {
                // note: response inherits the changed state from text_response
                response.mark_changed();
            }

            response
        })
        .inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::qualified_identity::encrypted_key_storage::KeyStorage;
    use crate::model::qualified_identity::{IdentityStatus, IdentityType, QualifiedIdentity};
    use crate::test_support::DASH_EVO_DATA_DIR_LOCK;
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::dpp::version::PlatformVersion;

    // ── Isolation helpers ─────────────────────────────────────────────────────
    //
    // `make_ctx` resolves its data dir through `DASH_EVO_DATA_DIR`. Tests
    // that construct an `AppContext` must serialize on a process-global lock and
    // redirect to a throwaway temp dir to avoid opening the real user data dir or
    // racing with parallel test threads.

    /// Runs `f` in a unique temp data dir with a Tokio runtime in context.
    /// Serialized by the crate-level lock so that parallel test threads don't
    /// race on `DASH_EVO_DATA_DIR`. `make_ctx` wires the wallet backend via an
    /// `.await`, so a multi-thread runtime must be entered before calling it.
    fn with_isolated_dir<R>(f: impl FnOnce() -> R) -> R {
        let lock = DASH_EVO_DATA_DIR_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tmp = tempfile::tempdir().expect("create temp data dir");
        let prior = std::env::var("DASH_EVO_DATA_DIR").ok();
        // Safety: serialized by `lock`; env var restored below before drop.
        unsafe {
            std::env::set_var("DASH_EVO_DATA_DIR", tmp.path());
        }
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let _guard = rt.enter();
        let result = f();
        drop(_guard);
        drop(rt);
        unsafe {
            match &prior {
                Some(v) => std::env::set_var("DASH_EVO_DATA_DIR", v),
                None => std::env::remove_var("DASH_EVO_DATA_DIR"),
            }
        }
        drop(lock);
        drop(tmp);
        result
    }

    /// Build an `AppContext` with the wallet backend wired synchronously, in the
    /// temp data dir set by [`with_isolated_dir`].
    ///
    /// This mirrors `context::tests::offline_ctx`: it constructs `AppContext`
    /// directly and `.await`s `ensure_wallet_backend` to completion — so the
    /// one-time `restore_selected_identity_from_kv` runs (settling the in-memory
    /// selection from the empty k/v) BEFORE the context is returned. Building via
    /// `AppState::new()` instead would spawn that wiring in the background, and
    /// its restore could land AFTER a test's `set_selected_identity`, clobbering
    /// the selection to `None` (a timing-sensitive false failure). With the
    /// backend already wired here, `set_selected_identity` also persists to k/v.
    fn make_ctx() -> Arc<AppContext> {
        use crate::app::TaskResult;
        use crate::app_dir::ensure_env_file;
        use crate::context::connection_status::ConnectionStatus;
        use crate::database::test_helpers::create_database_at_path;
        use crate::utils::egui_mpsc::SenderAsync;
        use crate::utils::tasks::TaskManager;

        let data_dir = std::path::PathBuf::from(
            std::env::var("DASH_EVO_DATA_DIR").expect("with_isolated_dir sets DASH_EVO_DATA_DIR"),
        );
        ensure_env_file(&data_dir).expect("write .env");
        let db = Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("db"));
        let app_kv = AppContext::open_app_kv(&data_dir).expect("app kv");
        let secret_store = AppContext::open_secret_store(&data_dir).expect("secret store");
        let ctx = AppContext::new(
            data_dir,
            dash_sdk::dpp::dashcore::Network::Testnet,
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
        // `with_isolated_dir` entered a multi-thread runtime; `block_in_place`
        // lets us drive the async wiring to completion from this worker thread.
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current()
                .block_on(ctx.ensure_wallet_backend(sender))
                .expect("wire wallet backend offline");
        });
        ctx
    }

    /// Create a wallet-less `QualifiedIdentity` from a raw id byte. Constructed
    /// in-memory and passed directly to the selector's `identities` slice — no
    /// DB insertion, no wallet backend needed.
    fn make_qi(byte: u8) -> QualifiedIdentity {
        let pv = PlatformVersion::latest();
        let identity = Identity::create_basic_identity(Identifier::from([byte; 32]), pv)
            .expect("basic identity");
        QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::User,
            alias: Some(format!("test-{byte:02x}")),
            private_keys: KeyStorage::default(),
            dpns_names: vec![],
            associated_wallets: std::collections::BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: std::collections::BTreeMap::new(),
            status: IdentityStatus::PendingCreation,
            network: dash_sdk::dpp::dashcore::Network::Testnet,
        }
    }

    // ── Tests ─────────────────────────────────────────────────────────────────

    /// R2 regression-lock: a selector that did NOT opt in via `with_app_default`
    /// never reads the app-scoped selection to seed its buffer — so a
    /// recipient/target/filter picker behaves exactly as before the feature.
    #[test]
    fn default_selector_does_not_seed_from_global() {
        let mut buf = String::from("some-id");
        let ids: Vec<QualifiedIdentity> = vec![];
        let sel = IdentitySelector::new("recipient", &mut buf, &ids);
        assert!(sel.app_default.is_none());
        assert!(sel.app_default_seed().is_none());
    }

    /// R2 regression-lock: a selector that did NOT opt in via `syncing_global`
    /// has no write-back target, so a user change can never touch
    /// `selected_identity_id` — the 9 no-sync sites stay inert. A regression
    /// that defaulted `sync_target` to `Some(..)` would fail here.
    #[test]
    fn default_selector_has_no_sync_target() {
        let mut buf = String::new();
        let ids: Vec<QualifiedIdentity> = vec![];
        let sel = IdentitySelector::new("recipient", &mut buf, &ids);
        assert!(sel.sync_target.is_none());
    }

    /// Method-level lock for `sync_to_global`: when the buffer holds a known
    /// identity's Base58 and `syncing_global` is set, calling `sync_to_global()`
    /// must invoke `ctx.set_selected_identity(Some(id))`.
    ///
    /// Calls `sync_to_global()` directly (private access inside this module).
    /// This tests the *mechanism* in isolation; the *rendering gate*
    /// (`combo_changed || text_response.changed()` at line 321) is covered by
    /// the kittest at `tests/kittest/identity_selector.rs`.
    #[test]
    fn syncing_global_writes_selection_to_app_context() {
        with_isolated_dir(|| {
            let ctx = make_ctx();

            let first = make_qi(0xAA);
            let second = make_qi(0xBB);
            let ids = vec![first.clone(), second.clone()];
            ctx.save_identity_profile_name(second.identity.id(), Some("Second profile"));

            // Global starts pointing at first.
            ctx.set_selected_identity(Some(first.identity.id()));
            assert_eq!(ctx.selected_identity_id(), Some(first.identity.id()));

            // Build a selector whose buffer holds the second identity's ID.
            let mut buf = second.identity.id().to_string(Encoding::Base58);
            let sel = IdentitySelector::new("write_back_test", &mut buf, &ids)
                .syncing_global(ctx.clone());

            assert_eq!(sel.identity_label(&second), "Second profile");

            // Fire the write-back directly (bypasses egui rendering).
            sel.sync_to_global();

            assert_eq!(
                ctx.selected_identity_id(),
                Some(second.identity.id()),
                "syncing_global must write the chosen identity to AppContext"
            );
        });
    }

    /// `with_app_default` inert guard: when the global selection names
    /// an identity that is NOT in the selector's candidate list, `app_default_seed`
    /// must return `None` — the selector must not seed from a foreign identity.
    ///
    /// This locks the wallet-membership guard used by `CreateAssetLockScreen`
    /// (R1): if the app-scoped identity belongs to wallet A but the screen is
    /// opened for wallet B, wallet B's identity list won't contain the A-identity,
    /// so no seed occurs.
    #[test]
    fn with_app_default_inert_when_global_id_not_in_candidate_list() {
        with_isolated_dir(|| {
            let ctx = make_ctx();

            let global_qi = make_qi(0xCC);
            let other_qi = make_qi(0xDD);

            // Point the global selection at global_qi.
            ctx.set_selected_identity(Some(global_qi.identity.id()));

            // Candidate list contains ONLY other_qi — global_qi is absent.
            let candidate_list = vec![other_qi.clone()];
            ctx.save_identity_profile_name(other_qi.identity.id(), Some("Other profile"));
            let mut buf = String::new(); // empty → with_app_default may attempt a seed
            let sel = IdentitySelector::new("inert_test", &mut buf, &candidate_list)
                .with_app_default(&ctx);

            assert_eq!(sel.identity_label(&other_qi), "Other profile");
            assert_eq!(
                sel.app_default_seed(),
                None,
                "with_app_default must not seed when the global id is absent \
                 from the selector's candidate list (wallet-membership guard)"
            );
        });
    }
}
