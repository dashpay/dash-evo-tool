use super::super::TokenNameLanguage;
use super::*;
use crate::model::token_creator::{DraftField, DraftInput, NameDraft, Section};
use crate::ui::state::token_creator::Proposal;

pub(super) fn show(ui: &mut Ui, state: &mut CreatorWorkspace) {
    card(ui, |ui| {
        heading(ui, "What are you creating?", "basics", &mut state.help);
        ui.label("Give people a recognizable name, then choose how the supply should work.");
        field(ui, state, &[DraftField::TokenNames], names);
        checkbox(
            ui,
            "Capitalize token names",
            "capitalization",
            &mut state.draft.capitalize,
            &mut state.help,
        );
    });
    card(ui, |ui| {
        heading(ui, "Choose a supply policy", "policy", &mut state.help);
        ui.label("A starting point is a choice about power. Nothing is selected for you.");
        field(ui, state, &[DraftField::StartingPolicy], policy);
        for (title, body, key) in [
            (
                "Fixed supply",
                "1,000 tokens, permanently capped at 1,000. No one can mint more, freeze accounts, pause transfers or change the rules.",
                "fixed-policy",
            ),
            (
                "Owner-managed, with a hard cap",
                "1,000 tokens to start, up to 10,000. The owner can mint, burn their own tokens and pause or resume transfers. All other issuer powers stay off.",
                "owner-policy",
            ),
        ] {
            label(ui, title, key, &mut state.help);
            ui.label(body);
            ui.add_space(12.0);
        }
        ui.small("These are explicit custom examples, separate from the protocol templates below.");
        egui::CollapsingHeader::new("Existing protocol templates").show(ui, |ui| {
            ui.label("These retain the original protocol permissions. They differ from the two examples above. Compare every performer, administrator and allowance.");
            use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationPresetFeatures::*;
            for features in [MostRestrictive,WithOnlyEmergencyAction,WithMintingAndBurningActions,WithExtremeActions,WithAllAdvancedActions] {
                if ui.button(format!("Compare {}",preset_label(features))).clicked() { state.proposal = Some(Proposal { title: preset_label(features), draft: state.draft.preset_proposal(features) }); }
            }
        });
    });
}

/// The token's names in every language; returns the first name's input.
fn names(ui: &mut Ui, state: &mut CreatorWorkspace) -> Option<egui::Response> {
    let mut first = None;
    if let Some(name) = state.draft.names.first_mut() {
        ui.columns(2, |columns| {
            let singular = text(
                &mut columns[0],
                "Token name",
                "name",
                &mut name.singular,
                &mut state.help,
            );
            target(&columns[0], DraftInput::NameSingular(0), Some(&singular));
            first = Some(singular);
            columns[0].small("Required. For example, StudioCredit.");
            let plural = text(
                &mut columns[1],
                "Plural name",
                "plural",
                &mut name.plural,
                &mut state.help,
            );
            target(&columns[1], DraftInput::NamePlural(0), Some(&plural));
            columns[1].small("Required. For example, StudioCredits.");
        });
    }
    ui.small("Use 3 to 25 UTF-8 bytes without spaces. Accented letters and other multibyte characters use more than one byte each.");
    // A problem in another language opens the section; until it shows, the
    // input is recorded as not yet drawn.
    let hidden = state
        .problems
        .arrive
        .filter(|arrive| *arrive == DraftField::TokenNames)
        .and_then(|arrive| state.problems.input(arrive))
        .filter(|&input| {
            matches!(
                input,
                DraftInput::NameLanguage(row)
                    | DraftInput::NameSingular(row @ 1..)
                    | DraftInput::NamePlural(row @ 1..)
                    if row < state.draft.names.len()
            )
        });
    if let Some(input) = hidden {
        target(ui, input, None);
    }
    let languages =
        egui::CollapsingHeader::new("Names in other languages").open(hidden.map(|_| true));
    languages.show(ui, |ui| {
        ui.label("Keep one set of names per language.");
        let mut remove = None;
        for (index, name) in state.draft.names.iter_mut().enumerate() {
            ui.push_id(index, |ui| {
                let caption = label(ui, "Language", "localizations", &mut state.help);
                let language = egui::ComboBox::from_id_salt("language")
                    .selected_text(&name.language)
                    .show_ui(ui, |ui| {
                        for language in TokenNameLanguage::selection_order() {
                            ui.selectable_value(
                                &mut name.language,
                                language.iso_code().into(),
                                language.ui_label(),
                            );
                        }
                    })
                    .response
                    .labelled_by(caption.id);
                target(ui, DraftInput::NameLanguage(index), Some(&language));
                if index > 0 {
                    let singular = text(
                        ui,
                        "Token name",
                        "name",
                        &mut name.singular,
                        &mut state.help,
                    );
                    target(ui, DraftInput::NameSingular(index), Some(&singular));
                    let plural = text(
                        ui,
                        "Plural name",
                        "plural",
                        &mut name.plural,
                        &mut state.help,
                    );
                    target(ui, DraftInput::NamePlural(index), Some(&plural));
                    if ui.button("Remove language").clicked() {
                        remove = Some(index);
                    }
                }
                checkbox(
                    ui,
                    "Include this name in search",
                    "keywords",
                    &mut name.searchable,
                    &mut state.help,
                );
            });
        }
        if let Some(index) = remove {
            state.draft.names.remove(index);
        }
        if ui.button("Add language").clicked() {
            state.draft.names.push(NameDraft {
                language: "es".into(),
                singular: String::new(),
                plural: String::new(),
                searchable: false,
            });
        }
    });
    first
}

/// The supply policy choices and the current choice; returns the first choice.
fn policy(ui: &mut Ui, state: &mut CreatorWorkspace) -> Option<egui::Response> {
    let first = ui.horizontal_wrapped(|ui| {
        let mut first = None;
        for (limited, caption, title) in [
            (false, "Compare fixed example", "Fixed supply"),
            (
                true,
                "Compare owner example",
                "Owner-managed, with a hard cap",
            ),
        ] {
            let choice = ui.button(caption);
            if choice.clicked() {
                state.proposal = Some(Proposal {
                    title,
                    draft: state.draft.example_proposal(limited),
                });
            }
            first.get_or_insert(choice);
        }
        if ui.button("Choose custom rules →").clicked() {
            state.draft.policy = Policy::Custom;
            state.section = Section::Supply;
        }
        first
    });
    ui.label(policy_label(state.draft.policy));
    if state.undo.is_some() && ui.button("Undo last example or template").clicked() {
        state.undo_proposal();
    }
    first.inner
}
