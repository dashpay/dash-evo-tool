use crate::app::AppAction;
use crate::model::fee_estimation::format_credits_as_dash;
use crate::ui::MessageType;
use crate::ui::components::message_banner::MessageBanner;
use crate::ui::identity::funding_common::{
    FundingAssetLockPicker, FundingMethod, TopUpFundingFit, actionable_asset_locks,
    asset_lock_address, asset_lock_status_label, existing_funding_refusal,
    show_no_funding_large_enough, top_up_funding_fit,
};
use crate::ui::identity::top_up_identity_screen::{TopUpIdentityScreen, WalletFundedScreenStep};
use crate::ui::theme::DashColors;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use egui::{Color32, Frame, Margin, RichText, Ui};
use platform_wallet::wallet::asset_lock::tracked::TrackedAssetLock;

impl TopUpIdentityScreen {
    fn render_choose_funding_asset_lock(&mut self, ui: &mut egui::Ui) {
        let tracked =
            match actionable_asset_locks(ui, &mut self.asset_lock_cache, self.wallet.as_ref()) {
                FundingAssetLockPicker::Handled => return,
                FundingAssetLockPicker::Available(tracked) => tracked,
            };

        let identity_id = self.identity.identity.id();
        // The paying wallet's slot applies only to an identity it holds itself.
        let paying_wallet = self
            .wallet
            .as_ref()
            .and_then(|wallet| wallet.read().ok().map(|wallet| wallet.seed_hash()));
        let wallet_index = paying_wallet.and_then(|paying| self.paying_wallet_slot(&paying));
        // Funding saved for another identity, slot or purpose is not offered.
        let fits: Vec<(TrackedAssetLock, TopUpFundingFit)> = tracked
            .into_iter()
            .map(|lock| {
                let fit = top_up_funding_fit(&lock, identity_id, wallet_index);
                (lock, fit)
            })
            .filter(|(_, fit)| *fit != TopUpFundingFit::NotForThisIdentity)
            .collect();
        if fits.is_empty() {
            ui.label("No unfinished funding was found for this identity.");
            return;
        }
        let tracked: Vec<TrackedAssetLock> = fits.iter().map(|(lock, _)| lock.clone()).collect();

        ui.heading("Select the unfinished funding to use:");

        let minimum_duffs = self.minimum_top_up_duffs();
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (lock, fit) in fits {
                let refusal = match fit {
                    TopUpFundingFit::Unrecorded(reason) => Some(reason),
                    _ => existing_funding_refusal(lock.amount, minimum_duffs),
                };
                let lock = &lock;
                ui.horizontal(|ui| {
                    let selected_text = if self.funding_asset_lock == Some(lock.out_point) {
                        " (Selected)"
                    } else {
                        ""
                    };
                    let address_text = match asset_lock_address(lock, self.app_context.network) {
                        Some(address) => format!(", Address: {address}"),
                        None => String::new(),
                    };
                    ui.label(format!(
                        "TxID: {}, Vout: {}{}, Amount: {:.8} DASH, Status: {}{}",
                        lock.out_point.txid,
                        lock.out_point.vout,
                        address_text,
                        lock.amount as f64 * 1e-8,
                        asset_lock_status_label(&lock.status),
                        selected_text,
                    ));
                    if refusal.is_some() {
                        ui.add_enabled(false, egui::Button::new("Select"));
                    } else if lock.proof.is_some() {
                        if ui.button("Select").clicked() {
                            self.funding_asset_lock = Some(lock.out_point);
                            self.set_step(WalletFundedScreenStep::ReadyToCreate);
                        }
                    } else if ui.button("Select").clicked() {
                        // The proof may have arrived since the list was read.
                        if let Some(paying) = paying_wallet {
                            self.asset_lock_cache.invalidate_one(&paying);
                        }
                        MessageBanner::set_global(
                            ui.ctx(),
                            "This funding isn't ready to use yet. Wait for it to be confirmed on the Dash network, then try again.",
                            MessageType::Warning,
                        );
                    }
                });
                if let Some(reason) = refusal {
                    ui.colored_label(DashColors::warning_color(ui.visuals().dark_mode), reason);
                }
                ui.add_space(5.0);
            }
            show_no_funding_large_enough(ui, &tracked, minimum_duffs);
        });
    }

    pub fn render_ui_by_using_unused_asset_lock(
        &mut self,
        ui: &mut Ui,
        step_number: u32,
    ) -> AppAction {
        let mut action = AppAction::None;

        ui.heading(
            format!("{step_number}. Choose the unfinished funding you'd like to use.").as_str(),
        );
        ui.add_space(10.0);
        self.render_choose_funding_asset_lock(ui);
        ui.add_space(10.0);

        let fee_estimator = self.app_context.fee_estimator();
        let estimated_fee = fee_estimator.estimate_identity_topup();

        let dark_mode = ui.style().visuals.dark_mode;
        Frame::new()
            .fill(DashColors::surface(dark_mode))
            .inner_margin(Margin::symmetric(10, 8))
            .corner_radius(5.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Estimated fee:")
                            .color(DashColors::text_secondary(dark_mode))
                            .size(14.0),
                    );
                    ui.label(
                        RichText::new(format_credits_as_dash(estimated_fee))
                            .color(DashColors::text_primary(dark_mode))
                            .size(14.0),
                    );
                });
            });

        ui.add_space(10.0);

        let mut new_style = (**ui.style()).clone();
        new_style.spacing.button_padding = egui::vec2(10.0, 5.0);
        ui.set_style(new_style);
        let button = egui::Button::new(RichText::new("Add funds").color(Color32::WHITE))
            .fill(DashColors::DASH_BLUE)
            .frame(true)
            .corner_radius(3.0);
        if ui.add(button).clicked() {
            action |= self.top_up_identity_clicked(FundingMethod::UseUnusedAssetLock);
        }

        ui.add_space(40.0);
        action
    }
}
