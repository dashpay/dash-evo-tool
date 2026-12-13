//! Retained draft, navigation, and reversible comparison state for Token Creator.

use crate::model::token_creator::rules::RuleKind;
use crate::model::token_creator::{DraftError, DraftField, DraftInput, Section, TokenDraft};
use crate::ui::components::local_schedule_input::LocalScheduleInput;
use crate::ui::components::message_banner::BannerHandle;
use dash_sdk::platform::Identifier;
use std::collections::BTreeMap;

/// Which authority rows are shown; hidden rules remain part of the draft.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum RuleFilter {
    Enabled,
    Changeable,
    #[default]
    All,
}

/// A proposed complete replacement, applied only after comparison.
pub struct Proposal {
    pub title: &'static str,
    pub draft: TokenDraft,
}

/// Screen-owned editor state, independent of identity readiness.
#[derive(Default)]
pub struct CreatorWorkspace {
    pub draft: TokenDraft,
    pub section: Section,
    pub help: Option<String>,
    pub proposal: Option<Proposal>,
    pub undo: Option<TokenDraft>,
    pub(crate) undo_schedule_inputs: BTreeMap<u64, LocalScheduleInput>,
    pub rule_editor: Option<RuleKind>,
    pub rule_filter: RuleFilter,
    pub error: Option<DraftError>,
    pub notice: Option<String>,
    pub schedule_inputs: BTreeMap<u64, LocalScheduleInput>,
    pub next_schedule_id: u64,
    pub preview_reference: String,
    pub pending: Option<crate::backend_task::BackendTaskContext>,
    pub pending_draft: Option<(dash_sdk::platform::Identifier, TokenDraft)>,
    /// Whether `notice` corrects the submitted draft rather than reporting payment or status.
    pub notice_scoped: bool,
    pub prepared: Option<crate::model::token_creator::registration::PreparedRegistration>,
    pub reviewed_draft: Option<TokenDraft>,
    pub recovery: Option<crate::model::token_creator::registration::RegistrationRecord>,
    pub outcome: Option<crate::model::token_creator::registration::RegistrationOutcome>,
    pub recovery_loaded: bool,
    /// Suppress repeated warnings while Review retries the same failed read.
    pub(crate) recovery_read_logged: bool,
    pub dismissed_receipt: Option<[u8; 32]>,
    pub acknowledged: bool,
    /// The creation dialog is open: choose the owner, check, confirm and pay.
    pub creating: bool,
    pub last_navigation: Option<(Section, u32)>,
    pub problems: DraftProblems,
}

/// Draft problems shown at their fields, and where a failed check leads.
#[derive(Default)]
pub struct DraftProblems {
    /// Each field's current problem: its step and message.
    shown: BTreeMap<DraftField, (Section, String)>,
    /// The failing input of each shown field that has several.
    inputs: BTreeMap<DraftField, DraftInput>,
    /// The owner and draft the shown problems were checked against.
    checked: Option<(Option<Identifier>, TokenDraft)>,
    /// Whether Continue checked an owner. Until then the creation dialog has
    /// not chosen one, and field checks compare owner rows only with each other.
    pub owner_chosen: bool,
    /// The draft the last failed check judged.
    reported: Option<TokenDraft>,
    /// The steps marked at the end of the last frame.
    marked: Vec<Section>,
    /// A newly marked step whose tab should be scrolled into view.
    pub reveal: Option<Section>,
    /// The field to scroll to and focus when it is next shown.
    pub arrive: Option<DraftField>,
    /// The field and input holding focus at the end of the last frame.
    focus: Option<(DraftField, egui::Id)>,
    /// The field and input seen holding focus during this frame.
    focus_seen: Option<(DraftField, egui::Id)>,
    /// A failed check's problem waiting for its banner: step, field, message.
    pub raise: Option<(Section, DraftField, String)>,
    /// A failed check's banner, kept while its field shows the same problem.
    pub banner: Option<(DraftField, BannerHandle)>,
}

impl DraftProblems {
    /// Shows a failed check's problem at its field and asks for a banner
    /// saying `message`. `checked` is the owner and draft the check judged;
    /// `lead` scrolls to the field and focuses it.
    pub fn report(
        &mut self,
        error: &DraftError,
        checked: (Option<Identifier>, TokenDraft),
        message: String,
        lead: bool,
    ) {
        self.show(error);
        self.reported = Some(checked.1.clone());
        self.checked = Some(checked);
        if lead {
            self.arrive = Some(error.field);
        }
        self.raise = Some((error.section, error.field, message));
    }

    /// Clears every problem after the complete check passed.
    pub fn passed(&mut self) {
        self.shown.clear();
        self.inputs.clear();
        self.arrive = None;
        self.raise = None;
        if let Some((_, banner)) = self.banner.take() {
            banner.clear();
        }
    }

    /// Keep problems that still fail for the chosen owner. A problem only the
    /// network can check stays while the reported draft is unchanged.
    pub fn passed_offline(
        &mut self,
        draft: &TokenDraft,
        check: impl Fn(DraftField) -> Option<Result<(), DraftError>>,
    ) {
        let unchanged = self.reported.as_ref() == Some(draft);
        self.shown.retain(|field, _| match check(*field) {
            Some(result) => result.is_err(),
            None => unchanged,
        });
        self.inputs
            .retain(|field, _| self.shown.contains_key(field));
        self.arrive = None;
        self.raise = None;
        if let Some((_, banner)) = self
            .banner
            .take_if(|(field, _)| !self.shown.contains_key(field))
        {
            banner.clear();
        }
    }

    /// The problem shown for any of `fields`.
    pub fn problem(&self, fields: &[DraftField]) -> Option<&str> {
        fields
            .iter()
            .find_map(|field| self.shown.get(field))
            .map(|(_, text)| text.as_str())
    }

    /// The failing input of `field`'s shown problem, when it has several.
    pub fn input(&self, field: DraftField) -> Option<DraftInput> {
        self.inputs.get(&field).copied()
    }

    fn show(&mut self, error: &DraftError) {
        self.shown
            .insert(error.field, (error.section, error.to_string()));
        match error.input {
            Some(input) => self.inputs.insert(error.field, input),
            None => self.inputs.remove(&error.field),
        };
    }

    fn hide(&mut self, field: DraftField) {
        self.shown.remove(&field);
        self.inputs.remove(&field);
    }

    /// Whether a field of `section` shows a problem.
    pub fn marks(&self, section: Section) -> bool {
        self.shown.values().any(|(shown, _)| *shown == section)
    }

    /// Records that input `id` of `field` holds focus this frame.
    pub fn focused(&mut self, field: DraftField, id: egui::Id) {
        self.focus_seen = Some((field, id));
    }

    /// Checks a field whose input lost focus this frame, and re-checks the
    /// shown problems once the owner or draft changes, so a fixed field
    /// clears. `check` returns `None` for a field only the complete check can
    /// judge: its problem stays until `section`, the step shown, is edited.
    /// Returns whether the shown problems changed, so the next frame shows them.
    pub fn end_frame(
        &mut self,
        owner: Option<Identifier>,
        draft: &TokenDraft,
        section: Section,
        check: impl Fn(DraftField) -> Option<Result<(), DraftError>>,
    ) -> bool {
        let left = self.focus.filter(|focus| Some(*focus) != self.focus_seen);
        self.focus = self.focus_seen.take();
        let changed = self
            .checked
            .as_ref()
            .is_none_or(|(checked_owner, checked)| *checked_owner != owner || checked != draft);
        let mut fields: Vec<DraftField> = left.map(|(field, _)| field).into_iter().collect();
        if changed {
            fields.extend(self.shown.keys().copied());
        }
        let previous = (!fields.is_empty()).then(|| self.shown.clone());
        if !fields.is_empty() {
            for field in fields {
                match check(field) {
                    Some(result) => {
                        self.hide(field);
                        if let Err(error) = result {
                            self.show(&error);
                        }
                    }
                    None if self
                        .shown
                        .get(&field)
                        .is_some_and(|(shown, _)| *shown == section) =>
                    {
                        self.hide(field);
                    }
                    None => {}
                }
            }
            self.checked = Some((owner, draft.clone()));
            if let Some(previous) = &previous
                && self.banner.as_ref().is_some_and(|(field, _)| {
                    let now = self.shown.get(field);
                    now.is_none() || now != previous.get(field)
                })
                && let Some((_, banner)) = self.banner.take()
            {
                banner.clear();
            }
        }
        let marked: Vec<Section> = self.shown.values().map(|(shown, _)| *shown).collect();
        if let Some(newly) = marked.iter().find(|section| !self.marked.contains(section)) {
            self.reveal = Some(*newly);
        }
        self.marked = marked;
        previous.is_some_and(|previous| previous != self.shown)
    }
}

impl CreatorWorkspace {
    /// Moves within the approved sequence without changing any draft data.
    pub fn navigate(&mut self, forward: bool) {
        let index = Section::ALL
            .iter()
            .position(|section| *section == self.section)
            .unwrap_or(0);
        if forward && index + 1 < Section::ALL.len() {
            self.section = Section::ALL[index + 1];
        } else if !forward && index > 0 {
            self.section = Section::ALL[index - 1];
        }
    }

    /// Applies a reviewed proposal and retains an exact undo copy.
    pub fn apply_proposal(&mut self) {
        if let Some(proposal) = self.proposal.take() {
            self.ensure_schedule_inputs();
            self.undo_schedule_inputs = self.schedule_inputs.clone();
            self.undo = Some(std::mem::replace(&mut self.draft, proposal.draft));
            self.error = None;
        }
    }

    /// Restores every previous input, including inactive distributions.
    pub fn undo_proposal(&mut self) {
        if let Some(previous) = self.undo.take() {
            self.draft = previous;
            self.error = None;
            self.schedule_inputs = std::mem::take(&mut self.undo_schedule_inputs);
        }
    }
    fn ensure_schedule_inputs(&mut self) {
        for row in &self.draft.scheduled {
            self.schedule_inputs.entry(row.id).or_insert_with(|| {
                row.timestamp
                    .and_then(|ms| i64::try_from(ms).ok())
                    .and_then(chrono::DateTime::from_timestamp_millis)
                    .map(|time| LocalScheduleInput::new().with_time(time))
                    .unwrap_or_default()
                    .with_label("Allocation date and time")
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_sections_are_sequential_and_navigation_preserves_draft() {
        let mut state = CreatorWorkspace {
            draft: TokenDraft::example(true),
            ..Default::default()
        };
        let original = state.draft.clone();
        for section in Section::ALL {
            assert_eq!(state.section, section);
            state.navigate(true);
        }
        assert_eq!(state.section, Section::Review);
        for section in Section::ALL.into_iter().rev() {
            assert_eq!(state.section, section);
            state.navigate(false);
        }
        assert_eq!(state.draft, original);
    }

    #[test]
    fn comparison_cancel_apply_and_undo_preserve_complete_draft() {
        let mut state = CreatorWorkspace::default();
        state.draft.names[0].singular = "Studio".into();
        state.draft.documents = "{\"note\":{}}".into();
        state.draft.recurring.enabled = true;
        let original = state.draft.clone();
        state.proposal = Some(Proposal {
            title: "Fixed supply",
            draft: state.draft.example_proposal(false),
        });
        assert_eq!(state.draft, original);
        state.proposal = None;
        assert_eq!(state.draft, original);
        state.proposal = Some(Proposal {
            title: "Fixed supply",
            draft: state.draft.example_proposal(false),
        });
        state.apply_proposal();
        assert_eq!(state.draft.documents, original.documents);
        assert_eq!(state.draft.names, original.names);
        assert!(!state.draft.recurring.enabled);
        state.undo_proposal();
        assert_eq!(state.draft, original);
    }
    #[test]
    fn checkpoint_review_undo_restores_the_shown_schedule_instant() {
        use crate::model::token_creator::{Recipient, ScheduleDraft, amount::TokenAmountInput};
        use crate::ui::components::Component;
        let first = 1_900_000_020_000;
        let second = 1_900_086_420_000;
        let mut state = CreatorWorkspace::default();
        state.draft.scheduled_enabled = true;
        state.draft.scheduled.push(ScheduleDraft {
            id: 0,
            timestamp: Some(first),
            recipient: Recipient::Owner,
            amount: TokenAmountInput::tokens("1"),
        });
        state.proposal = Some(Proposal {
            title: "Fixed",
            draft: state.draft.example_proposal(false),
        });
        state.apply_proposal();
        state.draft.scheduled[0].timestamp = Some(second);
        state.schedule_inputs.insert(
            0,
            LocalScheduleInput::new()
                .with_time(chrono::DateTime::from_timestamp_millis(second as i64).unwrap()),
        );
        state.undo_proposal();
        assert_eq!(state.draft.scheduled[0].timestamp, Some(first));
        assert_eq!(state.schedule_inputs[&0].current_value(), Some(first));
    }

    /// A problem only the complete check can judge stays shown while the
    /// user edits other steps, and goes once its step is edited or the
    /// complete check passes.
    #[test]
    fn a_problem_only_the_full_check_judges_survives_unrelated_edits() {
        use crate::model::token_creator::DraftIssue;
        use dash_sdk::dpp::dashcore::Network;
        use dash_sdk::dpp::version::PlatformVersion;
        let mut draft = TokenDraft::example(false);
        let mut problems = DraftProblems::default();
        let error = DraftError::new(
            Section::Groups,
            DraftField::GroupMemberIdentity,
            DraftIssue::GroupTooSmall,
        );
        let shown = |problems: &DraftProblems| {
            problems
                .problem(&[DraftField::GroupMemberIdentity])
                .is_some()
        };
        let end_frame = |problems: &mut DraftProblems, draft: &TokenDraft, section| {
            problems.end_frame(None, draft, section, |field| {
                draft.check_field(field, None, Network::Testnet, PlatformVersion::latest(), 0)
            })
        };
        problems.report(&error, (None, draft.clone()), error.to_string(), true);
        draft.description = "Edited elsewhere".into();
        end_frame(&mut problems, &draft, Section::Documents);
        assert!(shown(&problems));
        assert!(problems.marks(Section::Groups));

        draft
            .groups
            .push(crate::model::token_creator::groups::GroupDraft::new(0));
        end_frame(&mut problems, &draft, Section::Groups);
        assert!(!shown(&problems), "editing its step clears it");

        problems.report(&error, (None, draft.clone()), error.to_string(), true);
        problems.passed();
        assert!(!shown(&problems), "a passing check clears it");
    }
}
