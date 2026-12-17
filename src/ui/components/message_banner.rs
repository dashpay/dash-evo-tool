use crate::ui::components::component_trait::{Component, ComponentResponse};
use crate::ui::components::technical_details::TechnicalDetails;
use crate::ui::theme::{DashColors, Shape, Spacing, Typography};
use crate::ui::{MessageType, RootScreenType};
use egui::InnerResponse;
use std::any::Any;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, error, warn};

const DEFAULT_AUTO_DISMISS_SHORT: Duration = Duration::from_secs(5);
const DEFAULT_AUTO_DISMISS_LONG: Duration = Duration::from_secs(9);
/// How many global banners show at once. Raising one past this cap evicts
/// the oldest, so a handle can outlive the banner it names.
pub(crate) const MAX_BANNERS: usize = 5;
const BANNER_STATE_ID: &str = "__global_message_banner";
/// Egui context-data slot holding the pending action ids that the
/// per-frame app loop drains via [`MessageBanner::take_action`]. A
/// banner with an attached [`BannerHandle::with_action`] pushes its
/// `action_id` here when the user clicks the action button — the app
/// loop consumes it to dispatch the matching backend task.
const BANNER_ACTIONS_ID: &str = "__global_message_banner_actions";
/// Egui context-data slot holding clicked [`BannerHandle::with_typed_action`]
/// payloads until their owner claims them with
/// [`MessageBanner::take_typed_action`].
const BANNER_TYPED_ACTIONS_ID: &str = "__global_message_banner_typed_actions";

/// A payload handed to whichever code claims its type.
type ActionPayload = Arc<dyn Any + Send + Sync>;

/// A banner button whose payload type names the code that handles it.
#[derive(Clone)]
struct TypedAction {
    label: String,
    payload: ActionPayload,
    route: Option<RootScreenType>,
}

/// A clicked typed action waiting for its owner to claim it.
#[derive(Clone)]
struct PendingTypedAction {
    payload: ActionPayload,
    route: Option<RootScreenType>,
    /// Whether the app already opened `route` for it.
    routed: bool,
}

/// Monotonic counter for generating unique banner keys.
static BANNER_KEY_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_banner_key() -> u64 {
    // Relaxed is sufficient: we only need uniqueness (monotonic counter),
    // not ordering with other atomic operations. The counter runs in a
    // single-threaded UI context.
    BANNER_KEY_COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// The domain type for `MessageBanner`, representing the banner's lifecycle state.
#[derive(Clone, Debug, PartialEq)]
pub enum BannerStatus {
    /// The banner is currently visible.
    Visible,
    /// The user clicked the dismiss button.
    Dismissed,
    /// The banner expired via auto-dismiss.
    TimedOut,
}

/// Response returned by `MessageBanner::show()` via the `Component` trait.
#[derive(Clone)]
pub struct MessageBannerResponse {
    pub status: Option<BannerStatus>,
    changed: bool,
}

impl ComponentResponse for MessageBannerResponse {
    type DomainType = BannerStatus;

    fn has_changed(&self) -> bool {
        self.changed
    }

    fn is_valid(&self) -> bool {
        true
    }

    fn changed_value(&self) -> &Option<Self::DomainType> {
        &self.status
    }

    fn error_message(&self) -> Option<&str> {
        None
    }
}

#[derive(Clone)]
struct BannerState {
    key: u64,
    /// Changes when the banner is reset without changing its handle key.
    reset_generation: u64,
    /// Set when the cap drops this banner to make room. Shared with every
    /// [`BannerHandle`] naming it, so the attribution lives exactly as long
    /// as someone still holds a handle to ask — no bounded log to age out
    /// while a warning about the user's money is still unresolved.
    evicted: Arc<AtomicBool>,
    text: String,
    message_type: MessageType,
    created_at: Instant,
    /// When `Some`, the banner auto-dismisses after this duration.
    /// `None` means the banner persists until manually dismissed.
    auto_dismiss_after: Option<Duration>,
    /// When `true`, display elapsed time since creation instead of countdown.
    show_elapsed: bool,
    /// Optional technical details (shown in a collapsible section).
    details: Option<String>,
    /// Optional recovery suggestion (shown inline below the summary).
    suggestion: Option<String>,
    /// Optional action button (e.g. "Retry now"). When clicked, the
    /// `action_id` is pushed into the global [`BANNER_ACTIONS_ID`]
    /// queue so the per-frame app loop can dispatch the matching
    /// backend task — banners stay UI-only and never call backend
    /// code directly. See [`BannerHandle::with_action`].
    action: Option<(String, String)>,
    /// Optional typed action button. See [`BannerHandle::with_typed_action`].
    typed_action: Option<TypedAction>,
    /// Whether the details section is currently expanded.
    details_expanded: bool,
    /// Whether the banner has been logged (to avoid duplicate log entries on each frame).
    logged: bool,
}

impl BannerState {
    /// Create a fresh banner with a new key and default auto-dismiss for the given type.
    fn new(key: u64, text: String, message_type: MessageType) -> Self {
        Self {
            key,
            reset_generation: 0,
            evicted: Arc::new(AtomicBool::new(false)),
            text,
            message_type,
            created_at: Instant::now(),
            auto_dismiss_after: default_auto_dismiss(message_type),
            show_elapsed: false,
            details: None,
            suggestion: None,
            action: None,
            typed_action: None,
            details_expanded: false,
            logged: false,
        }
    }

    /// Reset an existing banner's content, keeping its key.
    /// Resets timestamps, clears details/suggestion, resets logged flag.
    fn reset_to(&mut self, text: String, message_type: MessageType) {
        self.reset_generation = self.reset_generation.wrapping_add(1);
        self.text = text;
        self.message_type = message_type;
        self.created_at = Instant::now();
        self.auto_dismiss_after = default_auto_dismiss(message_type);
        self.show_elapsed = false;
        self.details = None;
        self.suggestion = None;
        self.action = None;
        self.typed_action = None;
        self.details_expanded = false;
        self.logged = false;
    }

    /// Emits a tracing log for this banner, with log level based on message type.
    fn log(&self) {
        let text = self.text.as_str();
        let details = self.details.as_deref();
        match self.message_type {
            MessageType::Error => error!(banner = text, details, "Banner displayed"),
            MessageType::Warning => warn!(banner = text, details, "Banner displayed"),
            MessageType::Success | MessageType::Info => {
                debug!(banner = text, details, "Banner displayed")
            }
        }
    }
}

/// Handle for a global banner, returned by [`MessageBanner::set_global`] and
/// [`MessageBanner::replace_global`]. Identifies the banner by an internal key,
/// so the display text can be updated without losing the reference.
///
/// The handle is `'static` and safe to store. Methods that modify the banner
/// (`set_message`, `with_auto_dismiss`) take `&self` so the handle can be reused.
///
/// BannerHandle is deliberately Send+Sync because egui::Context is
/// Send+Sync with internal locking. This is acceptable for a single-threaded
/// UI app; egui's own thread-safety guarantees apply.
#[derive(Clone, Debug)]
pub struct BannerHandle {
    ctx: egui::Context,
    key: u64,
    /// Shared with the banner this handle names — see [`BannerState::evicted`].
    evicted: Arc<AtomicBool>,
}

impl BannerHandle {
    /// Whether the banner this handle names is still in the global list.
    ///
    /// A handle outlives its banner: raising a new one past [`MAX_BANNERS`]
    /// evicts the oldest without telling whoever holds its handle. Holding a
    /// handle is therefore not proof the user can still see the message —
    /// callers that must keep one on screen re-raise it when this is `false`.
    pub fn is_live(&self) -> bool {
        get_banners(&self.ctx).iter().any(|b| b.key == self.key)
    }

    /// Whether this banner is gone *because the cap took it*, rather than
    /// because the user dismissed it or a timer retired it.
    ///
    /// The distinction is what lets a caller restore an important message
    /// without overriding the user: re-raise on `true`, stay quiet otherwise.
    /// The answer stays available for as long as the handle does.
    pub fn was_evicted(&self) -> bool {
        self.evicted.load(Ordering::Relaxed)
    }

    /// The banner's current display text, or `None` if it no longer exists.
    ///
    /// Lets a caller that adopted a banner raised elsewhere reproduce its copy
    /// verbatim after an eviction, without having to be told the text
    /// separately and risk the two drifting apart.
    pub fn text(&self) -> Option<String> {
        get_banners(&self.ctx)
            .iter()
            .find(|b| b.key == self.key)
            .map(|b| b.text.clone())
    }

    /// Returns how long ago this banner was created, looked up from context data.
    /// Returns `None` if the banner no longer exists.
    pub fn elapsed(&self) -> Option<Duration> {
        let banners = get_banners(&self.ctx);
        banners
            .iter()
            .find(|b| b.key == self.key)
            .map(|b| b.created_at.elapsed())
    }

    /// Returns the current timer origin for deterministic UI regression tests.
    #[cfg(feature = "testing")]
    pub fn created_at(&self) -> Option<Instant> {
        get_banners(&self.ctx)
            .iter()
            .find(|b| b.key == self.key)
            .map(|b| b.created_at)
    }

    /// Update the display text of this banner.
    /// Returns `None` if the banner no longer exists.
    pub fn set_message(&self, text: impl fmt::Display) -> Option<&Self> {
        let text = text.to_string();
        self.update(|b| b.text = text)
    }

    /// Override the auto-dismiss duration for this banner.
    /// Resets the countdown timer.
    /// Returns `None` if the banner no longer exists.
    pub fn with_auto_dismiss(&self, duration: Duration) -> Option<&Self> {
        self.update(|b| {
            b.auto_dismiss_after = Some(duration);
            b.created_at = Instant::now();
        })
    }

    /// Enable elapsed-time display on this banner. Disables auto-dismiss
    /// and shows how long the banner has been visible (e.g. for long-running operations).
    /// Returns `None` if the banner no longer exists.
    pub fn with_elapsed(&self) -> Option<&Self> {
        self.update(|b| {
            b.show_elapsed = true;
            b.auto_dismiss_after = None;
        })
    }

    /// Attach optional technical details to this banner.
    /// Details are shown in a collapsible section (collapsed by default).
    ///
    /// Accepts `impl Debug` (not `Display`) because callers typically pass
    /// error types whose `Debug` representation includes structured context
    /// (nested causes, variant names) that is more useful in a diagnostic
    /// details pane than the single-line `Display` output.
    ///
    /// When plain strings are passed, `{:?}` wraps them in quotes. This is
    /// acceptable since `with_details` is primarily for error types, not
    /// user-facing text.
    ///
    /// Returns `None` if the banner no longer exists.
    pub fn with_details(&self, details: impl fmt::Debug) -> Option<&Self> {
        let details = format!("{:?}", details);
        if details.is_empty() {
            return Some(self);
        }
        self.update(|b| {
            // Skip if details would just repeat the primary text (exact match or
            // Debug-quoted match, e.g. `"same text"` vs `same text`).
            let is_redundant = details == b.text
                || details.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
                    == Some(b.text.as_str());

            if is_redundant {
                b.details = None;
            } else {
                b.details = Some(details);
            }
        })
    }

    /// Attach a primary action button (label + opaque `action_id`) to
    /// this banner. The renderer paints the button next to the
    /// dismiss control; clicks push `action_id` into the per-context
    /// action queue, which the app loop drains via
    /// [`MessageBanner::take_action`] to dispatch the matching backend
    /// task.
    ///
    /// Empty `label` removes any existing action — convenient for
    /// idempotent re-renders.
    ///
    /// Returns `None` if the banner no longer exists.
    pub fn with_action(
        &self,
        label: impl fmt::Display,
        action_id: impl fmt::Display,
    ) -> Option<&Self> {
        let label = label.to_string();
        let action_id = action_id.to_string();
        self.update(|b| {
            b.action = if label.is_empty() {
                None
            } else {
                Some((label, action_id))
            };
        })
    }

    /// Attach an action button whose click hands `payload` to the code that
    /// claims its type with [`MessageBanner::take_typed_action`], typically the
    /// screen that raised the banner. A screen-private payload type is its
    /// route: no other code can take it.
    ///
    /// When no code claims a click in the frame it happens, the app opens
    /// `route` (if any) and gives the screen there one frame to claim it;
    /// otherwise the click is dropped and logged.
    ///
    /// ```ignore
    /// #[derive(Clone)]
    /// struct GoToStep(Section);
    /// handle.with_typed_action("Go to Basics", GoToStep(Section::Basics), Some(root));
    /// // In the owning screen, every frame:
    /// if let Some(GoToStep(section)) = MessageBanner::take_typed_action(ctx) { /* ... */ }
    /// ```
    ///
    /// Returns `None` if the banner no longer exists.
    pub fn with_typed_action<T: Any + Clone + Send + Sync>(
        &self,
        label: impl fmt::Display,
        payload: T,
        route: Option<RootScreenType>,
    ) -> Option<&Self> {
        let action = TypedAction {
            label: label.to_string(),
            payload: Arc::new(payload),
            route,
        };
        self.update(|b| b.typed_action = Some(action))
    }

    /// Attach an optional recovery suggestion to this banner.
    /// The suggestion is shown inline (visible without expanding).
    /// Returns `None` if the banner no longer exists.
    pub fn with_suggestion(&self, suggestion: impl fmt::Display) -> Option<&Self> {
        let suggestion = suggestion.to_string();
        if suggestion.is_empty() {
            return Some(self);
        }
        self.update(|b| b.suggestion = Some(suggestion))
    }

    /// Disable auto-dismiss for this banner so it stays visible until
    /// manually dismissed or cleared. Intended for messages that genuinely
    /// affect the user (data loss, a major feature not working) — these
    /// must not vanish on a timer before the user has a chance to read
    /// them. Mirrors [`MessageBanner::disable_auto_dismiss`] for the
    /// per-instance API.
    /// Returns `None` if the banner no longer exists.
    pub fn disable_auto_dismiss(&self) -> Option<&Self> {
        self.update(|b| b.auto_dismiss_after = None)
    }

    /// Remove this banner immediately.
    pub fn clear(self) {
        update_banners(&self.ctx, |banners| banners.retain(|b| b.key != self.key));
    }

    /// Applies `change` to this banner in one step on the global list.
    /// Returns `None` if the banner no longer exists.
    fn update(&self, change: impl FnOnce(&mut BannerState)) -> Option<&Self> {
        update_banners(&self.ctx, |banners| {
            banners.iter_mut().find(|b| b.key == self.key).map(change)
        })?;
        Some(self)
    }
}

/// A banner widget for displaying screen-level messages.
///
/// Supports two modes:
/// - **Global**: State stored in egui context data, rendered by `island_central_panel`.
///   Use `set_global`, `clear_global_message`, `show_global`, `has_global`.
/// - **Per-instance**: Each screen owns a `MessageBanner` and calls `show()`.
///
/// Follows component conventions: private fields, `new()` constructor, builder methods.
pub struct MessageBanner {
    state: Option<BannerState>,
}

impl MessageBanner {
    /// Creates an empty banner (no message displayed).
    pub fn new() -> Self {
        Self { state: None }
    }

    /// Sets or replaces the current message. Resets the auto-dismiss timer.
    /// An empty string is treated as a clear operation.
    pub fn set_message(&mut self, text: impl fmt::Display, message_type: MessageType) -> &mut Self {
        let text = text.to_string();
        if text.is_empty() {
            self.state = None;
        } else {
            self.state = Some(BannerState::new(next_banner_key(), text, message_type));
        }
        self
    }

    /// Override the auto-dismiss duration for the current message.
    /// Resets the countdown timer. No-op if no message is set.
    // Exercised by the `kittest` integration tests (a separate crate the lib
    // build does not see), so it is dead in a plain lib build.
    #[allow(dead_code)]
    pub fn set_auto_dismiss(&mut self, duration: Duration) -> &mut Self {
        if let Some(state) = &mut self.state {
            state.auto_dismiss_after = Some(duration);
            state.created_at = Instant::now();
        }
        self
    }

    /// Disable auto-dismiss for the current message so the banner stays
    /// visible until cleared via [`clear`](Self::clear) or replaced via
    /// [`set_message`](Self::set_message). Intended for persistent in-screen
    /// state notices that are bound to a long-lived app mode (e.g. "Single
    /// key wallet unavailable while on SPV backend"). No-op if no message is
    /// currently set.
    pub fn disable_auto_dismiss(&mut self) -> &mut Self {
        if let Some(state) = &mut self.state {
            state.auto_dismiss_after = None;
        }
        self
    }

    /// Attach structured diagnostic details to the current per-instance banner.
    pub fn set_details(&mut self, details: impl fmt::Debug) -> &mut Self {
        if let Some(state) = &mut self.state {
            state.details = Some(format!("{details:?}"));
        }
        self
    }

    /// Clears the current message immediately.
    pub fn clear(&mut self) {
        self.state = None;
    }

    /// Returns whether a message is currently displayed.
    pub fn has_message(&self) -> bool {
        self.state.is_some()
    }

    // -- Global API (egui context data) --
    //
    // Multiple messages can be displayed simultaneously. Messages are
    // deduplicated by text — calling `set_global` with the same text twice
    // results in a single banner. Use `replace_global` to swap one message
    // for another (e.g., replacing a generic "Success" with a specific one).

    /// Adds a global banner message if one with the same text does not already exist.
    ///
    /// **Idempotent**: if a banner with identical text is already displayed,
    /// this is a no-op and the existing banner is returned unchanged
    /// (timestamps, auto-dismiss timer, and `logged` flag are all preserved).
    /// This makes it safe to call every frame without side-effects.
    ///
    /// To reset the auto-dismiss timer of an existing banner, use
    /// [`replace_global`](Self::replace_global) with the same text for both
    /// `old_text` and `new_text`, or store the returned [`BannerHandle`] and
    /// call [`BannerHandle::with_auto_dismiss`].
    ///
    /// Evicts the oldest message when the cap ([`MAX_BANNERS`]) is reached.
    ///
    /// Returns a [`BannerHandle`] for updating or clearing the banner later.
    pub fn set_global(
        ctx: &egui::Context,
        text: impl fmt::Display,
        message_type: MessageType,
    ) -> BannerHandle {
        Self::insert_global(ctx, text.to_string(), message_type, true)
    }

    /// Starts independently owned progress, even if another form shows the same text.
    pub(crate) fn start_progress(ctx: &egui::Context, text: impl fmt::Display) -> BannerHandle {
        let handle = Self::insert_global(ctx, text.to_string(), MessageType::Info, false);
        handle.with_elapsed();
        handle
    }

    fn insert_global(
        ctx: &egui::Context,
        text: String,
        message_type: MessageType,
        deduplicate: bool,
    ) -> BannerHandle {
        let (key, evicted) = update_banners(ctx, |banners| {
            if deduplicate && let Some(existing) = banners.iter_mut().find(|b| b.text == text) {
                // Same text already displayed: update message_type if it changed,
                // but preserve timestamps and auto-dismiss timer (idempotent for text).
                existing.message_type = message_type;
                return (existing.key, existing.evicted.clone());
            }
            let key = next_banner_key();
            // An empty text raises nothing, so the handle names no banner and can
            // never be evicted; its own cell stays false.
            if text.is_empty() {
                return (key, Arc::new(AtomicBool::new(false)));
            }
            (
                key,
                push_banner(banners, BannerState::new(key, text, message_type)),
            )
        });
        BannerHandle {
            ctx: ctx.clone(),
            key,
            evicted,
        }
    }

    /// Set a global error banner from any error type that implements `Display` + `Debug`.
    ///
    /// Uses `Display` for the user-facing message and attaches `Debug` as details.
    pub fn set_global_with_error<E: fmt::Debug + fmt::Display>(
        ctx: &egui::Context,
        err: E,
    ) -> BannerHandle {
        let handle = Self::set_global(ctx, err.to_string(), MessageType::Error);
        handle.with_details(err);
        handle
    }

    /// Finds a message by `old_text` and replaces it with `new_text`.
    /// If `old_text` is not found, falls back to adding `new_text` as a new
    /// message (with dedup check). This fallback is intentional: callers use
    /// `replace_global` for progress updates where the previous banner may
    /// have been dismissed or evicted, and the new message should still appear.
    ///
    /// If `old_text` is not found but `new_text` is already displayed, returns
    /// a handle to the existing banner without resetting it (consistent with
    /// [`Self::set_global`] idempotency).
    ///
    /// **Empty `new_text`**: clears the `old_text` banner (if present) and
    /// returns a handle with a fresh key that does not correspond to any banner.
    /// Subsequent calls on this handle (`set_message`, `with_details`, `clear`)
    /// are safe no-ops returning `None`.
    ///
    /// Returns a [`BannerHandle`] for updating or clearing the banner later.
    pub fn replace_global(
        ctx: &egui::Context,
        old_text: impl fmt::Display,
        new_text: impl fmt::Display,
        message_type: MessageType,
    ) -> BannerHandle {
        let old_text = old_text.to_string();
        let new_text = new_text.to_string();
        if new_text.is_empty() {
            Self::clear_global_message(ctx, &old_text);
            return BannerHandle {
                ctx: ctx.clone(),
                key: next_banner_key(),
                evicted: Arc::new(AtomicBool::new(false)),
            };
        }
        let (key, evicted) = update_banners(ctx, |banners| {
            if let Some(b) = banners.iter_mut().find(|b| b.text == old_text) {
                b.reset_to(new_text, message_type);
                (b.key, b.evicted.clone())
            } else if let Some(existing) = banners.iter().find(|b| b.text == new_text) {
                // Idempotent: if new_text already displayed, return handle without
                // resetting (consistent with set_global behavior).
                (existing.key, existing.evicted.clone())
            } else {
                let key = next_banner_key();
                (
                    key,
                    push_banner(banners, BannerState::new(key, new_text, message_type)),
                )
            }
        });
        BannerHandle {
            ctx: ctx.clone(),
            key,
            evicted,
        }
    }

    /// Clears the specific global banner message matching `text`.
    pub fn clear_global_message(ctx: &egui::Context, text: impl fmt::Display) {
        let text = text.to_string();
        update_banners(ctx, |banners| banners.retain(|b| b.text != text));
    }

    /// Clears all global banner messages.
    ///
    /// Use when the context changes significantly (e.g., network switch) and
    /// stale messages from the previous context should not persist.
    pub fn clear_all_global(ctx: &egui::Context) {
        update_banners(ctx, Vec::clear);
    }

    /// Whether another banner fits without evicting an existing message.
    pub(crate) fn has_capacity(ctx: &egui::Context) -> bool {
        get_banners(ctx).len() < MAX_BANNERS
    }

    /// Returns whether any global banner messages exist.
    // Exercised by the `kittest` integration tests (a separate crate the lib
    // build does not see), so it is dead in a plain lib build.
    #[allow(dead_code)]
    pub fn has_global(ctx: &egui::Context) -> bool {
        !get_banners(ctx).is_empty()
    }

    /// Drain one matching action while retaining actions owned by other reconcilers.
    pub(crate) fn take_action_matching(
        ctx: &egui::Context,
        predicate: impl Fn(&str) -> bool,
    ) -> Option<String> {
        update_actions(ctx, |queue| {
            queue
                .iter()
                .position(|id| predicate(id))
                .map(|index| queue.remove(index))
        })
    }

    /// Drain and return the next pending action id queued by an
    /// [`BannerHandle::with_action`] button click. Returns `None` when
    /// nothing is pending. The app loop polls this each frame and
    /// dispatches a matching backend task. Banners themselves never
    /// touch backend code — the action id is the seam.
    pub fn take_action(ctx: &egui::Context) -> Option<String> {
        update_actions(ctx, |queue| (!queue.is_empty()).then(|| queue.remove(0)))
    }

    /// Claims the next clicked [`BannerHandle::with_typed_action`] payload of
    /// type `T`. Owners call this every frame they are shown.
    pub fn take_typed_action<T: Any + Clone + Send + Sync>(ctx: &egui::Context) -> Option<T> {
        update_list(
            ctx,
            BANNER_TYPED_ACTIONS_ID,
            |queue: &mut Vec<PendingTypedAction>| {
                let index = queue
                    .iter()
                    .position(|action| (*action.payload).is::<T>())?;
                (*queue.remove(index).payload).downcast_ref::<T>().cloned()
            },
        )
    }

    /// Settles the typed actions no code claimed this frame. Returns the root
    /// screen to open for the first one whose route was not opened yet; it
    /// waits one more frame there. Every other unclaimed action is dropped.
    /// The app loop calls this once per frame, after the screens.
    pub fn settle_typed_actions(ctx: &egui::Context) -> Option<RootScreenType> {
        update_list(
            ctx,
            BANNER_TYPED_ACTIONS_ID,
            |queue: &mut Vec<PendingTypedAction>| {
                let mut open = None;
                queue.retain_mut(|action| match action.route {
                    Some(route) if !action.routed && open.is_none() => {
                        action.routed = true;
                        open = Some(route);
                        true
                    }
                    _ => {
                        debug!(
                            route = ?action.route,
                            "No screen claimed a clicked banner action; dropping it"
                        );
                        false
                    }
                });
                open
            },
        )
    }

    /// Renders all global banners from egui context data.
    /// Call inside `island_central_panel` before content.
    pub fn show_global(ui: &mut egui::Ui) {
        // Rendering needs the context, so it works on a copy and merges the
        // outcome back by key: banners raised or changed meanwhile survive.
        let shown = get_banners(ui.ctx());
        if shown.is_empty() {
            return;
        }
        let rendered = shown
            .into_iter()
            .map(|mut banner| {
                let status = process_banner(ui, &mut banner);
                (banner, status)
            })
            .collect();
        Self::merge_rendered_banners(ui.ctx(), rendered);
    }

    fn merge_rendered_banners(
        ctx: &egui::Context,
        rendered_banners: Vec<(BannerState, BannerStatus)>,
    ) {
        update_banners(ctx, |banners| {
            for (rendered, status) in rendered_banners {
                let Some(index) = banners.iter().position(|b| b.key == rendered.key) else {
                    continue;
                };
                let current = &mut banners[index];
                match status {
                    // A banner reset meanwhile keeps its fresh state.
                    BannerStatus::Visible => {
                        if current.reset_generation == rendered.reset_generation
                            && current.text == rendered.text
                        {
                            current.details_expanded = rendered.details_expanded;
                            current.logged |= rendered.logged;
                        }
                    }
                    BannerStatus::Dismissed => {
                        banners.remove(index);
                    }
                    // A banner whose timer was reset meanwhile stays.
                    BannerStatus::TimedOut => {
                        if current.auto_dismiss_after == rendered.auto_dismiss_after
                            && current.created_at == rendered.created_at
                        {
                            banners.remove(index);
                        }
                    }
                }
            }
        });
    }
}

impl Default for MessageBanner {
    fn default() -> Self {
        Self::new()
    }
}

impl Component for MessageBanner {
    type DomainType = BannerStatus;
    type Response = MessageBannerResponse;

    fn show(&mut self, ui: &mut egui::Ui) -> InnerResponse<Self::Response> {
        let Some(state) = &mut self.state else {
            return empty_response(ui);
        };
        let status = process_banner(ui, state);
        if status != BannerStatus::Visible {
            self.state = None;
        }
        let changed = status != BannerStatus::Visible;
        InnerResponse::new(
            MessageBannerResponse {
                status: Some(status),
                changed,
            },
            ui.allocate_response(egui::Vec2::ZERO, egui::Sense::hover()),
        )
    }

    fn current_value(&self) -> Option<BannerStatus> {
        if self.state.is_some() {
            Some(BannerStatus::Visible)
        } else {
            None
        }
    }
}

/// Returns the default auto-dismiss duration for a message type.
/// All banners auto-dismiss: success/info after 5s, warning/error after 9s.
fn default_auto_dismiss(message_type: MessageType) -> Option<Duration> {
    match message_type {
        MessageType::Success | MessageType::Info => Some(DEFAULT_AUTO_DISMISS_SHORT),
        MessageType::Warning | MessageType::Error => Some(DEFAULT_AUTO_DISMISS_LONG),
    }
}

/// Helper for the empty-state return in `Component::show()`.
fn empty_response(ui: &mut egui::Ui) -> InnerResponse<MessageBannerResponse> {
    InnerResponse::new(
        MessageBannerResponse {
            status: None,
            changed: false,
        },
        ui.allocate_response(egui::Vec2::ZERO, egui::Sense::hover()),
    )
}

/// Processes a single banner: checks expiry, renders, handles dismiss, requests repaint.
/// Returns the banner's resulting status.
fn process_banner(ui: &mut egui::Ui, state: &mut BannerState) -> BannerStatus {
    let elapsed = state.created_at.elapsed();

    // Check auto-dismiss expiry
    if let Some(duration) = state.auto_dismiss_after
        && elapsed >= duration
    {
        return BannerStatus::TimedOut;
    }

    // Compute the right-side time annotation
    let annotation = if state.show_elapsed {
        Some(format!("({}s)", elapsed.as_secs()))
    } else if let Some(duration) = state.auto_dismiss_after {
        let remaining = duration.saturating_sub(elapsed);
        Some(format!("({}s)", remaining.as_secs() + 1))
    } else {
        None
    };

    // Log banner message once on first display
    if !state.logged {
        state.logged = true;
        state.log();
    }

    if render_banner(
        ui,
        &state.text,
        state.message_type,
        annotation.as_deref(),
        state.suggestion.as_deref(),
        state.details.as_deref(),
        state.action.as_ref(),
        state.typed_action.as_ref(),
        &mut state.details_expanded,
        state.key,
    ) {
        return BannerStatus::Dismissed;
    }
    if state.auto_dismiss_after.is_some() || state.show_elapsed {
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    }
    BannerStatus::Visible
}

/// Shared rendering logic for both global and per-instance banners.
/// Returns `true` if the dismiss button was clicked.
#[allow(clippy::too_many_arguments)]
fn render_banner(
    ui: &mut egui::Ui,
    text: &str,
    message_type: MessageType,
    annotation: Option<&str>,
    suggestion: Option<&str>,
    details: Option<&str>,
    action: Option<&(String, String)>,
    typed_action: Option<&TypedAction>,
    details_expanded: &mut bool,
    banner_key: u64,
) -> bool {
    let dark_mode = ui.style().visuals.dark_mode;
    let fg_color = DashColors::message_color(message_type, dark_mode);
    let bg_color = DashColors::message_background_color(message_type, dark_mode);
    let secondary_color = DashColors::text_secondary(dark_mode);

    let icon = icon_for_type(message_type);
    let mut dismissed = false;

    egui::Frame::new()
        .fill(bg_color)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .corner_radius(Shape::RADIUS_SM as f32)
        .stroke(egui::Stroke::new(Shape::BORDER_WIDTH, fg_color))
        .show(ui, |ui| {
            // First row: icon + wrapping text + right-aligned dismiss
            let available_width = ui.available_width();

            ui.horizontal_top(|ui| {
                // Icon
                ui.label(egui::RichText::new(icon).color(fg_color).strong());
                ui.add_space(Spacing::XS);

                // Reserve space for dismiss button and annotation on the right
                let dismiss_width = 40.0;
                let annotation_width = if let Some(ann) = annotation {
                    // Annotations are short digit strings like "(5s)", "(30s)".
                    // Average character width ~0.4× font size for digits/parens.
                    let char_width = Typography::SCALE_SM * 0.4;
                    ann.len() as f32 * char_width + ui.spacing().item_spacing.x
                } else {
                    0.0
                };
                let text_width =
                    (available_width - dismiss_width - annotation_width - 30.0).max(0.0);

                // Message text with wrapping, left-aligned
                ui.allocate_ui(egui::vec2(text_width, 0.0), |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(text).color(fg_color)).wrap());
                });

                // Right-aligned: annotation + dismiss
                ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                    let dismiss_response = ui
                        .add(
                            egui::Label::new(
                                egui::RichText::new("\u{274C}")
                                    .color(fg_color)
                                    .font(Typography::body_small()),
                            )
                            .sense(egui::Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if dismiss_response.clicked() {
                        dismissed = true;
                    }

                    if let Some(annotation) = annotation {
                        ui.label(
                            egui::RichText::new(annotation)
                                .font(Typography::body_small())
                                .color(secondary_color),
                        );
                    }
                });
            });

            // Recovery suggestion (always visible, inline)
            if let Some(suggestion) = suggestion {
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(suggestion)
                            .color(secondary_color)
                            .italics()
                            .font(Typography::body_small()),
                    )
                    .wrap(),
                );
            }

            // Primary action button (e.g. "Retry now"). Click pushes the
            // action id into the banner-actions queue; the app loop drains
            // it and dispatches the matching BackendTask. Keyboard-
            // reachable so the Diziet §2.3 a11y rule
            // ("Retry reachable in ≤2 Tab stops") holds via standard egui
            // focus order.
            if let Some((label, action_id)) = action {
                ui.add_space(4.0);
                let response = ui.add(egui::Button::new(
                    egui::RichText::new(label).color(fg_color).strong(),
                ));
                if response.clicked() {
                    push_action(ui.ctx(), action_id);
                }
            }
            if let Some(action) = typed_action {
                ui.add_space(4.0);
                let response = ui.add(egui::Button::new(
                    egui::RichText::new(&action.label).color(fg_color).strong(),
                ));
                if response.clicked() {
                    push_typed_action(ui.ctx(), action.payload.clone(), action.route);
                }
            }

            // Technical details (collapsible)
            if let Some(details) = details {
                ui.add_space(2.0);
                let toggle_text = if *details_expanded {
                    "Hide details"
                } else {
                    "Show details"
                };
                let toggle_response = ui
                    .add(
                        egui::Label::new(
                            egui::RichText::new(toggle_text)
                                .font(Typography::body_small())
                                .color(DashColors::DASH_BLUE)
                                .underline(),
                        )
                        .sense(egui::Sense::click()),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if toggle_response.clicked() {
                    *details_expanded = !*details_expanded;
                }

                if *details_expanded {
                    ui.add_space(4.0);
                    TechnicalDetails::new(banner_key, details).show(ui);
                }
            }
        });
    ui.add_space(Spacing::SM);

    dismissed
}

/// Reads the global banner list from egui context data.
fn get_banners(ctx: &egui::Context) -> Vec<BannerState> {
    ctx.data(|d| d.get_temp::<Vec<BannerState>>(egui::Id::unique(BANNER_STATE_ID)))
        .unwrap_or_default()
}

/// The texts of every global banner currently set, oldest first. Test-only:
/// lets a unit test assert which message a screen surfaced.
#[cfg(test)]
pub(crate) fn global_banner_texts(ctx: &egui::Context) -> Vec<String> {
    get_banners(ctx).into_iter().map(|b| b.text).collect()
}

/// Reads, changes and writes the global banner list under one context lock,
/// so a banner raised or cleared on another thread is never lost. Enforces
/// the capacity limit, then logs any eviction outside the context lock.
/// `change` must not use `ctx`.
fn update_banners<R>(ctx: &egui::Context, change: impl FnOnce(&mut Vec<BannerState>) -> R) -> R {
    let (result, evicted_type) = update_list(ctx, BANNER_STATE_ID, |banners| {
        let result = change(banners);
        let evicted_type = (banners.len() > MAX_BANNERS).then(|| {
            let evicted = banners.remove(0);
            evicted.evicted.store(true, Ordering::Relaxed);
            evicted.message_type
        });
        (result, evicted_type)
    });
    if let Some(message_type) = evicted_type {
        warn!("Banner evicted (capacity {MAX_BANNERS}): {message_type:?}");
    }
    result
}

/// Appends `raised` to `banners` and returns its eviction cell for the handle.
fn push_banner(banners: &mut Vec<BannerState>, raised: BannerState) -> Arc<AtomicBool> {
    let lifecycle = raised.evicted.clone();
    banners.push(raised);
    lifecycle
}

/// Changes the pending banner-action queue (FIFO) under one context lock.
fn update_actions<R>(ctx: &egui::Context, change: impl FnOnce(&mut Vec<String>) -> R) -> R {
    update_list(ctx, BANNER_ACTIONS_ID, change)
}

/// Changes the list stored under `slot` in one `data_mut` call, removing the
/// slot when the list ends up empty.
fn update_list<T, R>(ctx: &egui::Context, slot: &str, change: impl FnOnce(&mut Vec<T>) -> R) -> R
where
    T: Clone + Send + Sync + 'static,
{
    let id = egui::Id::unique(slot);
    ctx.data_mut(|d| {
        let list = d.get_temp_mut_or_default::<Vec<T>>(id);
        let result = change(list);
        if list.is_empty() {
            d.remove::<Vec<T>>(id);
        }
        result
    })
}

/// Appends an action id to the queue. Called from the renderer when
/// the user clicks an [`BannerHandle::with_action`] button.
fn push_action(ctx: &egui::Context, action_id: &str) {
    update_actions(ctx, |queue| queue.push(action_id.to_string()));
}

/// Queues a clicked typed action for its owner.
fn push_typed_action(ctx: &egui::Context, payload: ActionPayload, route: Option<RootScreenType>) {
    update_list(
        ctx,
        BANNER_TYPED_ACTIONS_ID,
        |queue: &mut Vec<PendingTypedAction>| {
            queue.push(PendingTypedAction {
                payload,
                route,
                routed: false,
            })
        },
    );
}

/// The leading icon for a message of `message_type`, shared with `InlineNotice`.
pub(crate) fn icon_for_type(message_type: MessageType) -> &'static str {
    match message_type {
        MessageType::Error => "\u{26D4}",   // no entry (⛔)
        MessageType::Warning => "\u{26A0}", // warning sign (⚠)
        MessageType::Success => "\u{2705}", // white heavy check mark (✅)
        MessageType::Info => "\u{1F4AC}",   // speech balloon (💬)
    }
}

// ---------------------------------------------------------------------------
// Extension traits for ergonomic banner display on Result and Option.
// ---------------------------------------------------------------------------

/// Extension for `Result<T, E>` — show an error banner on `Err`, pass through unchanged.
///
/// ```ignore
/// let wallet = get_selected_wallet(&identity, None, key)
///     .or_show_error(app_context.egui_ctx())
///     .unwrap_or(None);
/// ```
pub trait ResultBannerExt<T, E> {
    /// If `Err`, displays a global error banner with the error's `Display` text.
    /// Returns `self` unchanged — this is a side-effect-only method.
    ///
    /// Deliberately shows raw `Display` text directly. Callers must
    /// ensure error types have user-friendly Display implementations.
    fn or_show_error(self, ctx: &egui::Context) -> Self;
}

impl<T, E: fmt::Display> ResultBannerExt<T, E> for Result<T, E> {
    fn or_show_error(self, ctx: &egui::Context) -> Self {
        if let Err(ref e) = self {
            MessageBanner::set_global(ctx, e, MessageType::Error);
        }
        self
    }
}

/// Extension for `Option<T>` — show an error banner on `None`, pass through unchanged.
///
/// ```ignore
/// let identity = identities.first().cloned()
///     .or_show_error(ctx, "No identities loaded");
/// ```
pub trait OptionBannerShowExt<T> {
    /// If `None`, displays a global error banner with the given message.
    /// Returns `self` unchanged — this is a side-effect-only method.
    fn or_show_error(self, ctx: &egui::Context, msg: impl fmt::Display) -> Self;
}

impl<T> OptionBannerShowExt<T> for Option<T> {
    fn or_show_error(self, ctx: &egui::Context, msg: impl fmt::Display) -> Self {
        if self.is_none() {
            MessageBanner::set_global(ctx, msg, MessageType::Error);
        }
        self
    }
}

/// Extension for `Option<BannerHandle>` — banner lifecycle management.
///
/// Screens that run backend tasks typically store a `refresh_banner: Option<BannerHandle>`.
/// This trait provides convenience methods to clear and/or replace that banner atomically.
///
/// ```ignore
/// self.refresh_banner.take_and_clear();
/// self.refresh_banner.raise(ctx, "Loading...", MessageType::Info);
/// self.refresh_banner.replace_with_elapsed(ctx, "Refreshing...", MessageType::Info);
/// ```
pub trait OptionBannerExt {
    /// Whether a handle is held and its banner was dropped to make room.
    ///
    /// The check `is_some()` cannot make: possessing a handle stays true after
    /// a capacity eviction silently removed the banner. Gate a re-raise on
    /// this so an evicted message returns while a dismissed one stays gone.
    fn was_evicted(&self) -> bool;

    /// Takes the handle (leaving `None`) and clears the associated banner.
    fn take_and_clear(&mut self);

    /// Clears any existing banner, sets a new global banner, and stores the handle.
    fn raise(&mut self, ctx: &egui::Context, msg: impl fmt::Display, msg_type: MessageType);

    /// Like [`raise`](OptionBannerExt::raise), but also enables elapsed-time display on
    /// the new banner (useful for long-running operations).
    fn replace_with_elapsed(
        &mut self,
        ctx: &egui::Context,
        msg: impl fmt::Display,
        msg_type: MessageType,
    );

    /// Like [`raise`](OptionBannerExt::raise), but disables auto-dismiss so the banner
    /// stays until manually dismissed. Use for messages that genuinely affect the user
    /// (data loss, a major feature not working) — these must not disappear on a timer.
    fn raise_persistent(
        &mut self,
        ctx: &egui::Context,
        msg: impl fmt::Display,
        msg_type: MessageType,
    );
}

impl OptionBannerExt for Option<BannerHandle> {
    fn was_evicted(&self) -> bool {
        self.as_ref().is_some_and(BannerHandle::was_evicted)
    }

    fn take_and_clear(&mut self) {
        if let Some(h) = self.take() {
            h.clear();
        }
    }

    fn raise(&mut self, ctx: &egui::Context, msg: impl fmt::Display, msg_type: MessageType) {
        self.take_and_clear();
        *self = Some(MessageBanner::set_global(ctx, msg.to_string(), msg_type));
    }

    fn replace_with_elapsed(
        &mut self,
        ctx: &egui::Context,
        msg: impl fmt::Display,
        msg_type: MessageType,
    ) {
        self.take_and_clear();
        let handle = MessageBanner::set_global(ctx, msg.to_string(), msg_type);
        handle.with_elapsed();
        *self = Some(handle);
    }

    fn raise_persistent(
        &mut self,
        ctx: &egui::Context,
        msg: impl fmt::Display,
        msg_type: MessageType,
    ) {
        self.take_and_clear();
        let handle = MessageBanner::set_global(ctx, msg.to_string(), msg_type);
        handle.disable_auto_dismiss();
        *self = Some(handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_merge_keeps_new_banner_and_does_not_restore_cleared_banner() {
        let ctx = egui::Context::default();
        let cleared = MessageBanner::set_global(&ctx, "Old banner", MessageType::Info);
        let rendered = get_banners(&ctx).pop().expect("banner in render snapshot");

        MessageBanner::set_global(&ctx, "New banner", MessageType::Info);
        cleared.clear();

        MessageBanner::merge_rendered_banners(&ctx, vec![(rendered, BannerStatus::Visible)]);

        assert_eq!(
            global_banner_texts(&ctx),
            ["New banner"],
            "the cleared banner must stay gone and the new banner must survive"
        );
    }

    #[test]
    fn same_text_replacement_keeps_fresh_flags_after_render_merge() {
        let ctx = egui::Context::default();
        MessageBanner::set_global(&ctx, "Warning", MessageType::Warning);
        let mut rendered = get_banners(&ctx).pop().expect("banner present");
        rendered.logged = true;
        rendered.details_expanded = true;

        MessageBanner::replace_global(&ctx, "Warning", "Warning", MessageType::Warning);
        MessageBanner::merge_rendered_banners(&ctx, vec![(rendered, BannerStatus::Visible)]);

        let banners = get_banners(&ctx);
        assert_eq!(banners.len(), 1);
        assert!(
            !banners[0].logged,
            "the replacement still needs to be logged"
        );
        assert!(
            !banners[0].details_expanded,
            "the replacement starts collapsed"
        );
    }

    /// TC-MIG-005 (unit) — `with_action` records `(label, id)` on the
    /// banner state. `take_action` is initially empty until the user
    /// clicks the button (the click path is exercised by the kittest
    /// suite); this unit covers the wiring shape.
    #[test]
    fn with_action_records_label_and_id_on_banner() {
        let ctx = egui::Context::default();
        let handle = MessageBanner::set_global(&ctx, "boom", MessageType::Error);
        handle.with_action("Retry now", "migration:retry");

        // Inspect the stored banner state via the get_banners helper.
        let banners = get_banners(&ctx);
        let b = banners
            .iter()
            .find(|b| b.text == "boom")
            .expect("banner present");
        assert_eq!(
            b.action.as_ref().map(|(l, i)| (l.as_str(), i.as_str())),
            Some(("Retry now", "migration:retry")),
        );
    }

    /// `with_action("")` clears any previously-attached action — keeps
    /// per-frame reconciliation idempotent when a banner downgrades
    /// from Failed to Running.
    #[test]
    fn empty_action_label_removes_action() {
        let ctx = egui::Context::default();
        let handle = MessageBanner::set_global(&ctx, "boom", MessageType::Error);
        handle.with_action("Retry now", "x");
        handle.with_action("", "x");

        let banners = get_banners(&ctx);
        let b = banners.iter().find(|b| b.text == "boom").expect("banner");
        assert!(b.action.is_none(), "empty label must clear the action");
    }

    /// A handle names a live banner right after raising it, and can report
    /// its copy — the pair a caller needs to restore an evicted message.
    #[test]
    fn a_fresh_handle_is_live_and_reports_its_text() {
        let ctx = egui::Context::default();
        let handle = MessageBanner::set_global(&ctx, "still here", MessageType::Error);

        assert!(handle.is_live());
        assert_eq!(handle.text().as_deref(), Some("still here"));
    }

    /// The trap `is_some()` hides: the handle is still held, the banner is
    /// gone. Anything gating a re-raise on possession alone goes silent here.
    #[test]
    fn a_handle_stops_being_live_once_its_banner_is_evicted_at_capacity() {
        let ctx = egui::Context::default();
        let handle = MessageBanner::set_global(&ctx, "oldest", MessageType::Error);
        for n in 0..MAX_BANNERS {
            MessageBanner::set_global(&ctx, format!("later {n}"), MessageType::Info);
        }

        assert!(!handle.is_live(), "capacity eviction must be observable");
        assert!(handle.text().is_none());
        assert!(handle.was_evicted(), "and attributable to the cap");
        assert!(
            Some(handle).was_evicted(),
            "the Option helper must agree with the handle it wraps"
        );
    }

    /// The distinction the whole restore path rests on. A banner that went
    /// away because someone closed it was not evicted — reporting otherwise
    /// would let callers resurrect messages the user deliberately silenced,
    /// which is the difference between restoring a message and making it
    /// impossible to close.
    ///
    /// The question has to be put to a handle that outlives the dismissal.
    /// Asking the `Option` after `take_and_clear` only ever asks a `None`, and
    /// `Option::was_evicted` is `is_some_and(..)`, so that answer is `false`
    /// however the eviction machinery behaves — including when it is removed
    /// altogether. A clone keeps a live witness to interrogate instead.
    #[test]
    fn a_dismissed_banner_is_not_reported_as_evicted() {
        let ctx = egui::Context::default();
        let handle = MessageBanner::set_global(&ctx, "bye", MessageType::Info);
        let witness = handle.clone();
        let mut held = Some(handle);
        assert!(!held.was_evicted());

        held.take_and_clear();

        assert!(
            !witness.is_live(),
            "dismissing must actually take the banner off the list"
        );
        assert!(
            !witness.was_evicted(),
            "a banner removed on purpose must not look like one the cap took"
        );
    }

    /// Eviction is attributed per banner, not to whatever happens to be gone:
    /// the survivors of a flood are still live and still not evicted.
    #[test]
    fn eviction_is_recorded_only_for_the_banner_actually_dropped() {
        let ctx = egui::Context::default();
        let oldest = MessageBanner::set_global(&ctx, "oldest", MessageType::Error);
        let survivor = MessageBanner::set_global(&ctx, "survivor", MessageType::Error);
        for n in 1..MAX_BANNERS {
            MessageBanner::set_global(&ctx, format!("later {n}"), MessageType::Info);
        }

        assert!(oldest.was_evicted());
        assert!(survivor.is_live(), "only the oldest is dropped");
        assert!(!survivor.was_evicted());
    }

    /// Attribution used to live in a bounded log of recently-evicted keys, so
    /// a burst of unrelated notifications could age a still-held warning out
    /// of it and turn `was_evicted` permanently false — losing the message
    /// for good. The cause now travels with the handle, so no amount of
    /// later churn can forget it.
    #[test]
    fn eviction_stays_attributable_after_a_long_burst_of_later_evictions() {
        let ctx = egui::Context::default();
        let unresolved = MessageBanner::set_global(&ctx, "money in flight", MessageType::Error);
        // Far past the old bound (MAX_BANNERS * 4) of remembered evictions.
        for n in 0..MAX_BANNERS * 20 {
            MessageBanner::set_global(&ctx, format!("chatter {n}"), MessageType::Info);
        }

        assert!(!unresolved.is_live());
        assert!(
            unresolved.was_evicted(),
            "a handle must still recognise its own eviction after later churn"
        );
    }

    /// TC-MIG-005 (unit) — push_action enqueues FIFO and take_action
    /// drains in the same order, returning None once empty.
    #[test]
    fn action_queue_drains_fifo() {
        let ctx = egui::Context::default();
        assert!(MessageBanner::take_action(&ctx).is_none());

        push_action(&ctx, "first");
        push_action(&ctx, "second");
        assert_eq!(MessageBanner::take_action(&ctx).as_deref(), Some("first"));
        assert_eq!(MessageBanner::take_action(&ctx).as_deref(), Some("second"));
        assert!(MessageBanner::take_action(&ctx).is_none());
    }

    /// Raises a banner on one thread while `churn` runs on another, many times
    /// over, and counts how often the raised banner is gone at once.
    fn banners_lost_while(churn: impl Fn(&egui::Context) + Send + 'static) -> usize {
        let ctx = egui::Context::default();
        let stop = Arc::new(AtomicBool::new(false));
        let churner = {
            let (ctx, stop) = (ctx.clone(), Arc::clone(&stop));
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    churn(&ctx);
                }
            })
        };
        let mut lost = 0;
        for n in 0..5_000 {
            let raised = MessageBanner::set_global(&ctx, format!("kept {n}"), MessageType::Error);
            raised.disable_auto_dismiss();
            if !raised.is_live() {
                lost += 1;
            }
            raised.clear();
        }
        stop.store(true, Ordering::Relaxed);
        churner.join().expect("churn thread");
        lost
    }

    /// A banner cleared on another thread never takes a banner raised
    /// meanwhile with it: the clear reads and writes the list in one step.
    #[test]
    fn clearing_a_banner_keeps_one_raised_meanwhile() {
        let lost = banners_lost_while(|ctx| {
            MessageBanner::set_global(ctx, "churn", MessageType::Info).clear();
        });
        assert_eq!(
            lost, 0,
            "banners raised during a concurrent clear were lost"
        );
    }

    /// Rendering the banners keeps one raised while the frame was drawn.
    #[test]
    fn rendering_keeps_a_banner_raised_during_the_frame() {
        let lost = banners_lost_while(|ctx| {
            let mut output = ctx.run_ui(egui::RawInput::default(), MessageBanner::show_global);
            output.textures_delta.clear();
        });
        assert_eq!(lost, 0, "banners raised during a frame were lost");
    }

    #[derive(Clone, Debug, PartialEq)]
    struct OpenStep(u8);
    #[derive(Clone, Debug, PartialEq)]
    struct OtherPayload;

    /// Clicking a typed action queues its payload for the one owner that knows
    /// its type; the string action queue is left alone.
    #[test]
    fn a_typed_action_reaches_only_the_owner_of_its_type() {
        use egui_kittest::kittest::Queryable;
        let mut harness = crate::test_support::harness_builder_with_app_fonts()
            .with_size(egui::vec2(900.0, 300.0))
            .build_ui(MessageBanner::show_global);
        MessageBanner::set_global(&harness.ctx, "Step 2 needs a change.", MessageType::Error)
            .with_typed_action("Go to step 2", OpenStep(2), None);
        harness.run();
        harness.get_by_label("Go to step 2").click();
        harness.run();
        assert!(MessageBanner::take_action(&harness.ctx).is_none());
        assert!(MessageBanner::take_typed_action::<OtherPayload>(&harness.ctx).is_none());
        assert_eq!(
            MessageBanner::take_typed_action::<OpenStep>(&harness.ctx),
            Some(OpenStep(2))
        );
        assert!(MessageBanner::take_typed_action::<OpenStep>(&harness.ctx).is_none());
    }

    /// An action no screen claimed is kept for one more frame while its route
    /// opens, then dropped; one without a route is dropped at once.
    #[test]
    fn unclaimed_typed_actions_open_their_route_once_then_drop() {
        use crate::ui::RootScreenType;
        let ctx = egui::Context::default();
        push_typed_action(
            &ctx,
            Arc::new(OpenStep(1)),
            Some(RootScreenType::RootScreenTokenCreator),
        );
        push_typed_action(&ctx, Arc::new(OtherPayload), None);
        assert_eq!(
            MessageBanner::settle_typed_actions(&ctx),
            Some(RootScreenType::RootScreenTokenCreator)
        );
        assert!(MessageBanner::take_typed_action::<OtherPayload>(&ctx).is_none());
        assert_eq!(MessageBanner::settle_typed_actions(&ctx), None);
        assert!(MessageBanner::take_typed_action::<OpenStep>(&ctx).is_none());

        push_typed_action(
            &ctx,
            Arc::new(OpenStep(3)),
            Some(RootScreenType::RootScreenTokenCreator),
        );
        assert!(MessageBanner::settle_typed_actions(&ctx).is_some());
        assert_eq!(
            MessageBanner::take_typed_action::<OpenStep>(&ctx),
            Some(OpenStep(3)),
            "the routed screen claims it on the next frame"
        );
    }
}
