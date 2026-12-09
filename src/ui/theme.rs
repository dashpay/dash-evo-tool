use egui::{
    Button, Color32, CursorIcon, FontFamily, FontId, RichText, Stroke, Ui, Vec2, WidgetText,
};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::Duration;

pub use crate::model::settings::ThemeMode;

use crate::model::qualified_identity::IdentityStatus;

impl From<IdentityStatus> for Color32 {
    fn from(value: IdentityStatus) -> Self {
        match value {
            IdentityStatus::Active => Color32::from_rgb(0, 128, 0), // Green
            IdentityStatus::Unknown => Color32::from_rgb(128, 128, 128), // Gray
            IdentityStatus::PendingCreation => Color32::from_rgb(255, 165, 0), // Orange
            IdentityStatus::NotFound => Color32::from_rgb(255, 0, 0), // Red
            IdentityStatus::FailedCreation => Color32::from_rgb(255, 0, 0), // Red
        }
    }
}

/// How long a caller waits for the OS to report its theme before giving up
/// for this attempt. Matches the 25 ms budget `dark_light` 2.x enforced
/// internally; 3.x dropped it, and its Linux `detect()` blocks on D-Bus portal
/// activation for 25–90 s when `xdg-desktop-portal` cannot start. The egui
/// frame loop polls this every 2 s, so an unbounded call freezes the UI.
const THEME_DETECTION_BUDGET: Duration = Duration::from_millis(25);

/// Outcome of one bounded OS theme detection attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Detection {
    Dark,
    /// Also reported when the OS has no preference (`Mode::Unspecified`),
    /// which is common on Linux.
    Light,
    /// The OS could not report a theme (no portal, unsupported platform).
    Failed,
    /// No answer within the budget. The detection keeps running and its
    /// result is handed to a later caller.
    Pending,
}

/// Encoding of [`Detection`] in the lock-free late-result slot.
/// `Pending` is never parked.
const LATE_EMPTY: u8 = 0;
const LATE_DARK: u8 = 1;
const LATE_LIGHT: u8 = 2;
const LATE_FAILED: u8 = 3;

impl Detection {
    fn to_late(self) -> u8 {
        match self {
            Detection::Dark => LATE_DARK,
            Detection::Light => LATE_LIGHT,
            Detection::Failed => LATE_FAILED,
            Detection::Pending => LATE_EMPTY,
        }
    }

    fn from_late(raw: u8) -> Option<Self> {
        match raw {
            LATE_DARK => Some(Detection::Dark),
            LATE_LIGHT => Some(Detection::Light),
            LATE_FAILED => Some(Detection::Failed),
            _ => None,
        }
    }
}

/// Logs a persistent detection failure (e.g. no XDG portal on headless Linux)
/// once instead of on every poll. A successful detection re-arms it so a later
/// failure logs again. Owned by the detector worker thread, so no atomics.
#[derive(Debug, Default)]
struct FailureLogLatch {
    logged: bool,
}

impl FailureLogLatch {
    /// `true` for the first failure since the last success, `false` after.
    fn should_log(&mut self) -> bool {
        !std::mem::replace(&mut self.logged, true)
    }

    fn reset(&mut self) {
        self.logged = false;
    }
}

/// Runs a blocking OS theme detector on one dedicated worker thread, so
/// startup and explicit preference changes wait at most `budget` per attempt,
/// while recurring frame-loop polls never wait for the worker.
///
/// Invariants:
/// - At most one detection runs at a time (`in_flight`). A caller arriving
///   while one runs gets `Pending` and queues nothing, so a hung portal pins
///   exactly one thread — never a growing backlog of blocked calls.
/// - The worker parks every result in `late` *before* clearing `in_flight`, so
///   a result whose caller already gave up is returned to the next caller and
///   the theme converges once the OS answers.
/// - No locks: callers and the worker share two atomics and hand replies over
///   a per-request channel, so there is no lock ordering to get wrong.
struct BoundedThemeDetector {
    requests: mpsc::Sender<mpsc::SyncSender<Detection>>,
    in_flight: Arc<AtomicBool>,
    late: Arc<AtomicU8>,
    budget: Duration,
}

impl BoundedThemeDetector {
    fn spawn<F, E>(mut detect: F, budget: Duration) -> Self
    where
        F: FnMut() -> Result<dark_light::Mode, E> + Send + 'static,
        E: std::fmt::Display,
    {
        let (requests, inbox) = mpsc::channel::<mpsc::SyncSender<Detection>>();
        let in_flight = Arc::new(AtomicBool::new(false));
        let late = Arc::new(AtomicU8::new(LATE_EMPTY));
        let worker_in_flight = Arc::clone(&in_flight);
        let worker_late = Arc::clone(&late);

        let spawned = thread::Builder::new()
            .name("theme-detector".to_owned())
            .spawn(move || {
                let mut failure_log = FailureLogLatch::default();
                // Ends once the detector — the only `requests` sender — is dropped.
                for reply in inbox {
                    let outcome = match panic::catch_unwind(AssertUnwindSafe(&mut detect)) {
                        Ok(Ok(dark_light::Mode::Dark)) => {
                            failure_log.reset();
                            Detection::Dark
                        }
                        Ok(Ok(dark_light::Mode::Light | dark_light::Mode::Unspecified)) => {
                            failure_log.reset();
                            Detection::Light
                        }
                        Ok(Err(e)) => {
                            if failure_log.should_log() {
                                tracing::debug!("OS theme detection failed: {e}");
                            }
                            Detection::Failed
                        }
                        // A panicking detector must not kill the worker: that
                        // would leave `in_flight` set and detection off for good.
                        Err(_) => {
                            if failure_log.should_log() {
                                tracing::debug!("OS theme detection panicked");
                            }
                            Detection::Failed
                        }
                    };
                    worker_late.store(outcome.to_late(), Ordering::SeqCst);
                    worker_in_flight.store(false, Ordering::SeqCst);
                    // Fails only when the caller stopped waiting; the result is
                    // already parked in `late` for the next caller.
                    let _ = reply.try_send(outcome);
                }
            });
        if let Err(e) = spawned {
            // `inbox` was dropped with the closure, so every `detect` reports
            // `Failed` and the app falls back to its default theme.
            tracing::debug!("Failed to start the OS theme detection thread: {e}");
        }

        Self {
            requests,
            in_flight,
            late,
            budget,
        }
    }

    /// Returns the OS theme, waiting at most `budget`.
    fn detect(&self) -> Detection {
        self.detect_with_budget(self.budget)
    }

    /// Returns a completed result or starts a probe without waiting for it.
    /// Uses the same single-flight worker and late-result slot as `detect`.
    fn poll(&self) -> Detection {
        self.detect_with_budget(Duration::ZERO)
    }

    fn detect_with_budget(&self, budget: Duration) -> Detection {
        if let Some(parked) = Detection::from_late(self.late.swap(LATE_EMPTY, Ordering::SeqCst)) {
            return parked;
        }
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Detection::Pending;
        }

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self.requests.send(reply_tx).is_err() {
            // The worker thread never started; nothing will ever answer.
            self.in_flight.store(false, Ordering::SeqCst);
            return Detection::Failed;
        }
        match reply_rx.recv_timeout(budget) {
            Ok(outcome) => {
                // Drop the copy the worker parked: this is the freshest completed
                // result, and replaying it would skip the next real detection.
                self.late.store(LATE_EMPTY, Ordering::SeqCst);
                outcome
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Detection::Pending,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.in_flight.store(false, Ordering::SeqCst);
                Detection::Failed
            }
        }
    }
}

/// The process-wide detector backed by `dark_light`, started on first use.
fn system_theme_detector() -> &'static BoundedThemeDetector {
    static DETECTOR: OnceLock<BoundedThemeDetector> = OnceLock::new();
    DETECTOR.get_or_init(|| {
        // `dark_light::detect` uses Foundation APIs (e.g. `NSUserDefaults`) on
        // macOS that create autoreleased objects. This worker thread lives for
        // the process lifetime and runs repeatedly while polling, so without a
        // pool drained per call those allocations accumulate until exit.
        #[cfg(target_os = "macos")]
        let detect = || objc2::rc::autoreleasepool(|_| dark_light::detect());
        #[cfg(not(target_os = "macos"))]
        let detect = dark_light::detect;
        BoundedThemeDetector::spawn(detect, THEME_DETECTION_BUDGET)
    })
}

/// Detect system theme preference, waiting at most `THEME_DETECTION_BUDGET`.
pub fn detect_system_theme() -> Result<ThemeMode, String> {
    match system_theme_detector().detect() {
        Detection::Dark => Ok(ThemeMode::Dark),
        Detection::Light => Ok(ThemeMode::Light),
        Detection::Failed => Err("OS theme detection failed".to_owned()),
        Detection::Pending => Err("OS theme detection did not answer in time".to_owned()),
    }
}

/// Detect system theme, returning `None` when the OS gave no answer.
/// A `None` means "keep the previous theme" rather than
/// flipping to an arbitrary default. Never blocks the caller for longer than
/// `THEME_DETECTION_BUDGET`; a slower answer is returned on a later poll.
/// For recurring UI frames, use [`poll_system_theme`] to avoid even that wait.
/// `Unspecified` maps to Light (common on Linux where `dark_light` often
/// can't determine the theme).
pub fn try_detect_system_theme() -> Option<ThemeMode> {
    match try_detect_system_theme_detailed() {
        ThemeDetectionOutcome::Detected(mode) => Some(mode),
        ThemeDetectionOutcome::Pending | ThemeDetectionOutcome::Failed => None,
    }
}

/// Poll system theme without waiting for OS detection or requiring Tokio.
/// Returns a completed result, or dispatches a probe to the existing dedicated
/// worker and returns `None`. Pending and failed probes leave the caller's
/// current appearance unchanged. The worker retains late results for the next
/// poll and permits only one in-flight probe, even if the OS call hangs.
pub fn poll_system_theme() -> Option<ThemeMode> {
    match system_theme_detector().poll() {
        Detection::Dark => Some(ThemeMode::Dark),
        Detection::Light => Some(ThemeMode::Light),
        Detection::Pending | Detection::Failed => None,
    }
}

/// Outcome of a system-theme detection attempt for callers that must react
/// differently to "no answer yet" than to "detection failed" — e.g. an
/// explicit preference change, where a still-pending answer (common on a cold
/// Linux portal request) should not be reported as a failure: the next poll
/// will pick up the late result once it arrives. Polling callers that only
/// need a detected mode should use `poll_system_theme` instead, which
/// intentionally treats both as "keep the previous theme".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeDetectionOutcome {
    Detected(ThemeMode),
    /// No answer within `THEME_DETECTION_BUDGET` yet; detection keeps running
    /// in the background and a later poll may still resolve it.
    Pending,
    /// The OS could not report a theme (no portal, unsupported platform).
    Failed,
}

/// Detect system theme, distinguishing `Pending` from `Failed`. See
/// [`ThemeDetectionOutcome`] for when to prefer this over
/// `try_detect_system_theme`.
pub fn try_detect_system_theme_detailed() -> ThemeDetectionOutcome {
    match system_theme_detector().detect() {
        Detection::Dark => ThemeDetectionOutcome::Detected(ThemeMode::Dark),
        Detection::Light => ThemeDetectionOutcome::Detected(ThemeMode::Light),
        Detection::Failed => ThemeDetectionOutcome::Failed,
        Detection::Pending => ThemeDetectionOutcome::Pending,
    }
}

/// Resolve the actual theme to use based on preference
pub fn resolve_theme_mode(preference: ThemeMode) -> ThemeMode {
    match preference {
        ThemeMode::System => detect_system_theme().unwrap_or(ThemeMode::Light),
        other => other,
    }
}

/// Dash brand colors according to official guidelines
pub struct DashColors;

impl DashColors {
    /// Solid primary action fill (#086bb8). Use `info_color` for text on app surfaces.
    pub const DASH_BLUE: Color32 = Color32::from_rgb(8, 107, 184);

    /// Deep Blue (#012060)
    pub const DEEP_BLUE: Color32 = Color32::from_rgb(1, 32, 96);

    /// Midnight Blue (#0b0f3b)
    pub const MIDNIGHT_BLUE: Color32 = Color32::from_rgb(11, 15, 59);

    /// Black (#111921)
    pub const BLACK: Color32 = Color32::from_rgb(17, 25, 33);

    /// Light Gray - Replaced dark gray with lighter shade
    pub const GRAY: Color32 = Color32::from_rgb(160, 170, 180);

    /// White (#ffffff)
    pub const WHITE: Color32 = Color32::from_rgb(255, 255, 255);

    /// Black Pearl (#001624)
    pub const BLACK_PEARL: Color32 = Color32::from_rgb(0, 22, 36);

    // Semantic colors
    pub const SUCCESS: Color32 = Color32::from_rgb(39, 174, 96);
    pub const WARNING: Color32 = Color32::from_rgb(241, 196, 15);
    pub const ERROR: Color32 = Color32::from_rgb(174, 40, 36);
    pub const INFO: Color32 = Color32::from_rgb(52, 152, 219);
    /// Darker red for danger button hover state
    pub const DANGER_HOVER: Color32 = Color32::from_rgb(200, 0, 0);
    /// Red for danger/destructive action buttons (delete, remove)
    pub const DANGER_RED: Color32 = Self::ERROR;
    /// Gray fill for disabled/inactive buttons — dark mode variant (slightly lighter than background)
    pub const BUTTON_DISABLED_DARK: Color32 = Color32::from_rgb(100, 100, 100);
    /// Gray fill for disabled/inactive buttons — light mode variant (fades toward white background)
    pub const BUTTON_DISABLED_LIGHT: Color32 = Color32::from_rgb(220, 220, 220);
    /// Text color on disabled buttons — light mode (dark gray, ≥4.5:1 on BUTTON_DISABLED_LIGHT)
    pub const BUTTON_DISABLED_TEXT_LIGHT: Color32 = Color32::from_rgb(85, 85, 85);
    /// Text color on disabled buttons — dark mode (near-white, ≥4.5:1 on BUTTON_DISABLED_DARK)
    pub const BUTTON_DISABLED_TEXT_DARK: Color32 = Color32::from_rgb(230, 230, 230);
    /// Salmon/orange for input validation warnings
    pub const VALIDATION_WARNING: Color32 = Color32::from_rgb(255, 150, 100);
    /// Bright orange for important warnings (e.g., private key exposure, missing identities)
    pub const WARNING_BRIGHT: Color32 = Color32::from_rgb(255, 152, 0);
    /// Purple for Platform address type indicators
    pub const PLATFORM_PURPLE: Color32 = Color32::from_rgb(130, 80, 220);
    /// Blue for primary action buttons (Generate, Save, Import)
    pub const ACTION_BUTTON_BLUE: Color32 = Self::DASH_BLUE;
    /// Gold/amber for text highlighting (e.g., matched hashes in proof logs)
    pub const HIGHLIGHT_GOLD: Color32 = Color32::from_rgb(0x9b, 0x87, 0x0c);
    /// Light pink for very weak password strength
    pub const STRENGTH_WEAK: Color32 = Color32::from_rgb(255, 182, 193);
    /// Light yellow for fair password strength
    pub const STRENGTH_FAIR: Color32 = Color32::from_rgb(255, 224, 130);
    /// Light green for good password strength
    pub const STRENGTH_GOOD: Color32 = Color32::from_rgb(144, 238, 144);
    /// Medium green for strong password strength
    pub const STRENGTH_STRONG: Color32 = Color32::from_rgb(90, 200, 90);

    // Network accent colors
    /// Muted Dash blue for dark mode (20% darker)
    pub const DASH_BLUE_DARK: Color32 = Color32::from_rgb(0, 113, 182);
    /// Testnet orange for light mode
    pub const TESTNET_ORANGE: Color32 = Color32::from_rgb(255, 165, 0);
    /// Muted testnet orange for dark mode
    pub const TESTNET_ORANGE_DARK: Color32 = Color32::from_rgb(204, 132, 0);
    /// Devnet dark red for light mode (matches Color32::DARK_RED)
    pub const DEVNET_RED: Color32 = Color32::from_rgb(139, 0, 0);
    /// Muted devnet red for dark mode
    pub const DEVNET_RED_DARK: Color32 = Color32::from_rgb(111, 0, 0);
    /// Regtest brown for light mode
    pub const REGTEST_BROWN: Color32 = Color32::from_rgb(139, 69, 19);
    /// Muted regtest brown for dark mode
    pub const REGTEST_BROWN_DARK: Color32 = Color32::from_rgb(111, 55, 15);

    // Icon tint colors for nav panels
    /// Icon tint when selected/active
    pub const ICON_SELECTED: Color32 = Color32::WHITE;
    /// Cornflower blue tint for selected wallet panel icons
    pub const ICON_SELECTED_BLUE: Color32 = Color32::from_rgb(100, 149, 237);
    /// Gray tint for unselected icons in dark mode
    pub const ICON_UNSELECTED_DARK: Color32 = Color32::from_rgb(180, 180, 180);
    /// Gray tint for unselected icons in light mode
    pub const ICON_UNSELECTED_LIGHT: Color32 = Color32::from_rgb(160, 160, 160);
    /// Gray tint for unselected wallet panel icons
    pub const ICON_UNSELECTED: Color32 = Color32::from_rgb(169, 169, 169);

    // Entropy grid colors
    /// Off squares in entropy grid (dark mode)
    pub const ENTROPY_OFF_DARK: Color32 = Color32::from_rgb(80, 80, 80);

    // UI Colors - Light mode
    pub const BACKGROUND: Color32 = Color32::from_rgb(246, 245, 241);
    pub const BACKGROUND_DARK: Color32 = Color32::from_rgb(236, 234, 228);
    pub const SURFACE: Color32 = Color32::WHITE;
    pub const INPUT_BACKGROUND: Color32 = Color32::from_rgb(255, 255, 255);
    pub const BORDER: Color32 = Color32::from_rgb(214, 211, 203);
    pub const BORDER_LIGHT: Color32 = Self::BORDER;
    pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(29, 31, 34);
    pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(91, 96, 104);
    pub const TEXT_ON_PRIMARY: Color32 = Self::WHITE;

    // Dark mode UI colors
    pub const DARK_BACKGROUND: Color32 = Color32::from_rgb(27, 30, 34);
    pub const DARK_BACKGROUND_ELEVATED: Color32 = Color32::from_rgb(21, 23, 26);
    pub const DARK_SURFACE: Color32 = Color32::from_rgb(35, 39, 44);
    pub const DARK_INPUT_BACKGROUND: Color32 = Self::DARK_SURFACE;
    pub const DARK_BORDER: Color32 = Color32::from_rgb(66, 71, 78);
    pub const DARK_BORDER_LIGHT: Color32 = Self::DARK_BORDER;
    pub const DARK_TEXT_PRIMARY: Color32 = Color32::from_rgb(237, 240, 244);
    pub const DARK_TEXT_SECONDARY: Color32 = Color32::from_rgb(179, 186, 195);
    pub const DARK_TEXT_ON_PRIMARY: Color32 = Self::WHITE;

    // Gradient colors for modern effects
    pub const GRADIENT_START: Color32 = Color32::from_rgb(0, 141, 228); // Dash Blue
    pub const GRADIENT_END: Color32 = Color32::from_rgb(1, 32, 96); // Deep Blue
    pub const GRADIENT_ACCENT: Color32 = Color32::from_rgb(52, 152, 219); // Info blue
    pub const GRADIENT_PURPLE: Color32 = Color32::from_rgb(142, 68, 173); // Purple accent
    pub const GRADIENT_PINK: Color32 = Color32::from_rgb(231, 76, 60); // Pink accent
    pub const GRADIENT_TEAL: Color32 = Color32::from_rgb(26, 188, 156); // Teal accent

    // Interactive states - Light mode
    pub const HOVER: Color32 = Color32::from_rgb(241, 239, 234);
    pub const PRESSED: Color32 = Self::SELECTED;
    pub const SELECTED: Color32 = Color32::from_rgb(231, 241, 250);
    pub const DISABLED: Color32 = Color32::from_rgb(189, 195, 199);

    // Interactive states - Dark mode
    pub const DARK_HOVER: Color32 = Color32::from_rgb(48, 54, 61);
    pub const DARK_PRESSED: Color32 = Self::DARK_SELECTED;
    pub const DARK_SELECTED: Color32 = Color32::from_rgb(32, 59, 84);
    pub const DARK_DISABLED: Color32 = Color32::from_rgb(80, 80, 80);

    // Glass morphism colors (non-const functions)
    pub fn surface_elevated(dark_mode: bool) -> Color32 {
        if dark_mode {
            Color32::from_rgba_unmultiplied(40, 40, 40, 240)
        } else {
            Color32::from_rgba_unmultiplied(255, 255, 255, 250)
        }
    }

    pub fn glass_white(dark_mode: bool) -> Color32 {
        if dark_mode {
            Color32::from_rgba_unmultiplied(60, 60, 60, 180)
        } else {
            Color32::from_rgba_unmultiplied(255, 255, 255, 180)
        }
    }

    pub fn glass_blue(dark_mode: bool) -> Color32 {
        if dark_mode {
            Color32::from_rgba_unmultiplied(0, 141, 228, 60)
        } else {
            Color32::from_rgba_unmultiplied(0, 141, 228, 40)
        }
    }

    pub fn glass_border(dark_mode: bool) -> Color32 {
        if dark_mode {
            Color32::from_rgba_unmultiplied(100, 100, 100, 80)
        } else {
            Color32::from_rgba_unmultiplied(255, 255, 255, 60)
        }
    }

    // Animated gradient colors
    pub fn gradient_animated(time: f32) -> Color32 {
        let t = (time.sin() + 1.0) / 2.0;
        let r = (0.0 * (1.0 - t) + 142.0 * t) as u8;
        let g = (141.0 * (1.0 - t) + 68.0 * t) as u8;
        let b = (228.0 * (1.0 - t) + 173.0 * t) as u8;
        Color32::from_rgb(r, g, b)
    }

    pub fn pastel_gradient(index: usize) -> Color32 {
        match index % 6 {
            0 => Color32::from_rgb(255, 182, 193), // Light Pink
            1 => Color32::from_rgb(255, 218, 185), // Peach
            2 => Color32::from_rgb(255, 255, 224), // Light Yellow
            3 => Color32::from_rgb(193, 255, 193), // Light Green
            4 => Color32::from_rgb(224, 255, 255), // Light Cyan
            5 => Color32::from_rgb(230, 230, 250), // Lavender
            _ => Color32::from_rgb(255, 192, 203), // Pink
        }
    }

    // Theme-aware color getters
    pub fn background(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::DARK_BACKGROUND
        } else {
            Self::BACKGROUND
        }
    }

    pub fn surface(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::DARK_SURFACE
        } else {
            Self::SURFACE
        }
    }

    pub fn input_background(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::DARK_INPUT_BACKGROUND
        } else {
            Self::INPUT_BACKGROUND
        }
    }

    pub fn border(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::DARK_BORDER
        } else {
            Self::BORDER
        }
    }

    /// Boundary of an interactive control, distinct from a card divider.
    pub fn border_strong(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::SECONDARY_BUTTON_STROKE_DARK
        } else {
            Self::SECONDARY_BUTTON_STROKE_LIGHT
        }
    }

    pub fn border_light(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::DARK_BORDER_LIGHT
        } else {
            Self::BORDER_LIGHT
        }
    }

    pub fn text_primary(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::DARK_TEXT_PRIMARY
        } else {
            Self::TEXT_PRIMARY
        }
    }

    pub fn text_secondary(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::DARK_TEXT_SECONDARY
        } else {
            Self::TEXT_SECONDARY
        }
    }

    /// Emphasized text (`RichText::strong()`) and the tick, dot or arrow of a
    /// pressed control; drawn on plain surfaces as well as on the active fill.
    pub fn text_strong(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::WHITE
        } else {
            Self::TEXT_PRIMARY
        }
    }

    pub fn hover(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::DARK_HOVER
        } else {
            Self::HOVER
        }
    }

    pub fn pressed(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::DARK_PRESSED
        } else {
            Self::PRESSED
        }
    }

    pub fn selected(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::DARK_SELECTED
        } else {
            Self::SELECTED
        }
    }

    pub fn disabled(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::DARK_DISABLED
        } else {
            Self::DISABLED
        }
    }

    // Semantic colors that adapt to theme
    pub fn error_color(dark_mode: bool) -> Color32 {
        if dark_mode {
            Color32::from_rgb(255, 170, 164)
        } else {
            Self::ERROR
        }
    }

    pub fn success_color(dark_mode: bool) -> Color32 {
        if dark_mode {
            Color32::from_rgb(141, 217, 171)
        } else {
            Color32::from_rgb(35, 115, 76)
        }
    }

    /// Text and ring of an informational pill drawn on a 12% tint of itself
    /// over [`Self::surface`]. Darker than [`Self::DASH_BLUE`] in light mode
    /// and lighter in dark mode so the label reads at 4.5:1 or better.
    pub fn pill_accent(dark_mode: bool) -> Color32 {
        if dark_mode {
            Color32::from_rgb(80, 175, 250)
        } else {
            Color32::from_rgb(0, 100, 162)
        }
    }

    /// Text and ring of a neutral pill on its own 12% tint over
    /// [`Self::surface`]; reads at 4.5:1 or better in both themes.
    pub fn pill_neutral(dark_mode: bool) -> Color32 {
        if dark_mode {
            Color32::from_rgb(170, 170, 170)
        } else {
            Color32::from_rgb(85, 100, 118)
        }
    }

    pub fn warning_color(dark_mode: bool) -> Color32 {
        if dark_mode {
            Color32::from_rgb(240, 210, 122)
        } else {
            Color32::from_rgb(115, 85, 0)
        }
    }

    /// Magenta-red for sync/connection error state (distinct from disconnected red).
    pub fn sync_error_color(dark_mode: bool) -> Color32 {
        if dark_mode {
            Color32::from_rgb(230, 80, 180)
        } else {
            Color32::from_rgb(200, 50, 150)
        }
    }

    pub fn info_color(dark_mode: bool) -> Color32 {
        if dark_mode {
            Color32::from_rgb(118, 184, 238)
        } else {
            Self::DASH_BLUE
        }
    }

    /// Returns the foreground (text/border) color for a message severity level.
    pub fn message_color(message_type: crate::ui::MessageType, dark_mode: bool) -> Color32 {
        match message_type {
            crate::ui::MessageType::Error => Self::error_color(dark_mode),
            crate::ui::MessageType::Warning => Self::warning_color(dark_mode),
            crate::ui::MessageType::Success => Self::success_color(dark_mode),
            crate::ui::MessageType::Info => Self::info_color(dark_mode),
        }
    }

    /// Returns the tinted background color for a message severity level.
    pub fn message_background_color(
        message_type: crate::ui::MessageType,
        dark_mode: bool,
    ) -> Color32 {
        use crate::ui::MessageType;
        match (message_type, dark_mode) {
            (MessageType::Error, false) => Color32::from_rgb(251, 234, 232),
            (MessageType::Error, true) => Color32::from_rgb(69, 37, 34),
            (MessageType::Warning, false) => Color32::from_rgb(255, 244, 214),
            (MessageType::Warning, true) => Color32::from_rgb(58, 47, 18),
            (MessageType::Success, false) => Color32::from_rgb(232, 243, 237),
            (MessageType::Success, true) => Color32::from_rgb(32, 60, 44),
            (MessageType::Info, _) => Self::selected(dark_mode),
        }
    }

    pub fn muted_color(dark_mode: bool) -> Color32 {
        Self::text_secondary(dark_mode)
    }

    /// WCAG 2 contrast ratio of two opaque colors, from 1.0 to 21.0.
    pub fn contrast_ratio(a: Color32, b: Color32) -> f32 {
        fn luminance(color: Color32) -> f32 {
            let linear = |channel: u8| {
                let value = f32::from(channel) / 255.0;
                if value <= 0.04045 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(color.r()) + 0.7152 * linear(color.g()) + 0.0722 * linear(color.b())
        }
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    // Modal/popup overlay colors

    /// Semi-transparent black overlay behind modals/popups
    pub fn modal_overlay() -> Color32 {
        Color32::from_rgba_unmultiplied(0, 0, 0, 120)
    }

    /// Shadow color for popup/dialog frames
    pub fn popup_shadow() -> Color32 {
        Color32::from_rgba_unmultiplied(0, 0, 0, 100)
    }

    /// Subtle border glow for popup/dialog windows
    pub fn popup_border_glow() -> Color32 {
        Color32::from_rgba_unmultiplied(255, 255, 255, 30)
    }

    // Secondary button colors (theme-aware)
    /// Neutral buttons use a surface fill and a stronger control boundary.
    pub const SECONDARY_BUTTON_FILL_LIGHT: Color32 = Color32::from_rgb(255, 255, 255);
    pub const SECONDARY_BUTTON_FILL_DARK: Color32 = Self::DARK_SURFACE;
    pub const SECONDARY_BUTTON_TEXT_LIGHT: Color32 = Self::TEXT_PRIMARY;
    pub const SECONDARY_BUTTON_TEXT_DARK: Color32 = Self::DARK_TEXT_PRIMARY;
    pub const SECONDARY_BUTTON_STROKE_LIGHT: Color32 = Color32::from_rgb(138, 134, 125);
    pub const SECONDARY_BUTTON_STROKE_DARK: Color32 = Color32::from_rgb(115, 123, 134);

    /// Popup fill color adapting to dark/light mode
    pub fn popup_fill(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::DARK_INPUT_BACKGROUND
        } else {
            Self::WHITE
        }
    }

    /// Subtle stripe color for alternating table rows in dark mode
    pub fn stripe_dark() -> Color32 {
        Color32::from_rgba_unmultiplied(255, 255, 255, 10)
    }

    /// Subtle stripe color for alternating table rows in light mode
    pub fn stripe_light() -> Color32 {
        Color32::from_rgba_unmultiplied(0, 100, 200, 10)
    }

    /// Stripe color adapting to dark/light mode
    pub fn stripe(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::stripe_dark()
        } else {
            Self::stripe_light()
        }
    }

    /// Fill color for unselected toggle/segmented buttons
    pub fn unselected_fill(dark_mode: bool) -> Color32 {
        if dark_mode {
            Self::DARK_BORDER // rgb(60, 60, 60)
        } else {
            Color32::from_rgb(220, 220, 220)
        }
    }

    // Network accent color helpers

    /// Returns the accent color for a given network, adapting to dark/light mode
    pub fn network_accent(
        network: dash_sdk::dashcore_rpc::dashcore::Network,
        dark_mode: bool,
    ) -> Color32 {
        match network {
            dash_sdk::dashcore_rpc::dashcore::Network::Mainnet => {
                if dark_mode {
                    Self::DASH_BLUE_DARK
                } else {
                    Self::DASH_BLUE
                }
            }
            dash_sdk::dashcore_rpc::dashcore::Network::Testnet => {
                if dark_mode {
                    Self::TESTNET_ORANGE_DARK
                } else {
                    Self::TESTNET_ORANGE
                }
            }
            dash_sdk::dashcore_rpc::dashcore::Network::Devnet => {
                if dark_mode {
                    Self::DEVNET_RED_DARK
                } else {
                    Self::DEVNET_RED
                }
            }
            dash_sdk::dashcore_rpc::dashcore::Network::Regtest => {
                if dark_mode {
                    Self::REGTEST_BROWN_DARK
                } else {
                    Self::REGTEST_BROWN
                }
            }
        }
    }

    /// Returns the network label color (used in left panel, always light-mode tones)
    pub fn network_label_color(network: dash_sdk::dashcore_rpc::dashcore::Network) -> Color32 {
        match network {
            dash_sdk::dashcore_rpc::dashcore::Network::Testnet => Self::TESTNET_ORANGE,
            dash_sdk::dashcore_rpc::dashcore::Network::Devnet => Self::DEVNET_RED,
            dash_sdk::dashcore_rpc::dashcore::Network::Regtest => Self::REGTEST_BROWN,
            _ => Self::DASH_BLUE,
        }
    }

    /// Icon tint color based on selection state and dark mode
    pub fn icon_tint(selected: bool, dark_mode: bool) -> Color32 {
        if selected {
            Self::info_color(dark_mode)
        } else if dark_mode {
            Self::ICON_UNSELECTED_DARK
        } else {
            Self::ICON_UNSELECTED_LIGHT
        }
    }
}

/// User-facing network label, stable across all screens.
pub fn network_label(network: dash_sdk::dashcore_rpc::dashcore::Network) -> &'static str {
    use dash_sdk::dashcore_rpc::dashcore::Network;
    match network {
        Network::Mainnet => "Mainnet",
        Network::Testnet => "Testnet",
        Network::Devnet => "Devnet",
        Network::Regtest => "Regtest",
    }
}

/// Typography scale and font configuration
pub struct Typography;

impl Typography {
    pub const SCALE_XS: f32 = 12.0;
    pub const SCALE_SM: f32 = 13.0;
    pub const SCALE_BASE: f32 = 14.0;
    pub const SCALE_LG: f32 = 16.0;
    pub const SCALE_XL: f32 = 19.0;
    pub const SCALE_XXL: f32 = 21.0;
    pub const SCALE_XXXL: f32 = 27.0;
    pub const SCALE_DISPLAY: f32 = 32.0;

    /// Page title, distinct from the 21-point section headings.
    pub fn page_title() -> FontId {
        FontId::new(Self::SCALE_XXXL, Self::strong_family())
    }

    /// The bundled semibold family used for headings and controls.
    pub fn strong_family() -> FontFamily {
        FontFamily::Name(crate::bundled::STRONG_FONT_FAMILY.into())
    }

    pub fn heading_xlarge() -> FontId {
        FontId::new(Self::SCALE_DISPLAY, Self::strong_family())
    }

    pub fn heading_large() -> FontId {
        FontId::new(Self::SCALE_XXXL, Self::strong_family())
    }

    pub fn heading_medium() -> FontId {
        FontId::new(Self::SCALE_XXL, Self::strong_family())
    }

    pub fn heading_small() -> FontId {
        FontId::new(Self::SCALE_XL, Self::strong_family())
    }

    /// Subordinate section title, below the main 21-point heading.
    pub fn subheading() -> FontId {
        FontId::new(Self::SCALE_LG, Self::strong_family())
    }

    pub fn body_large() -> FontId {
        FontId::new(Self::SCALE_LG, FontFamily::Proportional)
    }

    pub fn body() -> FontId {
        FontId::new(Self::SCALE_BASE, FontFamily::Proportional)
    }

    pub fn body_small() -> FontId {
        FontId::new(Self::SCALE_SM, FontFamily::Proportional)
    }

    pub fn caption() -> FontId {
        FontId::new(Self::SCALE_XS, FontFamily::Proportional)
    }

    /// Instructional hints share the readable caption size used by egui Small.
    pub fn hint() -> FontId {
        Self::caption()
    }

    pub fn monospace() -> FontId {
        FontId::new(Self::SCALE_BASE, FontFamily::Monospace)
    }

    pub fn button() -> FontId {
        FontId::new(Self::SCALE_BASE, FontFamily::Proportional)
    }

    /// Measure the width of a representative sample using egui's active font metrics.
    pub fn measure_text_width(ui: &Ui, sample: impl Into<String>, font_id: FontId) -> f32 {
        ui.painter()
            .layout_no_wrap(sample.into(), font_id, Color32::TRANSPARENT)
            .size()
            .x
    }
}

/// Spacing constants for consistent layout
pub struct Spacing;

impl Spacing {
    pub const XXS: f32 = 2.0;
    pub const XS: f32 = 4.0;
    pub const SM: f32 = 8.0;
    pub const MD: f32 = 16.0;
    pub const LG: f32 = 24.0;
    pub const XL: f32 = 32.0;
    pub const XXL: f32 = 48.0;
    pub const XXXL: f32 = 64.0;

    // For egui Margin which expects i8
    pub const MD_I8: i8 = 16;
    pub const SM_I8: i8 = 8;

    pub const BUTTON_PADDING: Vec2 = Vec2::new(13.0, 9.0);
    pub const BUTTON_PADDING_SMALL: Vec2 = Vec2::new(10.0, 5.0);
    pub const BUTTON_PADDING_LARGE: Vec2 = Vec2::new(32.0, 16.0);

    pub const CARD_PADDING: f32 = 23.0;
    pub const CARD_PADDING_COMPACT: f32 = 19.0;
    pub const INPUT_MARGIN: egui::Margin = egui::Margin::symmetric(11, 10);
    pub const CONTROL_HEIGHT: f32 = 40.0;
    pub const INPUT_HEIGHT: f32 = 43.0;
    pub const TABLE_ROW_HEIGHT: f32 = 44.0;
    pub const SECTION_SPACING: f32 = 18.0;
    pub const FORM_SPACING: Vec2 = Vec2::new(17.0, 12.0);
}

/// Border radius and shape constants
pub struct Shape;

impl Shape {
    pub const RADIUS_NONE: u8 = 0;
    pub const RADIUS_SM: u8 = 6;
    pub const RADIUS_MD: u8 = 7;
    pub const RADIUS_LG: u8 = 10;
    pub const RADIUS_XL: u8 = 13;
    pub const RADIUS_FULL: u8 = 255;

    pub const BORDER_WIDTH: f32 = 1.0;
    pub const BORDER_WIDTH_THICK: f32 = 2.0;
}

/// Modern shadow definitions for depth and visual appeal
pub struct Shadow;

impl Shadow {
    pub fn small() -> egui::Shadow {
        egui::Shadow {
            offset: [0, 2],
            blur: 4,
            spread: 0,
            color: Color32::from_rgba_unmultiplied(0, 0, 0, 8),
        }
    }

    pub fn medium() -> egui::Shadow {
        egui::Shadow {
            offset: [0, 4],
            blur: 12,
            spread: 0,
            color: Color32::from_rgba_unmultiplied(0, 0, 0, 12),
        }
    }

    pub fn large() -> egui::Shadow {
        egui::Shadow {
            offset: [0, 8],
            blur: 24,
            spread: 0,
            color: Color32::from_rgba_unmultiplied(0, 0, 0, 15),
        }
    }

    /// Modern elevated shadow for cards and panels
    pub fn elevated() -> egui::Shadow {
        egui::Shadow {
            offset: [0, 12],
            blur: 32,
            spread: 0,
            color: Color32::from_rgba_unmultiplied(0, 0, 0, 18),
        }
    }

    /// Subtle inner shadow for glass morphism
    pub fn inner() -> egui::Shadow {
        egui::Shadow {
            offset: [0, 1],
            blur: 2,
            spread: 0,
            color: Color32::from_rgba_unmultiplied(255, 255, 255, 25),
        }
    }

    /// Glow effect for primary elements
    pub fn glow() -> egui::Shadow {
        egui::Shadow {
            offset: [0, 0],
            blur: 20,
            spread: 0,
            color: Color32::from_rgba_unmultiplied(0, 141, 228, 30),
        }
    }
}

/// A shared action button (from [`ComponentStyles::primary_button`] and its
/// siblings) that rings keyboard focus however it is added, since its own fill
/// and stroke hide egui's focus visuals, and shows the pointing hand on hover.
#[must_use = "add it with `ui.add`"]
pub struct ActionButton(Button<'static>);

impl ActionButton {
    /// Wrap a button whose own fill or stroke hides egui's focus visuals.
    pub fn new(button: Button<'static>) -> Self {
        Self(button)
    }

    /// Set the outline, as [`Button::stroke`].
    pub fn stroke(self, stroke: impl Into<Stroke>) -> Self {
        Self(self.0.stroke(stroke))
    }

    /// Set the minimum size, as [`Button::min_size`].
    pub fn min_size(self, min_size: Vec2) -> Self {
        Self(self.0.min_size(min_size))
    }
}

impl egui::Widget for ActionButton {
    fn ui(self, ui: &mut egui::Ui) -> egui::Response {
        let response = ui.add(self.0);
        ComponentStyles::paint_focus_ring(ui, &response);
        if response.enabled() {
            response.on_hover_cursor(CursorIcon::PointingHand)
        } else {
            response
        }
    }
}

/// Component style definitions
pub struct ComponentStyles;

impl ComponentStyles {
    /// Standard minimum size for dialog buttons (width × height)
    pub const DIALOG_BUTTON_MIN_SIZE: Vec2 = Vec2::new(96.0, Spacing::CONTROL_HEIGHT);

    pub fn primary_button_fill() -> Color32 {
        DashColors::DASH_BLUE
    }

    pub fn primary_button_text() -> Color32 {
        DashColors::WHITE
    }

    pub fn primary_button_stroke() -> Stroke {
        Stroke::new(1.0, DashColors::DASH_BLUE)
    }

    pub fn secondary_button_fill(dark_mode: bool) -> Color32 {
        if dark_mode {
            DashColors::SECONDARY_BUTTON_FILL_DARK
        } else {
            DashColors::SECONDARY_BUTTON_FILL_LIGHT
        }
    }

    pub fn secondary_button_text(dark_mode: bool) -> Color32 {
        if dark_mode {
            DashColors::SECONDARY_BUTTON_TEXT_DARK
        } else {
            DashColors::SECONDARY_BUTTON_TEXT_LIGHT
        }
    }

    pub fn secondary_button_stroke(dark_mode: bool) -> Stroke {
        if dark_mode {
            Stroke::new(1.0, DashColors::SECONDARY_BUTTON_STROKE_DARK)
        } else {
            Stroke::new(1.0, DashColors::SECONDARY_BUTTON_STROKE_LIGHT)
        }
    }

    pub fn danger_button_fill() -> Color32 {
        DashColors::ERROR
    }

    pub fn danger_button_text() -> Color32 {
        DashColors::WHITE
    }

    pub fn button_disabled_fill(dark_mode: bool) -> Color32 {
        if dark_mode {
            DashColors::BUTTON_DISABLED_DARK
        } else {
            DashColors::BUTTON_DISABLED_LIGHT
        }
    }

    pub fn button_disabled_text(dark_mode: bool) -> Color32 {
        if dark_mode {
            DashColors::BUTTON_DISABLED_TEXT_DARK
        } else {
            DashColors::BUTTON_DISABLED_TEXT_LIGHT
        }
    }

    pub fn input_stroke() -> Stroke {
        Stroke::new(1.0, DashColors::border_strong(false))
    }

    /// Stroke for a chart's data line.
    pub fn chart_line(visuals: &egui::Visuals) -> Stroke {
        Stroke::new(2.0, visuals.selection.stroke.color)
    }

    pub fn input_stroke_focused() -> Stroke {
        Stroke::new(2.0, DashColors::DASH_BLUE)
    }

    /// Ring around a custom-painted clickable (card, chip) that has keyboard focus.
    pub fn focus_stroke(dark_mode: bool) -> Stroke {
        let color = if dark_mode {
            DashColors::WHITE
        } else {
            DashColors::DEEP_BLUE
        };
        Stroke::new(Shape::BORDER_WIDTH_THICK, color)
    }

    pub fn input_stroke_error() -> Stroke {
        Stroke::new(2.0, DashColors::ERROR)
    }

    /// Returns a fully styled primary (action) button with Dash Blue fill and white text.
    ///
    /// Accepts any label type (`&str`, `String`, `RichText`, `WidgetText`).
    /// When a `RichText` is passed, its existing formatting (e.g. font size) is
    /// preserved and only `strong` + text color are applied on top.
    pub fn primary_button(label: impl Into<WidgetText>) -> ActionButton {
        let text = Self::primary_text(label);
        ActionButton(
            Button::new(text)
                .fill(Self::primary_button_fill())
                .stroke(Self::primary_button_stroke())
                .corner_radius(egui::CornerRadius::same(Shape::RADIUS_MD))
                .min_size(Self::DIALOG_BUTTON_MIN_SIZE),
        )
    }

    /// Returns a fully styled secondary (cancel/close) button with theme-aware colors.
    ///
    /// Accepts any label type (`&str`, `String`, `RichText`, `WidgetText`).
    pub fn secondary_button(label: impl Into<WidgetText>, dark_mode: bool) -> ActionButton {
        let text = Self::secondary_text(label, dark_mode);
        ActionButton(
            Button::new(text)
                .fill(Self::secondary_button_fill(dark_mode))
                .stroke(Self::secondary_button_stroke(dark_mode))
                .corner_radius(egui::CornerRadius::same(Shape::RADIUS_MD))
                .min_size(Self::DIALOG_BUTTON_MIN_SIZE),
        )
    }

    /// Returns a fully styled danger (destructive action) button with red fill and white text.
    ///
    /// Accepts any label type (`&str`, `String`, `RichText`, `WidgetText`).
    pub fn danger_button(label: impl Into<WidgetText>) -> ActionButton {
        let text = Self::danger_text(label);
        ActionButton(
            Button::new(text)
                .fill(Self::danger_button_fill())
                .stroke(egui::Stroke::NONE)
                .corner_radius(egui::CornerRadius::same(Shape::RADIUS_MD))
                .min_size(Self::DIALOG_BUTTON_MIN_SIZE),
        )
    }

    /// Add `button` with its label centered, at least `min_size` large.
    ///
    /// `add_sized` gives the button a `centered_and_justified` inner layout, so its
    /// `AtomLayout` inherits `horizontal_align = Center`. Without it the default
    /// top-down-left layout left-aligns a label narrower than `min_size`.
    ///
    /// `add_sized` also caps the width the label may use, so the target width is the
    /// label's natural width (floored at `min_size.x`, capped at the available width).
    /// Passing only `min_size` would wrap long labels in vertical layouts.
    fn add_centered_button(
        ui: &mut egui::Ui,
        text: &WidgetText,
        button: Button<'_>,
        min_size: Vec2,
    ) -> egui::Response {
        let galley = text.clone().into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Style(egui::TextStyle::Button),
        );
        // egui's button frame (inner margin + stroke + outer margin) nets out to
        // `button_padding` per side.
        let natural = galley.size() + 2.0 * ui.spacing().button_padding;
        let width = natural.x.ceil().min(ui.available_width()).max(min_size.x);
        let height = natural.y.ceil().max(min_size.y);
        let response = ui.add_sized(Vec2::new(width, height), button);
        Self::paint_focus_ring(ui, &response);
        response
    }

    /// A spinner in the accent colour; egui's default follows the text colour.
    pub fn spinner(ui: &egui::Ui) -> egui::Spinner {
        egui::Spinner::new().color(DashColors::info_color(ui.visuals().dark_mode))
    }

    /// Outlines `response` while it has keyboard focus: the shared actions set
    /// their own fill and stroke, which hide egui's focus visuals.
    pub fn paint_focus_ring(ui: &egui::Ui, response: &egui::Response) {
        if response.has_focus() {
            ui.painter().rect_stroke(
                response.rect,
                egui::CornerRadius::same(Shape::RADIUS_MD),
                Self::focus_stroke(ui.visuals().dark_mode),
                egui::StrokeKind::Outside,
            );
        }
    }

    fn primary_text(label: impl Into<WidgetText>) -> WidgetText {
        Self::styled_label(label, Self::primary_button_text(), true)
    }

    fn secondary_text(label: impl Into<WidgetText>, dark_mode: bool) -> WidgetText {
        Self::styled_label(label, Self::secondary_button_text(dark_mode), true)
    }

    fn danger_text(label: impl Into<WidgetText>) -> WidgetText {
        Self::styled_label(label, Self::danger_button_text(), true)
    }

    fn toolbar_text(label: impl Into<WidgetText>, fill: Color32) -> WidgetText {
        Self::styled_label(label, Self::toolbar_text_color(fill), false)
    }

    fn toolbar_text_color(fill: Color32) -> Color32 {
        if DashColors::contrast_ratio(DashColors::TEXT_PRIMARY, fill)
            > DashColors::contrast_ratio(DashColors::WHITE, fill)
        {
            DashColors::TEXT_PRIMARY
        } else {
            DashColors::WHITE
        }
    }

    /// Applies `color` (and optionally `strong`) to `label`, preserving any existing
    /// `RichText` formatting (e.g. font size).
    fn styled_label(label: impl Into<WidgetText>, color: Color32, strong: bool) -> WidgetText {
        let rt = match label.into() {
            WidgetText::RichText(rt) => rt.as_ref().clone(),
            WidgetText::LayoutJob(mut job) => {
                for section in &mut std::sync::Arc::make_mut(&mut job).sections {
                    section.format.color = color;
                }
                return WidgetText::LayoutJob(job);
            }
            other => RichText::new(other.text().to_string()),
        };
        // Render in the button style the label is measured with, unless the
        // caller chose a style.
        let rt = rt.fallback_text_style(egui::TextStyle::Button);
        let rt = if strong { rt.strong() } else { rt };
        rt.color(color).into()
    }

    /// Add a primary button to the UI with pointer cursor on hover.
    ///
    /// The label is centered; see [`Self::add_centered_button`].
    pub fn add_primary_button(ui: &mut egui::Ui, label: impl Into<WidgetText>) -> egui::Response {
        let text = Self::primary_text(label);
        let button = Self::primary_button(text.clone()).0;
        Self::add_centered_button(ui, &text, button, Self::DIALOG_BUTTON_MIN_SIZE)
            .on_hover_cursor(CursorIcon::PointingHand)
    }

    /// Add a primary button (conditionally enabled) with pointer cursor on hover.
    ///
    /// When disabled, uses `Sense::hover()` instead of `add_enabled(false, …)` so
    /// egui's disabled-state machinery (painter opacity multiplier, visuals
    /// desaturation) is never triggered. Our explicit fill and text colors render
    /// at full opacity with no interference.  The returned Response has
    /// `.clicked() == false` always when disabled — callers that gate on `.clicked()`
    /// need no changes.
    pub fn add_primary_button_enabled(
        ui: &mut egui::Ui,
        enabled: bool,
        label: impl Into<WidgetText>,
    ) -> egui::Response {
        if enabled {
            return Self::add_primary_button(ui, label);
        }
        let dark_mode = ui.style().visuals.dark_mode;
        let text = Self::styled_label(label, Self::button_disabled_text(dark_mode), true);
        let button = Button::new(text.clone())
            .fill(Self::button_disabled_fill(dark_mode))
            .stroke(egui::Stroke::NONE)
            .corner_radius(egui::CornerRadius::same(Shape::RADIUS_MD))
            .sense(egui::Sense::hover());
        Self::add_centered_button(ui, &text, button, Self::DIALOG_BUTTON_MIN_SIZE)
            .on_hover_cursor(CursorIcon::NotAllowed)
    }

    /// Add a secondary button to the UI with pointer cursor on hover.
    ///
    /// The label is centered; see [`Self::add_centered_button`].
    pub fn add_secondary_button(
        ui: &mut egui::Ui,
        label: impl Into<WidgetText>,
        dark_mode: bool,
    ) -> egui::Response {
        let text = Self::secondary_text(label, dark_mode);
        let button = Self::secondary_button(text.clone(), dark_mode).0;
        Self::add_centered_button(ui, &text, button, Self::DIALOG_BUTTON_MIN_SIZE)
            .on_hover_cursor(CursorIcon::PointingHand)
    }

    /// Add a danger button to the UI with pointer cursor on hover.
    ///
    /// The label is centered; see [`Self::add_centered_button`].
    pub fn add_danger_button(ui: &mut egui::Ui, label: impl Into<WidgetText>) -> egui::Response {
        let text = Self::danger_text(label);
        let button = Self::danger_button(text.clone()).0;
        Self::add_centered_button(ui, &text, button, Self::DIALOG_BUTTON_MIN_SIZE)
            .on_hover_cursor(CursorIcon::PointingHand)
    }

    /// Add any custom-styled button to the UI with pointer cursor on hover.
    ///
    /// Use this for buttons that don't fit the primary/secondary/danger/toolbar helpers.
    pub fn add_button(ui: &mut egui::Ui, button: Button<'_>) -> egui::Response {
        let response = ui.add(button);
        Self::paint_focus_ring(ui, &response);
        response.on_hover_cursor(CursorIcon::PointingHand)
    }

    /// Height for toolbar buttons in the top panel.
    const TOOLBAR_BUTTON_HEIGHT: f32 = Spacing::CONTROL_HEIGHT;

    /// Default minimum size for toolbar buttons.
    const TOOLBAR_BUTTON_MIN_SIZE: Vec2 = Vec2::new(100.0, Self::TOOLBAR_BUTTON_HEIGHT);

    /// Returns a toolbar button with contrasting text on the given opaque accent fill.
    ///
    /// Used for top-panel action buttons (Register Name, Refresh, Documents, etc.)
    /// whose fill color depends on the active network.
    pub fn toolbar_button(label: impl Into<WidgetText>, fill: egui::Color32) -> ActionButton {
        let text = Self::toolbar_text(label, fill);
        ActionButton(
            Button::new(text)
                .fill(fill)
                .frame(true)
                .corner_radius(egui::CornerRadius::same(Shape::RADIUS_MD))
                .stroke(egui::Stroke::NONE)
                .min_size(Self::TOOLBAR_BUTTON_MIN_SIZE),
        )
    }

    /// Add a toolbar menu button with a clearly visible dropdown indicator.
    pub fn add_toolbar_menu_button(
        ui: &mut egui::Ui,
        label: &str,
        fill: egui::Color32,
    ) -> egui::Response {
        let font = egui::TextStyle::Button.resolve(ui.style());
        let mut job = egui::text::LayoutJob::default();
        job.append(
            label,
            0.0,
            egui::TextFormat::simple(font.clone(), Self::toolbar_text_color(fill)),
        );
        job.append(
            " ▾",
            0.0,
            egui::TextFormat {
                font_id: egui::FontId::new(font.size * 1.5, font.family),
                color: Self::toolbar_text_color(fill),
                line_height: Some(font.size),
                valign: egui::Align::Center,
                ..Default::default()
            },
        );
        Self::add_toolbar_button(ui, job, fill)
    }

    /// Add a toolbar button to the UI with pointer cursor on hover.
    ///
    /// The label is centered; see [`Self::add_centered_button`].
    pub fn add_toolbar_button(
        ui: &mut egui::Ui,
        label: impl Into<WidgetText>,
        fill: egui::Color32,
    ) -> egui::Response {
        let text = Self::toolbar_text(label, fill);
        let button = Self::toolbar_button(text.clone(), fill).0;
        Self::add_centered_button(ui, &text, button, Self::TOOLBAR_BUTTON_MIN_SIZE)
            .on_hover_cursor(CursorIcon::PointingHand)
    }
}

/// Extension methods for [`egui::Response`] that enforce the project-wide tooltip cursor
/// policy. Never use bare `.on_hover_text()` or `.on_disabled_hover_text()` -- use these
/// methods instead.
///
/// Methods are **state-aware**: `clickable_tooltip` only applies when the widget is
/// enabled, `disabled_tooltip` only when disabled. This lets you chain both on the same
/// response and have exactly the right one take effect:
///
/// ```ignore
/// ui.add_enabled(ready, button)
///     .clickable_tooltip("Transfer credits")
///     .disabled_tooltip("Fill all fields first")
///     .clicked()
/// ```
///
/// All methods return `Self` for chaining -- this is a design contract. New methods
/// added to this trait must also be state-aware and return `Self`.
pub trait ResponseExt {
    /// Informational tooltip with `Help` (?) cursor.
    ///
    /// Applies regardless of enabled/disabled state -- informational text is always
    /// relevant. Use for non-interactive elements that show explanatory text on hover
    /// (status labels, setting descriptions).
    ///
    /// ```ignore
    /// ui.label("Sync status: connected")
    ///     .info_tooltip("Last synced 3 seconds ago");
    /// ```
    fn info_tooltip(self, text: impl Into<egui::WidgetText>) -> Self;

    /// Clickable tooltip with `PointingHand` cursor.
    ///
    /// Only applies when the widget is **enabled** -- skips silently when disabled so
    /// it can be chained with [`disabled_tooltip`](ResponseExt::disabled_tooltip). Use
    /// for interactive elements (buttons, clickable labels, links).
    ///
    /// ```ignore
    /// ui.add_enabled(ready, button)
    ///     .clickable_tooltip("Submit the form");
    /// ```
    fn clickable_tooltip(self, text: impl Into<egui::WidgetText>) -> Self;

    /// Disabled tooltip with `NotAllowed` cursor.
    ///
    /// Only applies when the widget is **disabled** (or enabled but not clickable, as
    /// with `ComponentStyles::add_primary_button_enabled(ui, false, …)`) -- skips
    /// silently when clickable so
    /// it can be chained with [`clickable_tooltip`](ResponseExt::clickable_tooltip). Use
    /// to explain why an action is unavailable.
    ///
    /// ```ignore
    /// ui.add_enabled(ready, button)
    ///     .disabled_tooltip("Fill all required fields first");
    /// ```
    fn disabled_tooltip(self, text: impl Into<egui::WidgetText>) -> Self;
}

impl ResponseExt for egui::Response {
    fn info_tooltip(self, text: impl Into<egui::WidgetText>) -> Self {
        let text = text.into();
        self.on_hover_text(text.clone())
            .on_disabled_hover_text(text)
            .on_hover_cursor(CursorIcon::Help)
    }

    fn clickable_tooltip(self, text: impl Into<egui::WidgetText>) -> Self {
        if self.enabled() {
            self.on_hover_text(text)
                .on_hover_cursor(CursorIcon::PointingHand)
        } else {
            self
        }
    }

    fn disabled_tooltip(self, text: impl Into<egui::WidgetText>) -> Self {
        if !self.enabled() {
            self.on_disabled_hover_text(text)
                .on_hover_cursor(CursorIcon::NotAllowed)
        } else if !self.sense.senses_click() {
            // Styled-disabled widgets (e.g. `ComponentStyles::add_primary_button_enabled`)
            // stay enabled but only sense hover, so `on_disabled_hover_text` never fires.
            self.on_hover_text(text)
                .on_hover_cursor(CursorIcon::NotAllowed)
        } else {
            self
        }
    }
}

/// Apply the modern Dash theme to the egui context
pub fn apply_theme(ctx: &egui::Context, theme_mode: ThemeMode) {
    let dark_mode = resolve_theme_mode(theme_mode) == ThemeMode::Dark;
    crate::bundled::install_ui_fonts(ctx);
    let mut style = (*ctx.global_style()).clone();
    style.visuals = if dark_mode {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    style.text_styles.extend([
        (egui::TextStyle::Body, Typography::body()),
        (egui::TextStyle::Small, Typography::caption()),
        (
            egui::TextStyle::Button,
            FontId::new(Typography::SCALE_BASE, Typography::strong_family()),
        ),
        (
            egui::TextStyle::Heading,
            FontId::new(Typography::SCALE_XXL, Typography::strong_family()),
        ),
        (egui::TextStyle::Monospace, Typography::monospace()),
    ]);

    let visuals = &mut style.visuals;
    visuals.panel_fill = DashColors::background(dark_mode);
    visuals.window_fill = DashColors::surface(dark_mode);
    visuals.extreme_bg_color = DashColors::input_background(dark_mode);
    visuals.faint_bg_color = DashColors::background(dark_mode);
    visuals.code_bg_color = DashColors::background(dark_mode);
    visuals.window_stroke = Stroke::new(1.0, DashColors::border(dark_mode));
    visuals.window_corner_radius = egui::CornerRadius::same(Shape::RADIUS_XL);
    visuals.window_shadow = Shadow::elevated();
    visuals.popup_shadow = Shadow::medium();
    visuals.override_text_color = Some(DashColors::text_primary(dark_mode));
    visuals.weak_text_color = Some(DashColors::text_secondary(dark_mode));
    visuals.hyperlink_color = DashColors::info_color(dark_mode);
    visuals.warn_fg_color = DashColors::warning_color(dark_mode);
    visuals.error_fg_color = DashColors::error_color(dark_mode);
    visuals.text_cursor.stroke = Stroke::new(1.0, DashColors::text_primary(dark_mode));
    visuals.selection.bg_fill = DashColors::selected(dark_mode);
    visuals.selection.stroke = Stroke::new(2.0, DashColors::info_color(dark_mode));

    for widget in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widget.bg_fill = DashColors::surface(dark_mode);
        widget.weak_bg_fill = DashColors::surface(dark_mode);
        widget.bg_stroke = Stroke::new(1.0, DashColors::border_strong(dark_mode));
        widget.fg_stroke.color = DashColors::text_primary(dark_mode);
        widget.corner_radius = egui::CornerRadius::same(Shape::RADIUS_SM);
        widget.expansion = 0.0;
    }
    visuals.widgets.noninteractive.bg_stroke.color = DashColors::border(dark_mode);
    visuals.widgets.hovered.bg_fill = DashColors::hover(dark_mode);
    visuals.widgets.hovered.weak_bg_fill = DashColors::hover(dark_mode);
    visuals.widgets.hovered.bg_stroke.color = DashColors::info_color(dark_mode);
    visuals.widgets.active.bg_fill = DashColors::selected(dark_mode);
    visuals.widgets.active.weak_bg_fill = DashColors::selected(dark_mode);
    // egui styles a focused widget as active; text edits take `selection.stroke`.
    visuals.widgets.active.bg_stroke = ComponentStyles::focus_stroke(dark_mode);
    visuals.widgets.active.fg_stroke.color = DashColors::text_strong(dark_mode);
    visuals.widgets.open.bg_stroke = visuals.selection.stroke;

    style.spacing.item_spacing = Vec2::splat(Spacing::SM);
    style.spacing.button_padding = Spacing::BUTTON_PADDING;
    style.spacing.interact_size = Vec2::splat(Spacing::CONTROL_HEIGHT);
    style.spacing.menu_margin = egui::Margin::same(Spacing::SM_I8);
    style.spacing.window_margin = egui::Margin::same(Spacing::LG as i8);
    style.spacing.indent = Spacing::MD;
    style.spacing.icon_width = 18.0;
    style.spacing.icon_width_inner = 12.0;
    style.spacing.icon_spacing = Spacing::SM;
    ctx.set_global_style(style);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    /// The `hint()` token must be larger than egui's built-in `.small()` (the
    /// style that made the instructional subtext too small to read) and pinned
    /// to the centralized scale — never a hard-coded ad-hoc size.
    #[test]
    fn hint_token_is_larger_than_egui_small_and_on_scale() {
        let egui_small = egui::TextStyle::Small.resolve(&egui::Style::default()).size;
        let hint = Typography::hint().size;
        assert!(
            hint > egui_small,
            "hint() ({hint}) must be larger than egui's default .small() ({egui_small})"
        );
        assert_eq!(
            hint,
            Typography::SCALE_XS,
            "hint() must use the caption token"
        );
    }

    fn themed_style(mode: ThemeMode) -> Arc<egui::Style> {
        let ctx = egui::Context::default();
        apply_theme(&ctx, mode);
        ctx.global_style()
    }

    /// Control boundaries meet the 3:1 UI-component contrast on every fill
    /// they sit on.
    #[test]
    fn control_boundaries_contrast_with_their_surroundings() {
        for dark in [false, true] {
            for (name, fill) in [
                ("card", DashColors::surface(dark)),
                ("page", DashColors::background(dark)),
                ("input", DashColors::input_background(dark)),
            ] {
                let ratio = DashColors::contrast_ratio(DashColors::border_strong(dark), fill);
                assert!(
                    ratio >= 3.0,
                    "dark={dark}: control boundary on the {name} fill has contrast {ratio:.2}"
                );
            }
        }
    }

    /// A chart line stays visible on the card and the page in both themes.
    #[test]
    fn chart_line_contrasts_with_its_surroundings() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let style = themed_style(mode);
            let dark = mode == ThemeMode::Dark;
            let line = ComponentStyles::chart_line(&style.visuals).color;
            for fill in [DashColors::surface(dark), DashColors::background(dark)] {
                let ratio = DashColors::contrast_ratio(line, fill);
                assert!(
                    ratio >= 3.0,
                    "{mode:?}: chart line {line:?} on {fill:?} has contrast {ratio:.2}"
                );
            }
        }
    }

    #[test]
    fn design_system_text_has_readable_body_hint_and_section_hierarchy() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let style = themed_style(mode);
            assert_eq!(egui::TextStyle::Body.resolve(&style).size, 14.0);
            assert_eq!(egui::TextStyle::Small.resolve(&style).size, 12.0);
            assert_eq!(egui::TextStyle::Button.resolve(&style).size, 14.0);
            assert_eq!(egui::TextStyle::Heading.resolve(&style).size, 21.0);
        }
    }

    #[test]
    fn design_system_standard_controls_have_readable_hit_areas() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let ctx = egui::Context::default();
            apply_theme(&ctx, mode);
            let mut text = String::from("A token name");
            let mut button_height = 0.0;
            let mut input_height = 0.0;
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    button_height = ui.button("Continue").rect.height();
                    input_height = ui
                        .add(crate::ui::components::styled::styled_text_edit_singleline(
                            &mut text,
                        ))
                        .rect
                        .height();
                });
            });
            output.textures_delta.clear();
            assert!(button_height >= 40.0, "{mode:?}: button {button_height}");
            assert!(input_height >= 43.0, "{mode:?}: input {input_height}");
        }
    }

    #[test]
    fn design_system_theme_switch_preserves_user_zoom() {
        let ctx = egui::Context::default();
        ctx.set_zoom_factor(1.25);
        ctx.run_ui(egui::RawInput::default(), |_| {})
            .textures_delta
            .clear();
        for mode in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::Light] {
            apply_theme(&ctx, mode);
            assert_eq!(ctx.zoom_factor(), 1.25);
        }
    }

    #[test]
    fn design_system_text_and_actions_contrast_in_both_themes() {
        for (mode, dark_mode) in [(ThemeMode::Light, false), (ThemeMode::Dark, true)] {
            let style = themed_style(mode);
            for text in [
                DashColors::text_primary(dark_mode),
                DashColors::text_secondary(dark_mode),
                style.visuals.hyperlink_color,
                DashColors::success_color(dark_mode),
                DashColors::warning_color(dark_mode),
                DashColors::error_color(dark_mode),
            ] {
                for background in [style.visuals.panel_fill, DashColors::surface(dark_mode)] {
                    assert!(
                        DashColors::contrast_ratio(text, background) >= 4.5,
                        "{mode:?}: {text:?} on {background:?}"
                    );
                }
            }
            assert!(
                DashColors::contrast_ratio(
                    ComponentStyles::primary_button_text(),
                    ComponentStyles::primary_button_fill()
                ) >= 4.5
            );
        }
    }

    /// `RichText::strong()` without a color ignores the theme's text override,
    /// so the color egui gives it must be readable on every text surface.
    #[test]
    fn bold_text_without_a_color_is_readable_on_every_surface() {
        for (mode, dark_mode) in [(ThemeMode::Light, false), (ThemeMode::Dark, true)] {
            let style = themed_style(mode);
            let job = WidgetText::from(RichText::new("Bold").strong()).into_layout_job(
                &style,
                egui::FontSelection::Default,
                egui::Align::Center,
            );
            let bold = job.sections[0].format.color;
            for (surface, fill) in [
                ("panel", style.visuals.panel_fill),
                ("window", style.visuals.window_fill),
                ("card", DashColors::surface(dark_mode)),
                ("input", style.visuals.extreme_bg_color),
                ("hovered", DashColors::hover(dark_mode)),
                ("selected", DashColors::selected(dark_mode)),
            ] {
                let ratio = DashColors::contrast_ratio(bold, fill);
                assert!(
                    ratio >= 4.5,
                    "{mode:?}: bold text {bold:?} on the {surface} fill {fill:?} has contrast {ratio:.2}"
                );
            }
        }
    }

    /// A pill paints its label in the accent over the fill `pill_colors`
    /// returns, composited on the card surface.
    #[test]
    fn pill_accents_read_on_their_own_tint_in_both_themes() {
        use crate::ui::components::pill::pill_colors;
        for dark_mode in [false, true] {
            let surface = DashColors::surface(dark_mode);
            for (name, accent) in [
                ("accent", DashColors::pill_accent(dark_mode)),
                ("neutral", DashColors::pill_neutral(dark_mode)),
            ] {
                let (fill, _) = pill_colors(accent);
                let ratio = DashColors::contrast_ratio(accent, surface.blend(fill));
                assert!(
                    ratio >= 4.5,
                    "dark_mode={dark_mode}: the {name} pill text {accent:?} reads at {ratio:.2}:1"
                );
            }
        }
    }

    /// A pressed or focused control draws its tick, dot or arrow in the active
    /// foreground over the active fill.
    #[test]
    fn pressed_control_foreground_contrasts_with_its_fill() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let active = themed_style(mode).visuals.widgets.active;
            let ratio = DashColors::contrast_ratio(active.fg_stroke.color, active.bg_fill);
            assert!(
                ratio >= 3.0,
                "{mode:?}: pressed foreground {:?} on {:?} has contrast {ratio:.2}",
                active.fg_stroke.color,
                active.bg_fill
            );
        }
    }

    #[test]
    fn theme_detection_failure_logs_once_until_reset() {
        let mut latch = FailureLogLatch::default();

        assert!(latch.should_log(), "first failure should log");
        assert!(!latch.should_log(), "repeated failure should be suppressed");
        assert!(
            !latch.should_log(),
            "still suppressed while failure persists"
        );

        // A successful detection resets the latch.
        latch.reset();
        assert!(
            latch.should_log(),
            "failure after a success should log again"
        );
    }

    /// Generous bound for "returned promptly" on a loaded CI host. The gated
    /// detectors below block forever unless released, so a correct detector
    /// finishes these tests in milliseconds and a broken one hangs past this.
    const PROMPT: Duration = Duration::from_secs(5);

    /// Budget for the gated detector; tiny so `Pending` tests stay fast.
    const TIGHT_BUDGET: Duration = Duration::from_millis(20);

    fn wait_until(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + PROMPT;
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// A detector that blocks until the test sends a mode through the returned
    /// gate (standing in for a hung D-Bus portal), counting invocations.
    fn gated_detector() -> (
        BoundedThemeDetector,
        mpsc::Sender<dark_light::Mode>,
        Arc<AtomicUsize>,
    ) {
        let (gate, gate_rx) = mpsc::channel::<dark_light::Mode>();
        let calls = Arc::new(AtomicUsize::new(0));
        let worker_calls = Arc::clone(&calls);
        let detector = BoundedThemeDetector::spawn(
            move || {
                worker_calls.fetch_add(1, Ordering::SeqCst);
                gate_rx.recv().map_err(|_| "gate closed")
            },
            TIGHT_BUDGET,
        );
        (detector, gate, calls)
    }

    #[test]
    fn polling_without_tokio_never_waits_and_shares_the_single_flight_worker() {
        assert!(tokio::runtime::Handle::try_current().is_err());
        let (mut detector, gate, calls) = gated_detector();
        // A poll must ignore even a very long synchronous detection budget.
        detector.budget = PROMPT;
        let (result_tx, result_rx) = mpsc::channel();
        let caller = thread::spawn(move || {
            let outcome = detector.poll();
            result_tx.send((outcome, detector)).unwrap();
        });
        let result = result_rx.recv_timeout(Duration::from_secs(1));
        if result.is_err() {
            // Release the gate even on failure, so the test leaves no hung worker.
            gate.send(dark_light::Mode::Dark).unwrap();
        }
        caller.join().unwrap();
        let (outcome, detector) = result.expect("poll must return while OS detection is blocked");
        assert_eq!(outcome, Detection::Pending);
        wait_until("the worker to start the probe", || {
            calls.load(Ordering::SeqCst) == 1
        });
        for _ in 0..3 {
            assert_eq!(detector.poll(), Detection::Pending);
        }
        // The bounded path must share the in-flight guard with the polling path.
        assert_eq!(detector.detect(), Detection::Pending);
        gate.send(dark_light::Mode::Dark).unwrap();
        wait_until("the late result to be parked", || {
            !detector.in_flight.load(Ordering::SeqCst)
        });
        assert_eq!(detector.poll(), Detection::Dark);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn fast_detector_answers_immediately() {
        let detector =
            BoundedThemeDetector::spawn(|| Ok::<_, &str>(dark_light::Mode::Dark), PROMPT);
        assert_eq!(detector.detect(), Detection::Dark);

        let detector =
            BoundedThemeDetector::spawn(|| Ok::<_, &str>(dark_light::Mode::Unspecified), PROMPT);
        assert_eq!(
            detector.detect(),
            Detection::Light,
            "an unspecified OS preference maps to Light"
        );
    }

    #[test]
    fn fast_answers_are_not_replayed_to_the_next_call() {
        let calls = Arc::new(AtomicUsize::new(0));
        let worker_calls = Arc::clone(&calls);
        let detector = BoundedThemeDetector::spawn(
            move || {
                Ok::<_, &str>(if worker_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    dark_light::Mode::Dark
                } else {
                    dark_light::Mode::Light
                })
            },
            PROMPT,
        );

        assert_eq!(detector.detect(), Detection::Dark);
        assert_eq!(
            detector.detect(),
            Detection::Light,
            "each call after a delivered answer must run a fresh detection"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn failing_detector_reports_failed() {
        let detector =
            BoundedThemeDetector::spawn(|| Err::<dark_light::Mode, _>("no portal"), PROMPT);
        assert_eq!(detector.detect(), Detection::Failed);
    }

    #[test]
    fn slow_detector_returns_pending_within_budget() {
        let (detector, _gate, _calls) = gated_detector();

        let started = Instant::now();
        assert_eq!(detector.detect(), Detection::Pending);
        assert!(
            started.elapsed() < PROMPT,
            "a hung detector must not block the caller (took {:?})",
            started.elapsed()
        );
    }

    #[test]
    fn late_result_is_delivered_to_the_next_call() {
        let (detector, gate, calls) = gated_detector();
        assert_eq!(detector.detect(), Detection::Pending);

        gate.send(dark_light::Mode::Dark)
            .expect("the detector is waiting on the gate");
        wait_until("the late result to be parked", || {
            !detector.in_flight.load(Ordering::SeqCst)
        });

        assert_eq!(
            detector.detect(),
            Detection::Dark,
            "the answer that missed its budget must reach the next caller"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the parked answer must be returned without running another detection"
        );
    }

    #[test]
    fn calls_while_a_detection_runs_do_not_start_another() {
        let (detector, gate, calls) = gated_detector();
        assert_eq!(detector.detect(), Detection::Pending);
        wait_until("the worker to start the first detection", || {
            calls.load(Ordering::SeqCst) == 1
        });

        for _ in 0..3 {
            assert_eq!(detector.detect(), Detection::Pending);
        }

        // Release the only running detection. Had the extra calls queued
        // requests, the worker would pick them up next and block again.
        gate.send(dark_light::Mode::Light)
            .expect("the detector is waiting on the gate");
        wait_until("the first detection to finish", || {
            !detector.in_flight.load(Ordering::SeqCst)
        });
        assert_eq!(detector.detect(), Detection::Light);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn panicking_detector_reports_failed_and_keeps_serving() {
        let calls = Arc::new(AtomicUsize::new(0));
        let worker_calls = Arc::clone(&calls);
        let detector = BoundedThemeDetector::spawn(
            move || {
                if worker_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("simulated detector panic");
                }
                Ok::<_, &str>(dark_light::Mode::Dark)
            },
            PROMPT,
        );

        assert_eq!(detector.detect(), Detection::Failed);
        assert_eq!(
            detector.detect(),
            Detection::Dark,
            "the worker must survive a panicking detector"
        );
    }
}

#[cfg(test)]
pub(crate) mod focus_ring_tests {
    use super::*;
    use egui_kittest::kittest::Queryable;

    /// Whether `shape` strokes an outline of `color` around `rect`.
    pub(crate) fn rings(shape: &egui::Shape, rect: egui::Rect, color: Color32) -> bool {
        match shape {
            egui::Shape::Rect(painted) => {
                painted.stroke.color == color
                    && painted.stroke.width > 0.0
                    && painted.rect.expand(1.0).contains_rect(rect)
                    && (painted.rect.size() - rect.size()).length() < 16.0
            }
            egui::Shape::Vec(shapes) => shapes.iter().any(|s| rings(s, rect, color)),
            _ => false,
        }
    }

    /// Keyboard focus is visible on a shared action whether it is added with a
    /// helper or as a bare `ComponentStyles` builder.
    #[test]
    fn shared_actions_show_keyboard_focus_however_they_are_added() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let dark = mode == ThemeMode::Dark;
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(600.0, 300.0))
                .with_context_setup(move |ctx| {
                    ctx.set_fonts(crate::bundled::fonts().expect("bundled fonts load"));
                    apply_theme(ctx, mode);
                })
                .build_ui(move |ui| {
                    ComponentStyles::add_secondary_button(ui, "Helper action", dark);
                    ui.add(ComponentStyles::secondary_button("Bare secondary", dark));
                    ui.add(ComponentStyles::primary_button("Bare primary"));
                });
            harness.run_steps(2);
            let color = ComponentStyles::focus_stroke(dark).color;
            for label in ["Helper action", "Bare secondary", "Bare primary"] {
                harness.get_by_label(label).focus();
                harness.run_steps(2);
                let rect = harness.get_by_label(label).rect();
                assert!(
                    harness.output().shapes.iter().any(|clipped| rings(
                        &clipped.shape,
                        rect,
                        color
                    )),
                    "{mode:?}: {label} shows no keyboard focus ring"
                );
            }
        }
    }

    /// A button that sets only its own fill keeps the theme's focus outline,
    /// and the outline stands out from the primary fill.
    #[test]
    fn filled_buttons_without_their_own_stroke_show_keyboard_focus() {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let dark = mode == ThemeMode::Dark;
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(600.0, 300.0))
                .with_context_setup(move |ctx| {
                    ctx.set_fonts(crate::bundled::fonts().expect("bundled fonts load"));
                    apply_theme(ctx, mode);
                })
                .build_ui(|ui| {
                    ui.add(Button::new("Filled action").fill(DashColors::DASH_BLUE));
                });
            harness.run_steps(2);
            harness.get_by_label("Filled action").focus();
            harness.run_steps(2);
            let rect = harness.get_by_label("Filled action").rect();
            let color = ComponentStyles::focus_stroke(dark).color;
            assert!(
                harness
                    .output()
                    .shapes
                    .iter()
                    .any(|clipped| rings(&clipped.shape, rect, color)),
                "{mode:?}: a filled button shows no keyboard focus ring"
            );
        }
    }

    /// A bare builder added with `ui.add` shows the pointing hand on hover,
    /// as the `add_*` helpers do.
    #[test]
    fn bare_builders_show_the_pointing_hand_on_hover() {
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(600.0, 300.0))
            .with_context_setup(|ctx| apply_theme(ctx, ThemeMode::Light))
            .build_ui(|ui| {
                ui.add(ComponentStyles::secondary_button("Bare secondary", false));
            });
        harness.run_steps(2);
        harness.get_by_label("Bare secondary").hover();
        harness.run_steps(2);
        assert_eq!(
            harness.output().platform_output.cursor_icon,
            CursorIcon::PointingHand
        );
    }
}
