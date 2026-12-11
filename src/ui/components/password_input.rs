use crate::ui::components::styled::styled_text_edit_singleline;
use egui::accesskit::Role;
use egui::{Rect, Response, Sense, Stroke, Ui, WidgetInfo, pos2, vec2};

use crate::model::secret::Secret;
use crate::ui::theme::{DashColors, ResponseExt, Typography};

const PASSWORD_INPUT_REVEAL_ICON_WIDTH: f32 = 28.0;

/// Default cap on typed/pasted characters — a paste guard, not the length
/// policy (that is a *byte* ceiling in `model/`). Set to the byte ceiling
/// itself because egui truncates silently: any smaller value could clip a
/// password the vault would have accepted, sealing the wallet under a string
/// the user never chose. Multi-byte input still exceeds the byte cap at this
/// limit, and gets a typed error from `model/` rather than being clipped.
const DEFAULT_PASSWORD_CHAR_LIMIT: usize = platform_wallet_storage::secrets::MAX_PASSPHRASE_LEN;

/// Response from [`PasswordInput::show`].
///
/// Intentionally does NOT implement `ComponentResponse` — exposing the `Secret`
/// through a generic trait would undermine the security model.
pub struct PasswordInputResponse {
    /// The underlying `TextEdit` response.
    pub response: Response,
    /// Whether the text changed this frame.
    pub changed: bool,
}

/// A masked text input with a hold-to-reveal eye icon.
///
/// The backing buffer is a [`Secret`] that is zeroized on drop.
/// The eye icon uses a press-and-hold gesture: the plaintext is visible
/// only while the pointer is held down on the icon, and re-masked
/// immediately on release.
///
/// # Usage
///
/// Store as `Option<PasswordInput>` for lazy initialization:
///
/// ```rust,ignore
/// let pw = self.password.get_or_insert_with(|| {
///     PasswordInput::new()
///         .with_hint_text("Wallet password")
///         .with_desired_width(300.0)
/// });
/// let resp = pw.show(ui);
/// if resp.changed { /* validate */ }
/// ```
// Intentional: `Clone` is derived so `passphrase_modal` can store the input
// state in egui's data cache (which requires `Clone + Send + Sync + 'static`).
// `Secret::clone` correctly allocates a new mlock-protected buffer so the clone
// is as safe as the original.  Callers should not clone `PasswordInput` in
// application code — this impl exists solely for the egui memory subsystem.
#[derive(Clone)]
pub struct PasswordInput {
    secret: Secret,
    hint_text: String,
    desired_width: Option<f32>,
    char_limit: Option<usize>,
    error_message: Option<String>,
    monospace: bool,
    /// Display-only: the text cannot be edited or selected (reveal still works).
    read_only: bool,
    /// Carry-over from the previous frame (see module-level note on timing).
    revealing: bool,
}

impl PasswordInput {
    /// Create a new empty password input with default hint text.
    pub fn new() -> Self {
        Self {
            secret: Secret::default(),
            hint_text: "Enter password".to_string(),
            desired_width: None,
            char_limit: Some(DEFAULT_PASSWORD_CHAR_LIMIT),
            error_message: None,
            monospace: false,
            read_only: false,
            revealing: false,
        }
    }

    // -- Builder methods (consuming self) ------------------------------------

    /// Override the hint / placeholder text.
    pub fn with_hint_text(mut self, hint: impl Into<String>) -> Self {
        self.hint_text = hint.into();
        self
    }

    /// Set the desired width of the text field (builder pattern).
    pub fn with_desired_width(mut self, width: f32) -> Self {
        self.desired_width = Some(width);
        self
    }

    /// Update the desired width of the text field on an existing instance.
    pub fn set_desired_width(&mut self, width: f32) {
        self.desired_width = Some(width);
    }

    /// Render the text in a monospace font (useful for WIF keys).
    pub fn with_monospace(mut self) -> Self {
        self.monospace = true;
        self
    }

    /// Make the field display-only: the text cannot be edited or selected,
    /// so what is shown (and copied from [`text`](Self::text)) is exactly what
    /// the caller set. Hold-to-reveal still works.
    pub fn with_read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Limit the maximum number of characters the user can enter, replacing
    /// [`DEFAULT_PASSWORD_CHAR_LIMIT`]. For fields with a fixed shape (a WIF
    /// key); passphrase length policy is byte-based and lives in `model/`.
    pub fn with_char_limit(mut self, limit: usize) -> Self {
        self.char_limit = Some(limit);
        self
    }

    /// Only explicit, fixed-shape limits participate in intrinsic sizing.
    /// The default password ceiling is a paste guard and would otherwise
    /// allocate and measure a multi-thousand-character sample every frame.
    fn intrinsic_width_char_limit(&self) -> Option<usize> {
        self.char_limit
            .filter(|limit| *limit != DEFAULT_PASSWORD_CHAR_LIMIT)
    }

    // -- Access methods ------------------------------------------------------

    /// Borrow the plaintext.
    pub fn text(&self) -> &str {
        self.secret.expose_secret()
    }

    /// Replace the secret with new content.
    pub fn set_text(&mut self, s: impl Into<String>) {
        self.secret = Secret::new(s);
    }

    /// Zeroize and reset the secret to empty.
    pub fn clear(&mut self) {
        self.secret = Secret::default();
    }

    /// Whether the secret is empty.
    pub fn is_empty(&self) -> bool {
        self.secret.is_empty()
    }

    /// Set or clear an external error message shown below the input.
    pub fn set_error(&mut self, err: Option<String>) {
        self.error_message = err;
    }

    /// Borrow the underlying [`Secret`].
    pub fn secret(&self) -> &Secret {
        &self.secret
    }

    /// Take the secret, replacing it with an empty one.
    pub fn take_secret(&mut self) -> Secret {
        std::mem::take(&mut self.secret)
    }

    // -- Rendering -----------------------------------------------------------

    /// Render the password input. Returns a [`PasswordInputResponse`].
    pub fn show(&mut self, ui: &mut Ui) -> PasswordInputResponse {
        let dark_mode = ui.style().visuals.dark_mode;

        // -- TextEdit --------------------------------------------------------
        // Egui TextEdit may cache plaintext in layout galleys and
        // accessibility state. Accepted as inherent framework limitation for desktop GUI threat model.
        let intrinsic_width_char_limit = self.intrinsic_width_char_limit();
        let frame = ui
            .widget_style::<egui::widget_style::TextEditStyle>(
                ui.next_auto_id(),
                &Default::default(),
            )
            .atom_layout
            .frame;
        let margin = egui::Margin {
            right: PASSWORD_INPUT_REVEAL_ICON_WIDTH as i8,
            ..crate::ui::theme::Spacing::INPUT_MARGIN
        };
        let mut text_edit = styled_text_edit_singleline(&mut self.secret)
            .password(!self.revealing)
            .hint_text(&self.hint_text)
            // Custom margins replace egui's inner margin; retain its expansion compensation.
            .margin(margin - frame.outer_margin);

        if self.monospace {
            text_edit = text_edit.font(egui::TextStyle::Monospace);
        }

        if self.read_only {
            text_edit = text_edit.interactive(false);
        }

        if let Some(limit) = self.char_limit {
            text_edit = text_edit.char_limit(limit);
        }

        if let Some(width) = self.desired_width {
            text_edit = text_edit.desired_width(width);
        } else if let Some(limit) = intrinsic_width_char_limit {
            let font_id = if self.monospace {
                egui::TextStyle::Monospace.resolve(ui.style())
            } else {
                egui::TextStyle::Body.resolve(ui.style())
            };
            // Wide glyph upper bound — identical width in monospace, safe upper bound in proportional.
            let sample = "W".repeat(limit);
            let measured_width = Typography::measure_text_width(ui, sample, font_id);
            text_edit = text_edit.desired_width(measured_width + margin.sum().x);
        } else {
            text_edit = text_edit.desired_width(ui.available_width());
        }

        let text_response = ui.add(text_edit);

        // Disable egui's Undoer to prevent plaintext undo history.
        if let Some(mut state) =
            egui::widgets::text_edit::TextEditState::load(ui.ctx(), text_response.id)
        {
            state.set_undoer(egui::util::undoer::Undoer::with_settings(
                egui::util::undoer::Settings {
                    max_undos: 0,
                    ..Default::default()
                },
            ));
            state.store(ui.ctx(), text_response.id);
        }

        let changed = text_response.changed();

        // -- Eye icon --------------------------------------------------------
        let eye_size = vec2(24.0, 24.0);
        let eye_center = pos2(
            text_response.rect.right() - 16.0,
            text_response.rect.center().y,
        );
        let eye_rect = Rect::from_center_size(eye_center, eye_size);

        let eye_id = text_response.id.with("eye");
        let eye_response = ui.interact(eye_rect, eye_id, Sense::click_and_drag());
        eye_response
            .widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), "Hold to reveal"));

        // Update for NEXT frame.
        let next_revealing = eye_response.is_pointer_button_down_on() && eye_response.hovered();
        let reveal_changed = next_revealing != self.revealing;
        self.revealing = next_revealing;

        let icon_color = if eye_response.hovered() || self.revealing {
            DashColors::info_color(dark_mode)
        } else {
            DashColors::text_secondary(dark_mode)
        };

        let painter = ui.painter();
        let cx = eye_center.x;
        let cy = eye_center.y;

        if self.revealing {
            // Open eye: circle outline + filled pupil.
            painter.circle_stroke(eye_center, 6.0, Stroke::new(1.5, icon_color));
            painter.circle_filled(eye_center, 2.5, icon_color);
        } else {
            // Closed eye: circle outline + diagonal slash.
            painter.circle_stroke(eye_center, 6.0, Stroke::new(1.5, icon_color));
            painter.line_segment(
                [pos2(cx - 5.0, cy - 5.0), pos2(cx + 5.0, cy + 5.0)],
                Stroke::new(1.5, icon_color),
            );
        }

        if eye_response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        eye_response.clickable_tooltip("Hold to reveal");

        if self.revealing || reveal_changed {
            ui.ctx().request_repaint();
        }

        // -- Error label -----------------------------------------------------
        if let Some(err) = &self.error_message {
            ui.colored_label(DashColors::VALIDATION_WARNING, err);
        }

        PasswordInputResponse {
            response: text_response,
            changed,
        }
    }
}

impl Default for PasswordInput {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use platform_wallet_storage::secrets::MAX_PASSPHRASE_LEN;

    /// The default paste guard must never silently clip a password the vault
    /// would accept — that seals the wallet under a string the user never
    /// typed, the very outcome this ceiling exists to prevent.
    #[test]
    fn default_char_limit_cannot_clip_a_vault_acceptable_password() {
        let limit = PasswordInput::new().char_limit.expect("a default is set");
        assert!(
            limit >= MAX_PASSPHRASE_LEN,
            "a {limit}-character guard can truncate a valid {MAX_PASSPHRASE_LEN}-byte password"
        );
    }

    /// Fields with a fixed shape (WIF keys) still set their own tighter limit.
    #[test]
    fn builder_overrides_the_default_char_limit() {
        assert_eq!(
            PasswordInput::new().with_char_limit(64).char_limit,
            Some(64)
        );
    }

    /// Typing into the field edits it, unless it is read-only — then the text
    /// the caller set is exactly the text it keeps.
    #[test]
    fn read_only_input_ignores_typing() {
        use egui::accesskit::Role;
        use egui_kittest::{Harness, kittest::Queryable};

        let typed_into = |input: PasswordInput| {
            let mut harness = Harness::builder().build_ui_state(
                |ui, input: &mut PasswordInput| {
                    input.show(ui);
                },
                input,
            );
            harness.run();
            let field = harness.get_by_role(Role::PasswordInput);
            field.click();
            field.type_text("x");
            harness.run();
            harness.state().text().to_string()
        };

        let mut editable = PasswordInput::new();
        editable.set_text("abc");
        assert_eq!(
            typed_into(editable),
            "abcx",
            "control: typing edits the field"
        );

        let mut read_only = PasswordInput::new().with_read_only();
        read_only.set_text("abc");
        assert_eq!(
            typed_into(read_only),
            "abc",
            "a read-only field keeps its text"
        );
    }

    /// A fixed-length field is wide enough for its longest value inside the
    /// margins it renders with, so a revealed key is never clipped.
    #[test]
    fn intrinsic_width_fits_the_longest_value_inside_the_rendered_margins() {
        let mut input = PasswordInput::new().with_char_limit(64).with_monospace();
        input.set_text("W".repeat(64));
        let mut harness = crate::test_support::harness_builder_with_app_fonts()
            .with_size(egui::vec2(1200.0, 200.0))
            .build_ui_state(
                |ui, (input, width): &mut (PasswordInput, f32)| {
                    *width = input.show(ui).response.rect.width();
                },
                (input, 0.0),
            );
        harness.run();
        let font = egui::TextStyle::Monospace.resolve(&harness.ctx.global_style());
        let text = harness.ctx.fonts_mut(|fonts| {
            fonts
                .layout_no_wrap("W".repeat(64), font, egui::Color32::WHITE)
                .size()
                .x
        });
        let margins = f32::from(crate::ui::theme::Spacing::INPUT_MARGIN.left)
            + PASSWORD_INPUT_REVEAL_ICON_WIDTH;
        let width = harness.state().1;
        assert!(
            width >= text + margins,
            "field width {width} cannot show {text} of text inside {margins} of margins"
        );
    }

    #[test]
    fn default_limit_does_not_drive_intrinsic_width_measurement() {
        assert_eq!(PasswordInput::new().intrinsic_width_char_limit(), None);
        assert_eq!(
            PasswordInput::new()
                .with_char_limit(64)
                .intrinsic_width_char_limit(),
            Some(64)
        );
    }
}
