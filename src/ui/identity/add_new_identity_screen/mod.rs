mod by_platform_address;
mod by_receive_deposit;
mod by_using_unused_asset_lock;
mod by_using_unused_balance;
mod success_screen;

use crate::app::AppAction;
use crate::backend_task::core::CoreItem;
use crate::backend_task::error::TaskError;
use crate::backend_task::identity::{
    IdentityKeyEntry, IdentityKeySpecs, IdentityRegistrationInfo, IdentityTask,
    RegisterIdentityFundingMethod, default_identity_key_specs,
};
use crate::backend_task::wallet::WalletTask;
use crate::backend_task::{BackendTask, BackendTaskContext, BackendTaskSuccessResult, FeeResult};
use crate::context::AppContext;
use crate::model::asset_lock::asset_lock_user_amount_range;
use crate::model::fee_estimation::{format_credits_as_dash, identity_create_min_funding_duffs};
use crate::model::secret::Secret;
use crate::model::wallet::balance_summary::{CoreFigure, WalletChoice};
use crate::model::wallet::{Wallet, WalletSeedHash};
use crate::ui::components::MessageBanner;
use crate::ui::components::info_popup::InfoPopup;
use crate::ui::components::left_panel::add_left_panel;
use crate::ui::components::styled::island_central_panel;
use crate::ui::components::top_panel::add_top_panel;
use crate::ui::components::wallet_selector::WalletSelector;
use crate::ui::components::wallet_unlock_popup::{
    WalletUnlockPopup, WalletUnlockResult, try_open_wallet_no_password, wallet_needs_unlock,
};
use crate::ui::identity::funding_common::{
    FUNDING_FEE_NOT_COVERED, FundingMethod, WalletFundedScreenStep, asset_lock_amount_refusal,
    default_funding_state, deposit_event_outcome, funding_method_after_switch,
    max_amount_after_fee_reserve, receive_deposit_ceiling_duffs, required_wallet_credits,
    show_network_fee_minimum, spendable_covers_minimum, step_after_task_failure,
};
use crate::ui::state::{
    AssetLockBalanceCache, AssetLockFeeCache, AssetLockFeeKey, TrackedAssetLockCache,
};
use crate::ui::theme::DashColors;
use crate::ui::{
    MessageType, ScreenLike, append_concurrent_backend_tasks, can_append_concurrent_backend_tasks,
};
use crate::wallet_backend::poison::RwLockRecover;
use dash_sdk::dashcore_rpc::dashcore::Address;
use dash_sdk::dashcore_rpc::dashcore::transaction::special_transaction::TransactionPayload;
use dash_sdk::dpp::balances::credits::CREDITS_PER_DUFF;
use dash_sdk::dpp::dashcore::OutPoint;
use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::{KeyType, Purpose, SecurityLevel};
use dash_sdk::dpp::key_wallet::bip32::DerivationPath;
use dash_sdk::platform::Identifier;
use egui::{Align, Button, Color32, ComboBox, ScrollArea, Ui};
use egui_extras::{Column, TableBuilder};
use std::collections::HashMap;
use std::collections::HashSet;

use crate::model::amount::Amount;
use crate::ui::components::amount_input::AmountInput;
use crate::ui::components::component_trait::{Component, ComponentResponse};
use crate::ui::components::qr_code_image::QrCodeImage;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};

pub const MAX_IDENTITY_INDEX: u32 = 30;

pub struct AddNewIdentityScreen {
    identity_id_number: u32,
    step: Arc<RwLock<WalletFundedScreenStep>>,
    /// Outpoint of an asset lock tracked by the upstream `AssetLockManager`,
    /// chosen by the user from the picker. Routed to the backend as
    /// `RegisterIdentityFundingMethod::UseAssetLock`; the upstream signer
    /// re-derives the credit-output key from the seed.
    funding_asset_lock: Option<OutPoint>,
    selected_wallet: Option<Arc<RwLock<Wallet>>>,
    wallet_selector: Option<WalletSelector>,
    funding_address: Option<Address>,
    qr_code: Option<QrCodeImage>,
    /// A queued deposit-address derivation for the "Receive a new deposit"
    /// method. Set when the QR view needs an address; drained at the end of
    /// `ui()` into a [`WalletTask::GenerateReceiveAddress`] task.
    pending_funding_address_request: Option<WalletSeedHash>,
    /// True after the queued receive-address request is dispatched and until
    /// its correlated success or failure result returns.
    funding_address_request_in_flight: bool,
    /// Set when deposit-address generation or parsing fails, so the QR view
    /// offers a manual retry instead of spinning forever.
    funding_address_request_failed: bool,
    /// Spendable duffs currently held at the address shown by the deposit flow.
    funding_address_balance_duffs: u64,
    /// Set on the transition to `FundsReceived` so the amount field pre-fills
    /// the fee-reserve-capped received balance on the next render.
    prefill_funding_amount: bool,
    funding_method: Arc<RwLock<FundingMethod>>,
    /// Whether the user has explicitly picked a funding method (as opposed to
    /// the screen's own default pre-selection). Once true, a wallet switch
    /// preserves the chosen method instead of recomputing the default.
    user_chose_funding_method: bool,
    funding_amount: Option<Amount>,
    funding_amount_input: Option<AmountInput>,
    copied_to_clipboard: Option<Option<String>>,
    /// The chosen key set, public-only. Populated from the identity-auth
    /// public-key cache (D4b); `master` is `None` until the cache is warm,
    /// which gates registration (fail-closed, RK-2).
    identity_keys: IdentityKeySpecs,
    /// `true` while a [`WalletTask::WarmIdentityAuthPubkeys`] task is in flight
    /// for the current identity index, so the warm is not re-dispatched every
    /// frame and the UI can show a "preparing keys" hint.
    warming_identity_keys: bool,
    /// A queued cache-warm request: (seed hash, identity index). Set when the
    /// chooser reads a cold cache; drained at the end of `ui()` into a
    /// [`WalletTask::WarmIdentityAuthPubkeys`] task.
    pending_warm_request: Option<([u8; 32], u32)>,
    /// Per-key-id revealed WIFs (advanced mode "Show WIF"), derived on demand
    /// via [`WalletTask::DeriveKeyForDisplay`]. Id 0 is the master key. Each is
    /// zeroize-on-drop and cleared when the key set is rebuilt.
    revealed_wifs: HashMap<u32, Secret>,
    /// A queued "derive WIF for display" request: (key id, derivation path).
    /// Drained at the end of `ui()` into a `DeriveKeyForDisplay` task so the
    /// seed is fetched just-in-time and only the WIF returns.
    pending_wif_request: Option<(u32, DerivationPath)>,
    wallet_unlock_popup: WalletUnlockPopup,
    wallet_open_attempted: bool,
    show_pop_up_info: Option<String>,
    in_key_selection_advanced_mode: bool,
    pub app_context: Arc<AppContext>,
    successful_qualified_identity_id: Option<Identifier>,
    /// Selected Platform address for funding  with the amount in credits
    selected_platform_address_for_funding: Option<(
        dash_sdk::dpp::address_funds::PlatformAddress,
        dash_sdk::dpp::fee::Credits,
    )>,
    /// Amount input for Platform address funding
    platform_funding_amount: Option<Amount>,
    platform_funding_amount_input: Option<AmountInput>,
    /// Whether to show advanced options
    show_advanced_options: bool,
    /// Fee result from completed identity registration
    completed_fee_result: Option<FeeResult>,
    /// Tracked asset locks for the selected wallet, fetched off the UI thread
    /// via the App Task System. Backs both the funding-method gate and the
    /// asset-lock picker.
    asset_lock_cache: TrackedAssetLockCache,
    asset_lock_balance: AssetLockBalanceCache,
    asset_lock_fee: AssetLockFeeCache,
}

impl AddNewIdentityScreen {
    pub fn new(app_context: &Arc<AppContext>) -> Self {
        Self::new_with_wallet(app_context, None)
    }

    pub fn new_with_wallet(
        app_context: &Arc<AppContext>,
        wallet_seed_hash: Option<[u8; 32]>,
    ) -> Self {
        let mut selected_wallet = None;

        if app_context.has_wallet.load(Ordering::Relaxed) {
            let wallets = app_context.wallet_context();
            // If a specific wallet seed hash is provided, use that wallet;
            // otherwise, select the first available wallet.
            selected_wallet = wallet_seed_hash
                .and_then(|seed_hash| wallets.hd_wallet(&seed_hash))
                .or_else(|| wallets.first_hd());
        }

        // The funding-method pre-selection is applied by `update_wallet` below
        // (and re-applied on every later wallet switch while the user has not
        // made an explicit choice), so the chooser always tracks a wallet the
        // pre-selection can actually be funded from.
        let mut created = Self {
            identity_id_number: 0, // updated later
            step: Arc::new(RwLock::new(WalletFundedScreenStep::ChooseFundingMethod)),
            funding_asset_lock: None,
            selected_wallet: None, // updated later
            wallet_selector: None,
            funding_address: None,
            qr_code: None,
            pending_funding_address_request: None,
            funding_address_request_in_flight: false,
            funding_address_request_failed: false,
            funding_address_balance_duffs: 0,
            prefill_funding_amount: false,
            funding_method: Arc::new(RwLock::new(FundingMethod::NoSelection)),
            user_chose_funding_method: false,
            funding_amount: None,
            funding_amount_input: None,
            copied_to_clipboard: None,
            // updated later
            identity_keys: IdentityKeySpecs::empty(),
            warming_identity_keys: false,
            pending_warm_request: None,
            revealed_wifs: HashMap::new(),
            pending_wif_request: None,
            wallet_unlock_popup: WalletUnlockPopup::new(),
            wallet_open_attempted: false,
            show_pop_up_info: None,
            in_key_selection_advanced_mode: false,
            app_context: app_context.clone(),
            successful_qualified_identity_id: None,
            selected_platform_address_for_funding: None,
            platform_funding_amount: None,
            platform_funding_amount_input: None,
            show_advanced_options: false,
            completed_fee_result: None,
            asset_lock_cache: TrackedAssetLockCache::default(),
            asset_lock_balance: AssetLockBalanceCache::default(),
            asset_lock_fee: AssetLockFeeCache::default(),
        };

        if let Some(wallet) = selected_wallet {
            created.update_wallet(wallet);
        };

        created
    }

    /// Default number of keys (master + additional) the chooser warms and reads
    /// from the auth-pubkey cache.
    fn default_key_count(&self) -> u32 {
        let dashpay_contract_id = self.app_context.dashpay_contract().id();
        // master (index 0) + the default additional keys.
        default_identity_key_specs(dashpay_contract_id).len() as u32 + 1
    }

    /// Read the chosen identity keys from the auth-pubkey cache (D4b),
    /// seed-free, for the current wallet + identity index.
    ///
    /// The chooser shows and submits **public** keys; the private keys are
    /// derived just-in-time at registration through the JIT chokepoint. On a
    /// cache hit this builds the [`IdentityKeySpecs`] entirely without the seed.
    /// On a miss it leaves the key set empty (registration stays disabled,
    /// fail-closed RK-2) and queues a cache warm (drained at the end of `ui()`
    /// into a [`WalletTask::WarmIdentityAuthPubkeys`] task); the next frame
    /// reads the now-warm cache.
    pub fn ensure_correct_identity_keys(&mut self) {
        self.revealed_wifs.clear();

        let Some(wallet_lock) = self.selected_wallet.clone() else {
            self.identity_keys = IdentityKeySpecs::empty();
            return;
        };

        let (seed_hash, is_open) = {
            let wallet = wallet_lock.read_recover();
            (wallet.seed_hash(), wallet.is_open())
        };
        if !is_open {
            self.identity_keys = IdentityKeySpecs::empty();
            return;
        }

        let network = self.app_context.network;
        let identity_index = self.identity_id_number;
        let dashpay_contract_id = self.app_context.dashpay_contract().id();
        let default_keys = default_identity_key_specs(dashpay_contract_id);

        let Ok(backend) = self.app_context.wallet_backend() else {
            self.identity_keys = IdentityKeySpecs::empty();
            return;
        };
        let cache = backend.auth_pubkey_cache().get(network, &seed_hash);

        // Master key at index 0.
        let Some(master_pk) = cache.get(network, identity_index, 0) else {
            self.queue_warm_identity_keys(seed_hash, identity_index);
            return;
        };
        let Ok(master) = IdentityKeyEntry::from_cached_public_key(
            master_pk,
            network,
            identity_index,
            0,
            KeyType::ECDSA_HASH160,
            Purpose::AUTHENTICATION,
            SecurityLevel::MASTER,
            None,
        ) else {
            return;
        };

        let mut others = Vec::with_capacity(default_keys.len());
        for (i, (key_type, purpose, security_level, contract_bounds)) in
            default_keys.into_iter().enumerate()
        {
            let key_index = (i + 1) as u32;
            let Some(pk) = cache.get(network, identity_index, key_index) else {
                self.queue_warm_identity_keys(seed_hash, identity_index);
                return;
            };
            let Ok(entry) = IdentityKeyEntry::from_cached_public_key(
                pk,
                network,
                identity_index,
                key_index,
                key_type,
                purpose,
                security_level,
                contract_bounds,
            ) else {
                return;
            };
            others.push(entry);
        }

        self.identity_keys = IdentityKeySpecs::new(Some(master), others);
        self.warming_identity_keys = false;
    }

    /// Queue a cache warm for the current identity index and mark the key set
    /// not-ready so registration stays disabled (fail-closed). The request is
    /// dispatched once at the end of `ui()`; `warming_identity_keys` prevents
    /// re-dispatch on subsequent frames while it is in flight.
    fn queue_warm_identity_keys(&mut self, seed_hash: [u8; 32], identity_index: u32) {
        self.identity_keys = IdentityKeySpecs::empty();
        if self.warming_identity_keys {
            return;
        }
        self.warming_identity_keys = true;
        self.pending_warm_request = Some((seed_hash, identity_index));
    }

    fn render_identity_index_input(&mut self, ui: &mut egui::Ui) {
        let mut index_changed = false; // Track if the index has changed

        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.add_space(15.0);
                ui.label("Identity Index:");
            });

            // Check if we have access to the selected wallet
            if let Some(wallet_guard) = self.selected_wallet.as_ref() {
                let wallet = wallet_guard.read_recover();
                let used_indices: HashSet<u32> = wallet.identities.keys().cloned().collect();

                // Modify the selected text to include "(used)" if the current index is used
                let selected_text = {
                    let is_used = used_indices.contains(&self.identity_id_number);
                    if is_used {
                        format!("{} (used)", self.identity_id_number)
                    } else {
                        format!("{}", self.identity_id_number)
                    }
                };

                // Render a ComboBox to select the identity index
                ComboBox::from_id_salt("identity_index")
                    .selected_text(selected_text)
                    .show_ui(ui, |ui| {
                        // Provide up to 30 entries for selection
                        for i in 0..MAX_IDENTITY_INDEX {
                            let is_used = used_indices.contains(&i);
                            let label = if is_used {
                                format!("{} (used)", i)
                            } else {
                                format!("{}", i)
                            };

                            let is_selected = self.identity_id_number == i;

                            // Enable the option if it's not used or if it's the currently selected index
                            let enabled = !is_used || is_selected;

                            // Use `add_enabled` to disable used indices
                            let response =
                                ui.add_enabled(enabled, Button::selectable(is_selected, label));

                            // Only allow selection if the index is not used
                            if response.clicked() && !is_used {
                                self.identity_id_number = i;
                                index_changed = true;
                            }
                        }
                    });
            } else {
                ui.label("No wallet selected");
            }
        });

        // If the index has changed, refresh the identity keys from the cache.
        if index_changed {
            self.ensure_correct_identity_keys();
        }
    }

    fn render_wallet_selection(&mut self, ui: &mut Ui) -> bool {
        let mut clicked_wallet = None;
        let rendered = if self.app_context.has_wallet.load(Ordering::Relaxed) {
            let wallets = self.app_context.wallet_context().wallets();

            if wallets.len() > 1 {
                ui.heading("1. Choose which wallet this identity's keys will come from.");

                // Each row shows what that wallet can put towards the new
                // identity through the chosen funding method, so funding
                // sufficiency is visible before choosing.
                let balance_kind = self.funding_method.read_recover().balance_kind();
                let selector = self.wallet_selector.get_or_insert_with(|| {
                    WalletSelector::new("select_wallet").with_core_figure(CoreFigure::Usable)
                });
                selector.set_balance_kinds(&[balance_kind]);
                selector.set_entries(self.app_context.wallet_selector_entries(false));
                selector.set_selected(
                    self.selected_wallet
                        .as_deref()
                        .map(WalletChoice::of_hd_wallet),
                );
                let response = selector.show(ui).inner;
                if response.has_changed()
                    && let Some(WalletChoice::Hd(seed_hash)) = response.changed_value()
                {
                    clicked_wallet = wallets.get(seed_hash).cloned();
                }
                true
            } else if let Some(wallet) = wallets.values().next() {
                if self.selected_wallet.is_none() {
                    // Automatically select the only available wallet.
                    clicked_wallet = Some(wallet.clone());
                }
                false
            } else {
                false
            }
        } else {
            false
        };

        if let Some(wallet) = clicked_wallet {
            // A wallet switch invalidates funding chosen for the previous
            // wallet; `update_wallet` re-derives the funding method/step.
            self.funding_address = None;
            self.pending_funding_address_request = None;
            self.funding_address_request_in_flight = false;
            self.funding_address_request_failed = false;
            self.funding_address_balance_duffs = 0;
            self.prefill_funding_amount = false;
            self.funding_asset_lock = None;
            self.copied_to_clipboard = None;
            self.update_wallet(wallet);
        }

        rendered
    }

    /// Smallest funding, in duffs, the network accepts for the chosen keys.
    /// `None` when it cannot be read for the protocol version in use; the
    /// backend then refuses the funding instead.
    fn minimum_creation_duffs(&self) -> Option<u64> {
        let key_count = self.identity_keys.others.len() + 1; // +1 for master key
        identity_create_min_funding_duffs(key_count, self.app_context.sdk_platform_version()).ok()
    }

    /// Fee reserve, in duffs, kept back from the builder ceiling.
    fn creation_reserve_duffs(&self) -> u64 {
        let key_count = self.identity_keys.others.len() + 1; // +1 for master key
        self.app_context
            .fee_estimator()
            .estimate_identity_create(key_count)
            .div_ceil(CREDITS_PER_DUFF)
    }

    /// Whether the form has an amount to offer for `funding_method` from what
    /// the wallet can send; `None` while that is not known. The amount field
    /// and the deposit arrival check both read this, so they cannot disagree.
    fn form_offers_amount(&self, funding_method: FundingMethod) -> Option<bool> {
        let ceiling = self.current_validation_ceiling_duffs(funding_method)?;
        let minimum = self.minimum_creation_duffs().unwrap_or(0);
        Some(
            asset_lock_user_amount_range(ceiling, self.creation_reserve_duffs(), minimum).is_some(),
        )
    }

    fn funding_fee_key(&self, seed_hash: WalletSeedHash) -> Option<AssetLockFeeKey> {
        let amount = self
            .funding_amount
            .as_ref()
            .map(|amount| amount.value() / CREDITS_PER_DUFF)
            .filter(|duffs| *duffs > 0)?;
        Some(AssetLockFeeKey::new(&self.app_context, seed_hash, amount))
    }

    fn show_funding_fees(&mut self, ui: &mut egui::Ui, seed_hash: WalletSeedHash) -> bool {
        let Some(key) = self.funding_fee_key(seed_hash) else {
            return false;
        };
        crate::ui::identity::funding_common::show_wallet_funding_fees(
            ui,
            &mut self.asset_lock_fee,
            &key,
            self.app_context
                .fee_estimator()
                .estimate_identity_create(self.identity_keys.others.len() + 1),
        )
    }

    /// What a wallet must hold, in credits, before it can fund the identity.
    fn required_wallet_credits(&self) -> u64 {
        required_wallet_credits(self.minimum_creation_duffs(), self.creation_reserve_duffs())
    }

    /// Whether the loaded builder ceiling covers the same minimum as the
    /// "not enough Dash" banner. An unloaded quote does not block the option.
    fn wallet_can_afford_creation(&self, wallet: &Arc<RwLock<Wallet>>) -> bool {
        let Ok(w) = wallet.read() else {
            return false;
        };
        let minimum_credits = self.required_wallet_credits();
        self.asset_lock_balance
            .get(&w.seed_hash())
            .is_none_or(|ceiling| spendable_covers_minimum(ceiling, minimum_credits))
    }

    /// Whether the builder ceiling for the wallet's current spendable inputs
    /// is still being checked (no quote yet, or the quote predates an input
    /// change and is being revalidated).
    fn asset_lock_quote_is_loading(&self, seed_hash: &WalletSeedHash) -> bool {
        let (_, input_state, _) = self.app_context.asset_lock_probe_snapshot(seed_hash);
        self.asset_lock_balance
            .get_current(seed_hash, &input_state)
            .is_none()
    }

    /// Builder ceiling for Max and dispatch validation — one accessor for
    /// both, valid only while the quote matches current wallet inputs, so Max
    /// can never offer an amount validation would refuse.
    fn current_validation_ceiling_duffs(&self, funding_method: FundingMethod) -> Option<u64> {
        let seed_hash = self
            .selected_wallet
            .as_ref()
            .and_then(|wallet| wallet.read().ok())
            .map(|wallet| wallet.seed_hash())?;
        let (_, input_state, _) = self.app_context.asset_lock_probe_snapshot(&seed_hash);
        let wallet_ceiling_duffs = self
            .asset_lock_balance
            .get_current(&seed_hash, &input_state)?;

        match funding_method {
            FundingMethod::UseWalletBalance => Some(wallet_ceiling_duffs),
            FundingMethod::ReceiveDeposit => Some(receive_deposit_ceiling_duffs(
                wallet_ceiling_duffs,
                self.funding_address_balance_duffs,
            )),
            _ => None,
        }
    }

    /// Update selected wallet and trigger all dependent actions, like updating
    /// identity keys and identity index.
    ///
    /// Called whenever the wallet changes in the UI or is unlocked. While the
    /// user has not explicitly chosen a funding method, the default
    /// pre-selection is recomputed for the new wallet; an explicit choice is
    /// preserved across the switch.
    fn update_wallet(&mut self, wallet: Arc<RwLock<Wallet>>) {
        let is_open = wallet.read().is_ok_and(|w| w.is_open());

        self.selected_wallet = Some(wallet);
        self.asset_lock_balance.invalidate();
        self.asset_lock_fee.invalidate();
        self.wallet_open_attempted = false;
        self.identity_id_number = self.next_identity_id();

        let can_afford = self
            .selected_wallet
            .as_ref()
            .is_some_and(|wallet| self.wallet_can_afford_creation(wallet));
        let current = (
            self.funding_method
                .read()
                .map(|m| *m)
                .unwrap_or(FundingMethod::NoSelection),
            self.step
                .read()
                .map(|s| *s)
                .unwrap_or(WalletFundedScreenStep::ChooseFundingMethod),
        );
        let (method, step) =
            funding_method_after_switch(self.user_chose_funding_method, current, can_afford);
        if let Ok(mut m) = self.funding_method.write() {
            *m = method;
        }
        if let Ok(mut s) = self.step.write() {
            *s = step;
        }

        if is_open {
            // A new wallet/index resets any in-flight warm so the cold cache
            // for the new selection is read fresh.
            self.warming_identity_keys = false;
            self.ensure_correct_identity_keys();
        }
    }

    /// Generate next identity ID that can be used for the new identity.
    ///
    /// TODO: This function is not working in a reliable way, because it relies on the
    /// `identities` map in the wallet, which may not be up to date (user can remove
    /// identities from the wallet while they still are stored on the Platform).
    fn next_identity_id(&self) -> u32 {
        self.selected_wallet
            .as_ref()
            .unwrap()
            .read_recover()
            .identities
            .keys()
            .copied()
            .max()
            .map(|max| max + 1)
            .unwrap_or_default()
    }

    fn render_funding_method(&mut self, ui: &mut egui::Ui) {
        let Some(selected_wallet) = self.selected_wallet.clone() else {
            return;
        };
        let funding_method_arc = self.funding_method.clone();
        let Ok(mut funding_method) = funding_method_arc.write() else {
            return;
        };

        ComboBox::from_id_salt("funding_method")
            .selected_text(format!("{}", *funding_method))
            .height(200.0)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_value(
                        &mut *funding_method,
                        FundingMethod::NoSelection,
                        format!("{}", FundingMethod::NoSelection),
                    )
                    .changed()
                {
                    // Deselecting returns to auto-default behavior so a later
                    // wallet switch may re-recommend a method.
                    self.user_chose_funding_method = false;
                    if let Ok(mut step) = self.step.write() {
                        *step = WalletFundedScreenStep::ChooseFundingMethod;
                    }
                    self.funding_amount = None;
                    self.funding_amount_input = None;
                }

                let (has_unused_asset_lock, has_balance) = {
                    let wallet = selected_wallet.read_recover();
                    let seed_hash = wallet.seed_hash();
                    // Offer the option on a failed fetch too, so the user can
                    // reach the picker's Retry rather than the option vanishing.
                    (
                        self.asset_lock_cache.has_unused(&seed_hash)
                            || self.asset_lock_cache.is_failed(&seed_hash),
                        self.asset_lock_balance
                            .get(&seed_hash)
                            .is_none_or(|ceiling| {
                                spendable_covers_minimum(ceiling, self.required_wallet_credits())
                            }),
                    )
                };

                if has_unused_asset_lock
                    && ui
                        .selectable_value(
                            &mut *funding_method,
                            FundingMethod::UseUnusedAssetLock,
                            format!("{}", FundingMethod::UseUnusedAssetLock),
                        )
                        .changed()
                {
                    self.user_chose_funding_method = true;
                    self.ensure_correct_identity_keys();
                    if let Ok(mut step) = self.step.write() {
                        *step = WalletFundedScreenStep::ReadyToCreate;
                    }
                    self.funding_amount = None;
                    self.funding_amount_input = None;
                }
                if has_balance
                    && ui
                        .selectable_value(
                            &mut *funding_method,
                            FundingMethod::UseWalletBalance,
                            format!("{}", FundingMethod::UseWalletBalance),
                        )
                        .changed()
                {
                    self.user_chose_funding_method = true;
                    self.funding_amount = None;
                    self.funding_amount_input = None;
                    if let Ok(mut step) = self.step.write() {
                        *step = WalletFundedScreenStep::ReadyToCreate;
                    }
                }
                // Check if wallet has Platform address balance
                let has_platform_balance = {
                    let wallet = selected_wallet.read_recover();
                    wallet
                        .platform_address_info
                        .values()
                        .any(|info| info.balance > 0)
                };
                if has_platform_balance
                    && ui
                        .selectable_value(
                            &mut *funding_method,
                            FundingMethod::UsePlatformAddress,
                            format!("{}", FundingMethod::UsePlatformAddress),
                        )
                        .changed()
                {
                    self.user_chose_funding_method = true;
                    self.ensure_correct_identity_keys();
                    if let Ok(mut step) = self.step.write() {
                        *step = WalletFundedScreenStep::ReadyToCreate;
                    }
                    self.platform_funding_amount = None;
                    self.platform_funding_amount_input = None;
                    self.selected_platform_address_for_funding = None;
                }
                // "Receive a new deposit" is always offered: it needs no existing
                // balance or asset lock, it creates the funds the wizard will use.
                if ui
                    .selectable_value(
                        &mut *funding_method,
                        FundingMethod::ReceiveDeposit,
                        format!("{}", FundingMethod::ReceiveDeposit),
                    )
                    .changed()
                {
                    self.user_chose_funding_method = true;
                    self.ensure_correct_identity_keys();
                    // Await the deposit; the QR view derives the address lazily.
                    if let Ok(mut step) = self.step.write() {
                        *step = WalletFundedScreenStep::WaitingOnFunds;
                    }
                    self.funding_address = None;
                    self.pending_funding_address_request = None;
                    self.funding_address_request_in_flight = false;
                    self.funding_address_request_failed = false;
                    self.funding_address_balance_duffs = 0;
                    self.prefill_funding_amount = false;
                    self.funding_amount = None;
                    self.funding_amount_input = None;
                }
            })
            .response
            .accessible_name("Funding method");
    }

    /// Return the deposit chooser to its initial state so the user is never
    /// trapped in the waiting/received sub-steps. Clears the shown address and
    /// any pending derivation; the wallet keeps any deposit already received.
    fn reset_to_choose_funding(&mut self) {
        let (method, step) = default_funding_state(false);
        if let Ok(mut m) = self.funding_method.write() {
            *m = method;
        }
        if let Ok(mut s) = self.step.write() {
            *s = step;
        }
        self.user_chose_funding_method = false;
        self.funding_address = None;
        self.pending_funding_address_request = None;
        self.funding_address_request_in_flight = false;
        self.funding_address_request_failed = false;
        self.funding_address_balance_duffs = 0;
        self.prefill_funding_amount = false;
        self.funding_amount = None;
        self.funding_amount_input = None;
    }

    /// Reset wallet- and network-bound state after changing contexts.
    pub(crate) fn reset_for_network_switch(&mut self) {
        self.selected_wallet = None;
        self.identity_id_number = 0;
        self.funding_asset_lock = None;
        self.reset_to_choose_funding();
        self.identity_keys = IdentityKeySpecs::empty();
        self.warming_identity_keys = false;
        self.pending_warm_request = None;
        self.revealed_wifs.clear();
        self.pending_wif_request = None;
        self.wallet_unlock_popup = WalletUnlockPopup::new();
        self.wallet_open_attempted = false;
        self.copied_to_clipboard = None;
        self.show_pop_up_info = None;
        self.successful_qualified_identity_id = None;
        self.selected_platform_address_for_funding = None;
        self.platform_funding_amount = None;
        self.platform_funding_amount_input = None;
        self.completed_fee_result = None;
        self.asset_lock_cache.invalidate();
        self.asset_lock_balance.invalidate();
        self.asset_lock_fee.invalidate();
    }

    // Function to render the key selection mode (Default or Advanced)
    fn render_key_selection(&mut self, ui: &mut egui::Ui) {
        // Provide the selection toggle for Default or Advanced mode
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.add_space(15.0);
                ui.label("Key Selection Mode:");
            });

            ComboBox::from_id_salt("key_selection_mode")
                .selected_text(if self.in_key_selection_advanced_mode {
                    "Advanced"
                } else {
                    "Default"
                })
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(
                            !self.in_key_selection_advanced_mode,
                            "Default (Recommended)",
                        )
                        .clicked()
                    {
                        self.in_key_selection_advanced_mode = false;
                    }
                    if ui
                        .selectable_label(self.in_key_selection_advanced_mode, "Advanced")
                        .clicked()
                    {
                        self.in_key_selection_advanced_mode = true;
                    }
                });
        });

        ui.add_space(10.0);

        // Render additional key options only if "Advanced" mode is selected
        if self.in_key_selection_advanced_mode {
            if self.warming_identity_keys && !self.identity_keys.has_master() {
                ui.label("Preparing identity keys…");
            }
            // Render all keys in one grid
            self.render_keys_input(ui);
        } else {
            ui.colored_label(Color32::DARK_GREEN, "Default allows for most operations on Platform: updating the identity, interacting with data contracts, transferring credits to other identities, and withdrawing to the Core payment chain. More keys can always be added later.".to_string());
        }
    }

    fn render_keys_input(&mut self, ui: &mut egui::Ui) {
        let mut keys_to_remove = vec![];
        // Per-row "Show WIF" requests collected inside the table closure and
        // applied after, to avoid borrowing `self` while the table borrows
        // `self.identity_keys`. Each is (key id, derivation path).
        let mut wif_requests: Vec<(u32, DerivationPath)> = vec![];
        let has_master_key = self.identity_keys.master.is_some();
        let has_other_keys = !self.identity_keys.others.is_empty();

        if has_master_key || has_other_keys {
            let row_height = 30.0;

            // Use a lighter stripe color that doesn't clash with comboboxes
            let original_stripe_color = ui.visuals().faint_bg_color;
            let dark_mode = ui.style().visuals.dark_mode;
            ui.visuals_mut().faint_bg_color = DashColors::stripe(dark_mode);

            let revealed_wifs = &self.revealed_wifs;

            TableBuilder::new(ui)
                .striped(true)
                .resizable(true)
                .vscroll(false)
                .cell_layout(egui::Layout::left_to_right(Align::Center))
                .column(Column::auto().at_least(80.0)) // Key
                .column(Column::auto().at_least(200.0)) // WIF
                .column(Column::auto().at_least(120.0)) // Purpose
                .column(Column::auto().at_least(120.0)) // Type
                .column(Column::auto().at_least(100.0)) // Security
                .column(Column::auto().at_least(30.0)) // Delete
                .header(row_height, |mut header| {
                    header.col(|ui| {
                        ui.label("Key");
                    });
                    header.col(|ui| {
                        ui.label("WIF");
                    });
                    header.col(|ui| {
                        ui.label("Purpose");
                    });
                    header.col(|ui| {
                        ui.label("Type");
                    });
                    header.col(|ui| {
                        ui.label("Security");
                    });
                    header.col(|_ui| {});
                })
                .body(|mut body| {
                    // Render master key first
                    if let Some(master) = self.identity_keys.master.as_mut() {
                        body.row(row_height, |mut row| {
                            row.col(|ui| {
                                ui.label("Master Key");
                            });
                            row.col(|ui| {
                                Self::render_wif_cell(
                                    ui,
                                    0,
                                    &master.derivation_path,
                                    revealed_wifs,
                                    &mut wif_requests,
                                );
                            });
                            row.col(|_ui| {
                                // No purpose for master key
                            });
                            row.col(|ui| {
                                ui.vertical(|ui| {
                                    ComboBox::from_id_salt("master_key_type")
                                        .selected_text(format!("{:?}", master.key_type))
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut master.key_type,
                                                KeyType::ECDSA_SECP256K1,
                                                "ECDSA_SECP256K1",
                                            );
                                            ui.selectable_value(
                                                &mut master.key_type,
                                                KeyType::ECDSA_HASH160,
                                                "ECDSA_HASH160",
                                            );
                                        });
                                });
                            });
                            row.col(|_ui| {
                                // No security level for master key
                            });
                            row.col(|_ui| {
                                // No delete for master key
                            });
                        });
                    }

                    // Render other keys
                    for (i, entry) in self.identity_keys.others.iter_mut().enumerate() {
                        let key_id = (i + 1) as u32;
                        body.row(row_height, |mut row| {
                            row.col(|ui| {
                                ui.label(format!("Key {}", i + 1));
                            });
                            row.col(|ui| {
                                Self::render_wif_cell(
                                    ui,
                                    key_id,
                                    &entry.derivation_path,
                                    revealed_wifs,
                                    &mut wif_requests,
                                );
                            });
                            row.col(|ui| {
                                ui.vertical(|ui| {
                                    let prev_purpose = entry.purpose;
                                    ComboBox::from_id_salt(format!("purpose_combo_{}", i))
                                        .selected_text(format!("{:?}", entry.purpose))
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut entry.purpose,
                                                Purpose::AUTHENTICATION,
                                                "AUTHENTICATION",
                                            );
                                            ui.selectable_value(
                                                &mut entry.purpose,
                                                Purpose::TRANSFER,
                                                "TRANSFER",
                                            );
                                            ui.selectable_value(
                                                &mut entry.purpose,
                                                Purpose::ENCRYPTION,
                                                "ENCRYPTION",
                                            );
                                            ui.selectable_value(
                                                &mut entry.purpose,
                                                Purpose::DECRYPTION,
                                                "DECRYPTION",
                                            );
                                        });
                                    // Auto-set security level when purpose changes
                                    if entry.purpose != prev_purpose {
                                        match entry.purpose {
                                            Purpose::TRANSFER => {
                                                entry.security_level = SecurityLevel::CRITICAL;
                                            }
                                            Purpose::ENCRYPTION | Purpose::DECRYPTION => {
                                                entry.security_level = SecurityLevel::MEDIUM;
                                            }
                                            Purpose::AUTHENTICATION
                                                if entry.security_level
                                                    != SecurityLevel::CRITICAL
                                                    && entry.security_level
                                                        != SecurityLevel::HIGH
                                                    && entry.security_level
                                                        != SecurityLevel::MEDIUM =>
                                            {
                                                entry.security_level = SecurityLevel::CRITICAL;
                                            }
                                            _ => {}
                                        }
                                    }
                                });
                            });
                            row.col(|ui| {
                                ui.vertical(|ui| {
                                    ComboBox::from_id_salt(format!("key_type_combo_{}", i))
                                        .selected_text(format!("{:?}", entry.key_type))
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut entry.key_type,
                                                KeyType::ECDSA_HASH160,
                                                "ECDSA_HASH160",
                                            );
                                            ui.selectable_value(
                                                &mut entry.key_type,
                                                KeyType::ECDSA_SECP256K1,
                                                "ECDSA_SECP256K1",
                                            );
                                        });
                                });
                            });
                            row.col(|ui| {
                                ui.vertical(|ui| {
                                    ComboBox::from_id_salt(format!("security_level_combo_{}", i))
                                        .selected_text(format!("{:?}", entry.security_level))
                                        .show_ui(ui, |ui| {
                                            if entry.purpose == Purpose::TRANSFER {
                                                entry.security_level = SecurityLevel::CRITICAL;
                                                ui.label("Locked to CRITICAL");
                                            } else if entry.purpose == Purpose::ENCRYPTION
                                                || entry.purpose == Purpose::DECRYPTION
                                            {
                                                entry.security_level = SecurityLevel::MEDIUM;
                                                ui.label("Locked to MEDIUM");
                                            } else {
                                                ui.selectable_value(
                                                    &mut entry.security_level,
                                                    SecurityLevel::CRITICAL,
                                                    "CRITICAL",
                                                );
                                                ui.selectable_value(
                                                    &mut entry.security_level,
                                                    SecurityLevel::HIGH,
                                                    "HIGH",
                                                );
                                                ui.selectable_value(
                                                    &mut entry.security_level,
                                                    SecurityLevel::MEDIUM,
                                                    "MEDIUM",
                                                );
                                            }
                                        });
                                });
                            });
                            row.col(|ui| {
                                if ui.button("-").clicked() {
                                    keys_to_remove.push(i);
                                }
                            });
                        });
                    }
                });

            // Restore original stripe color
            ui.visuals_mut().faint_bg_color = original_stripe_color;
        }

        // Apply any "Show WIF" request — only the most recent click matters.
        if let Some(request) = wif_requests.pop() {
            self.pending_wif_request = Some(request);
        }

        // Remove keys marked for deletion (revealed WIFs become stale).
        if !keys_to_remove.is_empty() {
            self.revealed_wifs.clear();
        }
        for i in keys_to_remove.iter().rev() {
            self.identity_keys.others.remove(*i);
        }

        // Add new key input entry
        ui.add_space(15.0);
        if ui.button("+ Add Key").clicked() {
            self.add_identity_key(
                KeyType::ECDSA_HASH160,  // Default key type
                Purpose::AUTHENTICATION, // Default purpose
                SecurityLevel::HIGH,     // Default security level
            );
        }
    }

    /// Render the advanced-mode WIF cell for one key: the revealed WIF if
    /// already derived, otherwise a "Show WIF" button that queues a
    /// just-in-time backend derivation. The seed never reaches `ui()` — only
    /// the derived WIF (wrapped in [`Secret`]) comes back via a backend task.
    fn render_wif_cell(
        ui: &mut egui::Ui,
        key_id: u32,
        derivation_path: &DerivationPath,
        revealed_wifs: &HashMap<u32, Secret>,
        wif_requests: &mut Vec<(u32, DerivationPath)>,
    ) {
        if let Some(wif) = revealed_wifs.get(&key_id) {
            // WIF displayed as plaintext label — user-initiated key view.
            // Secret wrapper provides zeroize-on-drop for the Rust-side variable.
            ui.label(wif.expose_secret());
        } else if ui.button("Show WIF").clicked() {
            wif_requests.push((key_id, derivation_path.clone()));
        }
    }

    fn register_identity_clicked(&mut self, funding_method: FundingMethod) -> AppAction {
        let Some(selected_wallet) = &self.selected_wallet else {
            return AppAction::None;
        };
        // Fail-closed: the key set is only populated once the auth-pubkey cache
        // is warm. A cold cache leaves `master` empty, so registration is
        // blocked until the keys are ready (RK-2).
        if !self.identity_keys.has_master() {
            return AppAction::None;
        };
        match funding_method {
            FundingMethod::UseUnusedAssetLock => {
                if let Some(out_point) = self.funding_asset_lock {
                    let identity_input = IdentityRegistrationInfo {
                        keys: self.identity_keys.clone(),
                        wallet: Arc::clone(selected_wallet), // Clone the Arc reference
                        wallet_identity_index: self.identity_id_number,
                        identity_funding_method: RegisterIdentityFundingMethod::UseAssetLock {
                            out_point,
                            identity_index: self.identity_id_number,
                        },
                    };

                    let mut step = self.step.write_recover();
                    *step = WalletFundedScreenStep::WaitingForPlatformAcceptance;

                    AppAction::BackendTask(BackendTask::IdentityTask(
                        IdentityTask::RegisterIdentity(identity_input),
                    ))
                } else {
                    AppAction::None
                }
            }
            // A received deposit lands in the wallet balance, so it funds
            // through the same wallet-balance path once it arrives.
            FundingMethod::UseWalletBalance | FundingMethod::ReceiveDeposit => {
                // Get the funding amount in duffs from the Amount
                let amount = self
                    .funding_amount
                    .as_ref()
                    .map(|a| a.value() / 1000) // Convert credits to duffs
                    .unwrap_or(0);

                if amount == 0 {
                    return AppAction::None;
                }
                let seed_hash = selected_wallet.read_recover().seed_hash();
                // While the wallet is busy its Max is unknown and the button
                // waits for the fee check; the backend decides the amount. A
                // received deposit stays bounded by what its address holds,
                // so other wallet funds are never drawn in.
                let quoted_ceiling = self.current_validation_ceiling_duffs(funding_method);
                let max_amount = quoted_ceiling.or_else(|| {
                    (funding_method == FundingMethod::ReceiveDeposit)
                        .then_some(self.funding_address_balance_duffs)
                });
                if quoted_ceiling.is_none() && !self.asset_lock_balance.is_busy(&seed_hash) {
                    MessageBanner::set_global(
                        self.app_context.egui_ctx(),
                        self.asset_lock_balance
                            .validation_unavailable_message(&seed_hash),
                        MessageType::Warning,
                    );
                    return AppAction::None;
                }
                if let Some(message) = asset_lock_amount_refusal(
                    amount,
                    max_amount,
                    self.creation_reserve_duffs(),
                    self.minimum_creation_duffs(),
                ) {
                    MessageBanner::set_global(
                        self.app_context.egui_ctx(),
                        message,
                        MessageType::Warning,
                    );
                    return AppAction::None;
                }

                let wallet_seed_hash = hex::encode(selected_wallet.read_recover().seed_hash());
                tracing::debug!(wallet_seed_hash, "funding with wallet balance");
                let identity_input = IdentityRegistrationInfo {
                    keys: self.identity_keys.clone(),
                    wallet: Arc::clone(selected_wallet), // Clone the Arc reference
                    wallet_identity_index: self.identity_id_number,
                    identity_funding_method: RegisterIdentityFundingMethod::FundWithWallet(
                        amount,
                        self.identity_id_number,
                    ),
                };

                let mut step = self.step.write_recover();
                *step = WalletFundedScreenStep::WaitingForAssetLock;

                // Create the backend task to register the identity
                AppAction::BackendTask(BackendTask::IdentityTask(IdentityTask::RegisterIdentity(
                    identity_input,
                )))
            }
            FundingMethod::UsePlatformAddress => {
                // Get selected Platform address and amount from the input fields
                let Some((platform_addr, amount)) = self.selected_platform_address_for_funding
                else {
                    MessageBanner::set_global(
                        self.app_context.egui_ctx(),
                        "Please select a Platform address",
                        MessageType::Error,
                    );
                    return AppAction::None;
                };

                if amount == 0 {
                    MessageBanner::set_global(
                        self.app_context.egui_ctx(),
                        "Amount must be greater than 0",
                        MessageType::Error,
                    );
                    return AppAction::None;
                }

                let wallet_seed_hash = selected_wallet.read_recover().seed_hash();

                let mut inputs = std::collections::BTreeMap::new();
                inputs.insert(platform_addr, amount);

                let identity_input = IdentityRegistrationInfo {
                    keys: self.identity_keys.clone(),
                    wallet: Arc::clone(selected_wallet),
                    wallet_identity_index: self.identity_id_number,
                    identity_funding_method:
                        RegisterIdentityFundingMethod::FundWithPlatformAddresses {
                            inputs,
                            wallet_seed_hash,
                        },
                };

                let mut step = self.step.write_recover();
                *step = WalletFundedScreenStep::WaitingForPlatformAcceptance;

                AppAction::BackendTask(BackendTask::IdentityTask(IdentityTask::RegisterIdentity(
                    identity_input,
                )))
            }
            _ => AppAction::None,
        }
    }

    fn render_funding_amount_input(&mut self, ui: &mut egui::Ui) {
        let funding_method = *self.funding_method.read_recover();
        let available_ceiling_duffs = self.current_validation_ceiling_duffs(funding_method);

        // Offer no amount at all when none covers the network fee, so neither
        // Max nor the prefill can propose one the network would refuse.
        let minimum_duffs = self.minimum_creation_duffs();
        if self.form_offers_amount(funding_method) == Some(false) {
            self.funding_amount = None;
            ui.colored_label(DashColors::WARNING, FUNDING_FEE_NOT_COVERED);
            ui.add_space(10.0);
            return;
        }

        // Reserve the estimated identity-creation fee from the relevant ceiling.
        let (max_amount_credits, show_max_button, fee_hint) =
            if let Some(available_ceiling_duffs) = available_ceiling_duffs {
                let key_count = self.identity_keys.others.len() + 1; // +1 for master key
                let estimated_fee = self
                    .app_context
                    .fee_estimator()
                    .estimate_identity_create(key_count);
                let max_with_fee_reserved =
                    max_amount_after_fee_reserve(available_ceiling_duffs, estimated_fee);
                (
                    Some(max_with_fee_reserved),
                    true,
                    Some(format!(
                        "The estimated fee reserves about {}.",
                        format_credits_as_dash(estimated_fee),
                    )),
                )
            } else {
                (None, false, None)
            };

        let should_prefill = self.prefill_funding_amount;
        let amount_input = self.funding_amount_input.get_or_insert_with(|| {
            AmountInput::new(Amount::new_dash(0.0))
                .with_label("Amount (DASH):")
                .with_hint_text("Enter amount (e.g., 0.1234)")
                .with_max_button(show_max_button)
                .with_desired_width(150.0)
        });

        // Update max amount and max button visibility dynamically
        amount_input
            .set_max_amount(max_amount_credits)
            .set_show_max_button(show_max_button)
            .set_max_exceeded_hint(fee_hint);
        show_network_fee_minimum(amount_input, minimum_duffs);

        // Pre-fill (once) with the fee-reserve-capped maximum when a deposit just
        // arrived, so the amount and Create button are populated but still editable.
        if should_prefill && let Some(max) = max_amount_credits {
            amount_input.set_value(Amount::dash_from_credits(max));
        }

        let response = amount_input.show(ui);
        response.inner.update(&mut self.funding_amount);

        if should_prefill {
            self.prefill_funding_amount = false;
        }

        ui.add_space(10.0);
    }

    /// The key id (0 = master, others id = index + 1) whose derivation path
    /// matches `path`, used to file a returned WIF into the right row.
    fn key_id_for_path(&self, path: &DerivationPath) -> Option<u32> {
        if let Some(master) = &self.identity_keys.master
            && &master.derivation_path == path
        {
            return Some(0);
        }
        self.identity_keys
            .others
            .iter()
            .position(|entry| &entry.derivation_path == path)
            .map(|i| (i + 1) as u32)
    }

    /// Add one advanced-mode key at the next index, reading its **public** key
    /// from the auth-pubkey cache. On a cache miss the next index is warmed
    /// (the key appears once the cache fills); manually added keys carry no
    /// contract bounds.
    fn add_identity_key(
        &mut self,
        key_type: KeyType,
        purpose: Purpose,
        security_level: SecurityLevel,
    ) {
        let Some(wallet_lock) = self.selected_wallet.clone() else {
            return;
        };
        let seed_hash = wallet_lock.read_recover().seed_hash();
        let network = self.app_context.network;
        let identity_index = self.identity_id_number;
        let new_key_index = self.identity_keys.others.len() as u32 + 1;

        let Ok(backend) = self.app_context.wallet_backend() else {
            return;
        };
        let cache = backend.auth_pubkey_cache().get(network, &seed_hash);
        match cache.get(network, identity_index, new_key_index) {
            Some(public_key) => {
                if let Ok(entry) = IdentityKeyEntry::from_cached_public_key(
                    public_key,
                    network,
                    identity_index,
                    new_key_index,
                    key_type,
                    purpose,
                    security_level,
                    None,
                ) {
                    self.identity_keys.others.push(entry);
                }
            }
            None => {
                // Warm enough keys to cover the new index; the chooser rebuilds
                // (and the key appears) once the cache is filled.
                self.warming_identity_keys = false;
                self.pending_warm_request = Some((seed_hash, identity_index));
            }
        }
    }
}

impl ScreenLike for AddNewIdentityScreen {
    fn refresh_on_arrival(&mut self) {
        self.asset_lock_balance.invalidate();
        self.asset_lock_fee.invalidate();
    }

    fn refresh(&mut self) {
        self.asset_lock_balance.invalidate();
        self.asset_lock_fee.invalidate();
    }

    fn display_message(&mut self, _message: &str, message_type: MessageType) {
        if matches!(message_type, MessageType::Error | MessageType::Warning) {
            let mut step = self.step.write_recover();
            *step = step_after_task_failure(*step);
        }
    }

    fn display_backend_task_error(&mut self, context: &BackendTaskContext, error: &TaskError) {
        if let Some((wallet, amount, id)) = context.asset_lock_fee_request() {
            self.asset_lock_fee.fail(wallet, amount, id, error);
            return;
        }
        if let Some((seed_hash, snapshot_generation, request_id)) =
            context.asset_lock_max_amount_request()
        {
            self.asset_lock_balance.mark_request_error(
                &seed_hash,
                snapshot_generation,
                request_id,
                error,
            );
        }
        let selected_seed_hash = self
            .selected_wallet
            .as_ref()
            .and_then(|wallet| wallet.read().ok().map(|wallet| wallet.seed_hash()));
        if self.funding_address_request_in_flight
            && context.generated_receive_address_wallet() == selected_seed_hash
        {
            self.funding_address_request_in_flight = false;
            self.funding_address_request_failed = true;
        }
    }

    fn should_suppress_backend_task_error(
        &self,
        context: &BackendTaskContext,
        _error: &TaskError,
    ) -> bool {
        context.asset_lock_fee_request().is_some()
            || context.asset_lock_max_amount_request().is_some()
    }

    fn display_task_result(&mut self, backend_task_success_result: BackendTaskSuccessResult) {
        if self.asset_lock_fee.store(&backend_task_success_result) {
            return;
        }
        match &backend_task_success_result {
            BackendTaskSuccessResult::IdentityAuthPubkeysWarmed { .. } => {
                // Cache is now warm; re-read the public keys for the current
                // selection (cache hit, no seed access).
                self.warming_identity_keys = false;
                self.ensure_correct_identity_keys();
                return;
            }
            BackendTaskSuccessResult::WalletKeyForDisplay {
                derivation_path,
                wif,
                ..
            } => {
                if let Some(key_id) = self.key_id_for_path(derivation_path) {
                    self.revealed_wifs.insert(key_id, wif.clone());
                }
                return;
            }
            BackendTaskSuccessResult::TrackedAssetLocks { seed_hash, locks } => {
                self.asset_lock_cache.store(*seed_hash, locks.clone());
                return;
            }
            BackendTaskSuccessResult::AssetLockMaxAmount {
                seed_hash,
                snapshot_generation,
                request_id,
                amount_duffs,
                observed_inputs,
                is_partial,
            } => {
                self.asset_lock_balance.store(
                    *seed_hash,
                    *snapshot_generation,
                    *request_id,
                    *amount_duffs,
                    observed_inputs.clone(),
                    *is_partial,
                );
                return;
            }
            BackendTaskSuccessResult::GeneratedReceiveAddress { seed_hash, address } => {
                // Adopt the SPV-watched deposit address only for the selected
                // wallet, so a stale result for another wallet is ignored.
                let is_ours = self
                    .selected_wallet
                    .as_ref()
                    .and_then(|w| w.read().ok())
                    .map(|w| w.seed_hash() == *seed_hash)
                    .unwrap_or(false);
                if is_ours {
                    self.funding_address_request_in_flight = false;
                    match address.parse::<Address<_>>() {
                        Ok(addr) => {
                            self.funding_address = Some(addr.assume_checked());
                            self.funding_address_request_failed = false;
                        }
                        Err(e) => {
                            self.funding_address_request_failed = true;
                            MessageBanner::set_global(
                                self.app_context.egui_ctx(),
                                "Could not prepare a deposit address. Choose a different \
                                 funding method, or try again.",
                                MessageType::Error,
                            )
                            .with_details(e);
                        }
                    }
                }
                return;
            }
            _ => {}
        }

        if let BackendTaskSuccessResult::RegisteredIdentity(qualified_identity, fee_result) =
            backend_task_success_result
        {
            self.successful_qualified_identity_id = Some(qualified_identity.identity.id());
            self.completed_fee_result = Some(fee_result);
            let mut step = self.step.write_recover();
            *step = WalletFundedScreenStep::Success;
            return;
        }

        let mut step = self.step.write_recover();
        let current_step = *step;
        match current_step {
            WalletFundedScreenStep::ChooseFundingMethod => {}
            WalletFundedScreenStep::WaitingOnFunds => {
                if let BackendTaskSuccessResult::CoreItem(
                    CoreItem::ReceivedAvailableUTXOTransaction(_, outputs),
                ) = &backend_task_success_result
                {
                    // This payment alone must be enough to spend into a funding.
                    let minimum_credits = self.deposit_minimum_credits();
                    let (next, prefill) = deposit_event_outcome(
                        current_step,
                        self.funding_address.as_ref(),
                        outputs,
                        minimum_credits,
                    );
                    // Pre-fill the amount with the fee-reserve-capped balance when
                    // the deposit lands, so the field and Create button populate.
                    if prefill.is_some() {
                        self.prefill_funding_amount = true;
                    }
                    *step = next;
                }
            }
            WalletFundedScreenStep::FundsReceived => {}
            WalletFundedScreenStep::ReadyToCreate => {}
            WalletFundedScreenStep::WaitingForAssetLock => {
                if let BackendTaskSuccessResult::CoreItem(
                    CoreItem::ReceivedAvailableUTXOTransaction(tx, _),
                ) = &backend_task_success_result
                    && let Some(TransactionPayload::AssetLockPayloadType(asset_lock_payload)) =
                        &tx.special_transaction_payload
                    && asset_lock_payload.credit_outputs.iter().any(|tx_out| {
                        let Ok(address) =
                            Address::from_script(&tx_out.script_pubkey, self.app_context.network)
                        else {
                            return false;
                        };
                        if let Some(wallet) = &self.selected_wallet {
                            let wallet = wallet.read_recover();
                            wallet.known_addresses.contains_key(&address)
                        } else {
                            false
                        }
                    })
                {
                    *step = WalletFundedScreenStep::WaitingForPlatformAcceptance;
                }
            }
            WalletFundedScreenStep::WaitingForPlatformAcceptance => {}
            WalletFundedScreenStep::Success => {}
        }
    }

    fn display_task_error(&mut self, _error: &TaskError) -> bool {
        // Flip an in-flight asset-lock fetch to a retryable state so the picker
        // shows a Retry button instead of a permanent "Loading…".
        self.asset_lock_cache.mark_loading_failed();
        false
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> AppAction {
        let ctx = ui.ctx().clone();
        let ctx = &ctx;
        let mut action = add_top_panel(
            ui,
            &self.app_context,
            vec![
                ("Identities", AppAction::OpenIdentityPicker),
                ("Create Identity", AppAction::None),
            ],
            vec![],
        );

        action |= add_left_panel(
            ui,
            &self.app_context,
            crate::ui::RootScreenType::RootScreenIdentityHub,
        );

        let mut request_asset_lock_balance = false;
        action |= island_central_panel(ui, |ui| {
            let mut inner_action = AppAction::None;

            ScrollArea::vertical().show(ui, |ui| {
                let step = {*self.step.read_recover()};
                if step == WalletFundedScreenStep::Success {
                    inner_action |= self.show_success(ui);
                    return;
                }
                ui.add_space(10.0);

                // Heading with checkbox on the same line
                ui.horizontal(|ui| {
                    ui.heading("Follow these steps to create your identity.");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.checkbox(&mut self.show_advanced_options, "Show Advanced Options");
                    });
                });
                ui.add_space(15.0);

                let mut step_number = 1;

                if self.render_wallet_selection(ui) {
                    // We had more than 1 wallet
                    step_number += 1;
                }

                if self.selected_wallet.is_none() {
                    ui.add_space(10.0);
                    ui.colored_label(
                        DashColors::WARNING,
                        "You need a wallet before you can create an identity.",
                    );
                    ui.add_space(8.0);
                    if ui.button("Set up a wallet").clicked() {
                        inner_action |= AppAction::SetMainScreenThenGoToMainScreen(
                            crate::ui::RootScreenType::RootScreenWalletsBalances,
                        );
                    }
                    return;
                };

                // Check if wallet needs unlocking
                let wallet = self
                    .selected_wallet
                    .as_ref()
                    .expect("invariant: selected_wallet checked Some above");

                // Try to open wallet without password if it doesn't use one
                if !self.wallet_open_attempted {
                    if let Err(e) = try_open_wallet_no_password(&self.app_context, wallet) {
                        MessageBanner::set_global(ui.ctx(), &e, MessageType::Error)
                            .disable_auto_dismiss();
                    }
                    self.wallet_open_attempted = true;
                }

                // If wallet needs password unlock
                if wallet_needs_unlock(wallet) {
                    // Show message and button to unlock
                    ui.add_space(10.0);
                    ui.colored_label(
                        Color32::from_rgb(200, 150, 50),
                        "Wallet is locked. Please unlock to continue.",
                    );
                    ui.add_space(8.0);
                    if ui.button("Unlock Wallet").clicked() {
                        self.wallet_unlock_popup.open();
                    }
                    return;
                }

                // Only show identity index and key selection in advanced mode
                if self.show_advanced_options {
                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(10.0);

                    // Display the heading with an info icon that shows a tooltip on hover
                    ui.horizontal(|ui| {
                        let wallet_guard = self
                            .selected_wallet
                            .as_ref()
                            .expect("invariant: selected_wallet checked Some above");
                        let wallet = wallet_guard.read_recover();
                        if wallet.identities.is_empty() {
                            ui.heading(format!(
                                "{}. Choose an identity index for the wallet. Leaving this 0 is recommended.",
                                step_number
                            ));
                        } else {
                            ui.heading(format!(
                                "{}. Choose an identity index for the wallet. Leaving this {} is recommended.",
                                step_number,
                                self.next_identity_id(),
                            ));
                        }


                        // Create info icon button with tooltip
                        let response = crate::ui::helpers::info_icon_button(ui, "The identity index is an internal reference within the wallet. The wallet's seed phrase can always be used to recover any identity, including this one, by using the same index.");

                        // Check if the label was clicked
                        if response.clicked() {
                            self.show_pop_up_info = Some("The identity index is an internal reference within the wallet. The wallet's seed phrase can always be used to recover any identity, including this one, by using the same index.".to_string());
                        }
                    });

                    step_number += 1;

                    ui.add_space(8.0);

                    self.render_identity_index_input(ui);

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(10.0);

                    // Display the heading with an info icon that shows a tooltip on hover
                    ui.horizontal(|ui| {
                        ui.heading(format!(
                            "{}. Choose what keys you want to add to this new identity.",
                            step_number
                        ));

                        // Create info icon button with tooltip
                        let response = crate::ui::helpers::info_icon_button(ui, "Keys allow an identity to perform actions on the Blockchain. They are contained in your wallet and allow you to prove that the action you are making is really coming from yourself.");

                        // Check if the label was clicked
                        if response.clicked() {
                            self.show_pop_up_info = Some("Keys allow an identity to perform actions on the Blockchain. They are contained in your wallet and allow you to prove that the action you are making is really coming from yourself.".to_string());
                        }
                    });

                    step_number += 1;

                    ui.add_space(8.0);

                    self.render_key_selection(ui);
                }

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(10.0);

                // Fund-first (design-spec §B.10): the funding method chooser is the
                // first everyday-facing step.
                ui.heading(
                    format!("{}. Choose your funding method.", step_number).as_str()
                );
                step_number += 1;

                ui.add_space(10.0);
                self.render_funding_method(ui);
                ui.add_space(10.0);
                ui.separator();

                // Extract the funding method from the RwLock to minimize borrow scope
                let funding_method = *self.funding_method.read_recover();

                if funding_method == FundingMethod::NoSelection {
                    return;
                }

                match funding_method {
                    FundingMethod::NoSelection => (),
                    FundingMethod::UseUnusedAssetLock => {
                        inner_action |= self.render_ui_by_using_unused_asset_lock(ui, step_number);
                    },
                    FundingMethod::UseWalletBalance => {
                        request_asset_lock_balance = true;
                        inner_action |= self.render_ui_by_using_unused_balance(ui, step_number);
                    },
                    FundingMethod::UsePlatformAddress => {
                        inner_action |= self.render_ui_by_platform_address(ui, step_number);
                    },
                    FundingMethod::ReceiveDeposit => {
                        request_asset_lock_balance = true;
                        inner_action |= self.render_ui_by_receive_deposit(ui, step_number);
                    },
                }
            });
            inner_action
        });

        // Show the info popup if requested
        if let Some(show_pop_up_info_text) = self.show_pop_up_info.clone() {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    let mut popup = InfoPopup::new(
                        egui::Id::unique("create_identity_info_popup"),
                        "Identity Information",
                        &show_pop_up_info_text,
                    );
                    if popup.show(ui).inner {
                        self.show_pop_up_info = None;
                    }
                });
        }

        // Show wallet unlock popup if open
        if self.wallet_unlock_popup.is_open()
            && let Some(wallet) = &self.selected_wallet
        {
            let result = self
                .wallet_unlock_popup
                .show(ctx, wallet, &self.app_context);
            if result == WalletUnlockResult::Unlocked {
                // Wallet was unlocked, update dependencies
                self.update_wallet(wallet.clone());
            }
        }

        if can_append_concurrent_backend_tasks(&action) {
            // Drain the queued end-of-frame backend reads into one concurrent
            // batch so none clobbers another.
            let mut pending_tasks: Vec<BackendTask> = Vec::new();

            // Auth-pubkey cache warm (cold-cache cover for the chooser, RK-2). One
            // in-flight at a time via `warming_identity_keys`.
            if let Some((seed_hash, identity_index)) = self.pending_warm_request.take() {
                // Warm at least the default range, plus a margin for any
                // advanced-mode keys already added beyond it.
                let key_count = self
                    .default_key_count()
                    .max(self.identity_keys.others.len() as u32 + 2);
                pending_tasks.push(BackendTask::WalletTask(
                    WalletTask::WarmIdentityAuthPubkeys {
                        seed_hash,
                        identity_index,
                        key_count,
                    },
                ));
            }

            // "Show WIF" derivation (advanced mode); the seed is fetched
            // just-in-time in the backend and only the WIF returns.
            if let Some((_key_id, derivation_path)) = self.pending_wif_request.take()
                && let Some(wallet) = &self.selected_wallet
            {
                let seed_hash = wallet.read_recover().seed_hash();
                pending_tasks.push(BackendTask::WalletTask(WalletTask::DeriveKeyForDisplay {
                    seed_hash,
                    derivation_path,
                }));
            }

            // Fetch the selected wallet's tracked asset locks once (off the UI
            // thread) so the funding-method gate and the picker can read them.
            if let Some(wallet) = &self.selected_wallet {
                let seed_hash = wallet.read_recover().seed_hash();
                if let Some(task) = self.asset_lock_cache.ensure_requested(seed_hash) {
                    pending_tasks.push(task);
                }
            }

            if request_asset_lock_balance
                && let Some(seed_hash) = self
                    .selected_wallet
                    .as_ref()
                    .and_then(|wallet| wallet.read().ok().map(|wallet| wallet.seed_hash()))
            {
                pending_tasks.extend(
                    self.asset_lock_fee
                        .ensure_requested(self.funding_fee_key(seed_hash)),
                );
                let (snapshot_generation, input_state, utxo_revision) =
                    self.app_context.asset_lock_probe_snapshot(&seed_hash);
                if let Some(task) = self.asset_lock_balance.ensure_requested(
                    seed_hash,
                    snapshot_generation,
                    input_state,
                    utxo_revision,
                ) {
                    pending_tasks.push(task);
                }
            }

            // Derive the "Receive a new deposit" address off the UI thread; the QR
            // view queues this when it has no address yet.
            if let Some(seed_hash) = self.pending_funding_address_request.take() {
                self.funding_address_request_in_flight = true;
                pending_tasks.push(BackendTask::WalletTask(
                    WalletTask::GenerateReceiveAddress { seed_hash },
                ));
            }

            action = append_concurrent_backend_tasks(action, pending_tasks);
        }

        action
    }
}

#[cfg(test)]
mod funding_method_tests {
    use super::*;
    use crate::context::test_support::{test_app_context, test_app_context_for_network};
    use crate::model::amount::DASH_DECIMAL_PLACES;
    use crate::ui::Screen;
    use crate::wallet_backend::AssetLockInputState;
    use dash_sdk::dpp::dashcore::{Network, OutPoint, Txid};

    fn different_asset_lock_inputs(seed_byte: u8) -> AssetLockInputState {
        AssetLockInputState::from_inputs([(
            OutPoint::new(Txid::from_byte_array([seed_byte; 32]), 0),
            1,
        )])
    }

    fn wallet_balance_screen(
        seed_byte: u8,
    ) -> (AddNewIdentityScreen, WalletSeedHash, tempfile::TempDir) {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let app_context = test_app_context(temp_dir.path());
        let seed =
            crate::test_support::keys::labelled_seed("add_new_identity", u64::from(seed_byte));
        let wallet = Arc::new(RwLock::new(
            Wallet::new_from_seed(seed, Network::Testnet, None, None).expect("wallet"),
        ));
        let seed_hash = wallet.read_recover().seed_hash();
        let master = IdentityKeyEntry::from_seed(
            &wallet.read_recover(),
            &seed,
            Network::Testnet,
            0,
            0,
            KeyType::ECDSA_HASH160,
            Purpose::AUTHENTICATION,
            SecurityLevel::MASTER,
            None,
        )
        .expect("master identity key");
        let mut screen = AddNewIdentityScreen::new(&app_context);
        screen.selected_wallet = Some(wallet);
        screen.identity_keys = IdentityKeySpecs::new(Some(master), Vec::new());
        screen.funding_amount = Some(Amount::new(CREDITS_PER_DUFF, DASH_DECIMAL_PLACES));
        (screen, seed_hash, temp_dir)
    }

    /// The picker shows the balance the chosen funding method draws on: a
    /// wallet funding from a Platform address reads its Platform funds, not
    /// its Core funds.
    #[test]
    fn wallet_picker_counts_platform_funds_when_funding_from_a_platform_address() {
        use egui_kittest::{Harness, kittest::Queryable};
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let app_context = test_app_context(temp_dir.path());
        let mut wallets = Vec::new();
        for (seed_byte, alias) in [(0x63, "Alpha"), (0x64, "Beta")] {
            let wallet = Wallet::new_from_seed(
                crate::test_support::keys::labelled_seed("add_new_identity", seed_byte),
                Network::Testnet,
                Some(alias.to_string()),
                None,
            )
            .expect("wallet");
            let seed_hash = wallet.seed_hash();
            let wallet = Arc::new(RwLock::new(wallet));
            app_context
                .wallet_context()
                .insert_test_wallet(seed_hash, wallet.clone());
            wallets.push((seed_hash, wallet));
        }
        app_context.has_wallet.store(true, Ordering::Relaxed);
        app_context
            .platform_balances
            .lock()
            .expect("platform balances")
            .insert(wallets[0].0, 30_000_000);
        let mut screen = AddNewIdentityScreen::new(&app_context);
        screen.selected_wallet = Some(wallets[0].1.clone());
        *screen.funding_method.write().expect("funding method lock") =
            FundingMethod::UsePlatformAddress;
        screen.user_chose_funding_method = true;

        let mut harness = Harness::builder()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_ui(|ui| {
                screen.ui(ui);
            });
        harness.run_steps(2);

        assert!(
            harness.query_by_value("HD: Alpha — 0.3000 DASH").is_some(),
            "the closed picker must show the wallet's Platform funds"
        );
    }

    #[test]
    fn wallet_funding_displays_the_amount_specific_core_fee_before_submission() {
        use egui_kittest::{Harness, kittest::Queryable};
        let (mut screen, seed_hash, _temp_dir) = wallet_balance_screen(0x61);
        set_funding_duffs(&mut screen, 1_000_000);
        let mut ready = false;
        {
            let mut harness =
                Harness::builder().build_ui(|ui| ready = screen.show_funding_fees(ui, seed_hash));
            harness.run_steps(2);
            assert!(
                harness
                    .query_by_label("Checking the Core transaction fee…")
                    .is_some()
            );
        }
        assert!(!ready);
        let key = screen.funding_fee_key(seed_hash).expect("positive amount");
        screen.asset_lock_fee.seed(key, 27_800);
        {
            let mut harness =
                Harness::builder().build_ui(|ui| ready = screen.show_funding_fees(ui, seed_hash));
            harness.run_steps(2);
            let fee = crate::model::fee_estimation::format_duffs_as_dash(27_800);
            assert!(
                harness
                    .query_by_label(&format!(
                        "Core transaction fee paid from your wallet: {fee}."
                    ))
                    .is_some()
            );
        }
        assert!(ready);
        set_funding_duffs(&mut screen, 1_000_001);
        assert!(
            screen
                .asset_lock_fee
                .get(&screen.funding_fee_key(seed_hash).expect("edited amount"))
                .is_none()
        );
    }

    fn asset_lock_request_id(task: Option<BackendTask>) -> u64 {
        match task {
            Some(BackendTask::WalletTask(WalletTask::GetAssetLockMaxAmount {
                request_id, ..
            })) => request_id,
            other => panic!("expected asset-lock maximum request, got {other:?}"),
        }
    }

    /// Render the list of existing funding transactions, click its only
    /// "Select", and report which of `texts` the list showed.
    fn select_only_existing_funding(
        screen: &mut AddNewIdentityScreen,
        texts: &[&str],
    ) -> Vec<bool> {
        use egui_kittest::{Harness, kittest::Queryable};
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_ui(|ui| {
                screen.render_ui_by_using_unused_asset_lock(ui, 1);
            });
        harness.run_steps(2);
        harness.get_by_label("Select").click();
        harness.run_steps(2);
        texts
            .iter()
            .map(|text| harness.query_by_label_contains(text).is_some())
            .collect()
    }

    const NO_FUNDING_LARGE_ENOUGH: &str = "Nothing listed here is large enough to cover the \
        network fee. Use a different funding method, or add more Dash to your wallet first.";

    fn funding_too_small(minimum_duffs: u64) -> String {
        format!(
            "This funding is too small to cover the network fee of {}. Choose a \
             larger one, or use a different funding method.",
            crate::model::fee_estimation::format_duffs_as_dash(minimum_duffs)
        )
    }

    /// The fee the network takes for a new identity grows with its keys, so
    /// the same funding transaction can be enough for one key and not for two.
    #[test]
    fn existing_funding_below_the_network_fee_cannot_be_selected() {
        use crate::model::asset_lock::confirmed_funding_for_test;
        let (mut screen, seed_hash, _temp_dir) = wallet_balance_screen(0x52);
        let one_key_minimum = screen.minimum_creation_duffs().expect("the network fee");
        let funding = confirmed_funding_for_test(1, one_key_minimum);
        screen
            .asset_lock_cache
            .store(seed_hash, vec![funding.clone()]);

        let another_key = screen.identity_keys.master.clone().expect("master key");
        screen.identity_keys.others.push(another_key);
        let two_key_minimum = screen.minimum_creation_duffs().expect("the network fee");
        assert!(two_key_minimum > one_key_minimum);
        let reason = funding_too_small(two_key_minimum);
        let shown = select_only_existing_funding(&mut screen, &[&reason, NO_FUNDING_LARGE_ENOUGH]);
        assert_eq!(
            screen.funding_asset_lock, None,
            "a funding transaction below the network fee must not be selectable"
        );
        assert_eq!(
            shown,
            [true, true],
            "the entry says why, and a list with nothing usable says what to do instead"
        );

        screen.identity_keys.others.clear();
        let shown = select_only_existing_funding(&mut screen, &[&reason, NO_FUNDING_LARGE_ENOUGH]);
        assert_eq!(
            screen.funding_asset_lock,
            Some(funding.out_point),
            "a funding transaction that covers the network fee stays selectable"
        );
        assert_eq!(shown, [false, false]);
    }

    /// Adding a key raises the fee, so a funding chosen before can stop being
    /// enough. It must not stay chosen, or "Create Identity" would send it.
    #[test]
    fn chosen_funding_is_dropped_when_more_keys_make_it_too_small() {
        use crate::model::asset_lock::confirmed_funding_for_test;
        let (mut screen, seed_hash, _temp_dir) = wallet_balance_screen(0x53);
        let one_key_minimum = screen.minimum_creation_duffs().expect("the network fee");
        let funding = confirmed_funding_for_test(1, one_key_minimum);
        screen
            .asset_lock_cache
            .store(seed_hash, vec![funding.clone()]);
        select_only_existing_funding(&mut screen, &[]);
        assert_eq!(screen.funding_asset_lock, Some(funding.out_point));

        let another_key = screen.identity_keys.master.clone().expect("master key");
        screen.identity_keys.others.push(another_key);
        let shown = select_only_existing_funding(&mut screen, &["Selected"]);
        assert_eq!(
            screen.funding_asset_lock, None,
            "a chosen funding that no longer covers the network fee must be dropped"
        );
        assert_eq!(shown, [false], "it must not be shown as selected either");
    }

    #[test]
    fn receive_deposit_dispatch_rejects_amount_above_deposit_address_balance() {
        const DEPOSIT_ADDRESS_DUFFS: u64 = 10_000_000;
        const REQUESTED_DUFFS: u64 = 20_000_000;
        const WALLET_CEILING_DUFFS: u64 = 100_000_000;

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let app_context = test_app_context(temp_dir.path());
        let seed = crate::test_support::keys::seed();
        let wallet = Arc::new(RwLock::new(
            Wallet::new_from_seed(seed, Network::Testnet, None, None).expect("wallet"),
        ));
        let seed_hash = wallet.read_recover().seed_hash();
        let master = IdentityKeyEntry::from_seed(
            &wallet.read_recover(),
            &seed,
            Network::Testnet,
            0,
            0,
            KeyType::ECDSA_HASH160,
            Purpose::AUTHENTICATION,
            SecurityLevel::MASTER,
            None,
        )
        .expect("master identity key");
        let mut screen = AddNewIdentityScreen::new(&app_context);
        screen.selected_wallet = Some(wallet);
        screen.identity_keys = IdentityKeySpecs::new(Some(master), Vec::new());
        screen.funding_address_balance_duffs = DEPOSIT_ADDRESS_DUFFS;
        screen.funding_amount = Some(Amount::new(
            REQUESTED_DUFFS * CREDITS_PER_DUFF,
            DASH_DECIMAL_PLACES,
        ));
        let (generation, final_funds, revision) = app_context.asset_lock_probe_snapshot(&seed_hash);
        let request_id = asset_lock_request_id(screen.asset_lock_balance.ensure_requested(
            seed_hash,
            generation,
            final_funds.clone(),
            revision,
        ));
        screen.asset_lock_balance.store(
            seed_hash,
            generation,
            request_id,
            WALLET_CEILING_DUFFS,
            final_funds,
            false,
        );

        assert!(matches!(
            screen.register_identity_clicked(FundingMethod::ReceiveDeposit),
            AppAction::None
        ));
    }

    #[test]
    fn register_identity_dispatch_rejects_quote_for_stale_utxo_composition() {
        let (mut screen, seed_hash, _temp_dir) = wallet_balance_screen(0x35);
        let (_, current_final_funds, current_revision) =
            screen.app_context.asset_lock_probe_snapshot(&seed_hash);
        let stale_inputs = different_asset_lock_inputs(0x35);

        let request_id = asset_lock_request_id(screen.asset_lock_balance.ensure_requested(
            seed_hash,
            7,
            current_final_funds,
            current_revision,
        ));
        screen
            .asset_lock_balance
            .store(seed_hash, 7, request_id, 10_000_000, stale_inputs, false);

        assert!(matches!(
            screen.register_identity_clicked(FundingMethod::UseWalletBalance),
            AppAction::None
        ));
        let ctx = screen.app_context.egui_ctx();
        assert!(MessageBanner::has_global(ctx));
        MessageBanner::clear_global_message(
            ctx,
            "Your wallet's available amount is still being checked. Wait a moment and try again.",
        );
        assert!(
            !MessageBanner::has_global(ctx),
            "stale composition must surface the loading warning rather than dispatch"
        );
    }

    #[test]
    fn register_identity_dispatch_distinguishes_failed_probe_from_loading() {
        let (mut screen, seed_hash, _temp_dir) = wallet_balance_screen(0x36);
        let ctx = screen.app_context.egui_ctx().clone();
        let (generation, final_funds, revision) =
            screen.app_context.asset_lock_probe_snapshot(&seed_hash);
        let request_id = asset_lock_request_id(screen.asset_lock_balance.ensure_requested(
            seed_hash,
            generation,
            final_funds,
            revision,
        ));

        assert!(matches!(
            screen.register_identity_clicked(FundingMethod::UseWalletBalance),
            AppAction::None
        ));
        assert!(MessageBanner::has_global(&ctx));
        MessageBanner::clear_global_message(
            &ctx,
            "Your wallet's available amount is still being checked. Wait a moment and try again.",
        );
        assert!(
            !MessageBanner::has_global(&ctx),
            "loading dispatch must use the loading-specific warning"
        );

        screen
            .asset_lock_balance
            .mark_loading_failed(&seed_hash, generation, request_id);
        assert!(screen.asset_lock_balance.is_failed(&seed_hash));

        assert!(matches!(
            screen.register_identity_clicked(FundingMethod::UseWalletBalance),
            AppAction::None
        ));
        assert!(MessageBanner::has_global(&ctx));
        MessageBanner::clear_global_message(
            &ctx,
            "The available amount could not be checked. Use Retry and try again.",
        );
        assert!(
            !MessageBanner::has_global(&ctx),
            "failed dispatch must use the failed-specific retry warning"
        );
    }

    #[test]
    fn network_switch_and_refresh_invalidate_asset_lock_balance() {
        let seed_33 = crate::test_support::keys::seed();
        let old_dir = tempfile::tempdir().expect("old context dir");
        let new_dir = tempfile::tempdir().expect("new context dir");
        let old_context = test_app_context(old_dir.path());
        let new_context = test_app_context_for_network(new_dir.path(), Network::Mainnet);
        let wallet = Arc::new(RwLock::new(
            Wallet::new_from_seed(seed_33, Network::Testnet, None, None).expect("wallet"),
        ));
        let seed_hash = wallet.read_recover().seed_hash();
        let mut screen = AddNewIdentityScreen::new(&old_context);
        screen.selected_wallet = Some(wallet);
        let request_id = asset_lock_request_id(screen.asset_lock_balance.ensure_requested(
            seed_hash,
            7,
            AssetLockInputState::default(),
            1,
        ));
        screen.asset_lock_balance.store(
            seed_hash,
            7,
            request_id,
            900,
            AssetLockInputState::default(),
            false,
        );

        let mut screen = Screen::AddNewIdentityScreen(screen);
        screen.change_context(new_context.clone());
        let Screen::AddNewIdentityScreen(mut screen) = screen else {
            panic!("screen variant changed");
        };
        assert!(Arc::ptr_eq(&screen.app_context, &new_context));
        assert_eq!(screen.app_context.network(), Network::Mainnet);
        assert!(screen.selected_wallet.is_none());
        assert_eq!(screen.asset_lock_balance.get(&seed_hash), None);

        let request_id = asset_lock_request_id(screen.asset_lock_balance.ensure_requested(
            seed_hash,
            8,
            AssetLockInputState::default(),
            1,
        ));
        screen.asset_lock_balance.store(
            seed_hash,
            8,
            request_id,
            800,
            AssetLockInputState::default(),
            false,
        );
        screen.refresh_on_arrival();
        assert_eq!(screen.asset_lock_balance.get(&seed_hash), None);

        let request_id = asset_lock_request_id(screen.asset_lock_balance.ensure_requested(
            seed_hash,
            9,
            AssetLockInputState::default(),
            1,
        ));
        screen.asset_lock_balance.store(
            seed_hash,
            9,
            request_id,
            700,
            AssetLockInputState::default(),
            false,
        );
        screen.refresh();
        assert_eq!(screen.asset_lock_balance.get(&seed_hash), None);
    }

    /// With only the master key, the network takes 0.002085 DASH from the
    /// funding of a new identity, and the form keeps the same amount in reserve.
    const ONE_KEY_FEE_DUFFS: u64 = 208_500;
    const AMOUNT_FIELD: &str = "Amount (DASH):";
    const NOT_ENOUGH_DASH: &str = "does not have enough Dash";

    /// A wallet-balance form whose wallet can build at most `ceiling_duffs`.
    fn wallet_form_with_ceiling(
        seed_byte: u8,
        ceiling_duffs: u64,
    ) -> (AddNewIdentityScreen, tempfile::TempDir) {
        let (mut screen, seed_hash, temp_dir) = wallet_balance_screen(seed_byte);
        *screen.funding_method.write_recover() = FundingMethod::UseWalletBalance;
        let (generation, inputs, revision) =
            screen.app_context.asset_lock_probe_snapshot(&seed_hash);
        let request_id = asset_lock_request_id(screen.asset_lock_balance.ensure_requested(
            seed_hash,
            generation,
            inputs.clone(),
            revision,
        ));
        screen.asset_lock_balance.store(
            seed_hash,
            generation,
            request_id,
            ceiling_duffs,
            inputs,
            false,
        );
        (screen, temp_dir)
    }

    /// Render one funding step and report whether a label containing `text`
    /// is on it.
    fn step_shows(
        screen: &mut AddNewIdentityScreen,
        render: fn(&mut AddNewIdentityScreen, &mut egui::Ui) -> AppAction,
        text: &str,
    ) -> bool {
        use egui_kittest::{Harness, kittest::Queryable};
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_ui(|ui| {
                render(screen, ui);
            });
        harness.run_steps(2);
        harness.query_by_label_contains(text).is_some()
    }

    fn wallet_step(screen: &mut AddNewIdentityScreen, ui: &mut egui::Ui) -> AppAction {
        screen.render_ui_by_using_unused_balance(ui, 1)
    }

    fn deposit_step(screen: &mut AddNewIdentityScreen, ui: &mut egui::Ui) -> AppAction {
        screen.render_ui_by_receive_deposit(ui, 1)
    }

    fn set_funding_duffs(screen: &mut AddNewIdentityScreen, duffs: u64) {
        screen.funding_amount = Some(Amount::new(duffs * CREDITS_PER_DUFF, DASH_DECIMAL_PLACES));
    }

    /// A wallet that can build 0.003 DASH used to be offered 0.000915 DASH as
    /// Max — less than the network takes for creating the identity.
    #[test]
    fn no_amount_is_offered_when_the_wallet_cannot_cover_the_creation_fee() {
        let (mut screen, _temp_dir) = wallet_form_with_ceiling(0x61, 300_000);
        screen.prefill_funding_amount = true;

        assert!(
            step_shows(&mut screen, wallet_step, NOT_ENOUGH_DASH),
            "the wallet must be reported as too small to create an identity from"
        );
        assert!(
            step_shows(
                &mut screen,
                wallet_step,
                "A deposit of 0.004399 DASH in one payment can cover the funding and its Core fee."
            ),
            "the amount to add must leave a funding the network accepts"
        );
        assert!(!step_shows(&mut screen, wallet_step, AMOUNT_FIELD));
    }

    #[test]
    fn form_states_the_smallest_amount_it_accepts() {
        let (mut screen, _temp_dir) = wallet_form_with_ceiling(0x62, 10_000_000);
        assert!(step_shows(
            &mut screen,
            wallet_step,
            "The network fee is taken from this amount, so it must be at least 0.002085 DASH."
        ));
    }

    /// Every key the identity starts with raises the fee the network takes.
    #[test]
    fn smallest_amount_follows_the_number_of_keys() {
        let (mut screen, _temp_dir) = wallet_form_with_ceiling(0x63, 10_000_000);
        let master = screen.identity_keys.master.clone().expect("master key");
        screen.identity_keys = IdentityKeySpecs::new(Some(master.clone()), vec![master]);
        assert!(step_shows(
            &mut screen,
            wallet_step,
            "The network fee is taken from this amount, so it must be at least 0.00215 DASH."
        ));
    }

    #[test]
    fn register_identity_dispatch_refuses_an_amount_below_the_network_fee() {
        let (mut screen, _temp_dir) = wallet_form_with_ceiling(0x64, 10_000_000);
        set_funding_duffs(&mut screen, ONE_KEY_FEE_DUFFS - 1);

        let action = screen.register_identity_clicked(FundingMethod::UseWalletBalance);

        assert!(
            matches!(action, AppAction::None),
            "expected no dispatch, got {action:?}"
        );
        assert_eq!(
            crate::ui::components::message_banner::global_banner_texts(
                screen.app_context.egui_ctx()
            ),
            vec![
                "This amount is too small to cover the network fee. \
                 Enter at least 0.002085 DASH and try again."
                    .to_string()
            ]
        );
    }

    /// While another transaction from the wallet is in progress, the wallet
    /// refuses both the available amount and the Core fee. The amount stays
    /// editable, the form says to wait instead of offering a retry or a lower
    /// amount, and Create Identity stays off. Once the transaction ends, the
    /// fee is checked again and Create Identity sends the registration.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_identity_waits_for_another_transaction_from_the_wallet() {
        use egui_kittest::kittest::{NodeT, Queryable};
        const CREATE: &str = "Create Identity";
        let (mut screen, seed_hash, _temp_dir) = wallet_balance_screen(0x67);
        *screen.funding_method.write_recover() = FundingMethod::UseWalletBalance;
        let (sender, _receiver) = tokio::sync::mpsc::channel(16);
        screen
            .app_context
            .ensure_wallet_backend(crate::utils::egui_mpsc::SenderAsync::new(
                sender,
                screen.app_context.egui_ctx().clone(),
            ))
            .await
            .expect("offline wallet");
        let backend = screen.app_context.wallet_backend().expect("wallet backend");
        let other_transaction = backend.begin_core_spend_for_test(&seed_hash);

        let (generation, inputs, revision) =
            screen.app_context.asset_lock_probe_snapshot(&seed_hash);
        let request_id = asset_lock_request_id(
            screen
                .asset_lock_balance
                .ensure_requested(seed_hash, generation, inputs, revision),
        );
        screen.asset_lock_balance.mark_request_error(
            &seed_hash,
            generation,
            request_id,
            &TaskError::SpendInProgress,
        );

        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_ui_state(
                |ui, (screen, action): &mut (AddNewIdentityScreen, AppAction)| {
                    let rendered = wallet_step(screen, ui);
                    if !matches!(rendered, AppAction::None) {
                        *action = rendered;
                    }
                },
                (screen, AppAction::None),
            );
        // The amount field starts empty; enter the amount once it is shown.
        harness.run_steps(2);
        let screen = &mut harness.state_mut().0;
        set_funding_duffs(screen, ONE_KEY_FEE_DUFFS);
        let fee_check = screen
            .asset_lock_fee
            .ensure_requested(screen.funding_fee_key(seed_hash))
            .expect("the form must ask for the Core fee");
        screen.display_backend_task_error(
            &BackendTaskContext::for_dispatch_on(&fee_check, Network::Testnet),
            &TaskError::SpendInProgress,
        );
        harness.run_steps(2);
        let create_enabled = |harness: &egui_kittest::Harness<'_, _>| {
            !harness.get_by_label(CREATE).accesskit_node().is_disabled()
        };
        assert!(
            harness
                .query_by_label(crate::model::spend_limit::SPEND_IN_PROGRESS_MESSAGE)
                .is_some()
        );
        assert!(
            harness
                .query_by_label(crate::model::spend_limit::FEE_CHECK_WAITS_FOR_SPEND_MESSAGE)
                .is_some(),
            "the fee line must say to wait for the other transaction"
        );
        assert!(
            harness
                .query_by_label_contains("The network fee is taken from this amount")
                .is_some(),
            "the amount field must stay usable"
        );
        assert!(
            harness
                .query_by_label_contains("could not be checked")
                .is_none()
        );
        assert!(
            harness.query_by_label("Retry fee check").is_none(),
            "retrying cannot help while the transaction is in progress"
        );
        assert!(!create_enabled(&harness), "no registration without a fee");
        harness.get_by_label(CREATE).click();
        harness.run_steps(2);
        assert!(matches!(harness.state().1, AppAction::None));

        drop(other_transaction);
        let screen = &mut harness.state_mut().0;
        let (generation, inputs, revision) =
            screen.app_context.asset_lock_probe_snapshot(&seed_hash);
        let request_id = asset_lock_request_id(screen.asset_lock_balance.ensure_requested(
            seed_hash,
            generation,
            inputs.clone(),
            revision,
        ));
        screen.asset_lock_balance.store(
            seed_hash,
            generation,
            request_id,
            10_000_000,
            inputs.clone(),
            false,
        );
        let Some(BackendTask::WalletTask(WalletTask::GetAssetLockFee {
            lock_amount_duffs,
            request_id,
            ..
        })) = screen
            .asset_lock_fee
            .ensure_requested(screen.funding_fee_key(seed_hash))
        else {
            panic!("the fee must be checked again once the transaction ends");
        };
        screen.display_task_result(BackendTaskSuccessResult::AssetLockFee {
            seed_hash,
            lock_amount_duffs,
            request_id,
            fee_duffs: 27_800,
            observed_inputs: inputs,
        });
        harness.run_steps(2);
        assert!(create_enabled(&harness), "the fee is known again");
        harness.get_by_label(CREATE).click();
        harness.run_steps(2);
        assert!(
            matches!(harness.state().1, AppAction::BackendTask(_)),
            "expected a dispatched registration, got {:?}",
            harness.state().1
        );
    }

    /// A busy wallet has no Max, but the deposit's bound still holds: the
    /// registration handler caps a deposit-funded amount at what the deposit
    /// address holds, so other wallet funds are never drawn in.
    #[test]
    fn a_deposit_funded_amount_stays_capped_while_another_transaction_is_in_progress() {
        const DEPOSIT_DUFFS: u64 = 1_000_000;
        let (mut screen, seed_hash, _temp_dir) = wallet_balance_screen(0x68);
        *screen.funding_method.write_recover() = FundingMethod::ReceiveDeposit;
        screen.funding_address_balance_duffs = DEPOSIT_DUFFS;
        let (generation, inputs, revision) =
            screen.app_context.asset_lock_probe_snapshot(&seed_hash);
        let request_id = asset_lock_request_id(
            screen
                .asset_lock_balance
                .ensure_requested(seed_hash, generation, inputs, revision),
        );
        screen.asset_lock_balance.mark_request_error(
            &seed_hash,
            generation,
            request_id,
            &TaskError::SpendInProgress,
        );

        set_funding_duffs(&mut screen, DEPOSIT_DUFFS + 1);
        let action = screen.register_identity_clicked(FundingMethod::ReceiveDeposit);
        assert!(
            matches!(action, AppAction::None),
            "an amount above the deposit must be refused, got {action:?}"
        );

        set_funding_duffs(&mut screen, ONE_KEY_FEE_DUFFS);
        let action = screen.register_identity_clicked(FundingMethod::ReceiveDeposit);
        assert!(
            matches!(action, AppAction::BackendTask(_)),
            "an amount within the deposit is dispatched, got {action:?}"
        );
    }

    /// The network accepts a funding equal to its fee, so the form must too.
    #[test]
    fn register_identity_dispatch_accepts_an_amount_equal_to_the_network_fee() {
        let (mut screen, _temp_dir) = wallet_form_with_ceiling(0x65, 10_000_000);
        set_funding_duffs(&mut screen, ONE_KEY_FEE_DUFFS);

        let action = screen.register_identity_clicked(FundingMethod::UseWalletBalance);

        assert!(
            matches!(action, AppAction::BackendTask(_)),
            "expected a dispatched registration, got {action:?}"
        );
    }

    /// An amount above what a small wallet can send used to be answered with
    /// "You can transfer up to 0.000915 DASH" — a suggestion the network refuses.
    #[test]
    fn register_identity_dispatch_never_suggests_an_amount_the_network_refuses() {
        let (mut screen, _temp_dir) = wallet_form_with_ceiling(0x66, 300_000);
        set_funding_duffs(&mut screen, ONE_KEY_FEE_DUFFS);

        let action = screen.register_identity_clicked(FundingMethod::UseWalletBalance);

        assert!(
            matches!(action, AppAction::None),
            "expected no dispatch, got {action:?}"
        );
        assert_eq!(
            crate::ui::components::message_banner::global_banner_texts(
                screen.app_context.egui_ctx()
            ),
            vec![FUNDING_FEE_NOT_COVERED.to_string()]
        );
    }

    /// A deposit-funded screen showing its deposit address.
    fn deposit_screen(seed_byte: u8) -> (AddNewIdentityScreen, Address, tempfile::TempDir) {
        use dash_sdk::dpp::dashcore::PubkeyHash;
        use dash_sdk::dpp::dashcore::address::Payload;

        let (mut screen, _seed_hash, temp_dir) = wallet_balance_screen(seed_byte);
        *screen.funding_method.write_recover() = FundingMethod::ReceiveDeposit;
        let address = Address::new(
            Network::Testnet,
            Payload::PubkeyHash(PubkeyHash::from_byte_array([seed_byte; 20])),
        );
        screen.funding_address = Some(address.clone());
        *screen.step.write_recover() = WalletFundedScreenStep::WaitingOnFunds;
        (screen, address, temp_dir)
    }

    /// The deposit request used to ask for 0.0021 DASH, which leaves nothing
    /// to send once the reserve is kept back.
    #[test]
    fn deposit_request_asks_for_enough_to_leave_a_funding_the_network_accepts() {
        let (mut screen, _address, _temp_dir) = deposit_screen(0x67);
        assert!(step_shows(
            &mut screen,
            deposit_step,
            "Send at least 0.0044 DASH to this address to fund your identity."
        ));
    }

    /// A payment of `duffs` arriving at `address`.
    fn deposit_event(address: &Address, duffs: u64) -> BackendTaskSuccessResult {
        deposit_event_paying(address, &[duffs])
    }

    /// One transaction paying each of `payments_duffs` to `address`.
    fn deposit_event_paying(address: &Address, payments_duffs: &[u64]) -> BackendTaskSuccessResult {
        use dash_sdk::dpp::dashcore::{Transaction, TxOut};
        BackendTaskSuccessResult::CoreItem(CoreItem::ReceivedAvailableUTXOTransaction(
            Transaction {
                version: 3,
                lock_time: 0,
                input: Vec::new(),
                output: Vec::new(),
                special_transaction_payload: None,
            },
            payments_duffs
                .iter()
                .map(|duffs| {
                    (
                        OutPoint::null(),
                        TxOut {
                            value: *duffs,
                            script_pubkey: address.script_pubkey(),
                        },
                        address.clone(),
                    )
                })
                .collect(),
        ))
    }

    use crate::model::fee_estimation::estimate_asset_lock_core_fee_duffs as deposit_core_fee;

    /// A deposit of what the old request asked for must keep waiting instead of
    /// opening a form that can only offer an amount the network refuses.
    #[test]
    fn deposit_too_small_for_the_network_fee_keeps_waiting() {
        let (mut screen, address, _temp_dir) = deposit_screen(0x68);

        screen.display_task_result(deposit_event(&address, 210_000));
        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::WaitingOnFunds
        );

        screen.display_task_result(deposit_event(&address, 420_000 + deposit_core_fee(1)));
        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::FundsReceived
        );
    }

    /// A deposit-funded screen for an identity with two keys: the network fee
    /// and the reserve are 0.00215 DASH each.
    fn two_key_deposit_screen(seed_byte: u8) -> (AddNewIdentityScreen, Address, tempfile::TempDir) {
        let (mut screen, address, temp_dir) = deposit_screen(seed_byte);
        let master = screen.identity_keys.master.clone().expect("master key");
        screen.identity_keys = IdentityKeySpecs::new(Some(master.clone()), vec![master]);
        (screen, address, temp_dir)
    }

    /// 0.0043 DASH is exactly the fee plus the reserve, and leaves nothing to
    /// pay for spending the deposit.
    #[test]
    fn deposit_request_covers_the_cost_of_spending_the_deposit() {
        let (mut screen, _address, _temp_dir) = two_key_deposit_screen(0x69);
        assert!(step_shows(
            &mut screen,
            deposit_step,
            "Send at least 0.0046 DASH to this address to fund your identity."
        ));
    }

    /// A deposit of exactly what the form waits for, into an otherwise empty
    /// wallet, used to open a form that could offer no amount: the builder
    /// takes a Core fee out of the deposit it spends.
    #[test]
    fn deposit_of_exactly_the_awaited_amount_leaves_an_amount_to_send() {
        let (mut screen, address, _temp_dir) = two_key_deposit_screen(0x6A);
        let awaited_duffs = screen.deposit_minimum_credits() / CREDITS_PER_DUFF;

        screen.display_task_result(deposit_event(&address, awaited_duffs - 1));
        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::WaitingOnFunds,
            "one duff less than awaited must keep waiting"
        );
        screen.display_task_result(deposit_event(&address, awaited_duffs));
        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::FundsReceived
        );

        // The deposit is all the wallet holds, so the builder can lock it less
        // its own fee.
        screen.funding_address_balance_duffs = awaited_duffs;
        let seed_hash = screen
            .selected_wallet
            .as_ref()
            .expect("selected wallet")
            .read_recover()
            .seed_hash();
        let (generation, inputs, revision) =
            screen.app_context.asset_lock_probe_snapshot(&seed_hash);
        let request_id = asset_lock_request_id(screen.asset_lock_balance.ensure_requested(
            seed_hash,
            generation,
            inputs.clone(),
            revision,
        ));
        screen.asset_lock_balance.store(
            seed_hash,
            generation,
            request_id,
            awaited_duffs - deposit_core_fee(1),
            inputs,
            false,
        );
        screen.settle_deposit_step();
        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::FundsReceived,
            "a usable deposit must stay on the form"
        );
        {
            let mut harness = egui_kittest::Harness::builder()
                .build_ui(|ui| screen.render_funding_amount_input(ui));
            harness.run_steps(2);
        }

        assert!(
            screen.funding_amount.is_some(),
            "the form must offer an amount from the awaited deposit"
        );
        let action = screen.register_identity_clicked(FundingMethod::ReceiveDeposit);
        assert!(
            matches!(action, AppAction::BackendTask(_)),
            "the offered amount must be accepted, got {action:?}"
        );
    }

    /// Record that the wallet can send at most `ceiling_duffs`, with
    /// `at_address_duffs` of its funds at the deposit address.
    fn store_deposit_quote(
        screen: &mut AddNewIdentityScreen,
        at_address_duffs: u64,
        ceiling_duffs: u64,
    ) {
        store_deposit_quote_as(screen, at_address_duffs, ceiling_duffs, false);
    }

    /// As [`store_deposit_quote`]; `partial` marks a check that covered only
    /// part of the wallet.
    fn store_deposit_quote_as(
        screen: &mut AddNewIdentityScreen,
        at_address_duffs: u64,
        ceiling_duffs: u64,
        partial: bool,
    ) {
        screen.funding_address_balance_duffs = at_address_duffs;
        let seed_hash = screen
            .selected_wallet
            .as_ref()
            .expect("selected wallet")
            .read_recover()
            .seed_hash();
        let (generation, inputs, revision) =
            screen.app_context.asset_lock_probe_snapshot(&seed_hash);
        let request_id = asset_lock_request_id(screen.asset_lock_balance.ensure_requested(
            seed_hash,
            generation,
            inputs.clone(),
            revision,
        ));
        screen.asset_lock_balance.store(
            seed_hash,
            generation,
            request_id,
            ceiling_duffs,
            inputs,
            partial,
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn confirmed_split_deposit_shows_the_additional_payment_and_updates_the_qr() {
        use egui_kittest::{Harness, kittest::Queryable};
        let (screen, address, _temp_dir) = two_key_deposit_screen(0x6B);
        let seed = screen
            .selected_wallet
            .as_ref()
            .expect("wallet")
            .read()
            .expect("wallet lock")
            .seed_hash();
        let (sender, _receiver) = tokio::sync::mpsc::channel(16);
        screen
            .app_context
            .ensure_wallet_backend(crate::utils::egui_mpsc::SenderAsync::new(
                sender,
                screen.app_context.egui_ctx().clone(),
            ))
            .await
            .expect("offline wallet");
        let backend = screen.app_context.wallet_backend().expect("wallet backend");
        let requested = screen.deposit_minimum_credits() / CREDITS_PER_DUFF;
        let half = requested / 2;
        backend.set_asset_lock_deposit_for_test(
            seed,
            address.clone(),
            &[(half, false), (requested - half, false)],
        );
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1000.0, 800.0))
            .build_ui_state(
                |ui, screen: &mut AddNewIdentityScreen| {
                    screen.render_ui_by_receive_deposit(ui, 1);
                },
                screen,
            );
        harness.run_steps(2);
        // Delivery alone cannot attest to confirmation or cover the second input's fee.
        store_deposit_quote(harness.state_mut(), requested, 0);
        harness.run_steps(2);
        assert!(
            harness
                .query_by_label("Your deposit has arrived. Waiting for the network to confirm it.")
                .is_some()
        );
        let original_qr = harness
            .state()
            .qr_code
            .as_ref()
            .expect("QR")
            .cached_value()
            .expect("deposit URI")
            .to_owned();
        backend.set_asset_lock_deposit_for_test(
            seed,
            address.clone(),
            &[(half, true), (requested - half, true)],
        );
        store_deposit_quote(
            harness.state_mut(),
            requested,
            requested - deposit_core_fee(2),
        );
        harness.run_steps(2);
        assert!(
            harness
                .query_by_label_contains("additional payment of about 0.000296 DASH")
                .is_some()
        );
        assert!(
            harness
                .query_by_label_contains("Waiting for the network to confirm")
                .is_none()
        );
        let adjusted_uri = format!("dash:{address}?amount=0.000296");
        assert_ne!(original_qr, adjusted_uri);
        assert_eq!(
            harness.state().qr_code.as_ref().expect("QR").cached_value(),
            Some(adjusted_uri.as_str())
        );
    }

    /// One transaction paying the deposit address twice reaches the awaited
    /// total, but spending two payments costs more than spending one, and what
    /// is left cannot cover the fee after the reserve. The form used to open
    /// with no amount and no way forward.
    #[test]
    fn deposit_split_into_two_payments_that_cannot_be_used_returns_to_the_request() {
        let (mut screen, address, _temp_dir) = two_key_deposit_screen(0x6B);
        let requested = 430_000 + deposit_core_fee(1);
        screen.display_task_result(deposit_event_paying(
            &address,
            &[requested / 2, requested - requested / 2],
        ));
        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::FundsReceived,
            "the total reaches the awaited amount, so the arrival is noticed"
        );

        store_deposit_quote(
            &mut screen,
            430_000 + deposit_core_fee(1),
            (430_000 + deposit_core_fee(1)) - deposit_core_fee(2),
        );
        screen.settle_deposit_step();

        assert_eq!(
            screen.form_offers_amount(FundingMethod::ReceiveDeposit),
            Some(false)
        );
        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::WaitingOnFunds,
            "a deposit the form cannot use must return to the deposit request"
        );
    }

    /// A deposit the wallet cannot spend yet is not counted by the builder, so
    /// the form has nothing to offer from it however large it is.
    #[test]
    fn deposit_that_cannot_be_spent_yet_returns_to_the_request() {
        let (mut screen, address, _temp_dir) = two_key_deposit_screen(0x6C);
        screen.display_task_result(deposit_event(&address, 1_000_000));
        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::FundsReceived
        );

        store_deposit_quote(&mut screen, 1_000_000, 0);
        screen.settle_deposit_step();

        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::WaitingOnFunds
        );
    }

    /// Adding keys after the deposit arrived raises the fee the network takes.
    /// A deposit that was enough for one key must not leave an empty form.
    #[test]
    fn more_keys_after_the_deposit_arrived_return_to_the_request() {
        let (mut screen, address, _temp_dir) = deposit_screen(0x6D);
        let awaited_duffs = screen.deposit_minimum_credits() / CREDITS_PER_DUFF;
        screen.display_task_result(deposit_event(&address, awaited_duffs));
        store_deposit_quote(
            &mut screen,
            awaited_duffs,
            awaited_duffs - deposit_core_fee(1),
        );
        screen.settle_deposit_step();
        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::FundsReceived
        );

        let master = screen.identity_keys.master.clone().expect("master key");
        screen.identity_keys = IdentityKeySpecs::new(Some(master.clone()), vec![master]);
        screen.settle_deposit_step();

        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::WaitingOnFunds
        );
    }

    /// A check that covered only part of the wallet may understate what it can
    /// send, so its answer must not take the form, and its Retry, away.
    #[test]
    fn deposit_checked_only_in_part_keeps_the_form_and_its_retry() {
        let (mut screen, address, _temp_dir) = two_key_deposit_screen(0x6E);
        screen.display_task_result(deposit_event(&address, 1_000_000));

        store_deposit_quote_as(&mut screen, 1_000_000, 0, true);
        screen.settle_deposit_step();

        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::FundsReceived
        );
    }

    /// When enough has arrived but cannot be used yet, the request must not
    /// ask for an amount that is already there.
    #[test]
    fn deposit_request_waits_for_a_wallet_observation_before_claiming_confirmation() {
        fn request(screen: &mut AddNewIdentityScreen, ui: &mut egui::Ui) -> AppAction {
            screen.render_deposit_qr(ui);
            AppAction::None
        }
        const AWAITING_CONFIRMATION: &str =
            "Your deposit has arrived. Waiting for the network to confirm it.";
        let (mut screen, _address, _temp_dir) = two_key_deposit_screen(0x6F);

        screen.funding_address_balance_duffs = 300_000;
        assert!(step_shows(
            &mut screen,
            request,
            "Waiting for at least 0.0046 DASH."
        ));
        assert!(!step_shows(&mut screen, request, AWAITING_CONFIRMATION));

        screen.funding_address_balance_duffs = 1_000_000;
        assert!(step_shows(
            &mut screen,
            request,
            "Checking how much of this deposit your wallet can spend."
        ));
        assert!(!step_shows(&mut screen, request, "Waiting for at least"));
    }

    /// Two payments arriving one after the other are judged together once the
    /// wallet has checked what it can send from them.
    #[test]
    fn deposits_arriving_separately_open_the_form_only_when_usable() {
        let (mut screen, address, _temp_dir) = two_key_deposit_screen(0x70);
        let requested = 430_000 + deposit_core_fee(1);
        screen.display_task_result(deposit_event(&address, requested / 2));
        screen.display_task_result(deposit_event(&address, requested - requested / 2));
        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::WaitingOnFunds
        );

        store_deposit_quote(
            &mut screen,
            430_000 + deposit_core_fee(1),
            (430_000 + deposit_core_fee(1)) - deposit_core_fee(2),
        );
        screen.settle_deposit_step();
        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::WaitingOnFunds
        );

        screen.asset_lock_balance.invalidate();
        store_deposit_quote(&mut screen, 430_000 + deposit_core_fee(2), 430_000);
        screen.settle_deposit_step();
        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::FundsReceived
        );
    }

    /// A wallet that already holds other funds pays the Core fee from them, so
    /// a deposit of just the fee and the reserve is enough to open the form.
    #[test]
    fn deposit_into_a_wallet_holding_other_funds_opens_the_form() {
        let (mut screen, address, _temp_dir) = two_key_deposit_screen(0x71);
        screen.display_task_result(deposit_event(&address, 430_000));
        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::WaitingOnFunds
        );

        store_deposit_quote(&mut screen, 430_000, 1_000_000);
        screen.settle_deposit_step();

        assert_eq!(
            *screen.step.read_recover(),
            WalletFundedScreenStep::FundsReceived
        );
        assert_eq!(
            screen.form_offers_amount(FundingMethod::ReceiveDeposit),
            Some(true)
        );
    }
}
