use super::*;
use crate::model::token_creator::DraftField;

pub(super) fn history(ui: &mut Ui, state: &mut CreatorWorkspace) {
    card(ui, |ui| {
        heading(ui, "History", "history", &mut state.help);
        ui.label("Choose which token events are retained. These choices are independent from the powers that perform the actions. They configure the contract's event histories, not local privacy settings.");
        ui.small("This does not hide the contract or make transactions private.");
        let count = state
            .draft
            .history
            .iter()
            .filter(|enabled| **enabled)
            .count();
        let mut all = count == 6;
        if ui
            .add(
                egui::Checkbox::new(&mut all, "Keep all six histories")
                    .indeterminate(count > 0 && count < 6),
            )
            .changed()
        {
            state.draft.history.fill(all);
        }
        for (index, caption) in [
            "Keep transfers history",
            "Keep freezes and unfreezes history",
            "Keep mints history",
            "Keep burns history",
            "Keep direct-pricing changes history",
            "Keep direct purchases history",
        ]
        .into_iter()
        .enumerate()
        {
            checkbox(
                ui,
                caption,
                "history",
                &mut state.draft.history[index],
                &mut state.help,
            );
        }
        ui.small(format!("{count} of 6 histories are selected. History settings are part of the reviewed contract."));
    });
}

pub(super) fn show(ui: &mut Ui, state: &mut CreatorWorkspace) {
    card(ui, |ui| {
        heading(ui, "Search & documents", "documents", &mut state.help);
        ui.label("Help people recognize the token, and optionally define related document types.");
        field(ui, state, &[DraftField::Description], true, |ui, state| {
            Some(text(
                ui,
                "Description (optional)",
                "description",
                &mut state.draft.description,
                &mut state.help,
            ))
        });
        ui.small("Explain the token's purpose in plain language. Use 3 to 100 UTF-8 bytes when provided.");
        ui.label("Names marked searchable in Basics are included automatically. Add other keywords separated by commas.");
        field(
            ui,
            state,
            &[DraftField::SearchKeywords],
            false,
            |ui, state| {
                let input = text(
                    ui,
                    "Search keywords",
                    "keywords",
                    &mut state.draft.keywords,
                    &mut state.help,
                );
                match state.draft.parse_keywords() {
                    Ok(keywords) => {
                        ui.label(format!("Search keywords: {}", keywords.join(", ")));
                    }
                    Err(error) => {
                        ui.colored_label(ui.visuals().error_fg_color, error.to_string());
                    }
                }
                Some(input)
            },
        );
        ui.small("Keywords affect registration cost. The actual contract estimate is calculated during preparation.");
    });
    card(ui, |ui| {
        heading(
            ui,
            "Document types (optional)",
            "documents",
            &mut state.help,
        );
        ui.label("Paste a JSON object mapping document type names to schemas. This is not a full-contract import. Clearing the field removes every document type from this draft.");
        let fields = [
            DraftField::DocumentTypeJson,
            DraftField::DocumentTypes,
            DraftField::DocumentActionFees,
        ];
        field(ui, state, &fields, false, |ui, state| {
            let caption = ui.label("Document types · JSON");
            let input = ui
                .add(
                    egui::TextEdit::multiline(&mut state.draft.documents)
                        .code_editor()
                        .desired_rows(15)
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(caption.id);
            match state.draft.parse_documents() {
                Ok(Some(schemas)) => {
                    ui.label(format!("JSON object parsed: {} document types. Document schema and token rule checks run during preparation.",schemas.len()));
                }
                Ok(None) => {
                    ui.label("No document types are included.");
                }
                Err(error) => {
                    ui.colored_label(ui.visuals().error_fg_color, error.to_string());
                }
            }
            Some(input)
        });
        if ui.button("Clear document types").clicked() {
            state.draft.documents.clear();
        }
        ui.small("Only local fragment references are accepted. External HTTP and file references are never loaded.");
    });
}
