# UI Components Reference

Concise catalog of all reusable UI components. Consult before creating new UI elements.

## Core Traits (`component_trait.rs`)

| Trait | Methods |
|-------|---------|
| `Component` | `show(&mut self, ui) -> InnerResponse<Response>`, `current_value() -> Option<DomainType>` |
| `ComponentResponse` | `has_changed()`, `is_valid()`, `changed_value()`, `error_message()`, `update(&mut Option<DomainType>)` |

## Input Components

| Component | File | DomainType | Description |
|-----------|------|------------|-------------|
| `AmountInput` | `amount_input.rs` | `Amount` | Decimal amount with validation, min/max, Max button, unit name |
| `AddressInput` | `address_input.rs` | `ValidatedAddress` | Unified address with autocomplete, type detection (Core/Platform/Shielded/Identity), DPNS resolution. GitHub-style tag search (`type:core\|platform\|…`, `wallet:name`; unrecognized tokens are free text). Rows render `[wallet pill] address (name) [type pill] balance`; when no explicit hint is set the placeholder is a live `type:…|… wallet:…|…` legend |
| `PasswordInput` | `password_input.rs` | N/A (security) | Masked input with hold-to-reveal, zeroizes on drop; `with_read_only()` for display-only secrets. NOT ComponentResponse |
| `AliasInput` | `alias_input.rs` | `String` | Wallet/key name field. Optional label wired as the field's accessible name, live counter of the cleaned length (`model::wallet::alias::alias_char_count`), truncation at 64 characters on a grapheme-cluster boundary, helper text. Collects raw text only — cleaning, default naming, and uniqueness are resolved by the backend on save |
| `ChoiceChips<T>` | `choice_chips.rs` | `T` | Single-select chip row (radio semantics). Each `ChoiceChip` has a label, an optional detail such as a balance (`Core · 0.8123`), a hover tooltip, and `disabled(reason)`. The selected chip has a fill, a thick border and a ✓ glyph; chips wrap on narrow rows, and `set_compact(true)` moves details into the tooltip. The screen feeds `set_chips` / `set_selected` every frame and reads `changed_value()`. Used by the Send form's Pay from / Receive into rows |
| `IdentitySelector` | `identity_selector.rs` | N/A (Widget) | ComboBox dropdown for identity selection |
| `LocalScheduleInput` | `local_schedule_input.rs` | `u64` (Unix ms) | Labelled ISO date field + hour/minute spinners read as the user's local time; the label names the zone's UTC offset at the shown time. A pre-filled time keeps its instant until a field is edited, so a time the clocks show twice is not moved to its first occurrence. Conversion lives in `model::datetime`; `with_zone` swaps the host's clocks for a fixed zone in tests. Parses only — reports whether the entry is a real instant; range rules ("in the future", "before the deadline") stay with the caller. Builders: `with_label`, `with_time`. Used by the DPNS review-and-cast sheet and the scheduled-vote editor |
| `WalletSelector` | `wallet_selector.rs` | `WalletChoice` | Wallet dropdown with one label format everywhere: `HD: {name} — {balance}` (`SK:` for an imported key), e.g. `HD: Main — 0.5000 DASH`. Amounts always show four decimal places, cut off rather than rounded up (`model::wallet::balance_summary::format_selector_balance`). The balance is the sum of the kinds the screen counts (`with_balance_kinds`: any of Core / Platform / Shielded / Identity; all by default), with Core read as the wallet total or as the funds ready to use (`with_core_figure`); hovering a row, or the closed selector, lists the sum per kind. The screen owns the choice and feeds the component each frame: `set_entries(AppContext::wallet_selector_entries(..))`, `set_selected`, `set_unavailable` (greys a row out and shows the reason on hover), `set_balance_kinds`. Identity balances need a storage read, so the screen loads them once when it opens (`AppContext::identity_credits_by_wallet()`) and hands them over with `set_identity_credits`. Sums and units live in `model::wallet::balance_summary`. Builders: `with_label`, `with_balance_kinds`, `with_core_figure`, `with_all_wallets_option`. Used by the Wallets page and the create-identity, add-funds and load-existing-identity screens |

## Breadcrumb Components

| Component | File | DomainType | Description |
|-----------|------|------------|-------------|
| `BreadcrumbPill` | `breadcrumb_pill.rs` | `String` | Label + optional icon + chevron. Three modes: Interactive / Subdued / Placeholder. Reusable anywhere a breadcrumb pill is needed (Identities hub breadcrumb, future wallet breadcrumbs). |
| `global_nav_switcher::render()` | `global_nav_switcher.rs` | `GlobalNavEffect` | Page-aware three-segment switcher (`segment-1 › 💼 wallet › 👤 identity/object`) via `top_panel::add_top_panel_with_global_nav[_capturing]` / the Hub's own `breadcrumb_switcher` shim. Live on Identities, DashPay, Wallets, Identity Hub, and Masternodes — interactive on Hub, Wallets and Masternodes (Masternodes also carries a page-scoped node pill, and its wallet segment is a read-only "not in a wallet" indicator since a node is wallet-less), subdued (read-only) on Identities and DashPay (the contest-voting views render inside the Masternodes screen's chrome); remaining root screens (Contracts, Tokens, Tools, Network Chooser, Withdraws, …) still render the plain breadcrumb (FR-GLOBAL-NAV rollout in progress). Composes per page from a `PageNavSpec` (`ui/state/global_nav.rs`) and reuses `BreadcrumbPill`/`IdentityPill`. |

## Display Components

`action_menu::show_action_menu()` renders anchored action popups for toolbar menus
and picker cards, including enabled state, tooltips, theme colors, and dismissal.

| Component | File | DomainType | Description |
|-----------|------|------------|-------------|
| `Avatar` | `avatar.rs` | N/A (display) | DashPay contact/profile avatar from a URL. Renders image / spinner / `👤` fallback, decoding + uploading the texture on the UI thread. Backed by `ui/state/avatar_cache.rs` (`AvatarCache`), which fetches off-frame via `DashPayTask::FetchAvatar`. `show(ui, &mut AvatarCache)` returns `AvatarResponse { fetch, clicked }`; the caller dispatches `fetch`. Builders: `corner_radius`, `clickable(tooltip)`. |
| `QrCodeImage` | `qr_code_image.rs` | N/A (display) | QR code for a string value (address, `dash:` URI, username). Hold it in the screen (`Option<QrCodeImage>`, lazy) and call `show(ui, &value)` every frame: the texture is keyed by the value and re-encoded/re-uploaded only when the value changes. An unencodable value shows one fallback sentence instead (no raw error; the cause is logged). Builders: `with_size` (square points, default 200), `with_natural_size`, `with_texture_options` (default linear), `with_fallback_text` (should tell the user to copy the value instead). Used by the Home Receive dialog, the receive/fund dialogs, deposit screens, username QR and DashPay QR generator |
| `accent_pill()` / `accent_pill_button()` / `pending_username_pill()` | `pill.rs` | N/A (display) | Shared accent-badge renderer, its clickable variant (a keyboard-focusable button named by its label, with the shared focus ring), and the DPNS-specific pending-name pill. `IdentityHeroCard` renders `pending_username_pill`; the Usernames card in Settings calls `accent_pill` directly; the top-bar voting attention chips use `accent_pill_button`. |
| `LegacyRecoverySection` | `legacy_recovery_section.rs` | `Vec<RecoveryItem>` | Per-identity offer to restore keys stranded in the previous version's saved data (issue #889). Borrows a `RecoveryPlan`; lists the restorable items by role label plus the ones that cannot be restored with their reason, and reports the approved set when Restore is pressed. Renders nothing for an empty plan, so the offer retires itself. Backed by `ui/state/legacy_recovery.rs` (`LegacyRecoveryState`), which dispatches detection and the restore. This module also owns the feature's copy: `completion_message(restored)` for the success banner, `exclusion_explanation(reason)` for an item that cannot be restored, and `recovery_item_labels(items)`, which names items through the shared `ui/masternodes::role_label_and_tip` vocabulary so a key reads the same here as on the "Manage keys" list. |

## Placement Rule

`src/ui/components/` holds **reusable** components only — widgets that plausibly
have a second consumer outside their originating screen (Wallets, Tokens,
Contracts, Tools, Settings, etc.).

Identity Hub-specific widgets (`IdentityHubTabBar`, `IdentityHeroCard`,
`OnboardingChecklist`, `IdentityPickerCard`, `IdentityPickerAddCard`,
`SocialProfileGateCard`, `RequestCard`, `IdentityPill`) live in
`src/ui/identity/` alongside the tab modules that consume them. If one of
those widgets gains a second consumer outside the hub, promote it into this
directory.

## Dialog Components

| Component | File | DomainType | Description |
|-----------|------|------------|-------------|
| `AskAi` | `ask_ai.rs` | `AiAssistant` | Caller-supplied prompt preview; Send reveals inline consent, Confirm emits an assistant once. Never opens URLs. |
| `ConfirmationDialog` | `confirmation_dialog.rs` | `ConfirmationStatus` | Modal confirm/cancel with danger mode; `with_summary(ConfirmationSummary)` renders label/value rows and separate notes. Summary content is up to 760 px wide, capped to the viewport; full selectable values wrap on narrow windows without horizontal scrolling |
| `SelectionDialog` | `selection_dialog.rs` | `SelectionStatus` | Modal with ComboBox selection |
| `InfoPopup` | `info_popup.rs` | N/A | Info popup with optional markdown |
| `WalletUnlockPopup` | `wallet_unlock_popup.rs` | `WalletUnlockResult` | Password-based wallet unlock (renders via shared `passphrase_modal`) |
| `passphrase_modal()` | `passphrase_modal.rs` | `PassphraseModalOutcome` | Shared passphrase-entry chrome: overlay, centered window, `PasswordInput`, error line, optional extra body (e.g. remember checkbox). Cancellable prompts map Cancel/Esc/X/click-outside to Cancel; blocking prompts expose only their configured actions. |
| `StartupErrorDialog` | `startup_error_dialog.rs` | `StartupErrorDialogAction` | Fatal startup failure window for a `model::error_report::StartupFailure`: message, support address, `TechnicalDetails`, log file location, Ask AI / Copy question (question from `model::error_report::ai_question`), Quit |
| `EguiSecretPromptHost` | `secret_prompt_host.rs` | N/A (`SecretPrompt`) | egui host for just-in-time secret prompts; enqueues requests for `AppState` to render and answers via one-shot. `ActivePrompt` owns the live modal |

## Feedback Components

| Component | File | Description |
|-----------|------|-------------|
| `MessageBanner` | `message_banner.rs` | Global error/warning/success/info banners. `set_global()`, `with_details()`, auto-dismiss. Extensions: `OptionBannerExt`, `OptionBannerShowExt`, `ResultBannerExt` |
| `CopyableId` | `copyable_id.rs` | A shortened monospace ID (full ID on hover) and a 📋 button with an accessible name; a click copies the full ID and confirms with a success banner. `copy_with_confirmation()` gives the same copy and banner to a menu item. Every string is passed whole |
| `InlineNotice` | `inline_notice.rs` | A notice of one `MessageType` painted in place next to the content it is about, with optional action links (`with_link`, `with_link_unless(label, disabled_reason)`); `InlineNoticeResponse::clicked` is the index of the link clicked. `InlineNotice::show_with(ui, kind, content)` paints the same notice around custom content. For a screen-local message such as a failed refresh above the list it could not update; app-wide messages stay with `MessageBanner` |
| `TechnicalDetails` | `technical_details.rs` | Selectable monospace error details in a scroll frame with a Copy details action (`TechnicalDetailsAction`; `copy_text()` sets a different clipboard text, e.g. redacted); shared by `MessageBanner` and `StartupErrorDialog` |
| `ProgressOverlay` | `progress_overlay.rs` | Full-screen blocking progress overlay: spinner, optional step counter, generic buttons (`with_action(label, action_id)`, mirrors `MessageBanner::with_action`), 120s watchdog. A hard block is never keyboard-activatable except via `with_keyboard_escape(action_id)`, which designates one focus-pinned button as a keyboard-reachable escape (Enter/Space) for unbounded blocks (the SPV-sync block). Global path: `set_global()` (raise, mirrors `MessageBanner::set_global`) / `render_global()`, claims input each frame. Companions: `OverlayConfig`, `OverlayHandle`, `OptionOverlayExt` (`raise` — the banner's `replace`, renamed to dodge inherent `Option::replace`), `ProgressOverlayResponse` |

## Styled Components (`styled.rs`)

| Component | Description |
|-----------|-------------|
| `StyledButton` | Primary button following Dash design guidelines |
| `StyledCard` | Card with padding and border |
| `styled_text_edit_singleline()` / `styled_text_edit_multiline()` | Text edits with the input tokens (height, margin); use them for every text field |
| `muted_label()` | Secondary explanatory copy in the secondary text colour |
| `hint_label()` | Compact hint text (`Typography::hint()`) in the secondary text colour |
| `ComponentStyles::spinner(ui)` (`ui/theme.rs`) | Spinner in the accent colour; use it for every accent-coloured spinner instead of setting `info_color` by hand (a plain `egui::Spinner` follows the text colour) |
| `ActionButton` (`ui/theme.rs`) | A shared action button that rings keyboard focus and shows the pointing hand however it is added. The `ComponentStyles` builders and `nav_button` return one; `ActionButton::new(button)` wraps any button with its own fill or stroke. Builders: `min_size`, `stroke`, `selected` |
| `StyledCheckbox` | Themed checkbox |
| `GradientButton` | Animated gradient button |

## Layout

| Function/Module | File | Description |
|-----------------|------|-------------|
| `island_central_panel()` | `styled.rs` | Responsive central panel, renders global MessageBanners |
| `island_frame()` | `styled.rs` | The flat rounded frame every panel island uses (central panel, left navigation, sub-screen and Contracts choosers) |
| `add_location_view()` | `top_panel.rs` | Breadcrumb navigation + connection status |
| `add_top_panel_with_global_nav()` | `top_panel.rs` | Top panel wired to `global_nav_switcher::render()` for a page that only *reads* the selection — subdued pills (`subdued_everyday_spec`); used by Identities and DashPay. Every root screen not listed here still calls the plain `add_top_panel()` |
| `add_top_panel_with_global_nav_capturing()` | `top_panel.rs` | Same, but also returns the (already-applied) `GlobalNavEffect` so a page that *consumes* a selection can mirror it into its own state (two-way binding). Used by Wallets (`wallet_only_spec` → mirrors `SwitchWallet` into the page's cached wallet) and Masternodes (`masternodes_page_nav_spec` → mirrors `SelectPageObject` by opening that node) |
| `add_left_panel()` | `left_panel.rs` | Main icon navigation sidebar |
| `load_icon()` / `load_svg_icon()` | `icons.rs` | Load & cache embedded raster/SVG icons from `icons/` |
| Subscreen panels | `*_subscreen_chooser_panel.rs` | Tab navigation for DPNS, DashPay, Tokens, Tools. `nav_button(label, is_active, dark_mode)` styles an item but does not mark it selected: callers that expose selection add `.selected(is_active)` (the chooser panels and token creator steps); the identity hub tab bar intentionally does not |
| `ContractChooserState` | `contract_chooser_panel.rs` | Hierarchical contract tree view |

## Utility

| Component | File | Description |
|-----------|------|-------------|
| `U256EntropyGrid` | `entropy_grid.rs` | 32x8 interactive grid for 256-bit entropy generation |

> Non-widget UI state (per-screen view-models and async fetch-state caches that render no egui) lives in `src/ui/state/`, not here. For example `TrackedAssetLockCache` (`src/ui/state/tracked_asset_lock_cache.rs`) caches each wallet's tracked asset locks. See the module placement policy in `CLAUDE.md`.

## Usage Pattern

```rust
// Lazy init in screen struct
amount_input: Option<AmountInput>,
amount: Option<Amount>,

// In show():
let widget = self.amount_input.get_or_insert_with(|| {
    AmountInput::new(Amount::new_dash(0.0))
        .with_label("Amount (DASH):")
        .with_hint_text("Enter amount")
        .with_max_button(true)
});
let response = widget.show(ui);
response.inner.update(&mut self.amount);
```
