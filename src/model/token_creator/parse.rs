use super::rules::{RuleKind, parse_identity};
use super::*;
use dash_sdk::dpp::dashcore::Network;
use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
use dash_sdk::dpp::data_contract::associated_token::{
    token_configuration_convention::{
        TokenConfigurationConvention, v0::TokenConfigurationConventionV0,
    },
    token_configuration_localization::{
        TokenConfigurationLocalization, v0::TokenConfigurationLocalizationV0,
    },
    token_distribution_rules::v0::TokenDistributionRulesV0,
    token_keeps_history_rules::v0::TokenKeepsHistoryRulesV0,
    token_perpetual_distribution::{
        TokenPerpetualDistribution, distribution_recipient::TokenDistributionRecipient,
        reward_distribution_type::RewardDistributionType, v0::TokenPerpetualDistributionV0,
    },
    token_pre_programmed_distribution::{
        TokenPreProgrammedDistribution, v0::TokenPreProgrammedDistributionV0,
    },
};
use dash_sdk::dpp::data_contract::document_type::validate_private_document_entry_size;
use dash_sdk::dpp::data_contract::group::Group;
use dash_sdk::dpp::version::PlatformVersion;
use dash_sdk::platform::Identifier;
use std::collections::{BTreeMap, BTreeSet};

/// Groups by contract position, and each draft position's contract position.
type ParsedGroups = (BTreeMap<u16, Group>, BTreeMap<u16, u16>);

/// Scheduled amounts by time and recipient; `None` is the owner when the
/// owner is not known.
type Schedule = BTreeMap<u64, BTreeMap<Option<Identifier>, u64>>;

impl Recipient {
    /// Resolves owner and specific identities for an initial or scheduled allocation.
    pub fn identity(&self, owner: Identifier) -> Result<Identifier, DraftIssue> {
        match self {
            Self::Owner | Self::None => Ok(owner),
            Self::Identity(text) => parse_identity(text),
            Self::EvoNodes => Err(DraftIssue::Identity),
        }
    }
}

impl RecurringDraft {
    /// Parses and validates an enabled recurring allocation against the selected network.
    pub fn parse(
        &self,
        decimals: u8,
        network: Network,
        version: &PlatformVersion,
    ) -> Result<Option<TokenPerpetualDistribution>, DraftError> {
        if !self.enabled {
            return Ok(None);
        }
        let error =
            |issue| DraftError::new(Section::Distribution, DraftField::RecurringInterval, issue);
        let interval = self
            .interval
            .parse::<u64>()
            .map_err(|_| error(DraftIssue::Interval))?;
        if interval == 0 {
            return Err(error(DraftIssue::Interval));
        }
        let function = self.functions[self.function as usize].parse(decimals, 0, version)?;
        let distribution_type = match self.interval_kind {
            IntervalKind::Time => RewardDistributionType::TimeBasedDistribution {
                interval: self
                    .time_unit
                    .milliseconds(interval)
                    .ok_or_else(|| error(DraftIssue::Interval))?,
                function,
            },
            IntervalKind::Blocks => {
                RewardDistributionType::BlockBasedDistribution { interval, function }
            }
            IntervalKind::Epochs => RewardDistributionType::EpochBasedDistribution {
                interval: interval
                    .try_into()
                    .map_err(|_| error(DraftIssue::Interval))?,
                function,
            },
        };
        let validation = distribution_type
            .validate_structure_interval(network, version)
            .map_err(|source| {
                DraftError::protocol(Section::Distribution, DraftField::RecurringInterval, source)
            })?;
        if !validation.is_valid() {
            return Err(DraftError::consensus(
                Section::Distribution,
                DraftField::RecurringInterval,
                validation.errors,
            ));
        }
        let distribution_recipient = match &self.recipient {
            Recipient::Owner => TokenDistributionRecipient::ContractOwner,
            Recipient::Identity(text) => TokenDistributionRecipient::Identity(
                parse_identity(text)
                    .map_err(|issue| error(issue).at(DraftInput::RecurringRecipient))?,
            ),
            Recipient::EvoNodes if self.interval_kind == IntervalKind::Epochs => {
                TokenDistributionRecipient::EvonodesByParticipation
            }
            Recipient::EvoNodes => {
                return Err(error(DraftIssue::EvoNodeInterval).at(DraftInput::IntervalKind));
            }
            Recipient::None => {
                return Err(error(DraftIssue::Identity).at(DraftInput::RecurringRecipient));
            }
        };
        Ok(Some(TokenPerpetualDistribution::V0(
            TokenPerpetualDistributionV0 {
                distribution_type,
                distribution_recipient,
            },
        )))
    }
}

impl TokenDraft {
    /// Validates the draft into one immutable protocol configuration. No network or IO occurs.
    pub fn parse(
        &self,
        owner: Identifier,
        network: Network,
        version: &PlatformVersion,
        now_ms: u64,
    ) -> Result<TokenContractParams, DraftError> {
        self.parse_for(Some(owner), network, version, now_ms)
    }

    /// Checks the whole draft offline with the steps the check before payment
    /// runs, network checks aside. Without the `owner`, scheduled rows for the
    /// owner are compared only with each other.
    pub fn validate(
        &self,
        owner: Option<Identifier>,
        network: Network,
        version: &PlatformVersion,
        now_ms: u64,
    ) -> Result<(), DraftError> {
        let params = self.parse_for(owner, network, version, now_ms)?;
        let contract =
            super::contract::canonical_contract(owner.unwrap_or_default(), 1, params, version)?;
        // The SDK's private document preflight, which the check before payment runs.
        for document_type in contract.document_types().values() {
            validate_private_document_entry_size(document_type.as_ref())
                .map_err(|source| DraftError::private_documents(source, version))?;
        }
        Ok(())
    }

    /// [`Self::parse`]; a missing `owner` is replaced by the all-zero
    /// identity, which no rule judged here depends on.
    fn parse_for(
        &self,
        owner: Option<Identifier>,
        network: Network,
        version: &PlatformVersion,
        now_ms: u64,
    ) -> Result<TokenContractParams, DraftError> {
        let placeholder = owner.unwrap_or_default();
        self.check_policy()?;
        self.check_decimals()?;
        let token_names = self.parse_names(version)?;
        let description = self.parse_description()?;
        let base_supply = self.parse_initial()?;
        let max_supply = self.parse_maximum(base_supply)?;
        let (groups, remap) = self.parse_groups(version)?;
        let positions: BTreeSet<_> = remap.keys().copied().collect();
        self.check_main_group(&positions)?;
        let mut rules = self.permissions.parse(&positions, self.main_group)?;
        let remap_actor = |actor: &mut AuthorizedActionTakers| {
            if let AuthorizedActionTakers::Group(position) = actor
                && let Some(mapped) = remap.get(position)
            {
                *position = *mapped;
            }
        };
        for rule in &mut rules {
            let ChangeControlRules::V0(rule) = rule;
            remap_actor(&mut rule.authorized_to_make_change);
            remap_actor(&mut rule.admin_action_takers);
        }
        let mut main_control_group_change_authorized = self.parse_main_group_change(&positions)?;
        remap_actor(&mut main_control_group_change_authorized);
        let destination = self.parse_mint_destination(placeholder)?;
        let perpetual_distribution = self.recurring.parse(self.decimals, network, version)?;
        let pre_programmed_distribution =
            self.parse_schedule(owner, now_ms)?.map(|distributions| {
                TokenPreProgrammedDistribution::V0(TokenPreProgrammedDistributionV0 {
                    distributions: distributions
                        .into_iter()
                        .map(|(time, allocations)| {
                            let allocations = allocations
                                .into_iter()
                                .map(|(recipient, amount)| {
                                    (recipient.unwrap_or(placeholder), amount)
                                })
                                .collect();
                            (time, allocations)
                        })
                        .collect(),
                })
            });
        let once_amount = self.parse_once_amount()?;
        let distribution_rules = crate::model::token::distribution_rules_with_once_per_identity(
            TokenDistributionRulesV0 {
                perpetual_distribution,
                pre_programmed_distribution,
                perpetual_distribution_rules: rules[RuleKind::Recurring as usize].clone(),
                new_tokens_destination_identity: destination,
                new_tokens_destination_identity_rules: rules[RuleKind::Destination as usize]
                    .clone(),
                minting_allow_choosing_destination: self.permissions.allow_mint_recipient_choice,
                minting_allow_choosing_destination_rules: rules[RuleKind::Override as usize]
                    .clone(),
                change_direct_purchase_pricing_rules: rules[RuleKind::Pricing as usize].clone(),
            },
            once_amount,
        );
        let history = self.history;
        Ok(TokenContractParams {
            token_names,
            contract_keywords: self.parse_keywords()?,
            token_description: (!description.is_empty()).then(|| description.to_owned()),
            should_capitalize: self.capitalize,
            decimals: self.decimals,
            base_supply,
            max_supply,
            start_paused: self.start_paused,
            allow_transfers_to_frozen_identities: self.allow_receive_frozen,
            keeps_history: TokenKeepsHistoryRulesV0 {
                keeps_transfer_history: history[0],
                keeps_freezing_history: history[1],
                keeps_minting_history: history[2],
                keeps_burning_history: history[3],
                keeps_direct_pricing_history: history[4],
                keeps_direct_purchase_history: history[5],
            }
            .into(),
            main_control_group: self
                .main_group
                .and_then(|position| remap.get(&position).copied()),
            manual_minting_rules: rules[RuleKind::Mint as usize].clone(),
            manual_burning_rules: rules[RuleKind::Burn as usize].clone(),
            freeze_rules: rules[RuleKind::Freeze as usize].clone(),
            unfreeze_rules: rules[RuleKind::Unfreeze as usize].clone(),
            destroy_frozen_funds_rules: rules[RuleKind::Destroy as usize].clone(),
            emergency_action_rules: rules[RuleKind::Pause as usize].clone(),
            max_supply_change_rules: rules[RuleKind::Cap as usize].clone(),
            conventions_change_rules: rules[RuleKind::Conventions as usize].clone(),
            main_control_group_change_authorized,
            distribution_rules,
            groups,
            document_schemas: self.parse_documents()?,
            marketplace_rules: rules[RuleKind::Marketplace as usize].clone(),
            transferable: self.transferable,
        })
    }

    /// Checks one field with the same step [`Self::parse`] runs for it, so
    /// both report the same problem. `None`: only the complete check can
    /// judge the field. Without the `owner`, scheduled rows for the owner are
    /// compared only with each other.
    pub fn check_field(
        &self,
        field: DraftField,
        owner: Option<Identifier>,
        network: Network,
        version: &PlatformVersion,
        now_ms: u64,
    ) -> Option<Result<(), DraftError>> {
        let positions = || self.groups.iter().map(|group| group.position).collect();
        Some(match field {
            DraftField::StartingPolicy => self.check_policy(),
            DraftField::DecimalPlaces => self.check_decimals(),
            DraftField::TokenNames => self.parse_names(version).map(drop),
            DraftField::Description => self.parse_description().map(drop),
            DraftField::InitialSupply => self.parse_initial().map(drop),
            DraftField::MaximumSupply => self
                .parse_maximum(self.parse_initial().unwrap_or_default())
                .map(drop),
            DraftField::DefaultMintRecipient => self
                .parse_mint_destination(owner.unwrap_or_default())
                .map(drop),
            DraftField::Rule(kind) => self
                .permissions
                .parse_rule(kind, &positions(), self.main_group)
                .map(drop),
            DraftField::RecurringInterval
            | DraftField::RecurringFunction
            | DraftField::FunctionParameter(_)
            | DraftField::PhaseAmount => self
                .recurring
                .parse(self.decimals, network, version)
                .map(drop),
            DraftField::ScheduledAllocation | DraftField::ScheduledAmount => {
                self.parse_schedule(owner, now_ms).map(drop)
            }
            DraftField::AmountPerIdentity => self.parse_once_amount().map(drop),
            DraftField::SearchKeywords => self.parse_keywords().map(drop),
            DraftField::DocumentTypeJson => self.parse_documents().map(drop),
            DraftField::Groups
            | DraftField::Group
            | DraftField::GroupMembers
            | DraftField::GroupPosition => self.parse_groups(version).map(drop),
            DraftField::MainGroup | DraftField::MainGroupReplacement => {
                let positions = positions();
                self.check_main_group(&positions)
                    .and_then(|()| self.parse_main_group_change(&positions).map(drop))
            }
            _ => return None,
        })
    }

    /// The first group member input holding `identity`, for a problem only
    /// the complete check finds with that member.
    pub fn member_input(&self, identity: Identifier) -> Option<DraftInput> {
        self.groups.iter().find_map(|group| {
            group
                .members
                .iter()
                .position(|member| parse_identity(&member.identity).ok() == Some(identity))
                .map(|member| DraftInput::MemberIdentity(group.position, member))
        })
    }

    /// The draft's groups by contract position, and each draft position's
    /// contract position.
    fn parse_groups(&self, version: &PlatformVersion) -> Result<ParsedGroups, DraftError> {
        let mut groups = BTreeMap::new();
        let mut remap = BTreeMap::new();
        for (index, group) in self.groups.iter().enumerate() {
            let error = |issue| {
                DraftError::new(Section::Groups, DraftField::GroupPosition, issue)
                    .at(DraftInput::Group(group.position))
            };
            let position = u16::try_from(index).map_err(|_| error(DraftIssue::Unsigned))?;
            groups.insert(position, group.parse(version)?);
            if remap.insert(group.position, position).is_some() {
                return Err(error(DraftIssue::DuplicateGroup));
            }
        }
        Ok((groups, remap))
    }

    fn check_main_group(&self, positions: &BTreeSet<u16>) -> Result<(), DraftError> {
        if self
            .main_group
            .is_some_and(|position| !positions.contains(&position))
        {
            return Err(DraftError::new(
                Section::Groups,
                DraftField::MainGroup,
                DraftIssue::MissingGroup,
            ));
        }
        Ok(())
    }

    fn parse_main_group_change(
        &self,
        positions: &BTreeSet<u16>,
    ) -> Result<AuthorizedActionTakers, DraftError> {
        self.permissions
            .main_group_change
            .parse(positions, self.main_group)
            .map_err(|issue| {
                DraftError::new(Section::Groups, DraftField::MainGroupReplacement, issue)
            })
    }

    fn check_policy(&self) -> Result<(), DraftError> {
        if self.policy == Policy::Unselected {
            return Err(DraftError::new(
                Section::Basics,
                DraftField::StartingPolicy,
                DraftIssue::Policy,
            ));
        }
        Ok(())
    }

    fn check_decimals(&self) -> Result<(), DraftError> {
        if self.decimals > 16 {
            return Err(DraftError::new(
                Section::Supply,
                DraftField::DecimalPlaces,
                DraftIssue::Amount(AmountError::Decimals),
            ));
        }
        Ok(())
    }

    fn parse_description(&self) -> Result<&str, DraftError> {
        let description = self.description.trim();
        if !description.is_empty() && !(3..=100).contains(&description.len()) {
            return Err(DraftError::new(
                Section::Documents,
                DraftField::Description,
                DraftIssue::Description,
            ));
        }
        Ok(description)
    }

    fn parse_initial(&self) -> Result<TokenAmount, DraftError> {
        let base_supply = self.initial.parse(self.decimals).map_err(|source| {
            DraftError::new(Section::Supply, DraftField::InitialSupply, source.into())
        })?;
        if base_supply > i64::MAX as u64 {
            return Err(DraftError::new(
                Section::Supply,
                DraftField::InitialSupply,
                DraftIssue::Allocation,
            ));
        }
        Ok(base_supply)
    }

    fn parse_maximum(&self, base_supply: TokenAmount) -> Result<Option<TokenAmount>, DraftError> {
        let max_supply = if self.no_maximum {
            None
        } else {
            Some(self.maximum.parse(self.decimals).map_err(|source| {
                DraftError::new(Section::Supply, DraftField::MaximumSupply, source.into())
            })?)
        };
        if max_supply.is_some_and(|maximum| maximum < base_supply) {
            return Err(DraftError::new(
                Section::Supply,
                DraftField::MaximumSupply,
                DraftIssue::Supply,
            ));
        }
        Ok(max_supply)
    }

    fn parse_mint_destination(&self, owner: Identifier) -> Result<Option<Identifier>, DraftError> {
        let destination = match &self.mint_recipient {
            Recipient::None => None,
            other => Some(other.identity(owner).map_err(|issue| {
                DraftError::new(Section::Supply, DraftField::DefaultMintRecipient, issue)
            })?),
        };
        let override_rule = self.permissions.get(RuleKind::Override);
        if destination.is_none()
            && !self.permissions.allow_mint_recipient_choice
            && (override_rule.performer != ActorDraft::NoOne
                || override_rule.administrator != ActorDraft::NoOne)
        {
            return Err(DraftError::new(
                Section::Supply,
                DraftField::DefaultMintRecipient,
                DraftIssue::MintDestination,
            ));
        }
        Ok(destination)
    }

    fn parse_once_amount(&self) -> Result<Option<TokenAmount>, DraftError> {
        if !self.once_enabled {
            return Ok(None);
        }
        let amount = self.once_amount.parse(self.decimals).map_err(|source| {
            DraftError::new(
                Section::Distribution,
                DraftField::AmountPerIdentity,
                source.into(),
            )
        })?;
        if amount == 0 || amount > crate::model::token::MAX_ONCE_PER_IDENTITY_AMOUNT {
            return Err(DraftError::new(
                Section::Distribution,
                DraftField::AmountPerIdentity,
                DraftIssue::Allocation,
            ));
        }
        Ok(Some(amount))
    }

    fn parse_names(
        &self,
        version: &PlatformVersion,
    ) -> Result<Vec<(String, String, String)>, DraftError> {
        let error = |issue| DraftError::new(Section::Basics, DraftField::TokenNames, issue);
        let mut languages = BTreeSet::new();
        let mut localizations = BTreeMap::new();
        for (row, name) in self.names.iter().enumerate() {
            let inputs = [
                (&name.singular, DraftInput::NameSingular(row)),
                (&name.plural, DraftInput::NamePlural(row)),
            ];
            if let Some((_, input)) = inputs.iter().find(|(text, _)| text.is_empty()) {
                return Err(error(DraftIssue::Name).at(*input));
            }
            for (text, input) in inputs {
                if !(3..=25).contains(&text.len())
                    || text.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    return Err(error(DraftIssue::NameFormat).at(input));
                }
            }
            if !languages.insert(name.language.to_lowercase()) {
                return Err(error(DraftIssue::Language).at(DraftInput::NameLanguage(row)));
            }
            localizations.insert(
                name.language.clone(),
                TokenConfigurationLocalization::V0(TokenConfigurationLocalizationV0 {
                    singular_form: name.singular.clone(),
                    plural_form: name.plural.clone(),
                    should_capitalize: self.capitalize,
                }),
            );
        }
        if !languages.contains("en") {
            return Err(error(DraftIssue::Language).at(DraftInput::NameLanguage(0)));
        }
        let conventions = TokenConfigurationConvention::V0(TokenConfigurationConventionV0 {
            decimals: self.decimals,
            localizations,
        });
        let validation = conventions
            .validate_localizations(version)
            .map_err(|source| {
                DraftError::protocol(Section::Basics, DraftField::TokenNames, source)
            })?;
        if !validation.is_valid() {
            return Err(DraftError::consensus(
                Section::Basics,
                DraftField::TokenNames,
                validation.errors,
            ));
        }
        Ok(self
            .names
            .iter()
            .map(|name| {
                (
                    name.singular.clone(),
                    name.plural.clone(),
                    name.language.clone(),
                )
            })
            .collect())
    }

    /// The actual unique search keywords, including every name marked searchable.
    pub fn parse_keywords(&self) -> Result<Vec<String>, DraftError> {
        let mut keywords = BTreeSet::new();
        for text in self
            .keywords
            .split(',')
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .chain(
                self.names
                    .iter()
                    .filter(|name| name.searchable)
                    .map(|name| name.singular.as_str()),
            )
        {
            // DPP lowercases during contract reconstruction. Validate and deduplicate
            // that exact representation, including Unicode expansions such as İ → i̇.
            let canonical = text.to_lowercase();
            if !(3..=50).contains(&canonical.len())
                || canonical
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(DraftError::new(
                    Section::Documents,
                    DraftField::SearchKeywords,
                    DraftIssue::Keyword,
                ));
            }
            keywords.insert(canonical);
        }
        if keywords.len() > 50 {
            return Err(DraftError::new(
                Section::Documents,
                DraftField::SearchKeywords,
                DraftIssue::Keyword,
            ));
        }
        Ok(keywords.into_iter().collect())
    }

    /// Parses the document map afresh, so clearing it always removes old definitions.
    pub fn parse_documents(
        &self,
    ) -> Result<Option<BTreeMap<String, serde_json::Value>>, DraftError> {
        let error =
            |issue| DraftError::new(Section::Documents, DraftField::DocumentTypeJson, issue);
        let text = self.documents.trim();
        if text.is_empty() {
            return Ok(None);
        }
        if text.len() > 1_048_576 {
            return Err(error(DraftIssue::DocumentsSize));
        }
        let super::document_json::UniqueJson(value) = serde_json::from_str(text)
            .map_err(|source| error(DraftIssue::DocumentsJson { source }))?;
        let map = value
            .as_object()
            .ok_or_else(|| error(DraftIssue::DocumentsShape))?;
        if map.values().any(|schema| !schema.is_object()) {
            return Err(error(DraftIssue::DocumentsShape));
        }
        if map.is_empty() {
            return Ok(None);
        }
        validate_document_references(&value).map_err(error)?;
        Ok(Some(
            map.iter()
                .map(|(name, schema)| (name.clone(), schema.clone()))
                .collect(),
        ))
    }

    /// The scheduled allocations by time and recipient.
    fn parse_schedule(
        &self,
        owner: Option<Identifier>,
        now_ms: u64,
    ) -> Result<Option<Schedule>, DraftError> {
        if !self.scheduled_enabled {
            return Ok(None);
        }
        let error = |issue| {
            DraftError::new(
                Section::Distribution,
                DraftField::ScheduledAllocation,
                issue,
            )
        };
        if self.scheduled.is_empty() {
            return Err(error(DraftIssue::EmptySchedule));
        }
        let mut distributions = Schedule::new();
        for allocation in &self.scheduled {
            let at = |input: fn(u64) -> DraftInput, issue| error(issue).at(input(allocation.id));
            let timestamp = allocation
                .timestamp
                .filter(|timestamp| *timestamp > now_ms)
                .ok_or_else(|| at(DraftInput::ScheduleTime, DraftIssue::ScheduleTime))?;
            let recipient = match (&allocation.recipient, owner) {
                (Recipient::Owner | Recipient::None, None) => None,
                (recipient, owner) => Some(
                    recipient
                        .identity(owner.unwrap_or_default())
                        .map_err(|issue| at(DraftInput::ScheduleRecipient, issue))?,
                ),
            };
            let amount = allocation
                .amount
                .parse(self.decimals)
                .map_err(|source| at(DraftInput::ScheduleAmount, source.into()))?;
            if amount == 0 || amount > i64::MAX as u64 {
                return Err(at(DraftInput::ScheduleAmount, DraftIssue::Allocation));
            }
            if distributions
                .entry(timestamp)
                .or_default()
                .insert(recipient, amount)
                .is_some()
            {
                return Err(at(DraftInput::ScheduleTime, DraftIssue::DuplicateSchedule));
            }
        }
        for allocations in distributions.values() {
            if allocations
                .values()
                .try_fold(0u64, |sum, amount| sum.checked_add(*amount))
                .is_none_or(|sum| sum > i64::MAX as u64)
            {
                return Err(error(DraftIssue::Allocation));
            }
        }
        Ok(Some(distributions))
    }
}

// A fragment is the only reference that cannot escape the supplied document.
fn validate_document_references(value: &serde_json::Value) -> Result<(), DraftIssue> {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                if matches!(
                    key.as_str(),
                    "$ref" | "$dynamicRef" | "$recursiveRef" | "$id"
                ) && child
                    .as_str()
                    .is_some_and(|reference| !reference.starts_with('#'))
                {
                    return Err(DraftIssue::ExternalDocumentReference);
                }
                validate_document_references(child)?;
            }
        }
        serde_json::Value::Array(values) => {
            for child in values {
                validate_document_references(child)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dash_sdk::dpp::data_contract::associated_token::token_distribution_rules::accessors::v0::TokenDistributionRulesV0Getters;

    fn field_check(
        draft: &TokenDraft,
        field: DraftField,
        owner: Option<Identifier>,
    ) -> Result<(), DraftError> {
        draft
            .check_field(
                field,
                owner,
                Network::Testnet,
                PlatformVersion::latest(),
                1000,
            )
            .unwrap_or_else(|| panic!("{field} is checked on leaving"))
    }

    fn parse(draft: &TokenDraft) -> Result<TokenContractParams, DraftError> {
        draft.parse(
            Identifier::from([7; 32]),
            Network::Testnet,
            PlatformVersion::latest(),
            1000,
        )
    }

    #[test]
    fn blank_maximum_zero_and_unlimited_are_three_distinct_inputs() {
        let mut draft = TokenDraft::example(false);
        draft.maximum.text.clear();
        assert!(parse(&draft).is_err());
        draft.maximum.text = "0".into();
        assert!(parse(&draft).is_err());
        draft.initial.text = "0".into();
        assert_eq!(parse(&draft).unwrap().max_supply, Some(0));
        draft.no_maximum = true;
        assert_eq!(parse(&draft).unwrap().max_supply, None);
    }

    #[test]
    fn scheduled_instants_stay_exact_and_duplicates_are_rejected() {
        let mut draft = TokenDraft::example(false);
        draft.scheduled_enabled = true;
        draft.scheduled.push(ScheduleDraft {
            id: 1,
            timestamp: Some(100_000),
            recipient: Recipient::Owner,
            amount: TokenAmountInput::tokens("2"),
        });
        let first = parse(&draft).unwrap();
        let later = draft
            .parse(
                Identifier::from([7; 32]),
                Network::Testnet,
                PlatformVersion::latest(),
                2000,
            )
            .unwrap();
        assert_eq!(
            first.distribution_rules.pre_programmed_distribution(),
            later.distribution_rules.pre_programmed_distribution()
        );
        draft.scheduled.push(draft.scheduled[0].clone());
        assert!(matches!(
            parse(&draft).unwrap_err().issue,
            DraftIssue::DuplicateSchedule
        ));
    }

    /// Platform bounds both name forms at 3 to 25 UTF-8 bytes, not characters.
    #[test]
    fn token_names_are_bounded_in_utf8_bytes() {
        let check = |name: &str| {
            let mut draft = TokenDraft::example(false);
            draft.names[0].singular = name.into();
            draft.names[0].plural = name.into();
            draft
                .parse_names(PlatformVersion::latest())
                .map(|_| ())
                .map_err(|error| error.issue)
        };
        assert!(
            check("金币").is_ok(),
            "two three-byte characters are six bytes"
        );
        assert!(check(&format!("{}a", "é".repeat(12))).is_ok(), "25 bytes");
        assert!(matches!(
            check(&"é".repeat(13)),
            Err(DraftIssue::NameFormat)
        ));
        assert!(matches!(check("ab"), Err(DraftIssue::NameFormat)));
    }

    #[test]
    fn clearing_document_json_removes_previous_schemas() {
        let mut draft = TokenDraft::example(false);
        draft.documents = r#"{"note":{"type":"object","properties":{}}}"#.into();
        assert!(draft.parse_documents().unwrap().is_some());
        draft.documents.clear();
        assert!(draft.parse_documents().unwrap().is_none());
    }

    #[test]
    fn deleting_a_referenced_group_never_retargets_any_rule() {
        let mut draft = TokenDraft::example(false);
        draft.groups = vec![GroupDraft::new(0), GroupDraft::new(3)];
        draft.permissions.get_mut(RuleKind::Mint).performer = ActorDraft::Group(3);
        assert!(!draft.remove_group(3));
        assert!(draft.remove_group(0));
        assert_eq!(draft.groups[0].position, 3);
        assert_eq!(
            draft.permissions.get(RuleKind::Mint).performer,
            ActorDraft::Group(3)
        );
    }
    #[test]
    fn document_references_cannot_read_http_or_local_files() {
        for reference in [
            "https://example.invalid/private",
            "file:///etc/passwd",
            "../private.json",
        ] {
            let draft = TokenDraft {
                documents: serde_json::json!({"note": {"type": "object", "properties": {"field": {"$ref": reference}}}}).to_string(),
                ..TokenDraft::default()
            };
            assert!(draft.parse_documents().is_err(), "accepted {reference}");
        }
        let draft = TokenDraft {
            documents: r##"{"note":{"type":"object","$defs":{"name":{"type":"string"}},"properties":{"name":{"$ref":"#/$defs/name"}}}}"##.into(),
            ..TokenDraft::default()
        };
        assert!(draft.parse_documents().is_ok());
    }

    #[test]
    fn removing_unrelated_group_preserves_logical_authority_in_snapshot() {
        use super::super::groups::MemberDraft;
        use dash_sdk::dpp::data_contract::group::Group;
        use dash_sdk::dpp::platform_value::string_encoding::Encoding;
        let mut draft = TokenDraft::example(false);
        draft.groups = (0..3)
            .map(|position| {
                let mut group = GroupDraft::new(position);
                group.members = [position as u8 + 1, position as u8 + 11]
                    .map(|value| MemberDraft {
                        identity: Identifier::from([value; 32]).to_string(Encoding::Base58),
                        weight: "1".into(),
                    })
                    .into();
                group
            })
            .collect();
        draft.permissions.get_mut(RuleKind::Mint).performer = ActorDraft::Group(2);
        let before = parse(&draft).unwrap();
        assert!(draft.remove_group(0));
        let after = parse(&draft).unwrap();
        let ChangeControlRules::V0(rule) = after.manual_minting_rules;
        assert_eq!(
            rule.authorized_to_make_change,
            AuthorizedActionTakers::Group(1)
        );
        let Group::V0(before_group) = &before.groups[&2];
        let Group::V0(after_group) = &after.groups[&1];
        assert_eq!(before_group.members, after_group.members);
    }

    #[test]
    fn duplicate_document_names_or_nested_keys_are_rejected() {
        for text in [
            r#"{"note":{},"note":{}}"#,
            r#"{"note":{"type":"object","type":"string"}}"#,
        ] {
            let draft = TokenDraft {
                documents: text.into(),
                ..Default::default()
            };
            assert!(draft.parse_documents().is_err());
        }
    }

    #[test]
    fn owner_alias_and_same_explicit_identity_are_duplicate_allocations() {
        use dash_sdk::dpp::platform_value::string_encoding::Encoding;
        let mut draft = TokenDraft::example(false);
        draft.scheduled_enabled = true;
        draft.scheduled = vec![
            ScheduleDraft {
                id: 0,
                timestamp: Some(100_000),
                recipient: Recipient::Owner,
                amount: TokenAmountInput::tokens("1"),
            },
            ScheduleDraft {
                id: 1,
                timestamp: Some(100_000),
                recipient: Recipient::Identity(
                    Identifier::from([7; 32]).to_string(Encoding::Base58),
                ),
                amount: TokenAmountInput::tokens("2"),
            },
        ];
        assert!(matches!(
            parse(&draft).unwrap_err().issue,
            DraftIssue::DuplicateSchedule
        ));
    }
    /// Whether the network accepts these features is Platform's decision, not
    /// a protocol number this build hard-codes.
    #[test]
    fn non_transferable_and_once_per_identity_drafts_are_left_to_platform() {
        let owner = Identifier::from([9; 32]);
        let version = PlatformVersion::get(13).unwrap();
        let mut draft = TokenDraft::example(false);
        draft.transferable = false;
        draft.once_enabled = true;
        draft.once_amount = TokenAmountInput::tokens("1");
        assert!(draft.parse(owner, Network::Testnet, version, 0).is_ok());
    }

    #[test]
    fn token_registration_protocol_limits_are_enforced_before_signing() {
        let owner = Identifier::from([9; 32]);
        let version = PlatformVersion::latest();
        let mut draft = TokenDraft::example(false);
        draft.initial = TokenAmountInput {
            text: (i64::MAX as u64 + 1).to_string(),
            base_units: true,
        };
        draft.no_maximum = true;
        assert!(draft.parse(owner, Network::Testnet, version, 0).is_err());
        let mut draft = TokenDraft::example(false);
        draft.keywords = "é".repeat(30);
        assert!(draft.parse(owner, Network::Testnet, version, 0).is_err());
        draft.keywords = (0..51)
            .map(|i| format!("key{i}"))
            .collect::<Vec<_>>()
            .join(",");
        assert!(draft.parse(owner, Network::Testnet, version, 0).is_err());
        let mut draft = TokenDraft::example(false);
        draft.scheduled_enabled = true;
        draft.scheduled =
            vec![
                ScheduleDraft {
                    id: 0,
                    timestamp: Some(100_000),
                    recipient: Recipient::Owner,
                    amount: TokenAmountInput {
                        text: i64::MAX.to_string(),
                        base_units: true,
                    },
                },
                ScheduleDraft {
                    id: 1,
                    timestamp: Some(100_000),
                    recipient: Recipient::Identity(Identifier::from([8; 32]).to_string(
                        dash_sdk::dpp::platform_value::string_encoding::Encoding::Base58,
                    )),
                    amount: TokenAmountInput {
                        text: "1".into(),
                        base_units: true,
                    },
                },
            ];
        assert!(draft.parse(owner, Network::Testnet, version, 0).is_err());
    }

    /// Leaving a field checks it with the same step the full check runs, so
    /// both report the same field and problem.
    #[test]
    fn a_field_check_reports_what_the_full_check_reports() {
        type Break = fn(&mut TokenDraft);
        let breaks: [(DraftField, Break); 11] = [
            (DraftField::StartingPolicy, |d| {
                d.policy = Policy::Unselected
            }),
            (DraftField::TokenNames, |d| {
                d.names[0].singular = "Bad Name".into()
            }),
            (DraftField::Description, |d| d.description = "ab".into()),
            (DraftField::InitialSupply, |d| d.initial.text = "x".into()),
            (DraftField::MaximumSupply, |d| d.maximum.text = "1".into()),
            (DraftField::DefaultMintRecipient, |d| {
                d.mint_recipient = Recipient::Identity("not an id".into())
            }),
            (DraftField::RecurringInterval, |d| {
                d.recurring.enabled = true;
                d.recurring.interval = "0".into();
            }),
            (DraftField::ScheduledAllocation, |d| {
                d.scheduled_enabled = true
            }),
            (DraftField::AmountPerIdentity, |d| {
                d.once_enabled = true;
                d.once_amount.text = "0".into();
            }),
            (DraftField::SearchKeywords, |d| d.keywords = "a".into()),
            (DraftField::DocumentTypeJson, |d| d.documents = "{".into()),
        ];
        let valid = TokenDraft::example(false);
        for (field, break_field) in breaks {
            let check = |draft: &TokenDraft| field_check(draft, field, None);
            assert!(check(&valid).is_ok(), "{field}: the example is valid");
            let mut draft = valid.clone();
            break_field(&mut draft);
            let full = parse(&draft).unwrap_err();
            let single = check(&draft).unwrap_err();
            assert_eq!(full.field, field, "{field}: full check");
            assert_eq!(single.field, field, "{field}: field check");
            assert_eq!(single.section, full.section, "{field}");
            assert_eq!(single.to_string(), full.to_string(), "{field}");
        }
    }

    /// Leaving the Groups or Main group step's inputs checks them with the
    /// steps the full check runs.
    #[test]
    fn the_group_steps_check_on_leaving() {
        type Break = fn(&mut TokenDraft);
        let breaks: [(DraftField, Break); 3] = [
            (DraftField::Groups, |d| {
                d.groups
                    .push(crate::model::token_creator::groups::GroupDraft::new(0))
            }),
            (DraftField::MainGroup, |d| d.main_group = Some(9)),
            (DraftField::MainGroupReplacement, |d| {
                d.permissions.main_group_change = ActorDraft::Group(9)
            }),
        ];
        let valid = TokenDraft::example(false);
        for (field, break_field) in breaks {
            let check = |draft: &TokenDraft| field_check(draft, field, None);
            assert!(check(&valid).is_ok(), "{field}: the example is valid");
            let mut draft = valid.clone();
            break_field(&mut draft);
            let full = parse(&draft).unwrap_err();
            let single = check(&draft).expect_err(field.label());
            assert_eq!(single.field, full.field, "{field}");
            assert_eq!(single.to_string(), full.to_string(), "{field}");
        }
    }

    /// Leaving one rule reports only that rule's problem.
    #[test]
    fn a_rule_check_judges_only_that_rule() {
        let mut draft = TokenDraft::example(false);
        draft.permissions.get_mut(RuleKind::Mint).performer = ActorDraft::Group(9);
        let check = |kind| field_check(&draft, DraftField::Rule(kind), None);
        assert_eq!(
            check(RuleKind::Mint).unwrap_err().field,
            DraftField::Rule(RuleKind::Mint)
        );
        assert!(
            check(RuleKind::Freeze).is_ok(),
            "an untouched rule stays quiet"
        );
    }

    /// Without the owner, an Owner row never counts as a duplicate of an
    /// explicit identity: only the full check knows who the owner is.
    #[test]
    fn a_schedule_check_without_the_owner_does_not_guess_duplicates() {
        use dash_sdk::dpp::platform_value::string_encoding::Encoding;
        let mut draft = TokenDraft::example(false);
        draft.scheduled_enabled = true;
        for (id, recipient) in [
            Recipient::Owner,
            Recipient::Identity(Identifier::default().to_string(Encoding::Base58)),
        ]
        .into_iter()
        .enumerate()
        {
            draft.scheduled.push(ScheduleDraft {
                id: id as u64,
                timestamp: Some(4_000),
                recipient,
                amount: TokenAmountInput::tokens("1"),
            });
        }
        assert!(parse(&draft).is_ok(), "the owner is another identity");
        assert!(field_check(&draft, DraftField::ScheduledAllocation, None).is_ok());
        let duplicate = field_check(
            &draft,
            DraftField::ScheduledAllocation,
            Some(Identifier::default()),
        )
        .expect_err("a known owner duplicates its explicit row");
        assert!(matches!(duplicate.issue, DraftIssue::DuplicateSchedule));
    }

    /// The offline check before the creation dialog reports what the full
    /// check reports, and needs no owner.
    #[test]
    fn validating_without_an_owner_reports_the_full_check_problems() {
        let valid = TokenDraft::example(false);
        let validate = |draft: &TokenDraft, owner| {
            draft.validate(owner, Network::Testnet, PlatformVersion::latest(), 1000)
        };
        assert!(validate(&valid, None).is_ok());
        let mut broken = valid.clone();
        broken.names[0].singular = "Bad Name".into();
        let full = parse(&broken).unwrap_err();
        let offline = validate(&broken, None).unwrap_err();
        assert_eq!(offline.field, full.field);
        assert_eq!(offline.to_string(), full.to_string());
        assert!(validate(&broken, Some(Identifier::from([7; 32]))).is_err());
    }

    /// A problem in a field of several inputs names the failing input, also
    /// in a later row.
    #[test]
    fn a_problem_names_the_failing_input_of_a_later_row() {
        use super::super::distributions::FunctionKind;
        use super::super::groups::GroupDraft;
        use dash_sdk::dpp::platform_value::string_encoding::Encoding;
        let input = |draft: &TokenDraft, field| {
            field_check(draft, field, None)
                .expect_err("the field has a problem")
                .input
        };
        let valid = TokenDraft::example(false);

        let mut draft = valid.clone();
        draft.names.push(NameDraft {
            language: "es".into(),
            singular: "Credito".into(),
            plural: String::new(),
            searchable: false,
        });
        assert_eq!(
            input(&draft, DraftField::TokenNames),
            Some(DraftInput::NamePlural(1))
        );
        draft.names[1].plural = "Creditos".into();
        draft.names[1].language = draft.names[0].language.clone();
        assert_eq!(
            input(&draft, DraftField::TokenNames),
            Some(DraftInput::NameLanguage(1))
        );

        let mut draft = valid.clone();
        draft.recurring.enabled = true;
        draft.recurring.function = FunctionKind::Stepwise;
        draft.recurring.functions[FunctionKind::Stepwise as usize].steps = vec![
            ("1".into(), TokenAmountInput::tokens("1")),
            ("2".into(), TokenAmountInput::tokens("x")),
        ];
        assert_eq!(
            input(&draft, DraftField::PhaseAmount),
            Some(DraftInput::PhaseAmount(1))
        );

        let mut draft = valid.clone();
        draft.recurring.enabled = true;
        draft.recurring.recipient = Recipient::EvoNodes;
        draft.recurring.interval_kind = super::super::IntervalKind::Blocks;
        draft.recurring.interval = "1000".into();
        assert_eq!(
            input(&draft, DraftField::RecurringInterval),
            Some(DraftInput::IntervalKind)
        );

        let mut draft = valid.clone();
        draft.scheduled_enabled = true;
        for (id, amount) in [(4, "1"), (9, "0")] {
            draft.scheduled.push(ScheduleDraft {
                id,
                timestamp: Some(5_000 + id),
                recipient: Recipient::Owner,
                amount: TokenAmountInput::tokens(amount),
            });
        }
        assert_eq!(
            input(&draft, DraftField::ScheduledAllocation),
            Some(DraftInput::ScheduleAmount(9))
        );
        draft.scheduled[1].timestamp = Some(10);
        assert_eq!(
            input(&draft, DraftField::ScheduledAllocation),
            Some(DraftInput::ScheduleTime(9))
        );

        let mut draft = valid;
        let member = |byte| Identifier::from([byte; 32]).to_string(Encoding::Base58);
        draft.groups = vec![GroupDraft::new(0), GroupDraft::new(3)];
        for (group, byte) in draft.groups.iter_mut().zip([1, 3]) {
            group.members[0].identity = member(byte);
            group.members[1].identity = member(byte + 1);
        }
        draft.groups[1].members[1].identity = "not an identity".into();
        assert_eq!(
            input(&draft, DraftField::Groups),
            Some(DraftInput::MemberIdentity(3, 1))
        );
        draft.groups[1].members[1].identity = member(4);
        assert_eq!(
            draft.member_input(Identifier::from([4; 32])),
            Some(DraftInput::MemberIdentity(3, 1))
        );
        draft.groups[1].threshold = "9".into();
        assert_eq!(
            input(&draft, DraftField::Groups),
            Some(DraftInput::GroupThreshold(3))
        );
    }

    /// Fields only the complete check can judge are not checked on leaving.
    #[test]
    fn a_field_only_the_full_check_judges_is_not_checked_alone() {
        let draft = TokenDraft::example(false);
        for field in [
            DraftField::GroupMemberIdentity,
            DraftField::ContractSize,
            DraftField::DocumentTypes,
        ] {
            assert!(
                draft
                    .check_field(field, None, Network::Testnet, PlatformVersion::latest(), 0)
                    .is_none(),
                "{field}"
            );
        }
    }
}
