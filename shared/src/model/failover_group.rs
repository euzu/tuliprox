use crate::model::{FailoverGroupPolicy, VideoCodec, VideoResolution, VirtualId};
use std::collections::{HashMap, HashSet};

pub const FAILOVER_FILE_VERSION: u32 = 1;
pub const MAX_MANUAL_ID_LEN: usize = 64;
pub const MAX_GROUP_NAME_CHARS: usize = 200;
const ETAG_HEX_LEN: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum CapacityTier {
    Free,
    OwnRelease,
    Grace,
    Preempt,
    Exhausted,
}

/// Why a running group stream replaced its member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitchReason {
    UpstreamError,
    UpstreamEof,
    Stall,
    Underrun,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    Closed,
    OpenUntil(std::time::Instant),
    HalfOpenInFlight,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct ChannelMemberRefDto {
    pub input: String,
    pub stream_id: String,
}

/// One entry of a manual group's `members` or an auto override's `order`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberSelectorDto {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_regex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epg_channel_id: Option<String>,
}

impl MemberSelectorDto {
    fn has_other_criteria(&self) -> bool {
        self.name.is_some()
            || self.title.is_some()
            || self.name_regex.is_some()
            || self.group.is_some()
            || self.epg_channel_id.is_some()
    }

    fn has_criteria(&self) -> bool { !self.input.is_empty() || self.stream_id.is_some() || self.has_other_criteria() }

    /// Returns the static member reference when only non-empty `input` and `stream_id` are set.
    pub fn as_static_ref(&self) -> Option<ChannelMemberRefDto> {
        if self.input.is_empty() || self.has_other_criteria() {
            return None;
        }
        let stream_id = self.stream_id.as_ref().filter(|s| !s.is_empty())?;
        Some(ChannelMemberRefDto { input: self.input.clone(), stream_id: stream_id.clone() })
    }

    /// Returns `true` when the selector carries criteria beyond a static `(input, stream_id)` pair.
    pub fn is_dynamic(&self) -> bool { self.has_criteria() && self.as_static_ref().is_none() }
}

impl From<ChannelMemberRefDto> for MemberSelectorDto {
    fn from(member: ChannelMemberRefDto) -> Self {
        Self { input: member.input, stream_id: Some(member.stream_id), ..Default::default() }
    }
}

/// Compiles a selector regex with a bounded compiled size.
pub fn compile_selector_regex(pattern: &str) -> Result<regex::Regex, regex::Error> {
    regex::RegexBuilder::new(pattern).size_limit(1 << 20).build()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ManualFailoverGroupDto {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epg_channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<FailoverGroupPolicy>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<MemberSelectorDto>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AutoGroupOverrideDto {
    pub auto_key: String,
    /// Dissolves the auto group; its members stay ungrouped and keep their natural key.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<FailoverGroupPolicy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<MemberSelectorDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add: Vec<ChannelMemberRefDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove: Vec<ChannelMemberRefDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epg_channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist_group: Option<String>,
}

/// A manual group that resolved too few members to be materialized.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InactiveManualGroupDto {
    pub id: String,
    pub resolved: usize,
}

/// A member reference of an override that matched no catalog entry.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UnresolvedRefDto {
    /// Manual group id or auto key the reference belongs to.
    pub group: String,
    pub member_ref: ChannelMemberRefDto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectorStatus {
    Resolved,
    Unresolved,
    Ambiguous,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SelectorReportDto {
    pub group: String,
    #[serde(default)]
    pub manual: bool,
    pub index: usize,
    pub selector: MemberSelectorDto,
    pub status: SelectorStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched: Vec<ChannelMemberRefDto>,
}

/// Diagnostics of one grouping resolution: corrections that had no effect and why.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailoverOverrideDiagnosticsDto {
    /// Auto overrides whose `auto_key` matches no natural bucket.
    #[serde(default)]
    pub stale_auto_overrides: Vec<String>,
    #[serde(default)]
    pub inactive_manual_groups: Vec<InactiveManualGroupDto>,
    /// `add` refs that could not be claimed because another group already holds them.
    #[serde(default)]
    pub conflicting_refs: Vec<ChannelMemberRefDto>,
    #[serde(default)]
    pub unresolved_refs: Vec<UnresolvedRefDto>,
    /// Auto keys dissolved through `disabled`.
    #[serde(default)]
    pub dissolved: Vec<String>,
    #[serde(default)]
    pub selector_reports: Vec<SelectorReportDto>,
}

impl FailoverOverrideDiagnosticsDto {
    pub fn is_empty(&self) -> bool {
        self.stale_auto_overrides.is_empty()
            && self.inactive_manual_groups.is_empty()
            && self.conflicting_refs.is_empty()
            && self.unresolved_refs.is_empty()
            && self.dissolved.is_empty()
            && !self.selector_reports.iter().any(|report| report.status != SelectorStatus::Resolved)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailoverFileDto {
    pub version: u32,
    #[serde(default)]
    pub targets: Vec<TargetFailoverOverridesDto>,
}

/// Override section of a single target inside a failover file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TargetFailoverOverridesDto {
    pub target: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<ManualFailoverGroupDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_overrides: Vec<AutoGroupOverrideDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<ChannelMemberRefDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectorProblem {
    StreamIdWithoutInput,
    StreamIdWithOtherFields,
    InvalidRegex(String),
}

impl std::fmt::Display for SelectorProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StreamIdWithoutInput => f.write_str("stream_id requires input"),
            Self::StreamIdWithOtherFields => f.write_str("stream_id cannot be combined with other selector fields"),
            Self::InvalidRegex(err) => write!(f, "invalid name_regex: {err}"),
        }
    }
}

/// Non-fatal finding of [`TargetFailoverOverridesDto::validate`].
/// Group related variants carry the manual group id or the auto key of the offending entry.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "error", content = "detail", rename_all = "snake_case")]
pub enum OverrideValidationError {
    EmptyManualId,
    InvalidManualId(String),
    DuplicateManualId(String),
    EmptyName(String),
    NameTooLong(String),
    RefInMultipleGroups(ChannelMemberRefDto),
    DuplicateAutoKey(String),
    InvalidLogo(String),
    /// An auto override `add` ref that is also excluded; the addition wins.
    ExcludedAndAdded(ChannelMemberRefDto),
    InvalidSelector {
        group: String,
        problem: SelectorProblem,
    },
}

impl std::fmt::Display for OverrideValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyManualId => write!(f, "manual group id is empty"),
            Self::InvalidManualId(id) => {
                write!(f, "manual group id '{id}' must match [a-z0-9-] and be at most {MAX_MANUAL_ID_LEN} characters")
            }
            Self::DuplicateManualId(id) => write!(f, "manual group id '{id}' is used more than once"),
            Self::EmptyName(id) => write!(f, "manual group '{id}' has no name"),
            Self::NameTooLong(id) => {
                write!(f, "name of manual group '{id}' exceeds {MAX_GROUP_NAME_CHARS} characters")
            }
            Self::RefInMultipleGroups(member) => {
                write!(f, "channel {}/{} is claimed by more than one group", member.input, member.stream_id)
            }
            Self::DuplicateAutoKey(key) => write!(f, "auto group override '{key}' is defined more than once"),
            Self::InvalidLogo(id) => write!(f, "logo of '{id}' must be empty or start with http:// or https://"),
            Self::ExcludedAndAdded(member) => write!(
                f,
                "channel {}/{} is excluded and added to a group; the addition wins",
                member.input, member.stream_id
            ),
            Self::InvalidSelector { group, problem } => write!(f, "selector in '{group}': {problem}"),
        }
    }
}

impl std::error::Error for OverrideValidationError {}

fn trim_in_place(value: &mut String) {
    let trimmed = value.trim();
    if trimmed.len() != value.len() {
        *value = trimmed.to_string();
    }
}

fn trim_opt(value: &mut Option<String>) {
    if let Some(inner) = value {
        trim_in_place(inner);
        if inner.is_empty() {
            *value = None;
        }
    }
}

fn clear_if_blank(value: &mut Option<String>) {
    if value.as_deref().is_some_and(|s| s.trim().is_empty()) {
        *value = None;
    }
}

fn canonicalize_refs(refs: &mut Vec<ChannelMemberRefDto>) {
    for member in refs.iter_mut() {
        trim_in_place(&mut member.input);
        trim_in_place(&mut member.stream_id);
    }
    let mut seen = HashSet::with_capacity(refs.len());
    refs.retain(|member| !member.input.is_empty() && !member.stream_id.is_empty() && seen.insert(member.clone()));
}

fn canonicalize_selectors(selectors: &mut Vec<MemberSelectorDto>) {
    let mut seen = HashSet::with_capacity(selectors.len());
    selectors.retain_mut(|sel| {
        trim_in_place(&mut sel.input);
        trim_opt(&mut sel.name);
        trim_opt(&mut sel.title);
        clear_if_blank(&mut sel.name_regex);
        trim_opt(&mut sel.group);
        trim_opt(&mut sel.epg_channel_id);
        // Legacy rows with blank `stream_id` and no dynamic criteria were dropped before selectors existed;
        // clearing `stream_id` here would silently turn them into input-only selectors.
        let blank_stream_id = sel.stream_id.as_deref().is_some_and(|s| s.trim().is_empty());
        if blank_stream_id && !sel.has_other_criteria() {
            return false;
        }
        trim_opt(&mut sel.stream_id);
        sel.has_criteria() && seen.insert(sel.clone())
    });
}

fn validate_selectors(group: &str, selectors: &[MemberSelectorDto], errors: &mut Vec<OverrideValidationError>) {
    for sel in selectors {
        if sel.stream_id.is_some() {
            if sel.input.is_empty() {
                errors.push(OverrideValidationError::InvalidSelector {
                    group: group.to_string(),
                    problem: SelectorProblem::StreamIdWithoutInput,
                });
            }
            if sel.has_other_criteria() {
                errors.push(OverrideValidationError::InvalidSelector {
                    group: group.to_string(),
                    problem: SelectorProblem::StreamIdWithOtherFields,
                });
            }
        }
        if let Some(pattern) = sel.name_regex.as_deref() {
            if let Err(err) = compile_selector_regex(pattern) {
                errors.push(OverrideValidationError::InvalidSelector {
                    group: group.to_string(),
                    problem: SelectorProblem::InvalidRegex(err.to_string()),
                });
            }
        }
    }
}

fn is_valid_manual_id(id: &str) -> bool {
    id.len() <= MAX_MANUAL_ID_LEN && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_valid_logo(logo: Option<&str>) -> bool {
    logo.is_none_or(|url| url.is_empty() || url.starts_with("http://") || url.starts_with("https://"))
}

impl TargetFailoverOverridesDto {
    pub fn new(target: &str) -> Self {
        Self { target: target.to_string(), groups: Vec::new(), auto_overrides: Vec::new(), excluded: Vec::new() }
    }

    pub fn canonicalize(&mut self) {
        trim_in_place(&mut self.target);
        for group in &mut self.groups {
            trim_in_place(&mut group.id);
            trim_in_place(&mut group.name);
            trim_opt(&mut group.logo);
            trim_opt(&mut group.epg_channel_id);
            trim_opt(&mut group.playlist_group);
            canonicalize_selectors(&mut group.members);
        }
        for auto in &mut self.auto_overrides {
            trim_in_place(&mut auto.auto_key);
            trim_opt(&mut auto.name);
            trim_opt(&mut auto.logo);
            trim_opt(&mut auto.epg_channel_id);
            trim_opt(&mut auto.playlist_group);
            canonicalize_selectors(&mut auto.order);
            canonicalize_refs(&mut auto.add);
            canonicalize_refs(&mut auto.remove);
        }
        canonicalize_refs(&mut self.excluded);
    }

    pub fn is_empty(&self) -> bool {
        self.groups.is_empty() && self.auto_overrides.is_empty() && self.excluded.is_empty()
    }

    /// Reports every finding of a canonicalized section; findings are not fatal.
    pub fn validate(&self) -> Vec<OverrideValidationError> {
        let mut errors = Vec::new();

        let mut ids = HashSet::with_capacity(self.groups.len());
        for group in &self.groups {
            if group.id.is_empty() {
                errors.push(OverrideValidationError::EmptyManualId);
            } else {
                if !is_valid_manual_id(&group.id) {
                    errors.push(OverrideValidationError::InvalidManualId(group.id.clone()));
                }
                if !ids.insert(group.id.as_str()) {
                    errors.push(OverrideValidationError::DuplicateManualId(group.id.clone()));
                }
            }
            if group.name.is_empty() {
                errors.push(OverrideValidationError::EmptyName(group.id.clone()));
            } else if group.name.chars().count() > MAX_GROUP_NAME_CHARS {
                errors.push(OverrideValidationError::NameTooLong(group.id.clone()));
            }
            if !is_valid_logo(group.logo.as_deref()) {
                errors.push(OverrideValidationError::InvalidLogo(group.id.clone()));
            }
            validate_selectors(&group.id, &group.members, &mut errors);
        }

        let mut auto_keys = HashSet::with_capacity(self.auto_overrides.len());
        for auto in &self.auto_overrides {
            if !auto_keys.insert(auto.auto_key.as_str()) {
                errors.push(OverrideValidationError::DuplicateAutoKey(auto.auto_key.clone()));
            }
            if !is_valid_logo(auto.logo.as_deref()) {
                errors.push(OverrideValidationError::InvalidLogo(auto.auto_key.clone()));
            }
            validate_selectors(&auto.auto_key, &auto.order, &mut errors);
        }

        // A static ref may be claimed by multiple manual groups only when every holder is `shared`,
        // and never alongside an auto `add` list.
        let manual_claims = self.groups.iter().enumerate().flat_map(|(idx, group)| {
            group.members.iter().filter_map(MemberSelectorDto::as_static_ref).map(move |m| (idx, group.shared, m))
        });
        let add_claims = self
            .auto_overrides
            .iter()
            .enumerate()
            .flat_map(|(idx, auto)| auto.add.iter().map(move |m| (self.groups.len() + idx, false, m.clone())));
        let mut owners: HashMap<ChannelMemberRefDto, (usize, bool)> = HashMap::new();
        let mut reported: HashSet<ChannelMemberRefDto> = HashSet::new();
        for (owner, is_shared, member) in manual_claims.chain(add_claims) {
            let (first_owner, all_shared) = owners.entry(member.clone()).or_insert((owner, is_shared));
            *all_shared &= is_shared;
            if *first_owner != owner && !*all_shared && reported.insert(member.clone()) {
                errors.push(OverrideValidationError::RefInMultipleGroups(member));
            }
        }

        // Exclusion only keeps a channel out of the natural buckets; an auto `add` still wins (E3).
        if !self.excluded.is_empty() {
            let excluded: HashSet<&ChannelMemberRefDto> = self.excluded.iter().collect();
            let mut reported: HashSet<&ChannelMemberRefDto> = HashSet::new();
            for member in self.auto_overrides.iter().flat_map(|auto| &auto.add) {
                if excluded.contains(member) && reported.insert(member) {
                    errors.push(OverrideValidationError::ExcludedAndAdded(member.clone()));
                }
            }
        }

        errors
    }

    /// Short content hash of the serialized section. Callers pass a canonicalized section.
    pub fn etag(&self) -> String {
        let bytes = serde_json::to_vec(self).unwrap_or_default();
        blake3::hash(&bytes).to_hex()[..ETAG_HEX_LEN].to_string()
    }
}

/// How a persisted failover group came to be.
#[derive(Debug, Copy, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FailoverGroupOrigin {
    Auto,
    Manual,
    AutoEdited,
}

/// Selection score of a group member, as the ranking computes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct ScoreBreakdown {
    pub qos: u8,
    pub quality: u8,
    pub order: u8,
    pub total: u8,
    pub demoted: bool,
}

/// Whether the target of an override section can be edited and reprocessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailoverTargetState {
    /// The target exists and has failover groups enabled.
    #[default]
    Enabled,
    /// The target exists, but failover groups are disabled for it.
    Disabled,
    /// No target of this name exists.
    Orphan,
}

/// Override section of one target as the targets overview shows it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailoverGroupTargetStatusDto {
    pub name: String,
    /// Etag of the section in the current failover files.
    pub etag: Option<String>,
    /// Etag of the section that produced the persisted groups.
    pub applied_etag: Option<String>,
    pub file: Option<String>,
    pub findings: Vec<OverrideValidationError>,
    pub group_count: usize,
    pub problem_count: usize,
    #[serde(default)]
    pub state: FailoverTargetState,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailoverGroupTargetsDto {
    /// File or directory the failover files are read from.
    pub source: Option<String>,
    pub files_used: Vec<String>,
    pub load_error: Option<String>,
    pub targets: Vec<FailoverGroupTargetStatusDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailoverGroupMemberDto {
    /// Virtual id of the member in the persisted group, `None` when the group is not persisted.
    pub member_vid: Option<VirtualId>,
    pub member_ref: ChannelMemberRefDto,
    pub title: String,
    pub input_name: String,
    pub provider_id: u32,
    pub has_archive: bool,
    /// Playlist group the channel came from, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StreamFailoverMembersDto {
    pub group_name: String,
    pub current_member_vid: Option<u32>,
    pub members: Vec<FailoverGroupMemberDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StreamFailoverSwitchRequest {
    pub member_vid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailoverGroupDto {
    /// Virtual id of the persisted group, `None` for a group that only exists in a preview.
    pub group_vid: Option<VirtualId>,
    /// Manual group id or auto key.
    pub key: String,
    pub origin: FailoverGroupOrigin,
    pub policy: FailoverGroupPolicy,
    pub name: String,
    pub logo: Option<String>,
    pub epg_channel_id: Option<String>,
    pub playlist_group: Option<String>,
    pub members: Vec<FailoverGroupMemberDto>,
    /// References of the overrides that matched no channel.
    pub unresolved: Vec<ChannelMemberRefDto>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailoverGroupListDto {
    /// Etag of the section in the current failover files, also for a preview of a draft.
    pub etag: Option<String>,
    /// Etag of the section that produced the persisted groups.
    pub applied_etag: Option<String>,
    pub groups: Vec<FailoverGroupDto>,
    pub diagnostics: FailoverOverrideDiagnosticsDto,
    /// Keys of groups whose representative changed by a hot apply while the published playlist item still shows
    /// the old one; cleared by the next playlist update.
    #[serde(default)]
    pub display_stale: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TargetOverridesResponseDto {
    pub etag: Option<String>,
    pub file: Option<String>,
    pub overrides: TargetFailoverOverridesDto,
}

/// Body of the save route: the section the editor based on `expected_etag` (`None` = the section is new).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SaveOverridesRequestDto {
    #[serde(default)]
    pub expected_etag: Option<String>,
    pub overrides: TargetFailoverOverridesDto,
}

/// Answer of a successful save.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailoverGroupSaveResultDto {
    /// Etag of the stored section, `None` when the section was emptied and removed.
    pub etag: Option<String>,
    pub file: Option<String>,
    /// The change was applied to the persisted groups without a playlist update.
    pub hot_applied: bool,
}

/// Answer of a write whose `expected_etag` no longer matches the failover files.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailoverGroupConflictDto {
    pub current_etag: Option<String>,
}

/// Body of the route that re-enables a paused failover member.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResetMemberCircuitRequestDto {
    pub target: String,
    pub group: VirtualId,
    pub member: ChannelMemberRefDto,
}

/// Body of the route that moves a section to another target.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReassignOverridesRequestDto {
    pub from: String,
    pub to: String,
    pub expected_etag: String,
}

/// Which channels of the catalog a candidate search returns.
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailoverCandidateFilter {
    #[default]
    All,
    Ungrouped,
    Grouped,
    Excluded,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CandidateDto {
    pub member_ref: ChannelMemberRefDto,
    pub title: String,
    pub logo: String,
    pub playlist_group: String,
    pub provider_id: u32,
    pub has_archive: bool,
    /// Key of the persisted group the channel is a member of.
    pub group_key: Option<String>,
    /// Every persisted group holding the channel, sorted by group virtual id.
    #[serde(default)]
    pub group_keys: Vec<String>,
    pub excluded: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CandidatePageDto {
    /// Number of matches over all pages.
    pub total: usize,
    pub items: Vec<CandidateDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemberHealthDto {
    pub member_vid: VirtualId,
    pub member_ref: ChannelMemberRefDto,
    pub title: String,
    /// Position in the selection order, starting at 1.
    pub rank: usize,
    pub qos_24h: Option<u8>,
    pub qos_7d: Option<u8>,
    pub confidence: Option<u8>,
    pub failure_streak: u32,
    pub resolution: Option<VideoResolution>,
    /// Size of the picture in pixels, for example `1920x1080`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture_size: Option<String>,
    /// Frames per second, for example `50` or `29.97`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<String>,
    pub codec: Option<VideoCodec>,
    pub bitrate_kbps: Option<u32>,
    /// `closed`, `counting`, `open` or `half_open`.
    pub circuit: String,
    pub circuit_remaining_secs: Option<u64>,
    /// State of the circuit of the member's whole input, same values as `circuit`.
    pub input_circuit: String,
    /// Connections in use on the accounts of the member's input.
    pub slots_used: u32,
    /// Connection limit of the member's input accounts; accounts without a limit add nothing.
    pub slots_max: u32,
    pub score: ScoreBreakdown,
}

/// Union of the account pools of all members of a group, counted once per account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GroupCapacityDto {
    pub accounts: u32,
    pub max_connections: u32,
    pub in_use: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailoverGroupHealthDto {
    /// Members in selection order.
    pub members: Vec<MemberHealthDto>,
    pub capacity: GroupCapacityDto,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(input: &str, stream_id: &str) -> ChannelMemberRefDto {
        ChannelMemberRefDto { input: input.to_string(), stream_id: stream_id.to_string() }
    }

    fn sel(input: &str, stream_id: &str) -> MemberSelectorDto { MemberSelectorDto::from(member(input, stream_id)) }

    #[test]
    fn override_diagnostics_default_is_empty_and_roundtrips() {
        let mut diagnostics = FailoverOverrideDiagnosticsDto::default();
        assert!(diagnostics.is_empty());
        diagnostics.selector_reports.push(SelectorReportDto {
            group: "sport".to_string(),
            manual: true,
            index: 0,
            selector: MemberSelectorDto { name: Some("Sport 1".to_string()), ..Default::default() },
            status: SelectorStatus::Resolved,
            matched: vec![member("a", "1")],
        });
        assert!(diagnostics.is_empty(), "resolved selector reports do not count as problems");
        diagnostics.selector_reports.push(SelectorReportDto {
            group: "sport".to_string(),
            manual: true,
            index: 1,
            selector: MemberSelectorDto { name: Some("Sport 2".to_string()), ..Default::default() },
            status: SelectorStatus::Unresolved,
            matched: Vec::new(),
        });
        assert!(!diagnostics.is_empty());
        diagnostics.unresolved_refs.push(UnresolvedRefDto { group: "zdf".to_string(), member_ref: member("a", "1") });
        let json = serde_json::to_string(&diagnostics).expect("serialize");
        assert_eq!(serde_json::from_str::<FailoverOverrideDiagnosticsDto>(&json).expect("deserialize"), diagnostics);
    }

    fn manual(id: &str, members: Vec<ChannelMemberRefDto>) -> ManualFailoverGroupDto {
        ManualFailoverGroupDto {
            id: id.to_string(),
            name: format!("Group {id}"),
            members: members.into_iter().map(MemberSelectorDto::from).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn canonicalize_trims_and_dedups_refs() {
        let mut section = TargetFailoverOverridesDto::new("  Main TV ");
        section.groups.push(ManualFailoverGroupDto {
            id: " sport ".to_string(),
            name: " Sport ".to_string(),
            logo: Some("  ".to_string()),
            epg_channel_id: Some(" epg ".to_string()),
            members: vec![sel(" a ", " 1 "), sel("a", "1"), sel("", "2"), sel("b", " ")],
            ..Default::default()
        });
        section.auto_overrides.push(AutoGroupOverrideDto {
            auto_key: " zdf ".to_string(),
            name: Some(" ZDF ".to_string()),
            order: vec![sel("a", "1"), sel(" a", "1 ")],
            add: vec![member("b", "2"), member("b", "2")],
            remove: vec![member(" ", "3")],
            ..Default::default()
        });
        section.excluded = vec![member(" c ", "9"), member("c", " 9"), member("c", "")];
        section.canonicalize();

        assert_eq!(section.target, "Main TV");
        let group = &section.groups[0];
        assert_eq!(group.id, "sport");
        assert_eq!(group.name, "Sport");
        assert_eq!(group.logo, None);
        assert_eq!(group.epg_channel_id.as_deref(), Some("epg"));
        assert_eq!(group.members, vec![sel("a", "1"), sel("", "2")]);
        let auto = &section.auto_overrides[0];
        assert_eq!(auto.auto_key, "zdf");
        assert_eq!(auto.name.as_deref(), Some("ZDF"));
        assert_eq!(auto.order, vec![sel("a", "1")]);
        assert_eq!(auto.add, vec![member("b", "2")]);
        assert_eq!(auto.remove.len(), 0);
        assert_eq!(section.excluded, vec![member("c", "9")]);
    }

    #[test]
    fn validate_reports_duplicate_and_invalid_ids() {
        let mut section = TargetFailoverOverridesDto::new("T");
        section.groups = vec![manual("Zdf", vec![]), manual("", vec![]), manual("a", vec![]), manual("a", vec![])];
        let errors = section.validate();
        assert_eq!(
            errors,
            vec![
                OverrideValidationError::InvalidManualId("Zdf".to_string()),
                OverrideValidationError::EmptyManualId,
                OverrideValidationError::DuplicateManualId("a".to_string()),
            ]
        );
    }

    #[test]
    fn validate_reports_name_problems() {
        let mut section = TargetFailoverOverridesDto::new("T");
        let mut empty = manual("a", vec![]);
        empty.name = String::new();
        let mut long = manual("b", vec![]);
        long.name = "x".repeat(MAX_GROUP_NAME_CHARS + 1);
        let mut ok = manual("c", vec![]);
        ok.name = "ä".repeat(MAX_GROUP_NAME_CHARS);
        section.groups = vec![empty, long, ok];
        assert_eq!(
            section.validate(),
            vec![
                OverrideValidationError::EmptyName("a".to_string()),
                OverrideValidationError::NameTooLong("b".to_string()),
            ]
        );
    }

    #[test]
    fn validate_reports_ref_in_two_manual_groups() {
        let mut section = TargetFailoverOverridesDto::new("T");
        section.groups =
            vec![manual("a", vec![member("p", "1")]), manual("b", vec![member("p", "1"), member("p", "2")])];
        assert_eq!(section.validate(), vec![OverrideValidationError::RefInMultipleGroups(member("p", "1"))]);
    }

    #[test]
    fn validate_reports_ref_in_manual_group_and_auto_add() {
        let mut section = TargetFailoverOverridesDto::new("T");
        section.groups = vec![manual("a", vec![member("p", "1")])];
        section.auto_overrides.push(AutoGroupOverrideDto {
            auto_key: "zdf".to_string(),
            add: vec![member("p", "1")],
            ..Default::default()
        });
        assert_eq!(section.validate(), vec![OverrideValidationError::RefInMultipleGroups(member("p", "1"))]);
    }

    #[test]
    fn validate_allows_same_ref_in_add_and_order_of_one_entry() {
        let mut section = TargetFailoverOverridesDto::new("T");
        section.auto_overrides.push(AutoGroupOverrideDto {
            auto_key: "zdf".to_string(),
            add: vec![member("p", "1")],
            order: vec![sel("p", "1")],
            ..Default::default()
        });
        assert_eq!(section.validate().len(), 0);
    }

    #[test]
    fn validate_reports_excluded_ref_that_is_added() {
        let mut section = TargetFailoverOverridesDto::new("T");
        section.excluded = vec![member("p", "1"), member("p", "2")];
        section.auto_overrides.push(AutoGroupOverrideDto {
            auto_key: "zdf".to_string(),
            add: vec![member("p", "1"), member("p", "3")],
            ..Default::default()
        });
        let findings = section.validate();
        assert_eq!(findings, vec![OverrideValidationError::ExcludedAndAdded(member("p", "1"))]);
        assert_eq!(findings[0].to_string(), "channel p/1 is excluded and added to a group; the addition wins");
    }

    #[test]
    fn validate_allows_excluded_ref_in_manual_group() {
        let mut section = TargetFailoverOverridesDto::new("T");
        section.excluded = vec![member("p", "1")];
        section.groups = vec![manual("a", vec![member("p", "1")])];
        assert_eq!(section.validate().len(), 0);
    }

    #[test]
    fn validate_reports_duplicate_auto_key() {
        let mut section = TargetFailoverOverridesDto::new("T");
        for _ in 0..2 {
            section.auto_overrides.push(AutoGroupOverrideDto { auto_key: "zdf".to_string(), ..Default::default() });
        }
        assert_eq!(section.validate(), vec![OverrideValidationError::DuplicateAutoKey("zdf".to_string())]);
    }

    #[test]
    fn validate_rejects_non_http_logo() {
        let mut section = TargetFailoverOverridesDto::new("T");
        let mut bad = manual("a", vec![]);
        bad.logo = Some("ftp://x".to_string());
        let mut good = manual("b", vec![]);
        good.logo = Some("https://example.invalid/l.png".to_string());
        section.groups = vec![bad, good];
        section.auto_overrides.push(AutoGroupOverrideDto {
            auto_key: "zdf".to_string(),
            logo: Some("javascript:alert(1)".to_string()),
            ..Default::default()
        });
        assert_eq!(
            section.validate(),
            vec![
                OverrideValidationError::InvalidLogo("a".to_string()),
                OverrideValidationError::InvalidLogo("zdf".to_string()),
            ]
        );
    }

    #[test]
    fn disabled_defaults_false_and_is_not_serialized() {
        let auto: AutoGroupOverrideDto = serde_json::from_str(r#"{"auto_key":"zdf"}"#).expect("parses");
        assert!(!auto.disabled);
        let json = serde_json::to_string(&auto).expect("serializes");
        assert!(!json.contains("disabled"));
        let disabled = AutoGroupOverrideDto { auto_key: "zdf".to_string(), disabled: true, ..Default::default() };
        assert!(serde_json::to_string(&disabled).expect("serializes").contains(r#""disabled":true"#));
    }

    #[test]
    fn etag_is_stable_and_changes_on_any_field() {
        let build = || {
            let mut section = TargetFailoverOverridesDto::new("T");
            section.groups = vec![manual("a", vec![member("p", "1")])];
            section
        };
        let a = build();
        let b = build();
        assert_eq!(a.etag(), b.etag());
        assert_eq!(a.etag().len(), 16);

        let mut renamed = build();
        renamed.groups[0].name = "Other".to_string();
        assert_ne!(a.etag(), renamed.etag());
        let mut excluded = build();
        excluded.excluded.push(member("p", "2"));
        assert_ne!(a.etag(), excluded.etag());
    }

    #[test]
    fn is_empty_ignores_target_name() {
        let mut section = TargetFailoverOverridesDto::new("T");
        assert!(section.is_empty());
        section.excluded.push(member("p", "1"));
        assert!(!section.is_empty());
    }

    #[test]
    fn validation_error_serializes_with_snake_case_tag() {
        let json = serde_json::to_string(&OverrideValidationError::InvalidManualId("Zdf".to_string())).expect("json");
        assert_eq!(json, r#"{"error":"invalid_manual_id","detail":"Zdf"}"#);
        let json = serde_json::to_string(&OverrideValidationError::EmptyManualId).expect("json");
        assert_eq!(json, r#"{"error":"empty_manual_id"}"#);
        let back: OverrideValidationError = serde_json::from_str(&json).expect("roundtrip");
        assert_eq!(back, OverrideValidationError::EmptyManualId);
    }

    #[test]
    fn failover_file_roundtrips_multiple_targets() {
        let mut main = TargetFailoverOverridesDto::new("Main TV");
        main.groups = vec![manual("sport", vec![member("a", "1")])];
        main.auto_overrides.push(AutoGroupOverrideDto {
            auto_key: "rtl|rtl.de".to_string(),
            disabled: true,
            ..Default::default()
        });
        let kids = TargetFailoverOverridesDto::new("Kids");
        let file = FailoverFileDto { version: FAILOVER_FILE_VERSION, targets: vec![main, kids] };
        let json = serde_json::to_string(&file).expect("serializes");
        let back: FailoverFileDto = serde_json::from_str(&json).expect("parses");
        assert_eq!(back, file);
        let empty: FailoverFileDto = serde_json::from_str(r#"{"version":1}"#).expect("parses");
        assert_eq!(empty.targets.len(), 0);
    }

    #[test]
    fn target_state_serializes_snake_case_and_older_status_defaults_to_enabled() {
        assert_eq!(serde_json::to_string(&FailoverTargetState::Orphan).expect("serialize"), "\"orphan\"");
        assert_eq!(serde_json::to_string(&FailoverTargetState::Disabled).expect("serialize"), "\"disabled\"");
        let status: FailoverGroupTargetStatusDto = serde_json::from_str(
            r#"{"name":"t","etag":null,"applied_etag":null,"file":null,"findings":[],"group_count":0,"problem_count":0}"#,
        )
        .expect("deserialize");
        assert_eq!(status.state, FailoverTargetState::Enabled);
        let list: FailoverGroupListDto =
            serde_json::from_str(r#"{"etag":null,"applied_etag":null,"groups":[],"diagnostics":{}}"#).expect("list");
        assert_eq!(list.display_stale.len(), 0);
        let candidate: CandidateDto = serde_json::from_str(
            r#"{"member_ref":{"input":"a","stream_id":"1"},"title":"T","logo":"","playlist_group":"G","provider_id":1,"has_archive":false,"group_key":"g","excluded":false}"#,
        )
        .expect("candidate");
        assert_eq!(candidate.group_keys.len(), 0);
    }

    #[test]
    fn static_selector_serializes_identical_to_member_ref_and_preserves_old_section_etag() {
        let member_ref = member("prov-a", "42");
        let selector = MemberSelectorDto::from(member_ref.clone());
        assert_eq!(selector.as_static_ref().as_ref(), Some(&member_ref));
        assert!(!selector.is_dynamic());
        assert_eq!(serde_json::to_string(&selector).expect("sel"), serde_json::to_string(&member_ref).expect("ref"));

        let old_json = r#"{"target":"Main TV","groups":[{"id":"sport","name":"Sport","members":[{"input":"prov-a","stream_id":"1"},{"input":"prov-b","stream_id":"2"}]}],"auto_overrides":[{"auto_key":"zdf","order":[{"input":"prov-a","stream_id":"3"}],"add":[{"input":"prov-b","stream_id":"4"}]}],"excluded":[{"input":"prov-c","stream_id":"5"}]}"#;
        let section: TargetFailoverOverridesDto = serde_json::from_str(old_json).expect("parses old section");
        assert_eq!(serde_json::to_string(&section).expect("serializes"), old_json);
        let expected_etag = blake3::hash(old_json.as_bytes()).to_hex()[..ETAG_HEX_LEN].to_string();
        assert_eq!(section.etag(), expected_etag);
    }

    #[test]
    fn selector_rejects_unknown_fields_and_canonicalize_keeps_regex_whitespace() {
        assert!(serde_json::from_str::<MemberSelectorDto>(r#"{"input":"a","nam":"x"}"#).is_err());

        let mut section = TargetFailoverOverridesDto::new("T");
        let mut group = manual("g", vec![]);
        group.members = vec![
            MemberSelectorDto {
                input: " a ".to_string(),
                name: Some("  ".to_string()),
                title: Some(" Title ".to_string()),
                name_regex: Some(" HD$".to_string()),
                group: Some(" Sports ".to_string()),
                epg_channel_id: Some(" id ".to_string()),
                ..Default::default()
            },
            MemberSelectorDto {
                input: " a ".to_string(),
                name: None,
                title: Some("Title".to_string()),
                name_regex: Some(" HD$".to_string()),
                group: Some("Sports".to_string()),
                epg_channel_id: Some("id".to_string()),
                ..Default::default()
            },
            MemberSelectorDto { input: "  ".to_string(), name_regex: Some("   ".to_string()), ..Default::default() },
        ];
        section.groups.push(group);
        section.canonicalize();

        assert_eq!(section.groups[0].members.len(), 1);
        let kept = &section.groups[0].members[0];
        assert_eq!(kept.input, "a");
        assert_eq!(kept.name, None);
        assert_eq!(kept.title.as_deref(), Some("Title"));
        assert_eq!(kept.name_regex.as_deref(), Some(" HD$"));
        assert_eq!(kept.group.as_deref(), Some("Sports"));
        assert_eq!(kept.epg_channel_id.as_deref(), Some("id"));
        assert!(kept.is_dynamic());
        assert_eq!(kept.as_static_ref(), None);
    }

    #[test]
    fn canonicalize_drops_blank_stream_id_legacy_refs_without_other_criteria() {
        let mut dropped_section = TargetFailoverOverridesDto::new("T");
        let mut dropped_group = manual("legacy", vec![]);
        dropped_group.members = serde_json::from_str(r#"[{"input":"backup","stream_id":" "}]"#).expect("deserialize");
        dropped_section.groups.push(dropped_group);
        dropped_section.canonicalize();
        assert_eq!(dropped_section.groups[0].members, Vec::<MemberSelectorDto>::new());

        let mut section = TargetFailoverOverridesDto::new("T");
        let mut group = manual("g", vec![]);
        group.members = serde_json::from_str(
            r#"[
                {"input":"legacy","stream_id":" "},
                {"input":"legacy2","stream_id":" ","name":"  "},
                {"input":"backup"},
                {"input":"a","stream_id":"1"},
                {"input":"a","stream_id":" ","name":"X"}
            ]"#,
        )
        .expect("deserialize selectors");
        section.groups.push(group);
        section.canonicalize();

        assert_eq!(
            section.groups[0].members,
            vec![
                MemberSelectorDto { input: "backup".to_string(), ..Default::default() },
                MemberSelectorDto { input: "a".to_string(), stream_id: Some("1".to_string()), ..Default::default() },
                MemberSelectorDto { input: "a".to_string(), name: Some("X".to_string()), ..Default::default() },
            ]
        );
    }

    #[test]
    fn validate_reports_selector_problems_for_manual_and_auto() {
        let mut section = TargetFailoverOverridesDto::new("T");
        let mut group = manual("sport", vec![]);
        group.members = vec![
            MemberSelectorDto { input: String::new(), stream_id: Some("1".to_string()), ..Default::default() },
            MemberSelectorDto {
                input: "a".to_string(),
                stream_id: Some("1".to_string()),
                name: Some("Ch".to_string()),
                ..Default::default()
            },
        ];
        section.groups.push(group);
        section.auto_overrides.push(AutoGroupOverrideDto {
            auto_key: "zdf".to_string(),
            order: vec![MemberSelectorDto { name_regex: Some("(".to_string()), ..Default::default() }],
            ..Default::default()
        });

        let errors = section.validate();
        assert_eq!(errors.len(), 3);
        assert_eq!(
            errors[0],
            OverrideValidationError::InvalidSelector {
                group: "sport".to_string(),
                problem: SelectorProblem::StreamIdWithoutInput,
            }
        );
        assert_eq!(
            errors[1],
            OverrideValidationError::InvalidSelector {
                group: "sport".to_string(),
                problem: SelectorProblem::StreamIdWithOtherFields,
            }
        );
        assert!(matches!(
            &errors[2],
            OverrideValidationError::InvalidSelector {
                group,
                problem: SelectorProblem::InvalidRegex(msg),
            } if group == "zdf" && !msg.is_empty()
        ));
        assert!(errors[0].to_string().contains("stream_id requires input"));
        assert!(errors[1].to_string().contains("cannot be combined"));
        assert!(errors[2].to_string().contains("invalid name_regex"));
    }

    #[test]
    fn validate_allows_shared_manual_groups_and_flags_non_shared_or_auto_add() {
        let mut both_shared = TargetFailoverOverridesDto::new("T");
        both_shared.groups = vec![
            ManualFailoverGroupDto { shared: true, ..manual("a", vec![member("p", "1")]) },
            ManualFailoverGroupDto { shared: true, ..manual("b", vec![member("p", "1")]) },
        ];
        assert_eq!(both_shared.validate(), Vec::<OverrideValidationError>::new());

        let mut mixed = TargetFailoverOverridesDto::new("T");
        mixed.groups = vec![
            ManualFailoverGroupDto { shared: true, ..manual("a", vec![member("p", "1")]) },
            manual("b", vec![member("p", "1")]),
        ];
        assert_eq!(mixed.validate(), vec![OverrideValidationError::RefInMultipleGroups(member("p", "1"))]);

        let mut shared_and_auto = TargetFailoverOverridesDto::new("T");
        shared_and_auto.groups = vec![ManualFailoverGroupDto { shared: true, ..manual("a", vec![member("p", "1")]) }];
        shared_and_auto.auto_overrides.push(AutoGroupOverrideDto {
            auto_key: "zdf".to_string(),
            add: vec![member("p", "1")],
            ..Default::default()
        });
        assert_eq!(shared_and_auto.validate(), vec![OverrideValidationError::RefInMultipleGroups(member("p", "1"))]);
    }
}
