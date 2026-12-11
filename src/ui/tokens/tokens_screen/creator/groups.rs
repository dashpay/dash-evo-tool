use super::*;
use crate::model::token_creator::groups::{GroupDraft, MemberDraft};
use crate::model::token_creator::{DraftField, DraftInput};
use dash_sdk::dpp::version::PlatformVersion;

pub(super) fn show(ui: &mut Ui, state: &mut CreatorWorkspace, version: &PlatformVersion) {
    card(ui, |ui| {
        heading(ui, "Groups", "groups", &mut state.help);
        ui.label("Share authority using weighted approvals. A group acts when its approving members meet the required power.");
        ui.small("Labels are local. Review shows the positions stored in the contract.");
        if state.draft.groups.is_empty() {
            ui.label(
                "No groups yet. Use owner or identity rules, or add a group to share authority.",
            );
        }
        field(
            ui,
            state,
            &[
                DraftField::Groups,
                DraftField::Group,
                DraftField::GroupMembers,
                DraftField::GroupMemberIdentity,
                DraftField::GroupPosition,
                DraftField::GroupReferences,
            ],
            |ui, state| groups(ui, state, version),
        );
        if ui.button("Add group").clicked()
            && let Some(id) = (0..=u16::MAX)
                .find(|id| state.draft.groups.iter().all(|group| group.position != *id))
        {
            state.draft.groups.push(GroupDraft::new(id));
        }
    });
    card(ui, |ui| {
        heading(ui, "Main control group", "mainGroup", &mut state.help);
        ui.label("Rules that use Main group follow this selection.");
        field(
            ui,
            state,
            &[DraftField::MainGroup, DraftField::MainGroupReplacement],
            main_group,
        );
        ui.label("Changing the main group also changes the members addressed by every Main group authority.");
    });
}

/// Every draft group; returns the first group's first input.
fn groups(
    ui: &mut Ui,
    state: &mut CreatorWorkspace,
    version: &PlatformVersion,
) -> Option<egui::Response> {
    let mut first = None;
    let mut remove = None;
    for index in 0..state.draft.groups.len() {
        let id = state.draft.groups[index].position;
        let references = state.draft.group_references(id);
        let group = &mut state.draft.groups[index];
        ui.push_id(id, |ui| {
                ui.separator();
                ui.strong(format!("Draft group {id} · contract position {index}"));
                let name = text(ui,"Group name (local only)","groupName",&mut group.label,&mut state.help);
                target(ui, DraftInput::Group(id), Some(&name));
                if first.is_none() { first = Some(name); }
                let threshold = text(ui,"Required power","threshold",&mut group.threshold,&mut state.help);
                target(ui, DraftInput::GroupThreshold(id), Some(&threshold));
                ui.small("Required power must be positive and no greater than total member power.");
                ui.small("At least two members are required. Each power and the requirement must be from 1 to 65,535.");
                let mut member_remove = None;
                for (member_index,member) in group.members.iter_mut().enumerate() {
                    ui.push_id(member_index, |ui| {
                        let identity = text(ui,"Member identity ID","identity",&mut member.identity,&mut state.help);
                        target(ui, DraftInput::MemberIdentity(id, member_index), Some(&identity));
                        let power = text(ui,"Power","weight",&mut member.weight,&mut state.help);
                        target(ui, DraftInput::MemberPower(id, member_index), Some(&power));
                        if ui.button("Remove member").clicked() { member_remove = Some(member_index); }
                    });
                }
                if let Some(index) = member_remove { group.members.remove(index); }
                let add = ui.button("Add member");
                target(ui, DraftInput::AddMember(id), Some(&add));
                if add.clicked() { group.members.push(MemberDraft::default()); }
                ui.strong(group.power_summary());
                if let Err(error) = group.parse(version) { live_error(ui, error); }
                if references.is_empty() {
                    if ui.button("Delete group").clicked() { remove = Some(id); }
                } else { ui.label(format!("Used by: {}. Change these references before deleting this group.",references.join(", "))); }
            });
    }
    if let Some(id) = remove {
        state.draft.remove_group(id);
    }
    first
}

/// The main group and who may replace it; returns the main group chooser.
fn main_group(ui: &mut Ui, state: &mut CreatorWorkspace) -> Option<egui::Response> {
    let chooser = egui::ComboBox::from_label("Main group")
        .selected_text(
            state
                .draft
                .main_group
                .map_or_else(|| "No main group".into(), |id| format!("Draft group {id}")),
        )
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut state.draft.main_group, None, "No main group");
            for group in &state.draft.groups {
                ui.selectable_value(
                    &mut state.draft.main_group,
                    Some(group.position),
                    &group.label,
                );
            }
        })
        .response;
    let replacement = supply::actor(
        ui,
        "Who can change the main group",
        "mainChange",
        &mut state.draft.permissions.main_group_change,
        &state.draft.groups,
        state.draft.main_group,
        &mut state.help,
    );
    target(ui, DraftField::MainGroupReplacement, Some(&replacement));
    Some(chooser)
}
