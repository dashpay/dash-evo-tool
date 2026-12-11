//! Stable local group references and checked weighted membership.

use super::rules::parse_identity;
use super::{DraftError, DraftField, DraftInput, DraftIssue, Section};
use dash_sdk::dpp::consensus::{ConsensusError, basic::basic_error::BasicError};
use dash_sdk::dpp::data_contract::group::{Group, v0::GroupV0};
use dash_sdk::dpp::version::PlatformVersion;
use std::collections::BTreeMap;
use std::ops::RangeInclusive;

const VALID_POWER: RangeInclusive<u32> = 1..=u16::MAX as u32;

/// One weighted group member, including incomplete text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberDraft {
    pub identity: String,
    pub weight: String,
}

impl Default for MemberDraft {
    fn default() -> Self {
        Self {
            identity: String::new(),
            weight: "1".into(),
        }
    }
}

/// A stable local ID is mapped to a contiguous protocol position during approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupDraft {
    pub position: u16,
    pub label: String,
    pub threshold: String,
    pub members: Vec<MemberDraft>,
}

impl GroupDraft {
    /// Starts an explicit two-member draft with a two-point requirement.
    pub fn new(position: u16) -> Self {
        Self {
            position,
            label: format!("Group {position}"),
            threshold: "2".into(),
            members: vec![MemberDraft::default(), MemberDraft::default()],
        }
    }

    /// Checks duplicates before map insertion and delegates protocol limits to DPP.
    pub fn parse(&self, version: &PlatformVersion) -> Result<Group, DraftError> {
        let position = self.position;
        let error = |input, issue: DraftIssue| {
            DraftError::new(Section::Groups, DraftField::GroupMembers, issue).at(input)
        };
        let threshold = DraftInput::GroupThreshold(position);
        let required_power = self
            .threshold
            .parse::<u32>()
            .map_err(|_| error(threshold, DraftIssue::GroupPower))?;
        let mut members = BTreeMap::new();
        let mut total = 0u64;
        for (index, member) in self.members.iter().enumerate() {
            let (identity_input, power_input) = (
                DraftInput::MemberIdentity(position, index),
                DraftInput::MemberPower(position, index),
            );
            let identity =
                parse_identity(&member.identity).map_err(|issue| error(identity_input, issue))?;
            let power = member
                .weight
                .parse::<u32>()
                .map_err(|_| error(power_input, DraftIssue::GroupPower))?;
            if !VALID_POWER.contains(&power) {
                return Err(error(power_input, DraftIssue::GroupPower));
            }
            if members.insert(identity, power).is_some() {
                return Err(error(identity_input, DraftIssue::DuplicateMember));
            }
            total += u64::from(power);
        }
        if !VALID_POWER.contains(&required_power) {
            return Err(error(threshold, DraftIssue::GroupPower));
        }
        if members.len() < 2 {
            return Err(error(
                DraftInput::AddMember(position),
                DraftIssue::GroupTooSmall,
            ));
        }
        if total < u64::from(required_power) {
            return Err(error(
                threshold,
                DraftIssue::UnreachableGroup {
                    required: required_power,
                    available: total,
                },
            ));
        }
        let group = Group::V0(GroupV0 {
            members,
            required_power,
        });
        let validation = dash_sdk::platform::DataContract::validate_groups(
            &BTreeMap::from([(0, group.clone())]),
            version,
        )
        .map_err(|source| {
            DraftError::protocol(Section::Groups, DraftField::Group, source)
                .at(DraftInput::Group(position))
        })?;
        if !validation.is_valid() {
            let input = match validation.errors.first() {
                Some(ConsensusError::BasicError(
                    BasicError::GroupMemberHasPowerOverLimitError(error),
                )) => self
                    .members
                    .iter()
                    .position(|member| {
                        parse_identity(&member.identity).ok() == Some(error.member_id())
                    })
                    .map(|index| DraftInput::MemberPower(position, index)),
                _ => None,
            };
            return Err(DraftError::consensus(
                Section::Groups,
                DraftField::Group,
                validation.errors,
            )
            .at(input.unwrap_or(DraftInput::Group(position))));
        }
        Ok(group)
    }

    /// Says N-of-M only when equal nonzero weights make that statement correct.
    pub fn power_summary(&self) -> String {
        let Ok(required) = self.threshold.parse::<u32>() else {
            return "Enter the required approval power.".into();
        };
        let Some(weights) = self
            .members
            .iter()
            .map(|member| member.weight.parse::<u32>().ok())
            .collect::<Option<Vec<_>>>()
        else {
            return "Enter each member's approval power.".into();
        };
        if !VALID_POWER.contains(&required)
            || weights.iter().any(|power| !VALID_POWER.contains(power))
        {
            return DraftIssue::GroupPower.to_string();
        }
        let Some(available) = weights
            .iter()
            .try_fold(0u64, |total, weight| total.checked_add(u64::from(*weight)))
        else {
            return DraftIssue::GroupPower.to_string();
        };
        if u64::from(required) > available {
            return DraftIssue::UnreachableGroup {
                required,
                available,
            }
            .to_string();
        }
        if let Some(weight) = weights
            .first()
            .copied()
            .filter(|weight| weights.iter().all(|other| other == weight))
        {
            let count = required.div_ceil(weight);
            format!(
                "{count} of {members} members must approve ({required} of {available} approval points).",
                members = weights.len()
            )
        } else {
            format!("{required} approval points are required; {available} are available.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dash_sdk::dpp::platform_value::string_encoding::Encoding;
    use dash_sdk::platform::Identifier;

    fn member(value: u8, weight: &str) -> MemberDraft {
        MemberDraft {
            identity: Identifier::from([value; 32]).to_string(Encoding::Base58),
            weight: weight.into(),
        }
    }

    #[test]
    fn duplicate_members_and_unreachable_power_are_refused() {
        let mut group = GroupDraft::new(7);
        group.members = vec![member(1, "1"), member(1, "2")];
        assert!(matches!(
            group.parse(PlatformVersion::latest()).unwrap_err().issue,
            DraftIssue::DuplicateMember
        ));
        group.members = vec![member(1, "1"), member(2, "1")];
        group.threshold = "3".into();
        assert!(matches!(
            group.parse(PlatformVersion::latest()).unwrap_err().issue,
            DraftIssue::UnreachableGroup { .. }
        ));
    }

    /// Platform refuses a member whose power alone exceeds the requirement;
    /// the problem leads to that member's power.
    #[test]
    fn a_member_with_power_over_the_requirement_leads_to_its_power() {
        let mut group = GroupDraft::new(4);
        group.members = vec![member(1, "1"), member(2, "3")];
        let error = group.parse(PlatformVersion::latest()).unwrap_err();
        assert!(
            matches!(error.issue, DraftIssue::Consensus { .. }),
            "{error:?}"
        );
        assert_eq!(error.input, Some(DraftInput::MemberPower(4, 1)));
    }

    /// A group with one member leads to its Add member button.
    #[test]
    fn a_group_with_one_member_leads_to_add_member() {
        let mut group = GroupDraft::new(2);
        group.members = vec![member(1, "2")];
        let error = group.parse(PlatformVersion::latest()).unwrap_err();
        assert!(
            matches!(error.issue, DraftIssue::GroupTooSmall),
            "{error:?}"
        );
        assert_eq!(error.input, Some(DraftInput::AddMember(2)));
    }

    /// An empty group leads to its Add member button instead of Required power.
    #[test]
    fn an_empty_group_leads_to_add_member() {
        let mut group = GroupDraft::new(2);
        group.members.clear();
        let error = group.parse(PlatformVersion::latest()).unwrap_err();
        assert!(
            matches!(error.issue, DraftIssue::GroupTooSmall),
            "{error:?}"
        );
        assert_eq!(error.input, Some(DraftInput::AddMember(2)));
    }

    /// A one-member group whose power is below the requirement still leads to Add member.
    #[test]
    fn a_one_member_group_below_required_power_leads_to_add_member() {
        let mut group = GroupDraft::new(2);
        group.members = vec![member(1, "1")];
        let error = group.parse(PlatformVersion::latest()).unwrap_err();
        assert!(
            matches!(error.issue, DraftIssue::GroupTooSmall),
            "{error:?}"
        );
        assert_eq!(error.input, Some(DraftInput::AddMember(2)));
    }

    #[test]
    fn approval_summary_reports_only_reachable_member_counts() {
        let mut group = GroupDraft::new(0);
        assert!(
            group
                .power_summary()
                .starts_with("2 of 2 members must approve")
        );
        group.threshold = "3".into();
        assert_eq!(
            group.power_summary(),
            DraftIssue::UnreachableGroup {
                required: 3,
                available: 2
            }
            .to_string()
        );

        for power in ["0", "65536"] {
            group.threshold = power.into();
            assert_eq!(group.power_summary(), DraftIssue::GroupPower.to_string());
            group.threshold = "2".into();
            group.members[0].weight = power.into();
            assert_eq!(group.power_summary(), DraftIssue::GroupPower.to_string());
            group.members[0].weight = "1".into();
        }
    }

    #[test]
    fn weighted_summary_does_not_invent_a_member_count() {
        let mut group = GroupDraft::new(9);
        group.members = vec![member(1, "1"), member(2, "2"), member(3, "2")];
        group.threshold = "3".into();
        assert_eq!(
            group.power_summary(),
            "3 approval points are required; 5 are available."
        );
        assert!(group.parse(PlatformVersion::latest()).is_ok());
    }
}
