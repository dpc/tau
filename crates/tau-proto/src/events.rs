//! Protocol event types and payloads.
//!
//! Every [`Event`] variant is declared here; cohesive payload DTOs may live in
//! dedicated modules.
//!
//! Broadcast events include canonical facts plus peer-authored requests,
//! reports, and declarations that commit before downstream handling.
//! Point-to-point responses remain protocol messages rather than events.
//!
//! The event-name, routing, replay, and selected payload contracts are
//! specified by `SPEC-tau-proto-session-events`.
//! Provider streaming, retry, and recovery update payloads are specified by
//! `SPEC-tau-proto-provider-updates`.

use std::collections::HashSet;
mod canonical_recovery_fields;
use std::fmt;
use std::num::{NonZeroU8, NonZeroU32};

use serde::{Deserialize, Serialize, de as path_serde_de, ser as path_serde_ser};

use crate::{
    ActionInvocationId, AgentContextKey, AgentId, AgentInitializationContextSet,
    AgentInitializationId, AgentMessageId, AgentMetadataKey, AgentPromptId, CborValue, ContextItem,
    DiffSummary, EventCategory, EventName, ExtensionAgentDiscoverySnapshotDeclared,
    ExtensionInstanceId, ExtensionName, ExtensionSessionDiscoverySnapshotDeclared,
    HarnessAgentContextInitialized, HarnessProviderQuotaChanged, HarnessSessionSkillsAvailable,
    InterSessionNotice, InternalPromptKind, MessageDeleted, MessageDelivered, MessageEdited,
    MessageMoved, MessagePhase, MessageReactionAdded, MessageReactionRemoved, MessageSent, ModelId,
    ModelTag, ObservationId, PromptContext, PromptFragment, PromptSubmissionSource,
    ProviderCacheRefreshId, ProviderQuotaClear, ProviderQuotaPatch, ProviderQuotaReplace,
    ProviderTokenUsage, ReasoningTextKind, SessionId, ToolCallId, ToolCallRef, ToolDefinition,
    ToolGroupName, ToolName, ToolTag,
};

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(b: &bool) -> bool {
    !*b
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_default_affinity_neutral(value: &i32) -> bool {
    *value == 0
}

// ---------------------------------------------------------------------------
// Event names
// ---------------------------------------------------------------------------

/// Identifier of a node in one agent transcript tree. Lives on the wire
/// because tree-folding events stamp their `parent_node_id` so the
/// fold doesn't have to consult a shared write cursor.
///
/// Ids are valid only against the tree that produced them. The
/// in-memory agent tree uses the underlying `u64` as a positional
/// index into its node vector and assigns ids by insertion order, so
/// the same numeric id can refer to different nodes across different
/// trees. Replaying the same persisted agent event log yields the same ids
/// only because the fold is deterministic; an id that originated in
/// one agent is meaningless in another.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct NodeId(u64);

impl NodeId {
    #[must_use]
    pub const fn new(v: u64) -> Self {
        Self(v)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Durable branch-head target for one agent transcript tree.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "node_id")]
pub enum AgentHead {
    /// Select the transcript root before any materialized node.
    Root,
    /// Select an existing transcript node as the branch head.
    Node(NodeId),
}

/// Maximum encoded length of a standalone-compaction transaction identifier.
pub const MAX_COMPACTION_TRANSACTION_ID_LEN: usize = 128;
/// Maximum encoded length of a manual-compaction request identifier.
pub const MAX_COMPACTION_REQUEST_ID_LEN: usize = 128;

/// Durable correlation identifier for one standalone-compaction transaction.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CompactionTransactionId(String);

impl CompactionTransactionId {
    /// Validates and constructs a bounded, non-empty transaction identifier.
    pub fn parse(value: impl Into<String>) -> Result<Self, &'static str> {
        let value = value.into();
        if value.is_empty() {
            return Err("compaction transaction id must not be empty");
        }
        if value.len() > MAX_COMPACTION_TRANSACTION_ID_LEN {
            return Err("compaction transaction id is too long");
        }
        if !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err("compaction transaction id contains invalid characters");
        }
        Ok(Self(value))
    }
}

impl TryFrom<String> for CompactionTransactionId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<CompactionTransactionId> for String {
    fn from(value: CompactionTransactionId) -> Self {
        value.0
    }
}

impl fmt::Display for CompactionTransactionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Target-agent-local durable correlation identifier for one manual compaction.
///
/// The complete durable identity is the owning target [`AgentId`] paired with
/// this identifier.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CompactionRequestId(
    /// Validated path-safe request identifier.
    String,
);

impl CompactionRequestId {
    /// Validates and constructs a bounded, non-empty request identifier.
    pub fn parse(value: impl Into<String>) -> Result<Self, &'static str> {
        let value = value.into();
        if value.is_empty() {
            return Err("compaction request id must not be empty");
        }
        if value.len() > MAX_COMPACTION_REQUEST_ID_LEN {
            return Err("compaction request id is too long");
        }
        if !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err("compaction request id contains invalid characters");
        }
        Ok(Self(value))
    }
}

impl TryFrom<String> for CompactionRequestId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<CompactionRequestId> for String {
    fn from(value: CompactionRequestId) -> Self {
        value.0
    }
}

impl fmt::Display for CompactionRequestId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl AgentHead {
    /// Converts this durable target to the in-memory optional head pointer.
    #[must_use]
    pub const fn as_option(self) -> Option<NodeId> {
        match self {
            Self::Root => None,
            Self::Node(node_id) => Some(node_id),
        }
    }
}

/// Target requested by a UI tree navigation command.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum UiTreeNavigationTarget {
    /// Rewind to the transcript root before any prompt.
    Root,
    /// Rewind to before the user-facing prompt anchor with this one-based
    /// ordinal. UIs should encode `0` as [`Self::Root`], not as this variant.
    PromptAnchor(u64),
    /// Expert/debug navigation to an existing raw transcript node.
    Node(NodeId),
}

// ---------------------------------------------------------------------------
// Harness notices
// ---------------------------------------------------------------------------

/// Severity or verbosity of a harness notice.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    /// Harness/control-plane failure or other must-see failure notice.
    Critical,
    /// Something is wrong, but the session is not necessarily terminating.
    Warning,
    /// Useful normal information.
    #[default]
    Info,
    /// Debugging information that is not normally needed.
    Debug,
    /// Developer-only noisy details that users should not normally see.
    Trace,
}

impl NoticeLevel {
    /// Returns the canonical config/protocol string for this level.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Critical => "critical",
            Self::Warning => "warning",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    /// Parses a canonical notice level string.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "critical" => Some(Self::Critical),
            "warning" => Some(Self::Warning),
            "info" => Some(Self::Info),
            "debug" => Some(Self::Debug),
            "trace" => Some(Self::Trace),
            _ => None,
        }
    }

    /// Returns true when a notice at `self` should be shown for `threshold`.
    #[must_use]
    pub fn visible_at(self, threshold: Self) -> bool {
        self <= threshold
    }
}

/// Textual Tau/UI output from the harness.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessNotice {
    /// Stable machine-readable notice kind used by UIs for special casing.
    pub kind: String,
    /// Human-readable notice text.
    pub message: String,
    /// Severity or verbosity level.
    #[serde(default)]
    pub level: NoticeLevel,
    /// Why this notice exists from the user's perspective.
    pub purpose: NoticePurpose,
}

/// Why a textual Tau/UI notice exists from the user's perspective.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticePurpose {
    /// Exact feedback for an explicit action by the receiving UI.
    Response,
    /// An unsolicited condition the user must see or may need to act on.
    Alert,
    /// Ambient lifecycle, developer detail, or a projection of model control.
    Diagnostic,
}

impl HarnessNotice {
    /// Creates exact feedback for an explicit action by the receiving UI.
    #[must_use]
    pub fn response(
        kind: impl Into<String>,
        message: impl Into<String>,
        level: NoticeLevel,
    ) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            level,
            purpose: NoticePurpose::Response,
        }
    }

    /// Creates an unsolicited condition the user must see or may need to act
    /// on.
    #[must_use]
    pub fn alert(kind: impl Into<String>, message: impl Into<String>, level: NoticeLevel) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            level,
            purpose: NoticePurpose::Alert,
        }
    }

    /// Creates ambient lifecycle, developer detail, or model-control
    /// projection.
    #[must_use]
    pub fn diagnostic(
        kind: impl Into<String>,
        message: impl Into<String>,
        level: NoticeLevel,
    ) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            level,
            purpose: NoticePurpose::Diagnostic,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionDirStatus {
    #[default]
    New,
    Resumed,
    Ephemeral,
}

impl SessionDirStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Resumed => "resumed",
            Self::Ephemeral => "ephemeral",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessSessionDir {
    pub session_id: SessionId,
    pub path: std::path::PathBuf,
    pub status: SessionDirStatus,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessUiDir {
    pub path: std::path::PathBuf,
}

/// The harness announces all available models as `provider/model` strings.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessModelsAvailable {
    /// Each entry is `"provider_name/model_id"`.
    pub models: Vec<ModelId>,
}

/// The harness announces role names with resolved descriptions.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessRoleInfo {
    /// Stable role name accepted by `ui.role_select`.
    pub name: String,
    /// Human-readable summary of the role's resolved model and knobs.
    pub description: String,
    /// Optional free-form role summary from harness configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_description: Option<String>,
    /// Structured settings backing `description`; preferred by UIs over parsing
    /// the human-readable description string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<HarnessRoleDetails>,
}

/// Structured role settings for UI completions and status text.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessRoleDetails {
    /// Explicit role setting, even before a provider advertises the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_model: Option<ModelId>,
    /// Role model reference or implicit default, only when the preview
    /// resolves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    /// Resolved model parameters after provider/model defaults are applied.
    #[serde(default, skip_serializing_if = "ModelParams::is_default")]
    pub params: ModelParams,
    /// Explicit internal tool allow-list for this role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolName>>,
    /// Tool groups enabled in addition to the allow-list/default set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enable_tool_groups: Vec<ToolGroupName>,
    /// Tool groups disabled for this role.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disable_tool_groups: Vec<ToolGroupName>,
    /// Internal tools enabled in addition to the allow-list/default set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enable_tools: Vec<ToolName>,
    /// Internal tools disabled for this role.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disable_tools: Vec<ToolName>,
    /// Effective singular provider-inline/reactive compaction policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_compaction: Option<String>,
    /// Stable summaries of effective named standalone policies.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compactions: Vec<String>,
}

impl HarnessRoleDetails {
    /// Returns true when no structured role details are set.
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// One ordered role group used for keyboard navigation and grouped menus.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessRoleGroup {
    /// Stable group name from harness `agents.role_groups` configuration.
    pub name: String,
    /// Role names in navigation order. Names are accepted by `ui.role_select`.
    pub roles: Vec<String>,
}

/// One reusable prompt template configured by the running harness and offered
/// to UI clients as `:prompt import template <id>`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessCustomPrompt {
    /// Stable prompt id accepted by `:prompt import template <id>`.
    pub id: String,
    /// Prompt text inserted into the editable prompt buffer.
    pub text: String,
}

/// The harness announces all roles and reusable prompts available for
/// selection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessRolesAvailable {
    /// Role entries sorted by name for deterministic UI menus.
    pub roles: Vec<HarnessRoleInfo>,
    /// Ordered role groups for structured keyboard navigation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<HarnessRoleGroup>,
    /// Reusable prompt templates from the running harness config.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_prompts: Vec<HarnessCustomPrompt>,
}

/// The harness announces the selected role and its currently resolved model.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessRoleSelected {
    /// Selected agent role. Role selection is always the runtime source of
    /// truth; the model is derived from this role and provider availability.
    pub role: String,
    /// Model currently resolved for [`Self::role`], or `None` while the role's
    /// model is not provider-published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    /// Effective legal input limit, in tokens, if known for the resolved model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Effective role/provider baseline parameters, ignoring persisted state.
    /// The UI compares live parameters against this baseline so state overrides
    /// stay visible in the status bar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_params: Option<ModelParams>,
    /// Effective parameters derived from the selected role plus runtime role
    /// overrides for the currently resolved model.
    #[serde(default)]
    pub model_params: ModelParams,
}

/// Current context usage for the selected model.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessContextUsageChanged {
    /// Input tokens consumed by the most recent agent response, if the
    /// provider reported it. `None` means usage has never been
    /// reported for the current model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// Cached input tokens consumed by the most recent agent response,
    /// if the provider reported them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    /// Percentage of the effective legal input limit currently used. `None`
    /// when the selected provider model metadata is unavailable, so the UI
    /// can fall back to showing raw token count instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent_used: Option<u8>,
}

/// Current context usage for one agent transcript.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessAgentContextUsageChanged {
    /// Agent whose context usage changed.
    pub agent_id: AgentId,
    /// Input tokens consumed by that agent's most recent response, if the
    /// provider reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// Cached input tokens consumed by that agent's most recent response, if
    /// the provider reported them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    /// Effective legal input limit for the model that produced the response, if
    /// known from provider metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Percentage of the effective legal input limit currently used. `None`
    /// when either usage or provider model metadata is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent_used: Option<u8>,
}

/// Closed semantic vocabulary for exact provider-native reasoning levels.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum NativeReasoningEffort {
    /// Provider-native disabled/none reasoning.
    #[default]
    None = 0,
    /// Provider-native minimal reasoning.
    Minimal = 1,
    /// Provider-native low reasoning.
    Low = 2,
    /// Provider-native medium reasoning.
    Medium = 3,
    /// Provider-native high reasoning.
    High = 4,
    /// Provider-native extended-high reasoning.
    #[serde(rename = "xhigh")]
    XHigh = 5,
    /// Provider-native maximum reasoning.
    Max = 6,
}

impl NativeReasoningEffort {
    /// Every native level in increasing semantic order.
    pub const ALL: [Self; 7] = [
        Self::None,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];

    /// Canonical provider-independent native label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Returns whether this is the default native value.
    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::None)
    }
}

impl std::fmt::Display for NativeReasoningEffort {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Optional upstream service tier. `Fast` enables Fast mode on providers
/// that expose it; `Flex` is an explicit lower-priority service tier.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceTier {
    Fast,
    Flex,
}

impl ServiceTier {
    /// Config/event spelling used by Codex (`fast` / `flex`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Flex => "flex",
        }
    }

    /// OpenAI wire spelling used by Codex requests (`priority` / `flex`).
    #[must_use]
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Fast => "priority",
            Self::Flex => "flex",
        }
    }
}

/// Output verbosity hint sent to providers that support it (OpenAI
/// GPT-5 family: `verbosity` on Chat Completions, `text.verbosity` on
/// Responses). Providers that don't advertise `supportsVerbosity`
/// silently ignore the field.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum Verbosity {
    #[default]
    Low = 0,
    Medium = 1,
    High = 2,
}

impl Verbosity {
    /// Cycles to the next level (wraps `High → Low`).
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::Low,
        }
    }

    /// Applies a positive relative adjustment without wrapping past either end.
    #[must_use]
    pub fn adjust(self, adjustment: UiRoleSettingAdjustment) -> Self {
        (0..adjustment.amount().get()).fold(self, |value, _| match adjustment {
            UiRoleSettingAdjustment::Increase(_) => match value {
                Self::Low => Self::Medium,
                Self::Medium | Self::High => Self::High,
            },
            UiRoleSettingAdjustment::Decrease(_) => match value {
                Self::Low | Self::Medium => Self::Low,
                Self::High => Self::Medium,
            },
        })
    }

    /// Cycle in canonical order through levels that are in `allowed`.
    /// Falls back to plain [`Verbosity::next`] when `allowed` is empty.
    #[must_use]
    pub fn next_in(self, allowed: &[Self]) -> Self {
        if allowed.is_empty() {
            return self.next();
        }
        let mut candidate = self.next();
        for _ in 0..3 {
            if allowed.contains(&candidate) {
                return candidate;
            }
            candidate = candidate.next();
        }
        self
    }

    /// Short label for status display (`low` / `medium` / `high`).
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[must_use]
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Low),
            1 => Some(Self::Medium),
            2 => Some(Self::High),
            _ => None,
        }
    }

    /// Wire string for OpenAI's `verbosity` / `text.verbosity` field.
    /// All variants map to a non-empty string — there is no "off"
    /// sentinel — so callers gate the field on a provider-level
    /// `supports_verbosity` flag, not on the value itself.
    #[must_use]
    pub const fn as_openai_wire(self) -> &'static str {
        self.as_str()
    }

    /// True for the default level. Used by `#[serde(skip_serializing_if)]`
    /// on `ModelParams` so untouched values stay out of the wire form.
    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::Low)
    }
}

impl std::str::FromStr for Verbosity {
    type Err = ParseVerbosityError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            other => Err(ParseVerbosityError {
                input: other.to_owned(),
            }),
        }
    }
}

/// Error returned when a verbosity string is not one of the well-known
/// levels (`low`, `medium`, `high`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParseVerbosityError {
    input: String,
}

impl ParseVerbosityError {
    #[must_use]
    pub fn input(&self) -> &str {
        &self.input
    }
}

impl fmt::Display for ParseVerbosityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown verbosity level `{}`; expected low/medium/high",
            self.input
        )
    }
}

impl std::error::Error for ParseVerbosityError {}

impl fmt::Display for Verbosity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The harness announces which verbosity levels are valid for the
/// selected role's resolved model. Updated on startup and whenever the
/// resolved model changes. Empty list means the selected role has no
/// resolved model; a single-element `[Medium]` list means the provider
/// doesn't support the knob.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessVerbositiesAvailable {
    pub levels: Vec<Verbosity>,
}

/// Whether to ask the provider for a human-readable summary of its
/// reasoning, and at what verbosity. Currently only the OpenAI
/// Responses API exposes this surface (`reasoning.summary`). Auto by
/// default for providers that advertise `supportsReasoningSummary`;
/// `Off` everywhere else.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum ThinkingSummary {
    #[default]
    Off = 0,
    Auto = 1,
    Concise = 2,
    Detailed = 3,
}

impl ThinkingSummary {
    /// Cycles to the next level (wraps `Detailed → Off`).
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Off => Self::Auto,
            Self::Auto => Self::Concise,
            Self::Concise => Self::Detailed,
            Self::Detailed => Self::Off,
        }
    }

    /// Applies a positive relative adjustment without wrapping past either end.
    #[must_use]
    pub fn adjust(self, adjustment: UiRoleSettingAdjustment) -> Self {
        (0..adjustment.amount().get()).fold(self, |value, _| match adjustment {
            UiRoleSettingAdjustment::Increase(_) => match value {
                Self::Off => Self::Auto,
                Self::Auto => Self::Concise,
                Self::Concise | Self::Detailed => Self::Detailed,
            },
            UiRoleSettingAdjustment::Decrease(_) => match value {
                Self::Off | Self::Auto => Self::Off,
                Self::Concise => Self::Auto,
                Self::Detailed => Self::Concise,
            },
        })
    }

    /// Cycle in canonical order through levels that are in `allowed`.
    /// Falls back to plain [`ThinkingSummary::next`] when `allowed` is
    /// empty.
    #[must_use]
    pub fn next_in(self, allowed: &[Self]) -> Self {
        if allowed.is_empty() {
            return self.next();
        }
        let mut candidate = self.next();
        for _ in 0..4 {
            if allowed.contains(&candidate) {
                return candidate;
            }
            candidate = candidate.next();
        }
        self
    }

    /// Short label for status display.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Concise => "concise",
            Self::Detailed => "detailed",
        }
    }

    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[must_use]
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Off),
            1 => Some(Self::Auto),
            2 => Some(Self::Concise),
            3 => Some(Self::Detailed),
            _ => None,
        }
    }

    /// Wire string used by OpenAI's Responses `reasoning.summary`
    /// field, or `None` for the off mode where the field is omitted.
    #[must_use]
    pub const fn as_openai_wire(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Auto => Some("auto"),
            Self::Concise => Some("concise"),
            Self::Detailed => Some("detailed"),
        }
    }

    /// True for the default level.
    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::Off)
    }
}

impl std::str::FromStr for ThinkingSummary {
    type Err = ParseThinkingSummaryError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "off" => Ok(Self::Off),
            "auto" => Ok(Self::Auto),
            "concise" => Ok(Self::Concise),
            "detailed" => Ok(Self::Detailed),
            other => Err(ParseThinkingSummaryError {
                input: other.to_owned(),
            }),
        }
    }
}

/// Error returned when a thinking-summary string is not one of the
/// well-known modes (`off`, `auto`, `concise`, `detailed`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParseThinkingSummaryError {
    input: String,
}

impl ParseThinkingSummaryError {
    #[must_use]
    pub fn input(&self) -> &str {
        &self.input
    }
}

impl fmt::Display for ParseThinkingSummaryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown thinking summary `{}`; expected off/auto/concise/detailed",
            self.input
        )
    }
}

impl std::error::Error for ParseThinkingSummaryError {}

impl std::fmt::Display for ThinkingSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The harness announces which thinking-summary modes are valid for
/// the selected role's resolved model. Empty list means the selected role has
/// no resolved model; `[Off]` means the provider doesn't expose summaries.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessThinkingSummariesAvailable {
    pub levels: Vec<ThinkingSummary>,
}

/// Per-prompt model knobs the harness selects, persists, and stamps
/// onto every [`AgentPromptCreated`]. Bundling these together lets
/// providers and backends thread one struct through instead of a
/// growing list of fields. Reasoning stores both portable request and frozen
/// effective result; each provider sends only an effective native selector.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelParams {
    /// Portable request and frozen model-specific reasoning result.
    #[serde(default)]
    pub effort: crate::ReasoningSelection,
    #[serde(default, skip_serializing_if = "Verbosity::is_default")]
    pub verbosity: Verbosity,
    #[serde(default, skip_serializing_if = "ThinkingSummary::is_default")]
    pub thinking_summary: ThinkingSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<ServiceTier>,
}

impl ModelParams {
    #[must_use]
    /// Returns true when all model parameters are at their protocol defaults.
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}
/// The harness announces the exact reasoning capability for the selected
/// role's resolved model. Updated on startup and whenever the resolved model
/// changes; unsupported control represents no usable selector.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HarnessEffortsAvailable {
    /// Exact reasoning capability of the selected route.
    pub capability: crate::ReasoningEffortCapability,
}

// ---------------------------------------------------------------------------
// Tool events
// ---------------------------------------------------------------------------

/// Exclude a tool from exec. Also omit `exec_signature` for older harnesses.
pub const TOOL_DIRECT_ONLY_TAG: &str = "tool:direct-only";

/// Tool metadata used during registration and invocation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolType {
    #[default]
    Function,
    Custom,
}

impl ToolType {
    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::Function)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolGrammarSyntax {
    Lark,
    Regex,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolFormat {
    Text,
    Grammar {
        syntax: ToolGrammarSyntax,
        definition: String,
    },
}

/// Tool metadata used during registration and invocation.
///
/// For invocation UI, see the [tool status line
/// guidelines](ToolUseState#tool-status-line-guidelines).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: ToolName,
    /// One-line Python signature override: keyword arguments, waited value and
    /// optional semantic update shape. With protocol 29.43 on both sides the
    /// harness derives missing signatures for ordinary extension functions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_signature: Option<String>,
    /// Accepts cooperative immediate cancellation requests. This promises
    /// neither rollback nor a bounded time to terminal completion.
    pub cancellable: bool,
    /// Restricts this backing to models served by its registering connection
    /// under this exact provider namespace. An absent scope denotes a generic
    /// backing; eligible scoped backings take precedence for the same alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_scope: Option<crate::ProviderName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_visible_name: Option<ToolName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether this is a JSON-schema function tool or a freeform custom tool.
    pub tool_type: ToolType,
    /// JSON Schema describing the tool's input parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<serde_json::Value>,
    /// Optional freeform/custom input format. `None` means provider-default
    /// unconstrained text for custom tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<ToolFormat>,
    /// Neutral capability tags used by harness-owned tool policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<ToolTag>,
    /// Whether this tool should be advertised to the agent when the role has
    /// no explicit `tools` allow-list and `disable_tools` does not remove it.
    #[serde(default = "tool_enabled_by_default", skip_serializing_if = "is_true")]
    pub enabled_by_default: bool,
    /// Whether the harness may close the model-visible foreground turn before
    /// the real tool process has returned. `None` means the harness applies its
    /// default policy, currently
    /// [`BackgroundSupport::MinForegroundSeconds`]`(2)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_support: Option<BackgroundSupport>,
    /// Optional compact examples owned by the tool provider. The harness keeps
    /// these out of provider-visible tool definitions and may surface one after
    /// a failed call to help the model repair mechanical argument mistakes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<ToolExample>,
}

impl ToolSpec {
    /// Whether the bridge declares native dispatch via the public message tool.
    pub fn is_direct_message_backing(&self) -> bool {
        self.tags
            .iter()
            .any(|tag| tag.as_str() == crate::DIRECT_MESSAGE_BACKING_TOOL_TAG)
    }

    /// Whether this registration serves only as an outbound route grant.
    pub fn is_route_backing_only(&self) -> bool {
        self.tags
            .iter()
            .any(|tag| tag.as_str() == crate::ROUTE_BACKING_ONLY_TOOL_TAG)
    }
}

/// Compact example arguments for a tool.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolExample {
    /// Stable provider-owned id for de-duplication and deterministic selection.
    pub id: String,
    /// Optional short human-readable label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Arguments that form a valid call for this tool.
    pub arguments: CborValue,
    /// Optional short note explaining when to use the example.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Optional declarative subcommand selector. The harness only compares this
    /// exact argument-path value; it never infers subcommands from prose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subcommand: Option<ToolExampleSelector>,
}

/// Declarative selector for a tool example subcommand.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolExampleSelector {
    /// Path through the argument object, e.g. `["operation"]`.
    pub path: Vec<String>,
    /// Exact value at `path` for this subcommand.
    pub value: CborValue,
}

const fn tool_enabled_by_default() -> bool {
    true
}

const fn is_true(value: &bool) -> bool {
    *value
}

/// Foreground/background policy for a tool call after dispatch.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundSupport {
    /// Close the foreground as soon as the tool is dispatched.
    Instant,
    /// Keep the call in the foreground for at least this many seconds.
    MinForegroundSeconds(u64),
    /// Never synthesize foreground completion before the real result arrives.
    Never,
}

impl BackgroundSupport {
    /// Effective background support when a tool registration omits the field.
    ///
    /// The short default gives fast calls a chance to complete natively before
    /// they become eligible for backgrounding. The reduction from five seconds
    /// to two shortened the eligibility delay for slower calls. Explicit
    /// per-tool policies remain authoritative.
    ///
    /// Reaching the minimum permits, but does not force, a background
    /// transition: independently ready input or the separate provisional
    /// fallback can trigger the transition, subject to the round's existing
    /// blockers. Fast real completion never waits for this minimum.
    #[must_use]
    pub const fn default_effective() -> Self {
        Self::MinForegroundSeconds(2)
    }
}

// ---------------------------------------------------------------------------
// Action events
// ---------------------------------------------------------------------------

/// Extension-authored complete Action schema snapshot awaiting
/// canonicalization.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ActionSchemaDeclared {
    /// Full replacement snapshot; an empty schema withdraws every Action.
    pub schema: tau_actions::ActionSchema,
}

/// Harness-stamped action schema currently provided by one extension instance.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ActionSchemaPublished {
    /// Extension name owning this schema. Stamped by the harness.
    pub extension_name: ExtensionName,
    /// Extension instance id owning this schema. Stamped by the harness.
    pub instance_id: ExtensionInstanceId,
    /// Full action schema published by the extension.
    pub schema: tau_actions::ActionSchema,
}

/// UI request to invoke an extension-provided action.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionInvoke {
    /// Client-minted id used to route the matching result/error.
    pub invocation_id: ActionInvocationId,
    /// Active Tau session from which the action was invoked.
    pub session_id: SessionId,
    /// Extension name selected by the UI's schema snapshot.
    pub extension_name: ExtensionName,
    /// Extension instance id selected by the UI's schema snapshot.
    pub instance_id: ExtensionInstanceId,
    /// Stable action id selected by the parsed command line.
    pub action_id: String,
    /// Original command line submitted by the user.
    pub raw_line: String,
    /// Positional arguments in schema order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub argv: Vec<String>,
    /// Typed/named argument map encoded as CBOR values.
    pub arguments: CborValue,
}

impl fmt::Debug for ActionInvoke {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActionInvoke")
            .field("invocation_id", &self.invocation_id)
            .field("action_id", &self.action_id)
            .finish_non_exhaustive()
    }
}

/// UI-visible successful action output.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionResult {
    /// Invocation id copied from [`ActionInvoke`].
    pub invocation_id: ActionInvocationId,
    /// Stable action id that produced this result.
    pub action_id: String,
    /// Output the UI should render.
    pub output: ActionOutput,
}

// A private result can contain an operator credential. Transport diagnostics
// may format either direction, including malformed/out-of-order traffic.
impl fmt::Debug for ActionResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActionResult")
            .field("invocation_id", &self.invocation_id)
            .finish_non_exhaustive()
    }
}

/// UI-visible action failure.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionError {
    /// Invocation id copied from [`ActionInvoke`].
    pub invocation_id: ActionInvocationId,
    /// Stable action id that failed.
    pub action_id: String,
    /// Human-readable error message.
    pub message: String,
    /// Optional structured diagnostic details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<CborValue>,
}

/// Output shape for a successful extension action.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActionOutput {
    /// Plain text output rendered by the UI.
    Text {
        /// Text to display.
        text: String,
    },
    /// Text buffer that a UI may open in an editor in a later phase.
    EditorBuffer {
        /// Short title for the buffer.
        title: String,
        /// Buffer contents.
        text: String,
        /// Whether the UI may let the user edit this buffer.
        editable: bool,
    },
}

/// Per-prompt knob telling the provider whether the model is allowed
/// to call tools on this turn. Stamped onto every
/// [`AgentPromptCreated`]; the harness sets [`Self::None`] for
/// non-tool extension-side queries (e.g. `std-notifications`' idle
/// summary) so the cache prefix (tools + system_prompt) stays
/// byte-identical to the parent conv's while still preventing the
/// summarizer from accidentally calling `edit` / `agent_start`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    /// The model decides whether to call tools (provider default).
    #[default]
    Auto,
    /// The model must produce a text answer this turn; tools are
    /// still declared in the request (so cache prefix matches), but
    /// the provider rejects tool-call output.
    None,
}

impl ToolChoice {
    /// True for the default value. Used by `#[serde(skip_serializing_if)]`
    /// on [`AgentPromptCreated`] so untouched values stay out of the
    /// wire form.
    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// Tool group metadata published by an extension or provider.
///
/// Groups let roles enable or disable related tools together and optionally add
/// shared provider-visible prompt context when any group member is available.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolGroup {
    /// Stable group name shared by related tools from the same provider.
    pub name: ToolGroupName,
    /// Optional system-prompt fragment template rendered once when any tool in
    /// this group is enabled for the current role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_fragment: Option<PromptFragment>,
}

/// Tool registration declaration emitted by a tool or core extension.
///
/// Proposes one tool definition and its optional grouping/prompt context. The
/// harness validates the committed declaration before publishing
/// [`ToolRegister`]. Declarations are transient and interceptable; commit is
/// not an acceptance acknowledgement.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolRegistrationDeclared {
    /// Tool metadata made available to the agent and used for routing calls.
    pub tool: ToolSpec,
    /// Optional group containing this tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_group: Option<ToolGroup>,
    /// Optional system-prompt fragment template to render whenever this tool is
    /// enabled for the current role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_fragment: Option<PromptFragment>,
}

/// Tool unregistration declaration emitted when an extension proposes
/// withdrawing one of its tools.
///
/// The transient, interceptable declaration commits before the harness checks
/// ownership. An accepted active withdrawal produces [`ToolUnregister`];
/// unknown or non-owner withdrawals produce a diagnostic.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolUnregistrationDeclared {
    /// Name of the extension-owned tool proposed for withdrawal.
    pub tool_name: ToolName,
}

/// Harness-authored canonical state for one accepted tool registration.
///
/// This transient runtime-only event is immutable, must-pass, and not replayed
/// after a cold restart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolRegister {
    /// Stable configured extension identity that owns the tool.
    pub publisher_extension_id: ExtensionName,
    /// Harness-assigned logical configured-extension instance identity.
    ///
    /// This remains stable when the supervised process for that configured
    /// instance respawns; it is not a process-connection generation.
    pub publisher_instance_id: ExtensionInstanceId,
    /// Tool metadata made available to the agent and used for routing calls.
    pub tool: ToolSpec,
    /// Optional group containing this tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_group: Option<ToolGroup>,
    /// Optional system-prompt fragment rendered whenever this tool is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_fragment: Option<PromptFragment>,
}

/// Harness-authored canonical state for one accepted tool withdrawal.
///
/// This transient runtime-only event is immutable, must-pass, and not replayed
/// after a cold restart.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolUnregister {
    /// Stable configured extension identity that owned the tool.
    pub publisher_extension_id: ExtensionName,
    /// Harness-assigned logical configured-extension instance identity.
    ///
    /// This remains stable when the supervised process for that configured
    /// instance respawns; it is not a process-connection generation.
    pub publisher_instance_id: ExtensionInstanceId,
    /// Name of the tool removed from harness routing metadata.
    pub tool_name: ToolName,
}

/// Request to run a tool call.
///
/// This is the pre-routing intent: it may come from an agent response
/// (`ContextItem::ToolCall`) or from another extension, and the harness may
/// still reject it before any provider receives a [`ToolStarted`].
///
/// A matching [`ToolStarted`] means routing succeeded and the selected
/// tool extension should start handling the call. A matching
/// [`ToolRejected`] means no tool extension was invoked.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolRequest {
    /// Stable id assigned by the agent/provider for this logical tool call.
    /// All later started, rejected, progress, result, error, or cancellation
    /// events for the same call use this id.
    pub call_id: ToolCallId,
    /// Tool name requested by the agent or extension. The harness resolves this
    /// name against the live tool registry before emitting [`ToolStarted`].
    pub tool_name: ToolName,
    /// Protocol-level kind of tool being requested. Function tools are the
    /// normal model-callable tools; the value is echoed in rejection/error
    /// paths.
    pub tool_type: ToolType,
    /// Raw CBOR arguments supplied by the requester. These are not trusted
    /// until the harness validates and routes the request.
    pub arguments: CborValue,
    /// Agent that owns this tool call.
    pub agent_id: AgentId,
    /// Who started the prompt that produced this tool call. The
    /// harness stamps this from the call's owning conversation so
    /// subscribers can tell main-agent tool activity from sub-agent
    /// (delegate / extension-query) tool activity without having to
    /// map `call_id` back to a conversation themselves.
    #[serde(default)]
    pub originator: PromptOriginator,
}

/// Broadcast by the harness after accepting a tool request.
///
/// This is the post-routing counterpart to [`ToolRequest`]. All subscribers
/// may observe the start, but only the routed owner should execute it. Use
/// [`crate::EventDelivery::executable_tool_start`] before matching tool names
/// to skip replay and observer deliveries.
///
/// For progress and terminal display, see the [tool status line
/// guidelines](ToolUseState#tool-status-line-guidelines).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolStarted {
    /// Model-facing alias for display when the routing name differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_visible_name: Option<ToolName>,
    /// Calling tool, when this invocation was started inside another tool.
    /// Since protocol 29.45, producers use its presence to select exec capture.
    /// It grants no execution authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<ToolCallId>,
    /// Stable id of the accepted tool call, copied from
    /// [`ToolRequest::call_id`].
    pub call_id: ToolCallId,
    /// Registry-resolved tool name. A name match alone does not establish
    /// ownership of this call.
    pub tool_name: ToolName,
    /// Arguments to pass to the selected tool provider. These are copied from
    /// the accepted request after harness validation/routing.
    pub arguments: CborValue,
    /// Agent that owns this tool call.
    pub agent_id: AgentId,
    /// Echo of [`ToolRequest::originator`]. Tools usually don't
    /// branch on it, but it's available for logging / progress
    /// tagging / policy decisions that depend on whether the call
    /// is for the main agent or a sub-agent.
    #[serde(default)]
    pub originator: PromptOriginator,
    /// Harness-authored hidden invocation restrictions. Model arguments and
    /// extension `tool.request` inputs cannot select or relax this policy.
    #[serde(default)]
    pub invocation_policy: ToolInvocationPolicy,
}

/// Position in one extension's direct calls within a committed provider
/// response.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolResponsePhase {
    /// Opaque response identity shared by sibling calls, never by
    /// continuations.
    pub declaration: crate::ObservationId,
    /// Number of preceding declared barriers, including those rejected
    /// upstream.
    pub preceding_barriers: u32,
}

/// Exact route and settings for one ordinary provider search call.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StandaloneSearch {
    /// Prompt route before any subsequent model switch.
    pub model: ModelId,
    /// Whether the provider may access live pages.
    pub access: ProviderWebSearchAccess,
    /// Optional qualitative context budget.
    pub context_size: Option<WebSearchContextSize>,
}

impl StandaloneSearch {
    /// Selected route supports standalone search via a scoped tool.
    pub const MODEL_TAG: &'static str = "web:standalone-search";

    /// Explicit logical tool candidate expanded per provider namespace.
    pub const TOOL: &'static str = "codex_search_PROVIDER";

    /// Derive a bounded valid internal identifier even for non-ASCII
    /// namespaces.
    #[must_use]
    pub fn tool_name(provider: &crate::ProviderName) -> ToolName {
        let digest = blake3::hash(provider.as_str().as_bytes()).to_hex();
        ToolName::new(Self::TOOL.replace("PROVIDER", &digest[..32]))
    }
}

/// Hidden harness policy frozen with one accepted ordinary tool invocation.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolInvocationPolicy {
    /// Direct invocation ordering for extensions declaring response barriers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_phase: Option<Box<ToolResponsePhase>>,
    /// Exact live authority for a restricted native conversation tool. Replay
    /// grants nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_handoff: Option<Box<crate::channel_route::HandoffBinding>>,
    /// Provider-scoped standalone search settings, never model supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standalone_search: Option<Box<StandaloneSearch>>,
    /// Allowed web target/result domains. `None` is unrestricted and an empty
    /// list denies every domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_web_domains: Option<Vec<String>>,
    /// Harness-selected prepared image and audio transport for this exact
    /// invocation. Producers must not infer durable storage from session or
    /// blob access.
    #[serde(default, skip_serializing_if = "PreparedImageStorage::is_inline")]
    pub prepared_image_storage: PreparedImageStorage,
}

/// Captured harness authority for prepared media output, not a model argument.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreparedImageStorage {
    /// Retain canonical bytes inline, including ephemeral and memory-only work.
    #[default]
    Inline,
    /// Upload prepared bytes and report an exact typed reference for admission.
    Blob,
}

impl PreparedImageStorage {
    /// Identifies the legacy/default inline mode for optional wire encoding.
    #[must_use]
    pub const fn is_inline(&self) -> bool {
        matches!(self, Self::Inline)
    }
}

/// Broadcast by the harness when a tool request is rejected before any
/// tool extension is asked to run it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolRejected {
    /// Stable id of the rejected tool call, copied from
    /// [`ToolRequest::call_id`].
    pub call_id: ToolCallId,
    /// Requested tool name that could not be routed or accepted.
    pub tool_name: ToolName,
    /// Requested tool type, echoed so UIs and logs can render the rejected call
    /// without consulting the original request.
    pub tool_type: ToolType,
    /// Human-readable rejection reason produced by the harness.
    pub message: String,
    /// Echo of [`ToolRequest::originator`], stamped by the harness so UIs can
    /// attribute the rejected call to the main agent or a sub-agent.
    #[serde(default)]
    pub originator: PromptOriginator,
}

/// Provider-facing terminal result class for one logical tool call.
///
/// [`Self::Final`] is the normal terminal result: the real tool output is
/// available and can satisfy both UI rendering and provider tool-call state.
/// [`Self::BackgroundPlaceholder`] is synthetic foreground completion emitted
/// when the harness intentionally lets a long-running call continue in the
/// background; the real completion arrives later as [`ToolBackgroundResult`] or
/// [`ToolBackgroundError`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolResultKind {
    /// Real terminal tool result.
    #[default]
    Final,
    /// Synthetic foreground provider completion for a backgrounded call.
    BackgroundPlaceholder,
}

/// Harness-owned presentation authority for a provider-visible tool terminal.
///
/// Tool and extension payloads always use [`Self::ToolPayload`]. The harness
/// alone stamps [`Self::HarnessDedupPointer`] after it replaces an identical
/// large terminal with a reference to its earlier result.
/// Text presentation and the distinction between typed tool results and
/// injected envelopes follow `SPEC-context-output-formatting`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolResultPresentation {
    /// Ordinary untrusted tool output rendered as a tool response.
    #[default]
    ToolPayload,
    /// Harness-authenticated pointer to an earlier identical tool terminal.
    HarnessDedupPointer,
    /// Payload is the final stream tail; close the native call with a receipt.
    ToolStreamReceipt,
    /// Harness-captured foreground source, including deferred update batches.
    /// The normalized response already contains terminal status text.
    NativeCapturedOutput,
}

/// Successful logical tool completion.
///
/// For ordinary foreground calls this carries the final tool result. For
/// backgrounded calls, a result with [`ToolResultKind::BackgroundPlaceholder`]
/// closes only the provider-visible foreground turn; the later
/// [`ToolBackgroundResult`] carries the real output.
/// Tool/Core/Provider peers submit this payload for their own routed calls as
/// [`Event::ToolResultReported`]; the
/// harness uses [`Event::ToolResult`] and [`Event::ProviderToolResult`] for
/// canonical projections.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    /// Harness-owned final source capture for opted-in ordered text output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_output: Option<crate::ToolFinalOutput>,
    /// Stable id of the completed tool call.
    pub call_id: ToolCallId,
    /// Tool name that produced this result.
    pub tool_name: ToolName,
    /// Protocol-level tool kind echoed from the request.
    pub tool_type: ToolType,
    /// Tool-owned successful result payload.
    pub result: CborValue,
    /// Harness-owned provider-presentation authority. Configured tools must
    /// leave this as [`ToolResultPresentation::ToolPayload`].
    #[serde(default)]
    pub presentation: ToolResultPresentation,
    /// Typed provider-visible content that must not pass through text
    /// rendering.
    ///
    /// The harness strips this field from the generic UI completion event and
    /// preserves it only on the provider/transcript completion path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_content: Vec<crate::ToolResultContentPart>,
    /// Whether this is the real final result or a synthetic background
    /// placeholder.
    #[serde(default)]
    pub kind: ToolResultKind,
    /// Generic UI state for the completed tool use. See the
    /// [tool status line guidelines](ToolUseState#tool-status-line-guidelines).
    ///
    /// Tool producers should populate this instead of relying on terminal UIs
    /// to parse `result`. This is operational display metadata, not
    /// transcript truth; the raw `result` remains the
    /// model-/extension-facing payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<ToolUseState>,
    /// Echo of the originating [`ToolRequest::originator`]. Tool
    /// extensions usually pass [`PromptOriginator::User`] (the
    /// default); the harness re-stamps this with the call's owning
    /// conversation's originator before broadcasting, so subscribers
    /// see a faithful tag without every extension having to track
    /// it.
    #[serde(default)]
    pub originator: PromptOriginator,
}

/// Lightweight harness-owned presentation of a successful tool completion.
///
/// This projection intentionally excludes the raw result and provider content.
/// UI consumers render [`Self::display`] or a generic tool-name fallback
/// without decoding tool-specific result data.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolResultDisplay {
    /// Stable id of the completed tool call.
    pub call_id: ToolCallId,
    /// Tool name that produced this result.
    pub tool_name: ToolName,
    /// Protocol-level tool kind echoed from the request.
    pub tool_type: ToolType,
    /// Whether this is a real result or a foreground background placeholder.
    pub kind: ToolResultKind,
    /// Generic UI state supplied by the tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<ToolUseState>,
    /// Conversation originator used by UIs to classify the completion.
    #[serde(default)]
    pub originator: PromptOriginator,
}

impl From<&ToolResult> for ToolResultDisplay {
    fn from(result: &ToolResult) -> Self {
        Self {
            call_id: result.call_id.clone(),
            tool_name: result.tool_name.clone(),
            tool_type: result.tool_type,
            kind: result.kind,
            display: result.display.clone(),
            originator: result.originator.clone(),
        }
    }
}

/// Failed logical tool completion.
///
/// This is terminal for a foreground call. Backgrounded calls that have already
/// emitted a [`ToolResultKind::BackgroundPlaceholder`] must report their later
/// failure as [`ToolBackgroundError`] instead, so provider state is not closed
/// twice.
/// Tool/Core/Provider peers submit this payload for their own routed calls as
/// [`Event::ToolErrorReported`]; the
/// harness uses [`Event::ToolError`] and [`Event::ProviderToolError`] for
/// canonical projections.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolError {
    /// Harness-owned final source capture for opted-in ordered text output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_output: Option<crate::ToolFinalOutput>,
    /// Stable id of the failed tool call.
    pub call_id: ToolCallId,
    /// Tool name that produced this error.
    pub tool_name: ToolName,
    /// Protocol-level tool kind echoed from the request.
    pub tool_type: ToolType,
    /// Human-readable failure message.
    pub message: String,
    /// Optional structured error details for UIs or diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<CborValue>,
    /// Harness-owned provider-presentation authority. Configured tools must
    /// leave this as [`ToolResultPresentation::ToolPayload`].
    #[serde(default)]
    pub presentation: ToolResultPresentation,
    /// See [`ToolResult::display`]. On error, the state `status` is typically
    /// [`ToolUseStatus::Error`] and
    /// `status_text` carries an optional error label. Renderers add the
    /// generic error prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<ToolUseState>,
    /// Echo of the originating [`ToolRequest::originator`]; see
    /// [`ToolResult::originator`].
    #[serde(default)]
    pub originator: PromptOriginator,
}

/// Real success result for a tool call whose foreground was already completed
/// with a synthetic background placeholder.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolBackgroundResult {
    /// Typed images owned by this successful background completion.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_content: Vec<crate::ToolResultContentPart>,
    /// Harness-owned final source capture for opted-in ordered text output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_output: Option<crate::ToolFinalOutput>,
    /// Stable id of the backgrounded tool call.
    pub call_id: ToolCallId,
    /// Tool name that produced this result.
    pub tool_name: ToolName,
    /// Protocol-level tool kind echoed from the request.
    pub tool_type: ToolType,
    /// Real successful output produced after foreground placeholder completion.
    pub result: CborValue,
    /// Generic UI state for the completed background tool use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<ToolUseState>,
    /// Echo of the originating [`ToolRequest::originator`]; see
    /// [`ToolResult::originator`].
    #[serde(default)]
    pub originator: PromptOriginator,
}

/// Lightweight UI projection of a committed background tool result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolBackgroundResultDisplay {
    /// Stable id of the backgrounded tool call.
    pub call_id: ToolCallId,
    /// Tool name that produced this result.
    pub tool_name: ToolName,
    /// Protocol-level tool kind echoed from the request.
    pub tool_type: ToolType,
    /// Generic UI state supplied by the tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<ToolUseState>,
    /// Conversation originator used by UIs to classify the completion.
    #[serde(default)]
    pub originator: PromptOriginator,
}

impl From<&ToolBackgroundResult> for ToolBackgroundResultDisplay {
    fn from(result: &ToolBackgroundResult) -> Self {
        Self {
            call_id: result.call_id.clone(),
            tool_name: result.tool_name.clone(),
            tool_type: result.tool_type,
            display: result.display.clone(),
            originator: result.originator.clone(),
        }
    }
}

/// Real error result for a tool call whose foreground was already completed
/// with a synthetic background placeholder.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolBackgroundError {
    /// The harness committed this error to repair an interrupted background
    /// call on restart.
    #[serde(default, skip_serializing_if = "is_false")]
    pub restart_repair: bool,
    /// Actual terminal outcome, independent of optional cancellation causality.
    #[serde(default)]
    pub outcome: ToolBackgroundErrorOutcome,
    /// Harness-owned final source capture for opted-in ordered text output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_output: Option<crate::ToolFinalOutput>,
    /// Stable id of the backgrounded tool call.
    pub call_id: ToolCallId,
    /// Tool name that produced this error.
    pub tool_name: ToolName,
    /// Protocol-level tool kind echoed from the request.
    pub tool_type: ToolType,
    /// Human-readable failure message from the real background completion.
    pub message: String,
    /// Optional structured error details for UIs or diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<CborValue>,
    /// Generic UI state for the failed background tool use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<ToolUseState>,
    /// Echo of the originating [`ToolRequest::originator`]; see
    /// [`ToolResult::originator`].
    #[serde(default)]
    pub originator: PromptOriginator,
}

/// Non-success terminal outcome of a backgrounded tool.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolBackgroundErrorOutcome {
    /// Logical failure rather than cancellation.
    #[default]
    Error,
    /// Explicit cancellation, whether requested by the harness or reported by
    /// the routed producer without an observed harness request.
    Cancelled,
}

impl From<ToolBackgroundErrorOutcome> for crate::ToolCompletionOutcome {
    fn from(outcome: ToolBackgroundErrorOutcome) -> Self {
        match outcome {
            ToolBackgroundErrorOutcome::Error => Self::Error,
            ToolBackgroundErrorOutcome::Cancelled => Self::Cancelled,
        }
    }
}

/// A blob link displayed in a tool status row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolUseBlob {
    /// Canonical link target, independent of the visible label.
    pub key: crate::BlobKey,
    /// Optional original filename to show in place of the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

impl From<crate::BlobKey> for ToolUseBlob {
    fn from(key: crate::BlobKey) -> Self {
        Self {
            key,
            filename: None,
        }
    }
}

impl From<&crate::BlobDescriptor> for ToolUseBlob {
    fn from(descriptor: &crate::BlobDescriptor) -> Self {
        Self {
            key: descriptor.key.clone(),
            filename: descriptor.identity.filename().map(str::to_owned),
        }
    }
}

/// Output slot for a tool whose row distinguishes inputs from its output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolUseBlobOutput {
    /// The tool is still producing a blob.
    Pending,
    /// The tool produced this blob.
    Ready(ToolUseBlob),
}

/// Generic UI state for one tool use at one point in its lifecycle.
///
/// # Tool status line guidelines
///
/// This type exists to keep tool rendering semantic and uniform. A tool or the
/// harness should describe the current tool use here once, then every UI should
/// render this structure without parsing tool-specific arguments, CBOR result
/// shapes, error details, or ad-hoc strings. That separation is important: the
/// event log is the durable source of truth for replay, terminal rendering,
/// compact summaries, future graphical UIs, and alternate clients. If a
/// renderer has to know that `grep` uses `pattern`, `agent_start` has a role,
/// or `edit` carries a diff, the abstraction has failed and the special case
/// will spread.
///
/// Prefer extending this general-purpose structure when a new tool needs richer
/// presentation. Add optional fields, typed counters, typed chips, or a new
/// [`ToolUsePayload`] variant rather than teaching the CLI about that tool's
/// private input or output format. Free-form text fields are intentionally kept
/// small and display-oriented; model-visible transcript data still belongs in
/// the normal tool result payloads.
///
/// A `ToolUseState` may appear on `tool.progress`, `tool.result`, `tool.error`,
/// background result/error events, and delegated progress events. Each
/// occurrence is a complete replacement for the display
/// state at that lifecycle point, not a patch that renderers need to merge.
///
/// - Build display state with the same producer code for direct and code-mode
///   calls. Publish an explicit [`ToolUseStatus::InProgress`] for a running
///   row; the default status is `Success`.
/// - Use a short, display-safe argument label, not raw arguments. Keep useful
///   identity in each replacement, leave absent metrics unset, and use typed
///   fields for modes, ranges, and counts. Put expanded detail in
///   [`ToolUsePayload`], not in the status line.
/// - Report the actual outcome. Use `ok` for success, and let the renderer add
///   status decoration and fit the row to the available width.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolUseState {
    /// Harness-authored parent correlation for a codemode child tool row.
    /// This is UI metadata and grants no tool or routing authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<ToolCallId>,
    /// Short label rendered alongside the tool name (e.g.
    /// `"src/main.rs"`, `"\"foo\" in src"`, `"git status"`). Empty
    /// when the tool has nothing useful to surface beyond its name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub args: String,
    /// Optional compact execution mode rendered between the tool name
    /// and `args` (e.g. shell `"ro"` / `"rw"`). This is intentionally
    /// separate from `args` so themes can style mode chips distinctly.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mode: String,
    /// Optional display-oriented range rendered separately from `args`, for
    /// tools whose primary object and range should remain distinct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<ToolUseRange>,
    /// Compact `NM, NL, NkB`-style stats. Each field is optional
    /// so the renderer can omit a slot rather than emit `(0M, 1L)`.
    #[serde(default, skip_serializing_if = "ToolUseStats::is_empty")]
    pub stats: ToolUseStats,
    /// Labelled counter chips (current / optional total) rendered
    /// between stats and `info_chips`. Used for tools that surface
    /// progress data: `#12.3k/200k`, `%3`, `bytes: 12/200`,
    /// etc. The unit hint picks the rendering shape.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub progress_counters: Vec<ProgressCounter>,
    /// Free-form info chips beyond the stats slot (e.g. `"(2
    /// suggestions)"`). Rendered between counters and status.
    ///
    /// Keep these display-only and generic. If a chip starts requiring renderer
    /// code that knows which tool produced it, replace it with a typed optional
    /// field or typed counter instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub info_chips: Vec<String>,
    /// Ordered blob links; when `blob_output` is present these are inputs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blobs: Vec<ToolUseBlob>,
    /// Optional directional output slot. Omit for nondirectional blob lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_output: Option<ToolUseBlobOutput>,
    /// Severity of the trailing status chip. Picks its themed color.
    pub status: ToolUseStatus,
    /// Status word/message rendered as the last chip. Successfully completed
    /// tools use the shared short `"ok"` label unless a different label
    /// represents a documented non-success lifecycle state. For
    /// [`ToolUseStatus::Error`], this is the label without the
    /// generic `"err:"` prefix; renderers add that prefix and handle any
    /// width abbreviation needed for the current UI.
    pub status_text: String,
    /// Harness-authored assistant Markdown beside a foreground result.
    /// Render independently of tool verbosity, without ending the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_text: Option<String>,
    /// Optional rich content rendered in a block below the chip row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<ToolUsePayload>,
}

/// Display-oriented range attached to a tool use.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ToolUseRange {
    /// Inclusive or lower range bound, already normalized for display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    /// Exclusive/upper range bound, already normalized for display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
}

impl ToolUseRange {
    /// Return true when both range bounds are absent.
    pub fn is_empty(&self) -> bool {
        self.start.is_none() && self.end.is_none()
    }
}

/// One labelled counter rendered as an info chip. Shape depends on
/// `unit` and which of `complete` / `total` are populated:
/// - `Count`: `N` (complete only) or `N/M` (both).
/// - `Percent`: `N%` (complete only) or `N%/M` (both — `M` is e.g. a context
///   window size, formatted like a token count).
/// - `Tokens`: `N` or `N/M` rendered with token-count suffixes.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ProgressCounter {
    /// Human-readable prefix shown before the value (e.g. `"ctx"`,
    /// `"tools"`). Renders as `"label: value"`. `None` for an
    /// unlabelled chip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// What `complete` and `total` represent. Picks the rendering.
    pub unit: ProgressUnit,
    /// Completed amount. `None` is rendered as `?`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complete: Option<u64>,
    /// Optional denominator. For `Count`, the cumulative total; for
    /// `Percent`, the underlying span (e.g. context window size).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

/// Unit used to interpret numeric progress counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressUnit {
    /// Raw integers. Renders as `N` or `N/M`. Default if the sender
    /// doesn't specify.
    #[default]
    Count,
    /// `complete` is a percent 0..=100. Renders as `N%` or
    /// `N%/format_token_count(total)`.
    Percent,
    /// `complete` and `total` are token counts, each formatted with
    /// token-count suffixes.
    Tokens,
}

/// Volume metrics. Each is optional because a given tool typically
/// reports only some of them — `read` and `ls` have lines/bytes but no
/// matches; `grep` has all three.
///
/// See the [tool status line
/// guidelines](ToolUseState#tool-status-line-guidelines).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ToolUseStats {
    /// Number of matches produced by search-like tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matches: Option<u64>,
    /// Number of text lines read, written, or returned by the tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u64>,
    /// Number of bytes read, written, or returned by the tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

impl ToolUseStats {
    /// Returns true when no statistic counters are present.
    pub fn is_empty(&self) -> bool {
        self.matches.is_none() && self.lines.is_none() && self.bytes.is_none()
    }

    /// Build line and byte statistics for non-empty text.
    #[must_use]
    pub fn for_text(text: &str) -> Self {
        if text.is_empty() {
            return Self::default();
        }
        Self {
            matches: None,
            lines: Some(text.lines().count() as u64),
            bytes: Some(text.len() as u64),
        }
    }
}

/// Status severity for one rendered tool-use or progress item.
///
/// See the [tool status line
/// guidelines](ToolUseState#tool-status-line-guidelines).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolUseStatus {
    /// Tool execution completed successfully or progress is informational.
    #[default]
    Success,
    /// Tool execution completed with a non-fatal warning.
    Warning,
    /// Tool execution failed or progress describes an error state.
    Error,
    /// The tool provider has accepted the call and it is running. Used by
    /// progress events. The renderer trades an empty trailing status chip for
    /// [`crate::PROGRESS_INDICATOR_TEXT`].
    InProgress,
}

/// Rich content rendered below the chip row.
///
/// See the [tool status line
/// guidelines](ToolUseState#tool-status-line-guidelines).
///
/// Extend this enum when a tool needs structured body content that a plain
/// stats/counter/chip row cannot express. That is preferred over adding
/// renderer-side checks for individual tool names.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolUsePayload {
    /// Anonymous structured file diff. Use this only when the generic display
    /// state already identifies the changed file. The renderer derives the
    /// `+N -M` chip from the summary's `added`/`removed` and renders the hunks
    /// below the chip row.
    Diff(DiffSummary),
    /// One or more path-labelled structured file diffs. Each entry carries its
    /// display path so UIs can keep file boundaries while rendering the same
    /// hunk/inline data as an anonymous single-file diff.
    Diffs { files: Vec<crate::FileDiffSummary> },
    /// Plain text rendered below the chip row. Used when the inline
    /// args label would be too noisy (e.g. multi-line shell commands).
    Text { text: String },
}

/// Simple current/total progress counter for tool progress events.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProgressUpdate {
    /// Completed units so far. Omitted when the tool only has a message or
    /// display update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<u64>,
    /// Optional total units for bounded progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

/// Progress payload shared by peer reports and harness-validated canonical
/// facts.
///
/// Tool/Core/Provider peers submit this payload for their own routed calls as
/// [`Event::ToolProgressReported`].
/// Subscribers consume it as the harness-authored [`Event::ToolProgress`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolProgress {
    /// Tool call id this progress update belongs to.
    pub call_id: ToolCallId,
    /// Name of the tool handling the call.
    pub tool_name: ToolName,
    /// Optional human-readable progress message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Optional numeric progress counter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<ProgressUpdate>,
    /// Optional complete replacement for the running tool-use UI state. See
    /// the [tool status line
    /// guidelines](ToolUseState#tool-status-line-guidelines).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<ToolUseState>,
}

/// Informational replacement of a live harness-owned cancellation deadline.
///
/// Extensions must not cancel or start timers on this event. Only
/// [`ToolCancelRequest`] asks them to stop. Schedules are not restored on
/// replay.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolCancellationScheduled {
    /// Exact live tool invocation whose pending deadline was replaced.
    pub target_call_id: ToolCallId,
    /// Increasing replacement generation within this live invocation.
    pub revision: u64,
    /// Delay in whole seconds from harness acceptance, zero for immediate.
    pub timeout: u64,
}

/// Effective immediate request for cooperative cancellation of a running call.
/// The provider retains authority to report the actual terminal outcome.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolCancelRequest {
    /// Tool call id the requester wants canceled.
    pub target_call_id: ToolCallId,
}

/// Tool-provider observation or harness fact that one call was cancelled.
///
/// Tool/Core/Provider peers submit this payload for their own routed calls as
/// [`Event::ToolCancelledReported`].
/// The harness publishes [`Event::ToolCancelled`] only for accepted foreground
/// cancellation; backgrounded cancellation becomes [`ToolBackgroundError`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCancelled {
    /// Producer's available, not-yet-published final text; `None` means
    /// unavailable, while an empty string means an available empty tail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Harness-owned bounded final source. Peer-supplied values are discarded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_output: Option<crate::ToolFinalOutput>,
    /// Stable id of the cancelled tool call.
    pub call_id: ToolCallId,
    /// Tool name associated with the cancelled call.
    pub tool_name: ToolName,
    /// Protocol-level tool kind echoed from the request.
    pub tool_type: ToolType,
    /// Harness-owned provider-presentation authority. Cancellation currently
    /// has no pointer rendering, but retaining the discriminator makes every
    /// durable terminal fact unambiguous on replay.
    #[serde(default)]
    pub presentation: ToolResultPresentation,
    /// Generic UI state for the cancelled tool use. See the
    /// [tool status line guidelines](ToolUseState#tool-status-line-guidelines).
    ///
    /// This is a complete replacement display, matching progress and terminal
    /// result/error display semantics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<ToolUseState>,
}

// ---------------------------------------------------------------------------
// Extension supervision events
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExtensionStarting {
    pub instance_id: crate::ExtensionInstanceId,
    pub extension_name: ExtensionName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExtensionReady {
    pub instance_id: crate::ExtensionInstanceId,
    pub extension_name: ExtensionName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExtensionExited {
    pub instance_id: crate::ExtensionInstanceId,
    pub extension_name: ExtensionName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExtensionRestarting {
    pub instance_id: crate::ExtensionInstanceId,
    pub extension_name: ExtensionName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub attempt: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Declares that this extension provides prompt context after matching
/// `session.agent_loaded` events.
///
/// The transient declaration commits before provider membership changes.
/// Registration controls wait participation but does not gate value or
/// readiness publication.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExtensionContextProviderRegister {}

/// A transient session-provider declaration committed before provider
/// membership changes.
///
/// Effective registered Tool subscribers publish session-wide prompt context
/// after matching `session.started` events and acknowledge with
/// `extension.session_context_ready`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExtensionSessionContextProviderRegister {}

/// Acknowledges that this extension finished publishing context for one agent.
///
/// The transient acknowledgement commits before effects. It releases only the
/// source from the exact session/agent/initialization wait; session discovery
/// readiness is independent. Registration does not gate publication.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExtensionContextReady {
    /// Session containing the loaded agent.
    pub session_id: SessionId,
    /// Agent whose context contributions are complete for now.
    pub agent_id: AgentId,
    /// Exact initialization attempt whose provider wait this settles.
    pub agent_initialization_id: AgentInitializationId,
}

/// A transient session-discovery acknowledgement committed before it may
/// release session initialization.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExtensionSessionContextReady {
    /// Session whose session-wide context is complete for now.
    pub session_id: SessionId,
}

/// Arbitrary JSON value published by an extension for one agent context key.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentContextValue(pub serde_json::Value);

/// Publishes this extension's complete agent-scoped contribution for one key.
///
/// The transient value commits before slot replacement. Registration and
/// current loaded-agent membership do not gate publication.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtAgentContextPublish {
    /// Session containing the target initialization.
    pub session_id: SessionId,
    /// Agent this context belongs to.
    pub agent_id: AgentId,
    /// Exact initialization attempt receiving this contribution.
    pub agent_initialization_id: AgentInitializationId,
    /// Top-level context key exposed to templates under
    /// `agent_context.<key>`.
    pub key: AgentContextKey,
    /// Complete JSON contribution from this extension for the key.
    pub value: AgentContextValue,
}

/// An extension publishes or replaces one extension-level prompt fragment.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExtPromptFragmentPublish {
    /// Fragment template to make available during prompt rendering.
    ///
    /// The harness keys replacement by `(source_connection_id, fragment.name)`;
    /// the same extension publishing the same name again replaces its previous
    /// fragment.
    pub fragment: PromptFragment,
}

/// Configured-extension claim for an internal prompt's activation source.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InternalPromptActivationKind {
    /// Ordinary extension-authored internal prompt.
    InternalPrompt,
    /// Wakeup produced by an elapsed timer.
    Timer,
}

/// Request from an extension to submit an internal model-classified prompt to a
/// loaded agent.
///
/// Requests default to transient delivery and never enter semantic history. The
/// harness commits an admitted request before validating its target or
/// submitting the prompt. It owns transcript publication and stamps the
/// authenticated configured extension name on its canonical prompt fact;
/// extensions must not publish `agent.prompt_submitted` directly.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExtInternalPromptSubmitRequest {
    /// Delivery advice measured from decoded-frame receipt. Omitted advice and
    /// exact `Duration::MAX` are pull-only; other values replace that default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_delay: Option<std::time::Duration>,
    /// Loaded agent that should receive the prompt.
    pub agent_id: AgentId,
    /// Instructions or data, classified independently of activation.
    pub content: crate::InternalPromptContent,
    /// Optional submitter correlation id copied to the created prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx_id: Option<String>,
    /// Typed activation provenance claimed by the configured extension.
    ///
    /// Absence has the same meaning as
    /// [`InternalPromptActivationKind::InternalPrompt`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation_kind: Option<InternalPromptActivationKind>,
}

/// Recipient of a global agent-to-agent message.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentMessageRecipient {
    /// Deliver the message to another durable agent transcript.
    Agent { agent_id: AgentId },
    /// Deliver the message to an agent owned by another active harness session.
    ExternalAgent {
        /// Active session id of the harness that should receive the message.
        session_id: SessionId,
        /// Agent id within the target harness.
        agent_id: AgentId,
    },
}

/// Source semantics for an agent-to-agent delivery.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMessageKind {
    /// An explicit `message` tool invocation.
    #[default]
    Message,
    /// A local route change receipt keyed by notice identity. Grants use the
    /// assignment generation.
    RouteAssignment(crate::ObservationId),
    /// An automatic `agent_watch` response notification.
    WatchResponse,
    /// An automatic `agent_watch` user-prompt notification.
    WatchPrompt,
    /// An automatic structured, sanitized provider-work status notification.
    WatchProviderStatus,
    /// An automatic structured self-reported work-status notification.
    WatchWorkStatus,
    /// An automatic structured notification that a watched agent crossed a
    /// long-wait threshold.
    WatchLongWait,
    /// An automatic structured, content-free watched-agent lifecycle terminal.
    WatchLifecycle,
}

impl AgentMessageKind {
    /// Returns true when this value is the default message kind.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// One accepted review occurrence in the canonical main's retained journal.
///
/// Logical message IDs can be reused by retries; only the owning journal and
/// accepted sequence identify the immutable release authority.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerMessageReviewReference {
    /// Main agent whose journal owns the original peer review.
    pub main_agent_id: AgentId,
    /// Sequence of the original accepted receive, not its provider-context
    /// node.
    pub durable_event_seq: u64,
}

/// Harness-owned disposition of an ordinary authenticated peer input.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum PeerMessageReview {
    /// Accepted by main for review; the intended worker has received nothing.
    Pending {
        /// Exact worker authenticated in the original peer request.
        intended_recipient: AgentId,
    },
    /// A local worker's outbound message retained by its own main before I/O.
    Outbound {
        /// Immutable participant identities for an occurrence held on a
        /// connected lane.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pinned: Option<Box<crate::peer_lane::HeldPeerTarget>>,
        /// Remote session originally addressed by the worker.
        recipient_session_id: SessionId,
        /// Original remote destination, including an unresolved main alias.
        recipient: crate::ExternalAgentMessageRecipient,
    },
    /// A separate local-main message explaining an approval or rejection.
    Notice {
        /// Retained review to which this notice belongs.
        source: PeerMessageReviewReference,
        /// Approved communication scope, or `None` for rejection.
        allow: Option<PeerMessageReviewAllow>,
    },
    /// Main approved the original immutable review occurrence.
    Released {
        /// Retained occurrence whose facts were copied without editing.
        source: PeerMessageReviewReference,
    },
}

/// Permission granted by one local coordinator for one retained review.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerMessageReviewAllow {
    /// Release only the referenced message.
    #[default]
    Message,
    /// Permit subsequent messages in the reviewed direction for this exact
    /// pair.
    Direction,
    /// Permit both directions between this exact local and remote agent.
    Conversation,
}

/// Immutable local decision, separate from the original message and its
/// notices.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum PeerMessageReviewAction {
    /// Authorize delivery and optionally subsequent exact-pair communication.
    Approve {
        /// Extent of the permission, never an execution authorization.
        allow: PeerMessageReviewAllow,
        /// Optional separate guidance for our own worker.
        notice: Option<String>,
    },
    /// Refuse delivery and explain the refusal to our own worker.
    Reject {
        /// Required explanatory local notice.
        notice: String,
    },
    /// Record the peer's acceptance of a released outbound message.
    Sent {
        /// Exact original endpoint, not a remote review coordinator.
        recipient_id: AgentId,
        /// Whether the peer retained the message at its own independent review
        /// gate instead of delivering it to the addressed worker.
        pending_review: bool,
    },
}

/// One committed transition of a retained review in its owning main journal.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerMessageReviewUpdated {
    /// Journal and occurrence identifying the immutable original message.
    pub source: PeerMessageReviewReference,
    /// Decision or outbound completion established by this transition.
    pub action: PeerMessageReviewAction,
}

/// A harness-authored durable sender-side projection of a message sent by one
/// agent to another agent.
///
/// External clients and extensions must not forge this event. The harness-owned
/// `message` tool validates the sender and recipient, then publishes this
/// durable transcript fact into the sender's transcript.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentMessageSent {
    /// Stable id for this logical message, shared by sender/recipient
    /// projections.
    pub message_id: AgentMessageId,
    /// Agent id of the sender.
    pub sender_id: AgentId,
    /// Recipient agent.
    pub recipient: AgentMessageRecipient,
    /// Delivery source semantics.
    #[serde(default, skip_serializing_if = "AgentMessageKind::is_default")]
    pub kind: AgentMessageKind,
    /// Optional advisory text configured by the sending session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_notice: Option<InterSessionNotice>,
    /// Original peer address before selection. Absent for local and legacy
    /// events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_address: Option<crate::ExternalAgentMessageRecipient>,
    /// Original exact worker when the peer accepted this message for main
    /// review instead of delivering it to that worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_recipient: Option<AgentId>,
    /// Message body.
    pub message: crate::ContextMessage,
}

/// A harness-authored durable recipient-side projection of a message received
/// from another agent.
///
/// External clients and extensions must not forge this event. The harness emits
/// it only for agent recipients so the recipient transcript can represent the
/// inbound side distinctly from the sender transcript.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentMessageReceived {
    /// Receiver-relative delivery advice: omitted uses source defaults, MAX is
    /// pull-only, and every other duration replaces the default delay.
    /// This never grants activation authority to passive watch snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_delay: Option<std::time::Duration>,
    /// Stable id for this logical message, shared by sender/recipient
    /// projections.
    pub message_id: AgentMessageId,
    /// Agent id of the sender.
    pub sender_id: AgentId,
    /// Active session id of an external sender. Absent for same-session/local
    /// senders and for legacy records written before cross-harness messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_session_id: Option<SessionId>,
    /// Local CLI origin, rather than an agent sender. Absent on ordinary
    /// messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_origin: Option<CliMessageOrigin>,
    /// Recipient agent id that received the message.
    pub recipient_id: AgentId,
    /// Delivery source semantics.
    #[serde(default, skip_serializing_if = "AgentMessageKind::is_default")]
    pub kind: AgentMessageKind,
    /// Structured status carried by [`AgentMessageKind::WatchProviderStatus`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_provider_status: Option<AgentWatchProviderStatusNotification>,
    /// Structured work status carried by [`AgentMessageKind::WatchWorkStatus`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_work_status: Option<AgentWatchWorkStatusNotification>,
    /// Structured wait threshold carried by
    /// [`AgentMessageKind::WatchLongWait`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_long_wait: Option<AgentWatchLongWaitNotification>,
    /// Structured lifecycle terminal carried by
    /// [`AgentMessageKind::WatchLifecycle`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_lifecycle: Option<AgentWatchLifecycleNotification>,
    /// Optional advisory text configured by the sending session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_notice: Option<InterSessionNotice>,
    /// Optional advisory text configured by the receiving session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_notice: Option<InterSessionNotice>,
    /// Immutable review or approval metadata, separate from original peer
    /// provenance. Absent for local and nonordinary inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_review: Option<PeerMessageReview>,
    /// Original peer address before selection. Absent for local and legacy
    /// events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_address: Option<crate::ExternalAgentMessageRecipient>,
    /// Original addressee when peer routing selected another recipient.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intended_recipient: Option<AgentId>,
    /// Local route decision metadata, never an outbound send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_request: Option<Box<crate::channel_route::RouteRequestReceipt>>,
    /// Message body. Must be empty for [`AgentMessageKind::WatchLifecycle`].
    pub message: crate::ContextMessage,
}

/// Harness-authored reply policy for a local CLI message, persisted for replay.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliMessageOrigin {
    /// The caller requested delivery only and cannot receive replies.
    OneWay,
    /// A connection-owned address accepts exactly one final response.
    FinalResponse {
        /// Opaque address usable only in this recipient harness's message tool.
        recipient: String,
    },
}

/// Provider-owned reason that an unchanged logical request will be retried.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderRetryCategory {
    /// Network or transport failure.
    Transport,
    /// Provider overload.
    Overload,
    /// Provider throttling.
    Throttle,
    /// Provider usage-window exhaustion.
    UsageWindow,
    /// Provider account state.
    Account,
    /// Authentication or authorization state.
    Auth,
    /// Unclassified retryable provider failure.
    Unknown,
}

/// A closed, sanitized provider-work category safe for cross-agent delivery.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentWatchProviderCategory {
    /// Network or transport failure.
    Transport,
    /// Provider overload.
    Overload,
    /// Provider throttling.
    Throttle,
    /// Provider usage-window exhaustion.
    UsageWindow,
    /// Provider account state.
    Account,
    /// Authentication or authorization state.
    Auth,
    /// Unclassified retryable provider failure.
    Unknown,
    /// Context-window exhaustion or recovery.
    ContextWindow,
    /// Standalone or inline compaction work.
    Compaction,
    /// Provider output ended at its configured token limit.
    OutputLength,
}

impl AgentWatchProviderCategory {
    /// Stable wire-compatible label used in safe presentation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Transport => "transport",
            Self::Overload => "overload",
            Self::Throttle => "throttle",
            Self::UsageWindow => "usage_window",
            Self::Account => "account",
            Self::Auth => "auth",
            Self::Unknown => "unknown",
            Self::ContextWindow => "context_window",
            Self::Compaction => "compaction",
            Self::OutputLength => "output_length",
        }
    }
}

/// Provider-owned structured retry facts alongside human UI status.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderRetryStatus {
    /// Sanitized retry category.
    pub category: ProviderRetryCategory,
    /// Saturating logical attempt count.
    pub attempt: u32,
    /// Approximate delay until the next attempt, rounded to whole seconds.
    pub next_retry_delay_secs: u32,
}

/// Invariant-preserving current state of watched provider work.
///
/// The phase is the serde discriminator rather than an independent field, so
/// malformed phase/category/attempt combinations cannot be constructed through
/// this API or accepted from the wire.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentWatchProviderState {
    /// The provider will retry the unchanged logical request.
    Retrying {
        /// Sanitized reason for retrying.
        category: AgentWatchProviderCategory,
        /// Saturating logical attempt count.
        attempt: u32,
        /// Approximate delay until the next attempt, rounded to whole seconds.
        next_retry_delay_secs: u32,
    },
    /// The harness is recovering from a canonical context-window rejection.
    RecoveringContext {
        /// Saturating provider attempt that triggered recovery.
        attempt: u32,
    },
    /// Durable work is blocked pending manual recovery.
    Blocked {
        /// Sanitized reason the work is blocked.
        category: AgentWatchProviderCategory,
    },
    /// Dispatch may have happened and automatic replay is unsafe.
    DispatchUncertain {
        /// Sanitized class of the uncertain work.
        category: AgentWatchProviderCategory,
    },
    /// Provider work ended in a terminal error.
    TerminalError {
        /// Sanitized terminal failure category.
        failure_kind: ProviderFailureKind,
        /// Saturating provider attempt correlated with this prompt.
        attempt: u32,
    },
    /// Provider work ended with an incomplete output-length terminal.
    TerminalIncomplete {
        /// Sanitized terminal category.
        category: AgentWatchProviderCategory,
        /// Saturating provider attempt correlated with this prompt.
        attempt: u32,
    },
}

impl AgentWatchProviderState {
    /// Stable wire-compatible phase label used in safe presentation.
    pub const fn phase_str(&self) -> &'static str {
        match self {
            Self::Retrying { .. } => "retrying",
            Self::RecoveringContext { .. } => "recovering_context",
            Self::Blocked { .. } => "blocked",
            Self::DispatchUncertain { .. } => "dispatch_uncertain",
            Self::TerminalError { .. } => "terminal_error",
            Self::TerminalIncomplete { .. } => "terminal_incomplete",
        }
    }
}

/// Runtime-local generation of a watched agent's outer turn.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentOuterTurnGeneration(u64);

impl AgentOuterTurnGeneration {
    /// Reconstructs a generation in protocol fixtures and decoded boundaries.
    #[must_use]
    pub const fn from_raw(value: u64) -> Self {
        Self(value)
    }

    /// Returns the initial outer-turn generation.
    #[must_use]
    pub const fn initial() -> Self {
        Self(0)
    }

    /// Advances the generation while preserving saturation at the scalar
    /// maximum.
    #[must_use]
    pub const fn saturating_next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    /// Returns the scalar representation for diagnostics and foreign
    /// boundaries.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Harness-authored current provider-work snapshot for one watched agent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentWatchProviderStatusNotification {
    /// Session containing the watch relation.
    pub session_id: SessionId,
    /// Fresh identity for the directed watch relation.
    pub subscription_id: String,
    /// Watched-agent outer-turn generation.
    pub turn_generation: AgentOuterTurnGeneration,
    /// Prompt whose provider work produced this status.
    pub agent_prompt_id: AgentPromptId,
    /// Tagged provider-work state whose variants enforce phase invariants.
    pub state: AgentWatchProviderState,
    /// Whether this snapshot was returned when enabling an existing/new watch.
    pub initial: bool,
}

/// Closed self-reported task phase exposed to agent watchers.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentWorkStatusPhase {
    /// The agent has not reported task status.
    Unreported,
    /// The agent reports active work.
    Working,
    /// The agent reports completed work.
    Done,
    /// The agent reports work blocked pending external intervention.
    Blocked,
    /// The agent reports paused work that should resume without intervention.
    Waiting,
    /// The harness can no longer rely on the previous report.
    Unknown,
}

/// Runtime-local epoch of a watched agent's semantic work report.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentWorkStatusEpoch(u64);

impl AgentWorkStatusEpoch {
    /// Reconstructs an epoch in protocol fixtures and decoded boundaries.
    #[must_use]
    pub const fn from_raw(value: u64) -> Self {
        Self(value)
    }

    /// Returns the initial work-status epoch.
    #[must_use]
    pub const fn initial() -> Self {
        Self(0)
    }

    /// Advances the epoch while preserving saturation at the scalar maximum.
    #[must_use]
    pub const fn saturating_next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    /// Returns the scalar representation for diagnostics and foreign
    /// boundaries.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Harness-authored current self-reported work-status snapshot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentWatchWorkStatusNotification {
    /// Session containing the watch relation.
    pub session_id: SessionId,
    /// Fresh identity for the directed watch relation.
    pub subscription_id: String,
    /// Runtime-local generation of the watched agent's work report.
    pub status_epoch: AgentWorkStatusEpoch,
    /// Validated canonical phase/title pair, shared with agent listings.
    pub work_status: crate::WorkStatusSnapshot,
    /// Whether this is a non-activating snapshot returned at watch enable.
    pub initial: bool,
}

/// Harness-authored notification that an agent crossed a waiting threshold.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentWatchLongWaitNotification {
    /// Session containing the watch relation.
    pub session_id: SessionId,
    /// Fresh identity for the directed watch relation.
    pub subscription_id: String,
    /// Work-status epoch in which waiting accumulated.
    pub status_epoch: AgentWorkStatusEpoch,
    /// Newly crossed threshold in whole minutes.
    pub threshold_minutes: u32,
}

/// Closed watched-agent lifecycle after an unexpected endpoint unload.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentWatchLifecycleState {
    /// The watched endpoint can no longer accept work.
    Stopped,
}

/// Content-free reason why an unexpected watched endpoint stopped.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentWatchLifecycleReason {
    /// Cold recovery found durable delegation ownership without a complete
    /// completion route.
    RestoredDelegationRouteLost,
    /// Any other unexpected unload while a surviving watcher remained.
    UnexpectedUnload,
}

/// Structured terminal lifecycle projection delivered to one watcher.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentWatchLifecycleNotification {
    /// Closed terminal lifecycle.
    pub state: AgentWatchLifecycleState,
    /// Content-free failure category.
    pub reason: AgentWatchLifecycleReason,
}

/// Durable agent branch-state fact: the selected head moved, so the next
/// append should branch from that root-or-node target.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentHeadMoved {
    /// Agent whose selected branch head changed.
    pub agent_id: AgentId,
    /// Root or existing transcript node now selected as the branch head.
    pub head: AgentHead,
}

/// Immutable agent creation fact recorded at the start of an agent log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentStarted {
    /// Agent this log belongs to.
    pub agent_id: AgentId,
    /// Authenticated path that initiated this agent's creation. `None` decodes
    /// only pre-accounting legacy journals; forward harness writes always set
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator: Option<AgentCreator>,
    /// Optional parent agent whose inheritable metadata was copied at creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_agent: Option<AgentId>,
    /// Agent role used to build prompts for this agent.
    pub role: String,
    /// Optional human-friendly name for presenting this agent in UIs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Metadata facts present at creation time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metadata: Vec<AgentInitialMetadata>,
    /// Whether this agent's semantic transcript is memory-only in the current
    /// daemon and should not be expected after restart/resume.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ephemeral: bool,
}

/// Authenticated provenance for an immutable agent creation fact.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentCreator {
    /// A user-facing harness path created the agent.
    #[default]
    User,
    /// Another agent initiated creation, possibly across a session boundary.
    Agent {
        /// Session containing the initiating agent.
        session_id: SessionId,
        /// Initiating agent identity.
        agent_id: AgentId,
    },
    /// An extension initiated creation without an owning user or agent.
    Extension {
        /// Stable configured extension identity.
        name: ExtensionName,
        /// Runtime extension instance that authenticated the request.
        instance_id: ExtensionInstanceId,
    },
}

/// Stable identity of one non-overlapping outer agent turn.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct AgentOuterTurnId(
    /// Exact `ot-` prefix followed by a validated [`AgentPromptId`].
    String,
);

/// Error returned when parsing an outer-turn identifier.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AgentOuterTurnIdParseError {
    /// The identifier did not begin with the required `ot-` prefix.
    InvalidPrefix,
    /// The prompt-identifier suffix was invalid.
    InvalidPromptId(crate::AgentPromptIdParseError),
}

impl std::fmt::Display for AgentOuterTurnIdParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidPrefix => formatter.write_str("outer turn id must start with `ot-`"),
            Self::InvalidPromptId(error) => {
                write!(formatter, "invalid outer turn prompt id: {error}")
            }
        }
    }
}

impl std::error::Error for AgentOuterTurnIdParseError {}

impl AgentOuterTurnId {
    /// Derive the turn identity from its unique durable inference prompt.
    #[must_use]
    pub fn for_prompt(prompt_id: &AgentPromptId) -> Self {
        Self(format!("ot-{prompt_id}"))
    }

    /// Parse an outer-turn identifier in its exact derived representation.
    pub fn parse(value: impl AsRef<str>) -> Result<Self, AgentOuterTurnIdParseError> {
        let value = value.as_ref();
        let prompt_id = value
            .strip_prefix("ot-")
            .ok_or(AgentOuterTurnIdParseError::InvalidPrefix)?
            .parse()
            .map_err(AgentOuterTurnIdParseError::InvalidPromptId)?;
        Ok(Self::for_prompt(&prompt_id))
    }
}

impl std::str::FromStr for AgentOuterTurnId {
    type Err = AgentOuterTurnIdParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl<'de> serde::Deserialize<'de> for AgentOuterTurnId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(value).map_err(path_serde_de::Error::custom)
    }
}

impl std::fmt::Display for AgentOuterTurnId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::ops::Deref for AgentOuterTurnId {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

crate::validated_string_newtype!(
    /// Opaque stable correlation captured when a non-journaled input is
    /// accepted.
    AgentActivationCorrelationId,
    AgentActivationCorrelationIdParseError,
    "agent activation correlation id",
    128
);

crate::validated_string_newtype!(
    /// Unique identity for one harness accounting runtime.
    AccountingRuntimeId,
    AccountingRuntimeIdParseError,
    "accounting runtime id",
    32
);

/// Stable initiating occurrence for an outer turn.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "details", rename_all = "snake_case")]
pub enum AgentOuterTurnActivation {
    /// An exact occurrence in the owning agent journal.
    Journal {
        /// Durable transcript node that initiated the turn.
        occurrence: AgentHead,
    },
    /// A stable correlation copied from accepted non-journaled input.
    External {
        /// Opaque harness-minted accepted-input correlation.
        correlation_id: AgentActivationCorrelationId,
    },
}

/// Harness-authored durable fact that an accepted activation started an outer
/// turn.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentOuterTurnStarted {
    /// Agent executing the turn.
    pub agent_id: AgentId,
    /// Session to which this occurrence is attributed.
    pub session_id: SessionId,
    /// Stable per-agent outer-turn identity.
    pub outer_turn_id: AgentOuterTurnId,
    /// Durable inference checkpoint/prompt that owns this turn.
    pub agent_prompt_id: AgentPromptId,
    /// Harness-runtime identity used to distinguish a valid post-crash start
    /// from overlapping starts in one runtime.
    pub runtime_id: AccountingRuntimeId,
    /// Exact durable transcript occurrence that initiated this activation.
    pub activation: AgentOuterTurnActivation,
}

/// Maximum UTF-8 byte length of a final answer supplied by foreground exec.
pub const EXEC_FINAL_MAX_BYTES: usize = 16 * 1024;

/// Harness acceptance of a foreground exec answer in place of another
/// inference.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentExecFinal {
    /// Agent whose assistant history receives the answer.
    pub agent_id: AgentId,
    /// Inference that issued the exec call.
    pub agent_prompt_id: AgentPromptId,
    /// Open outer turn settled by this answer.
    pub outer_turn_id: AgentOuterTurnId,
    /// Sole call in the completed round.
    pub call_id: ToolCallId,
    /// Selected head through the committed tool result.
    pub through: AgentHead,
    /// Literal final assistant text, without status or attention parsing.
    pub text: String,
}

/// Terminal disposition of a durably bounded outer turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentOuterTurnDisposition {
    /// The harness settled all foreground work and returned the agent to idle.
    Settled,
}

/// Harness-authored durable fact that an outer agent turn returned to idle.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentOuterTurnFinished {
    /// Agent that executed the turn.
    pub agent_id: AgentId,
    /// Session to which this occurrence is attributed.
    pub session_id: SessionId,
    /// Identity copied from the matching start fact.
    pub outer_turn_id: AgentOuterTurnId,
    /// Terminal outcome selected at the actual running-to-idle transition.
    pub disposition: AgentOuterTurnDisposition,
    /// Terminal-owned automatic-compaction decision made runnable by this
    /// finish, when one was selected at the canonical response boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_compaction_decision: Option<CompactionTransactionId>,
}

/// Content-free durable fact recording one accepted visible user interaction.
///
/// The enclosing persisted record supplies the acceptance timestamp. Keeping
/// prompt content out of this fact lets derived summaries recover interaction
/// ordering even when a queued prompt is later recalled.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentUserInteractionRecorded {
    /// Agent that accepted the visible user interaction.
    pub agent_id: AgentId,
}

/// Payload shared by a metadata-set request and its durable canonical fact.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentMetadataSet {
    /// Target agent for the requested or recorded metadata operation.
    pub agent_id: AgentId,
    /// Metadata key requested or recorded as replaced.
    pub key: AgentMetadataKey,
    /// Arbitrary CBOR metadata value requested or recorded.
    pub value: CborValue,
    /// Optional opaque mutation correlation echoed unchanged if a canonical
    /// fact is published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mutation_id: Option<crate::AgentMetadataMutationId>,
    /// Requested or recorded child-agent inheritance behavior for this key.
    #[serde(default, skip_serializing_if = "is_false")]
    pub inheritable: bool,
}

/// Payload shared by a metadata-unset request and its durable canonical fact.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentMetadataUnset {
    /// Target agent for the requested or recorded metadata operation.
    pub agent_id: AgentId,
    /// Metadata key requested or recorded as deleted.
    pub key: AgentMetadataKey,
}

pub const MAX_AGENT_METADATA_VALUE_BYTES: usize = 64 * 1024;
pub const MAX_AGENT_METADATA_KEY_BYTES: usize = 256;
/// Maximum opaque metadata mutation-correlation identifier size.
pub const MAX_AGENT_METADATA_MUTATION_ID_BYTES: usize = crate::AGENT_METADATA_MUTATION_ID_MAX_BYTES;

/// A live, harness-authorized request for the user's attention.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentAttentionRequested {
    /// Immutable session hosting the requesting agent.
    pub session_id: SessionId,
    /// Agent whose accepted response requested attention.
    pub agent_id: AgentId,
    /// Short, single-line description of the decision or action needed.
    pub reason: String,
}

/// Durable fact that updates an agent's human-friendly display name.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentDisplayNameSet {
    /// Agent whose display name changed.
    pub agent_id: AgentId,
    /// New human-friendly display name. Empty names are rejected by the
    /// harness.
    pub display_name: String,
}

/// Session membership fact: an agent is now loaded in a session.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionAgentLoaded {
    /// Bind this agent as the session's immutable optional main identity.
    ///
    /// This is session ownership, not a role restriction. Once retained, a
    /// binding cannot be replaced or unloaded by ordinary membership changes.
    #[serde(default, skip_serializing_if = "is_false")]
    pub main: bool,
    /// Session membership container.
    pub session_id: SessionId,
    /// Agent now available in the session.
    pub agent_id: AgentId,
    /// Fresh correlation minted for this runtime load attempt.
    pub agent_initialization_id: AgentInitializationId,
    /// Whether this membership is live/memory-only because the agent is
    /// ephemeral in the current daemon.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ephemeral: bool,
}

/// Session membership fact: an agent is no longer loaded in a session.
///
/// Durable agents record this in the session store; ephemeral agents only fold
/// it into the live in-memory session view.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionAgentUnloaded {
    /// Session membership container.
    pub session_id: SessionId,
    /// Agent removed from the session.
    pub agent_id: AgentId,
}

/// Transient loss of an agent runtime without changing durable membership.
///
/// This does not unload, delete, or replace the session's main identity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentRuntimeUnavailable {
    /// Session that hosted the runtime, even if its first load failed.
    pub session_id: SessionId,
    /// Agent whose current runtime is no longer usable.
    pub agent_id: AgentId,
}

/// Transient request to start a side-agent conversation.
///
/// The harness commits configured peer requests before processing them, but raw
/// requests never enter semantic history.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StartAgentRequest {
    /// Requester-assigned correlation id, echoed back on accepted/result
    /// events. The harness accepts at most 128 UTF-8 bytes.
    pub query_id: String,
    /// User-style instruction text. Appended to the current
    /// conversation's history as a `User` message before dispatch.
    pub instruction: String,
    /// Byte spans of harness-authenticated bootstrap text in
    /// [`Self::instruction`].
    ///
    /// Configured extensions must leave this empty. The harness accepts
    /// nonempty spans only from its in-process `agent_start` path and
    /// copies them into the durable prompt fact for provider projection.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_internal_spans: Vec<TrustedInternalSpan>,
    /// Requested agent role for this side conversation. Tool-backed
    /// delegate queries default to `engineer`; non-tool queries without
    /// a role keep using the currently selected interactive role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Input stats for the extension-provided instruction, excluding
    /// any private prefix the extension may have added.
    #[serde(default, skip_serializing_if = "ToolUseStats::is_empty")]
    pub input_stats: ToolUseStats,
    /// `ToolCallId` of the tool invocation that triggered this query,
    /// when the extension is implementing a tool-backed side query. The current
    /// first-party `agent_start` path uses this only for side-agent teardown
    /// and background ownership; progress is reported with generic agent
    /// stats.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<ToolCallId>,
    /// Human-readable name for the delegated task. Optional for the same reason
    /// `tool_call_id` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_name: Option<String>,
    /// Optional parent agent whose inheritable metadata should be copied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_agent: Option<AgentId>,
}

/// A [`StartAgentRequest`] was accepted for side-agent startup.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StartAgentAccepted {
    /// Harness-run-unique operation correlation for the startup obligation.
    pub start_id: StartOperationId,
    /// Request correlation id copied from [`StartAgentRequest::query_id`].
    pub query_id: String,
    /// Harness-minted side-agent id for the accepted request.
    pub agent_id: AgentId,
}

/// Fixed-size harness-run-unique identity for one side-agent startup.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StartOperationId(pub u64);

/// Startup phase that failed after [`StartAgentAccepted`] committed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStartPhase {
    /// The immutable agent-creation fact was awaiting commit.
    AgentStarted,
    /// Session membership was awaiting commit.
    SessionAgentLoaded,
    /// The initial transcript prompt was awaiting commit.
    AgentPromptSubmitted,
    /// The inference-dispatch checkpoint was awaiting commit.
    AgentInferenceDispatchStarted,
}

/// Compact reason a committed side-agent startup obligation failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStartFailure {
    /// Semantic storage rejected one required phase.
    StorageAdmission,
    /// Agent installation or its persistence worker failed.
    CreationWorker,
    /// An interceptor dropped a required post-accept phase.
    InterceptionDropped,
    /// An interceptor disconnect rejected the publication.
    InterceptorDisconnected,
    /// Runtime cancellation won before dispatch committed.
    Canceled,
    /// Model selection or dispatch-checkpoint admission failed.
    DispatchRejected,
    /// The owning session stopped.
    SessionStopped,
    /// An invariant-preserving bounded internal failure occurred.
    Internal,
}

/// Transient canonical terminal for a committed startup obligation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentStartFailed {
    /// Correlated startup operation.
    pub start_id: StartOperationId,
    /// Reserved child identity.
    pub agent_id: AgentId,
    /// Required transition that did not commit.
    pub phase: AgentStartPhase,
    /// Compact stable failure classification.
    pub reason: AgentStartFailure,
}

/// Final reply to a [`StartAgentRequest`]. `text` is the agent's final answer
/// (empty when `error` is set).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StartAgentResult {
    /// Request correlation id copied from [`StartAgentRequest::query_id`].
    pub query_id: String,
    /// Final agent answer. Empty when [`Self::error`] is set.
    pub text: String,
    /// Failure message when the request could not be started or completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Transient runtime state of an agent as observed by the harness.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRuntimeState {
    /// The agent has no prompt currently running.
    #[default]
    Idle,
    /// The agent owns live work such as an in-flight provider prompt or tool
    /// execution.
    Running,
}

/// Retained runtime condition reported as a transient extension observation.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRuntimeIndicator {
    /// At least one session-scoped timer remains scheduled for the agent.
    TimerScheduled,
}

/// Complete transient ambient-indicator declaration for one agent and source.
///
/// Configured Tool/Core extensions replace their previous contribution with
/// this bounded set. The harness aggregates current source contributions by
/// union and clears them at connection, agent, and session lifecycle
/// boundaries.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentRuntimeIndicatorsDeclared {
    /// Live agent whose ambient runtime conditions are being declared.
    pub agent_id: AgentId,
    /// Complete replacement set contributed by this configured extension
    /// source.
    pub indicators: Vec<AgentRuntimeIndicator>,
}

/// Detailed, transient presentation of one agent's current turn activity.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTurnActivity {
    /// A provider is generating the agent response.
    Responding,
    /// At least one active tool is mutating state or is conservatively
    /// uncategorized.
    Manipulating,
    /// At least one active tool is fetching data.
    Fetching,
    /// At least one active tool is waiting.
    Waiting,
    /// No higher-precedence work is active and at least one timer is scheduled.
    TimerScheduled,
    /// No response, tool call, or ambient indicator is active.
    #[default]
    Idle,
}

/// Current runtime state for an agent.
///
/// This is a transient agent-state snapshot: it describes live work owned by
/// the harness and is not part of the durable agent transcript.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentStateChanged {
    /// Agent whose live runtime state changed.
    pub agent_id: AgentId,
    /// New transient runtime state for the agent.
    pub state: AgentRuntimeState,
}

/// Cause associated with an [`AgentWatchesUpdated`] snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentWatchUpdateCause {
    /// A successful `agent_start` tool call enabled the watch automatically.
    AgentStart,
    /// A successful `agent_watch` tool call enabled the watch.
    AgentWatchEnable,
    /// A successful `agent_watch` tool call disabled the watch.
    AgentWatchDisable,
    /// The harness pruned a stale watcher after delivery failed.
    WatcherPruned,
    /// Current in-memory state replayed to a late subscriber.
    SessionSnapshot,
}

/// Complete session-local watch set for one watcher agent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentWatchesUpdated {
    /// Session that owns these transient watch relationships.
    pub session_id: SessionId,
    /// Agent receiving watch notifications.
    pub watcher_id: AgentId,
    /// Complete replacement set of agents currently watched by `watcher_id`.
    pub watched_agent_ids: Vec<AgentId>,
    /// Agent whose relationship changed, when the snapshot follows one
    /// mutation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_agent_id: Option<AgentId>,
    /// Reason this snapshot was emitted.
    pub cause: AgentWatchUpdateCause,
}

/// Current tool counters for an agent.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentToolStats {
    /// Tool calls currently in flight for this agent.
    pub in_flight: u32,
    /// Cumulative tool calls started while the agent is loaded in this harness.
    pub started_total: u32,
}

/// Most recently known context usage for an agent.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentContextStats {
    /// Latest provider-reported input token count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// Latest provider-reported cached input token count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    /// Effective legal model input limit in tokens, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Percent of the effective legal input limit used, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent_used: Option<u8>,
}

/// Harness-owned classification controlling whether a loaded agent appears in
/// UI navigation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentNavigationMode {
    /// Always include the loaded agent in navigation targets.
    #[default]
    Active,
    /// Include the loaded agent only while its outer turn is running.
    ActiveAuto,
    /// Exclude the loaded agent from navigation targets.
    Suspended,
}

/// Complete operational snapshot for one loaded agent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentStatsUpdated {
    /// Incoming messages still owned by the scheduler, including deferred,
    /// pull-only, and dormant-branch inputs. Absence means unavailable
    /// evidence. Selection or explicit retirement removes an item, not
    /// provider success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_context_items: Option<Vec<crate::QueuedContextItem>>,
    /// Session that owns this transient agent runtime state.
    pub session_id: SessionId,
    /// Agent described by this snapshot.
    pub agent_id: AgentId,
    /// Current harness-owned semantic work status.
    pub work_status: crate::WorkStatusSnapshot,
    /// Current harness-owned navigation classification.
    pub navigation_mode: AgentNavigationMode,
    /// Current harness runtime state for the agent.
    pub runtime_state: AgentRuntimeState,
    /// Detailed transient activity reduced independently from binary runtime
    /// state.
    pub turn_activity: AgentTurnActivity,
    /// Current and cumulative tool counters.
    pub tools: AgentToolStats,
    /// Latest context usage known to the harness.
    pub context: AgentContextStats,
    /// Total ordinary model turns durably materialized for this agent, when
    /// the snapshot producer can provide that evidence.
    ///
    /// This counts committed inference prompt starts only. Standalone
    /// compaction operations and transport retries do not advance it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inner_turns_total: Option<u64>,
    /// Estimated equivalent API cost for this agent, including restored
    /// standalone costs.
    #[serde(default)]
    pub estimated_api_cost: crate::EstimatedApiCost,
    /// Inclusive estimate for this agent and its authenticated same-session
    /// creator descendants, including restored standalone costs.
    #[serde(default)]
    pub creator_subtree_estimated_api_cost: crate::EstimatedApiCost,
}
/// A modality that a provider route can accept as prompt input.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputModality {
    /// UTF-8 text input.
    Text,
    /// Validated raster image input.
    Image,
}

/// A provider-hosted tool capability available on one exact model route.
///
/// Hosted tools execute inside provider inference. They are not registered Tau
/// tools, never produce `tool.request`, and never accept Tau tool results.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderHostedToolCapability {
    /// Provider-hosted web search.
    WebSearch {
        /// Hosted access modes accepted by the exact route.
        access_modes: Vec<ProviderWebSearchAccess>,
        /// Whether the route accepts provider-side allowed-domain filters.
        supports_allowed_domains: bool,
        /// Whether the route accepts qualitative search-context sizing.
        supports_context_size: bool,
    },
}

/// Provider-hosted web-search source access supported by one exact route.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderWebSearchAccess {
    /// Cached/indexed web material.
    Cached,
    /// Current external web access.
    Live,
}

/// One provider-hosted tool selected for a materialized prompt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostedToolDefinition {
    /// Provider-hosted web search selected for this prompt.
    WebSearch {
        /// Hosted source access selected for this prompt.
        access: ProviderWebSearchAccess,
        /// Optional qualitative amount of search context.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_size: Option<WebSearchContextSize>,
        /// Optional provider-side allowed-domain restriction.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        allowed_domains: Vec<String>,
    },
}

/// Qualitative provider-hosted web-search context size.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSearchContextSize {
    /// Favor lower latency and cost.
    Low,
    /// Use a balanced context amount.
    Medium,
    /// Favor more retrieved context.
    High,
}

/// Metadata for one model currently served by a provider extension.
///
/// Raw [`ProviderModelsDeclared`] entries preserve numeric values that the
/// harness may reject as malformed. Harness-authored [`ProviderModelsUpdated`]
/// snapshots contain only entries that passed the canonical boundary checks.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelInfo {
    /// Fully-qualified model id. The provider segment is part of user-visible
    /// selection and harness routing.
    pub id: ModelId,
    /// Optional human-friendly label. UIs may fall back to [`Self::id`] when it
    /// is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Provider-published model capability tags used by harness-owned policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<ModelTag>,
    /// Tool definition kinds this model's provider can deliver upstream.
    ///
    /// An empty list means this route supports no native tools.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_tool_types: Vec<ToolType>,
    /// Provider-hosted tools supported by this exact route.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosted_tool_capabilities: Vec<ProviderHostedToolCapability>,
    /// Input modalities accepted by the exact provider/model route.
    ///
    /// Omitted legacy metadata means text-only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_modalities: Vec<InputModality>,
    /// Modalities accepted specifically inside native tool-result output.
    ///
    /// Image-reading tools require image support in both this field and
    /// [`Self::input_modalities`]. Omitted legacy metadata means text-only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_result_modalities: Vec<InputModality>,
    /// Whether the exact published route supports multiple tool calls in one
    /// model response. This is an effective route capability, not merely an
    /// abstract model capability.
    #[serde(default)]
    pub supports_parallel_tool_calls: bool,
    /// Provider-published preference for becoming the implicit default model
    /// when the selected role does not name one. Higher values win; ties are
    /// broken by model id for deterministic behavior. Zero means neutral.
    #[serde(default, skip_serializing_if = "is_default_affinity_neutral")]
    pub default_affinity: i32,
    /// Total model context window in tokens. Required so harness/UI state does
    /// not have to fall back to provider-specific config.
    pub context_window: crate::TokenCount,
    /// Maximum legal input tokens for this exact route.
    ///
    /// Omission preserves legacy declarations by using [`Self::context_window`]
    /// as the effective input boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<crate::TokenCount>,
    /// Maximum model output tokens for this exact route.
    ///
    /// Omission means the provider has not published a separate model
    /// capability; Tau must not invent one from the context window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<crate::TokenCount>,
    /// Portable-to-native reasoning-effort mapping for this exact route.
    #[serde(default)]
    pub efforts: crate::ReasoningEffortCapability,
    /// Output-verbosity levels accepted by this model, in UI cycling order.
    /// Providers that do not expose verbosity selection should publish
    /// [`Verbosity::Medium`] rather than an empty list.
    pub verbosities: Vec<Verbosity>,
    /// Thinking-summary modes accepted by this model, in UI cycling order.
    /// Providers that do not support summaries should publish
    /// [`ThinkingSummary::Off`] rather than an empty list.
    pub thinking_summaries: Vec<ThinkingSummary>,
    /// Whether this model can use provider/server-side context compaction.
    #[serde(default)]
    pub supports_compaction: bool,
    /// Whether this model supports a standalone replacement-window compaction
    /// operation, independently of inline context management.
    #[serde(default)]
    pub supports_standalone_compaction: bool,
    /// Whether this route normally supports standalone compaction but has
    /// generation-scoped negative capability evidence. Explicit compaction may
    /// ask the provider to refresh its credential/account identity; automatic
    /// compaction must treat the route as unavailable.
    #[serde(default, skip_serializing_if = "is_false")]
    pub standalone_compaction_generation_negative: bool,
    /// Provider-recommended token threshold for harness-scheduled standalone
    /// compaction. `None` means no provider default is published.
    ///
    /// Raw declarations may carry zero or internally inconsistent values so the
    /// harness can reject only that entry; accepted canonical snapshots do not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standalone_compaction_threshold: Option<crate::TokenCount>,
    /// Optional documented runtime cache contract for this exact route.
    ///
    /// Absence means that no operational cache contract is declared; it does
    /// not assert that the provider performs no caching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_policy: Option<crate::ProviderCachePolicy>,
    /// Estimated USD price per million uncached input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_uncached_input_cost_1m_usd: Option<crate::EstimatedUsdPerMillion>,
    /// Estimated USD price per million provider-reported cached input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_cached_input_cost_1m_usd: Option<crate::EstimatedUsdPerMillion>,
    /// Estimated USD price per million cache-write input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_cache_write_input_cost_1m_usd: Option<crate::EstimatedUsdPerMillion>,
    /// Estimated USD price per million output tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_output_cost_1m_usd: Option<crate::EstimatedUsdPerMillion>,
    /// Estimated USD storage price per million token-hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_cache_storage_cost_1m_token_hour_usd: Option<crate::EstimatedUsdPerMillionTokenHours>,
}

impl ProviderModelInfo {
    /// Return the legal input boundary used for admission and scheduling.
    ///
    /// The total context window remains an independent upper bound even when a
    /// malformed or optimistic declaration publishes a larger input maximum.
    #[must_use]
    pub fn input_token_limit(&self) -> crate::TokenCount {
        self.max_input_tokens
            .unwrap_or(self.context_window)
            .min(self.context_window)
    }

    /// Apply the published model output capability to a nonzero policy cap.
    ///
    /// A zero policy continues to mean “omit the request cap”, and an omitted
    /// model capability preserves the configured policy unchanged.
    #[must_use]
    pub fn apply_output_token_cap(&self, policy_cap: u32) -> u32 {
        if policy_cap == 0 {
            return 0;
        }
        self.max_output_tokens.map_or(policy_cap, |capability| {
            policy_cap.min(u32::try_from(capability.get()).unwrap_or(u32::MAX))
        })
    }

    /// Returns whether an explicit compaction request may either dispatch now
    /// or ask the provider to refresh generation-scoped negative evidence.
    #[must_use]
    pub fn supports_explicit_standalone_compaction(&self) -> bool {
        self.supports_standalone_compaction || self.standalone_compaction_generation_negative
    }

    /// Resolve explicit basic pricing, using the central GPT-5.6 equivalent for
    /// each omitted price.
    #[must_use]
    pub fn estimated_api_cost_rates(&self) -> crate::EstimatedApiCostRates {
        crate::EstimatedApiCostRates {
            uncached_input: self
                .est_uncached_input_cost_1m_usd
                .unwrap_or(crate::ESTIMATED_API_COST_FALLBACK.uncached_input),
            cached_input: self
                .est_cached_input_cost_1m_usd
                .unwrap_or(crate::ESTIMATED_API_COST_FALLBACK.cached_input),
            cache_write_input: self.est_cache_write_input_cost_1m_usd,
            output: self
                .est_output_cost_1m_usd
                .unwrap_or(crate::ESTIMATED_API_COST_FALLBACK.output),
            storage_per_million_token_hour: self.est_cache_storage_cost_1m_token_hour_usd,
        }
    }
}

/// Provider extension declaration of its currently available models.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelsDeclared {
    /// Complete replacement declaration of locally configured,
    /// credential-usable routes. An empty list means the provider declares
    /// no locally usable models; remote authentication success is not
    /// guaranteed.
    pub models: Vec<ProviderModelInfo>,
}

/// Harness-authored canonical current state for one stable provider publisher.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelsUpdated {
    /// Stable configured provider extension that owns this replacement
    /// snapshot.
    pub publisher_extension_id: ExtensionName,
    /// Complete validated replacement snapshot. An empty list means the
    /// provider currently serves no models. Every entry has a nonzero
    /// context window and satisfies the standalone metadata invariants
    /// documented on [`ProviderModelInfo`].
    pub models: Vec<ProviderModelInfo>,
}

/// Harness-authored diagnostic for one rejected provider model declaration.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelDeclarationDiagnostic {
    /// Stable configured provider extension that published the malformed entry.
    pub publisher_extension_id: ExtensionName,
    /// Provider-qualified model id of the rejected declaration entry.
    pub model: ModelId,
    /// Every validation issue found in the rejected entry, in canonical order.
    pub issues: Vec<ProviderModelDeclarationIssue>,
}

/// Closed reason why a provider model declaration entry was rejected.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderModelDeclarationIssue {
    /// The required total model context window is zero.
    ContextWindowZero,
    /// The optional maximum model output capability is zero.
    MaxOutputTokensZero,
    /// Standalone-only numeric metadata was supplied for a route that does not
    /// support explicit standalone compaction.
    StandaloneMetadataUnsupported,
    /// The optional standalone automatic-compaction threshold is zero.
    StandaloneCompactionThresholdZero,
    /// The standalone threshold exceeds the route's total context window.
    StandaloneCompactionThresholdExceedsContextWindow,
    /// The standalone threshold exceeds a separately published legal input
    /// maximum without exceeding the total context window.
    StandaloneCompactionThresholdExceedsInputLimit,
    /// Legacy diagnostic for a zero standalone historical-prefix byte budget.
    StandaloneCompactionPrefixBudgetZero,
    /// The reasoning capability has inconsistent provider-default metadata, or
    /// its mapping is empty, does not start at zero, uses an out-of-range or
    /// non-increasing threshold, or repeats/reorders native levels.
    InvalidReasoningEffortCapability,
}

/// Extension-defined event payload.
///
/// `name` is the dotted event name used for routing and subscription
/// matching. `payload` carries extension-owned CBOR data. `session_id`, when
/// set, is runtime routing/context metadata; custom events are not folded into
/// durable semantic logs unless a typed durable event is added for that use
/// case. The name must use an extension-owned category, not one of Tau's
/// reserved first-party categories such as `tool`, `harness`, `agent`, or
/// `extension`; this prevents custom payloads from spoofing typed protocol
/// events in routing code keyed by [`Event::name`].
#[derive(Clone, Debug, PartialEq)]
pub struct CustomEvent {
    /// Optional generic privacy scope; never interpreted as payload semantics.
    agent_id: Option<AgentId>,
    name: EventName,
    session_id: Option<SessionId>,
    payload: CborValue,
}

/// Error returned when a custom event uses a reserved first-party event
/// category.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvalidCustomEventName {
    name: EventName,
}
impl InvalidCustomEventName {
    /// Rejected event name.
    #[must_use]
    pub fn name(&self) -> &EventName {
        &self.name
    }

    /// Consume the error and return the rejected event name.
    #[must_use]
    pub fn into_name(self) -> EventName {
        self.name
    }
}

impl fmt::Display for InvalidCustomEventName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "custom event name must use an extension-owned category, got {}",
            self.name
        )
    }
}

impl std::error::Error for InvalidCustomEventName {}

impl CustomEvent {
    /// Create a custom event with a validated extension-owned event name.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidCustomEventName`] when `name` uses a reserved
    /// first-party event category.
    pub fn try_new(
        name: EventName,
        session_id: Option<SessionId>,
        payload: CborValue,
    ) -> Result<Self, InvalidCustomEventName> {
        if !Self::name_is_allowed(&name) {
            return Err(InvalidCustomEventName { name });
        }
        Ok(Self {
            agent_id: None,
            name,
            session_id,
            payload,
        })
    }

    /// Event name used for routing and subscription matching.
    #[must_use]
    pub fn name(&self) -> &EventName {
        &self.name
    }

    /// Optional session metadata associated with this custom event.
    #[must_use]
    pub fn session_id(&self) -> Option<&SessionId> {
        self.session_id.as_ref()
    }

    /// Associates opaque data with an agent's diagnostic privacy policy.
    ///
    /// This does not grant transcript, routing, or inference authority.
    #[must_use]
    pub fn with_agent_id(mut self, agent_id: AgentId) -> Self {
        self.agent_id = Some(agent_id);
        self
    }

    /// Returns the generic agent privacy scope, if the publisher supplied one.
    #[must_use]
    pub fn agent_id(&self) -> Option<&AgentId> {
        self.agent_id.as_ref()
    }

    /// Extension-owned CBOR payload.
    #[must_use]
    pub fn payload(&self) -> &CborValue {
        &self.payload
    }

    /// Returns `true` when `name` has valid segments and uses an
    /// extension-owned event category.
    #[must_use]
    pub fn name_is_allowed(name: &EventName) -> bool {
        matches!(
            EventCategory::from_wire(name.category().as_str()),
            EventCategory::Other(_)
        )
    }
}

impl Serialize for CustomEvent {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if !Self::name_is_allowed(&self.name) {
            return Err(path_serde_ser::Error::custom(InvalidCustomEventName {
                name: self.name.clone(),
            }));
        }

        #[derive(Serialize)]
        struct WireCustomEvent<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            agent_id: Option<&'a AgentId>,
            name: &'a EventName,
            #[serde(skip_serializing_if = "Option::is_none")]
            session_id: Option<&'a SessionId>,
            payload: &'a CborValue,
        }

        WireCustomEvent {
            agent_id: self.agent_id.as_ref(),
            name: &self.name,
            session_id: self.session_id.as_ref(),
            payload: &self.payload,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CustomEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct WireCustomEvent {
            #[serde(default)]
            agent_id: Option<AgentId>,
            name: EventName,
            #[serde(default)]
            session_id: Option<SessionId>,
            payload: CborValue,
        }

        let wire = WireCustomEvent::deserialize(deserializer)?;
        let mut event = Self::try_new(wire.name, wire.session_id, wire.payload)
            .map_err(path_serde_de::Error::custom)?;
        event.agent_id = wire.agent_id;
        Ok(event)
    }
}

// ---------------------------------------------------------------------------
// UI events — facts from the user interface
// ---------------------------------------------------------------------------

/// Classifies whether a prompt-like message came from the human user or from
/// harness internals.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptMessageClass {
    /// Default — visible user-authored prompt text.
    #[default]
    User,
    /// Internal control text that still belongs in model context.
    ///
    /// UIs hide this by default; a durable event may carry a typed presentation
    /// exception such as [`InternalPromptKind::ContextSizeAlert`].
    Internal,
}

impl PromptMessageClass {
    /// Returns true for internal prompt text excluded from user-prompt
    /// metadata.
    ///
    /// UIs may still render a separately typed internal presentation.
    #[must_use]
    pub fn is_internal(self) -> bool {
        matches!(self, Self::Internal)
    }
}

/// The user submitted a prompt in the UI.
///
/// `originator` is normally [`PromptOriginator::User`] — the field
/// exists so the harness can re-use this event type when dispatching
/// side queries spawned by extensions. The harness routes this UI request to a
/// concrete agent and publishes an `AgentPromptSubmitted` transcript fact when
/// the prompt is accepted. For an authenticated visible-user request to an
/// existing target, acceptance also makes that target's harness-owned
/// navigation mode `Active` before queue or dispatch and publishes a fresh
/// complete stats snapshot. The required `agent_id` is the routing target;
/// agent-like text mentions do not retarget the request. UIs and other
/// extensions filter on `originator.is_user()` to avoid rendering side
/// conversations as real user turns.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiPromptSubmitted {
    /// Optional JSON Schema hint for one tool-free inference. This is
    /// transient guidance only; the requester must still validate the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_schema: Option<Box<serde_json::Value>>,
    /// Delivery advice measured from frame receipt: omitted uses source
    /// defaults, exact `Duration::MAX` is pull-only, and other values
    /// replace the default. The `when_quiescent` policy queues input without
    /// independently interrupting owned work.
    /// Visible authenticated UI input defaults to user-prompt policy; internal
    /// input defaults to pull-only. Advice does not grant user authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_delay: Option<UiPromptDelivery>,
    pub session_id: SessionId,
    pub text: String,
    /// Whether the canonical text came from a doubled-colon literal escape and
    /// must bypass harness-owned prompt command processing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub literal: bool,
    /// Agent that should receive this prompt. Agent creation is explicit via
    /// [`UiCreateAgent`]; prompt submissions only target existing agents.
    pub agent_id: AgentId,
    /// Whether this prompt text is user-authored or internal control text.
    #[serde(default)]
    pub message_class: PromptMessageClass,
    #[serde(default)]
    pub originator: PromptOriginator,
    /// Free-form correlation tag chosen by the submitter and copied
    /// forward onto the first [`AgentPromptCreated`] the harness
    /// emits for this prompt. Lets a client (notably the test helper
    /// in `tau-harness::daemon`) match the response chain to the
    /// submission it made, without relying on event ordering or
    /// re-using a long-lived connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx_id: Option<String>,
}

/// UI-specific advice: preserve the existing duration wire shape while allowing
/// queued input to express an ownership condition rather than a deadline.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UiPromptDelivery {
    /// Existing delay advice, including zero and the pull-only MAX sentinel.
    Delay(std::time::Duration),
    /// A typed activation condition rather than elapsed time.
    Policy(UiPromptActivationPolicy),
}

/// Conditions under which a UI prompt may independently activate its recipient.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiPromptActivationPolicy {
    /// Activate only when idle or solely waiting for input, with no other work.
    WhenQuiescent,
}

/// A prompt-draft liveness snapshot emitted immediately on the first edit and
/// then at most once per second while the user is typing.
///
/// Defaults to transient, but caller-selected Emit metadata remains
/// independent: the interactive CLI currently sends `persist=true`. The
/// harness preserves either bit while excluding drafts from semantic stores and
/// replay. Subscribers use it to detect "user is alive" without polling: e.g.
/// std-notifications resets its idle deadline on every draft event so the
/// desktop notification doesn't fire while the user is mid-sentence.
///
/// Content is opt-in for the interactive CLI. Its default events leave
/// [`UiPromptDraft::text`] absent, so subscribers receive only the typing
/// observation; enabling `send_prompt_draft_content` in `cli.yaml` includes
/// the current buffer subject to the CLI's sensitive-command policy.
///
/// The target agent scopes the currently viewed transcript at the moment the
/// snapshot was captured. This keeps future draft restore, autocomplete, or
/// cross-UI synchronization consumers from guessing which visible agent a draft
/// belonged to. Modern producers must set it to `Some(agent_id)` when the draft
/// belongs to an existing loaded agent transcript. `None` means the draft is
/// session-level/unscoped, normally because the UI is composing the
/// start-new-agent prompt; legacy peers whose payloads predate this field also
/// decode as `None`, so stateful consumers must not reinterpret absence as the
/// current agent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiPromptDraft {
    /// Session whose attached UI owns the prompt buffer.
    pub session_id: SessionId,
    /// Existing agent transcript viewed by the user while editing this draft.
    ///
    /// `None` means the draft is session-level/unscoped, normally the
    /// start-new-agent prompt. It is also the compatibility value for legacy
    /// payloads that did not carry target scoping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_agent_id: Option<AgentId>,
    /// Current prompt-buffer contents, possibly redacted, when the producer
    /// opted into transmitting them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Synthetic boundary emitted after one loaded agent's historical replay.
///
/// The harness creates this transient event as a non-replay delivery. It is not
/// accepted from peers and is not persisted; ordered delivery lets restore
/// handlers treat it as "all earlier replay frames for this agent have run".
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentReplayComplete {
    /// Replay reached its boundary while an operator timer installation for
    /// this main agent was still pending. Hold timer firing, not other replay.
    #[serde(default, skip_serializing_if = "is_false")]
    pub timer_presets_pending: bool,
    /// Agent whose replay batch has reached its boundary.
    pub agent_id: AgentId,
    /// Session for which the agent was replayed, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    /// Replay error for this agent, if catch-up could not complete normally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Synthetic boundary emitted after session-scoped historical replay.
///
/// The harness creates this transient event as a non-replay delivery. It is not
/// accepted from peers and is not persisted; live deliveries for the connection
/// are released only after this boundary is sent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionReplayComplete {
    /// Canonical optional session main, even when its runtime is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_agent_id: Option<AgentId>,
    /// Session whose catch-up phase has reached its boundary.
    pub session_id: SessionId,
    /// Replay error for this session, if catch-up could not complete normally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The UI terminal focus state changed. Emitted when the terminal supports
/// focus-in/focus-out reporting and the user moves focus into or away from the
/// Tau terminal window.
///
/// Like [`UiPromptDraft`], this event defaults to transient while the
/// interactive CLI currently sends `persist=true`; the harness preserves
/// either bit and excludes the observation from semantic stores and replay.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiFocusChanged {
    /// Session whose attached UI observed the focus change.
    pub session_id: SessionId,
    /// Whether the terminal reported focus gained (`true`) or lost (`false`).
    pub focused: bool,
}

/// The user requests switching to an agent role.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiRoleSelect {
    /// Role name to make the runtime source of truth for model resolution.
    pub role: String,
}

/// The user requests switching the model used by one loaded agent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiAgentModelSelect {
    /// Session whose agent should be updated.
    pub session_id: SessionId,
    /// Agent to update. `None` asks the harness to use the session's only
    /// unambiguous loaded user agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_agent_id: Option<AgentId>,
    /// Model to use for future prompts sent to the target agent.
    pub model: ModelId,
}

/// The user sets or clears the reasoning effort used by one loaded agent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiAgentEffortSelect {
    /// Session whose agent should be updated.
    pub session_id: SessionId,
    /// Agent to update. `None` asks the harness to use the session's only
    /// unambiguous loaded user agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_agent_id: Option<AgentId>,
    /// Runtime effort override for future prompts, or `None` to return to the
    /// current role's resolved effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<crate::ReasoningIntent>,
}

/// The user changes or deletes an agent role.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiRoleUpdate {
    /// Role name whose runtime override should change.
    pub role: String,
    /// Typed mutation to apply to the role override.
    pub action: UiRoleUpdateAction,
}

/// A positive, saturating relative adjustment for one ordered role setting.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum UiRoleSettingAdjustment {
    /// Raise the setting by this many ordered levels.
    Increase(NonZeroU8),
    /// Lower the setting by this many ordered levels.
    Decrease(NonZeroU8),
}

impl UiRoleSettingAdjustment {
    /// Returns the validated positive number of ordered levels to move.
    #[must_use]
    pub const fn amount(self) -> NonZeroU8 {
        match self {
            Self::Increase(amount) | Self::Decrease(amount) => amount,
        }
    }
}

/// Typed role mutation requested by a UI. `None` fields clear the explicit
/// role value so normal model-specific fallback resolution applies.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum UiRoleUpdateAction {
    /// Remove this role's runtime override, or delete the runtime-only role.
    Delete,
    /// Set or clear the role's preferred model.
    SetModel {
        /// Model to pin this role to, or `None` to use the first available
        /// model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<ModelId>,
    },
    /// Set or clear the role's reasoning effort.
    SetEffort {
        /// Portable reasoning intent to store, or `None` to reveal
        /// configuration. Numeric absolute values must be in `0.0..=1.0`;
        /// only [`Self::AdjustEffort`] may create retained out-of-range intent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<crate::ReasoningIntent>,
    },
    /// Adjust the role's current portable requested reasoning intensity.
    AdjustEffort {
        /// Exact signed-millionth portable intensity change.
        adjustment: crate::ReasoningIntensityDelta,
    },
    /// Set or clear the role's output verbosity.
    SetVerbosity {
        /// Output verbosity to store, or `None` to use the model fallback.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verbosity: Option<Verbosity>,
    },
    /// Adjust the role's current effective output verbosity.
    AdjustVerbosity {
        /// Saturating direction and number of verbosity levels to move.
        adjustment: UiRoleSettingAdjustment,
    },
    /// Set or clear the role's thinking-summary mode.
    SetThinkingSummary {
        /// Thinking-summary mode to store, or `None` to use the model fallback.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking_summary: Option<ThinkingSummary>,
    },
    /// Adjust the role's current effective thinking-summary mode.
    AdjustThinkingSummary {
        /// Saturating direction and number of thinking-summary levels to move.
        adjustment: UiRoleSettingAdjustment,
    },
    /// Set or clear the role's provider service tier.
    SetServiceTier {
        /// Service tier to store, or `None` to use the provider default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        service_tier: Option<ServiceTier>,
    },
    /// Set or clear the role's automatic compaction token threshold.
    SetCompactionThreshold {
        /// Token threshold at which automatic server-side compaction should
        /// start, or `None` to use the provider/server default behavior.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compaction_threshold: Option<crate::TokenCount>,
    },
    /// Set or clear the role's explicit tool allow-list.
    SetTools {
        /// Internal tool names to allow. `None` clears back to default tool
        /// enablement; `Some(Vec::new())` is an explicit empty allow-list.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tools: Option<Vec<ToolName>>,
    },
    /// Set the role's additive tool-group allow-list.
    SetEnableToolGroups {
        /// Tool group names to enable before individual tool overrides are
        /// applied.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        enable_tool_groups: Vec<ToolGroupName>,
    },
    /// Set the role's explicit tool-group block-list.
    SetDisableToolGroups {
        /// Tool group names to disable before individual tool overrides are
        /// applied.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        disable_tool_groups: Vec<ToolGroupName>,
    },
    /// Set the role's additive tool allow-list.
    SetEnableTools {
        /// Internal tool names to enable in addition to defaults or the
        /// explicit `tools` allow-list.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        enable_tools: Vec<ToolName>,
    },
    /// Set the role's explicit tool block-list.
    SetDisableTools {
        /// Internal tool names to disable even when enabled by default or
        /// explicitly allowed.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        disable_tools: Vec<ToolName>,
    },
}

/// The UI requests creation of an agent and may include the first prompt
/// that should be submitted to it. This is the explicit boundary between
/// pre-agent UI state (role/cwd can still change freely) and agent state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiCreateAgent {
    /// Optional JSON Schema hint for one tool-free inference. This is
    /// transient guidance only; the requester must still validate the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_schema: Option<Box<serde_json::Value>>,
    /// Caller-generated correlation id echoed by [`UiCreateAgentResult`].
    ///
    /// Must contain 1 through [`MAX_UI_CREATE_AGENT_REQUEST_ID_BYTES`] UTF-8
    /// bytes.
    pub request_id: String,
    /// Session in which the agent should be loaded.
    pub session_id: SessionId,
    /// Role to bind to the new agent.
    pub role: String,
    /// Model override to apply to the new agent before its first prompt is
    /// dispatched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<ModelId>,
    /// Portable reasoning effort to apply to the loaded agent instead of its
    /// role's effort.
    ///
    /// This runtime-only override applies to every prompt while the agent
    /// remains loaded. It is not part of the durable agent identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_override: Option<crate::ReasoningIntent>,
    /// Initial metadata to embed in the new agent's durable creation fact.
    ///
    /// These entries override colliding inherited parent metadata as complete
    /// entries, including their inheritance flags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metadata: Vec<AgentInitialMetadata>,
    /// Optional first prompt to append after agent context has been loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_prompt: Option<String>,
    /// Whether `initial_prompt` must bypass harness-owned prompt command
    /// processing, such as after a doubled-colon escape or from
    /// `--prompt-stdin`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub literal: bool,
    /// Whether the initial prompt is user-authored or hidden internal control
    /// text.
    #[serde(default)]
    pub message_class: PromptMessageClass,
    #[serde(default)]
    pub originator: PromptOriginator,
    /// Correlation tag copied forward onto the first `AgentPromptCreated` for
    /// `initial_prompt`. Required and nonempty when `initial_prompt` is
    /// present, with at most [`MAX_UI_CREATE_AGENT_PROMPT_CTX_ID_BYTES`] UTF-8
    /// bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx_id: Option<String>,
    /// Optional parent agent whose noncolliding inheritable metadata should be
    /// copied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_agent: Option<AgentId>,
    /// Whether the new agent should keep its semantic transcript and session
    /// membership in memory only for the lifetime of the current daemon.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ephemeral: bool,
}

/// Maximum UTF-8 wire length of `UiCreateAgent.request_id`: exactly 128 bytes.
pub const MAX_UI_CREATE_AGENT_REQUEST_ID_BYTES: usize = 128;
/// Maximum UTF-8 wire length of `UiCreateAgent.ctx_id`: exactly 128 bytes.
pub const MAX_UI_CREATE_AGENT_PROMPT_CTX_ID_BYTES: usize = 128;

/// Admission state of an initial prompt carried by [`UiCreateAgent`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiCreateAgentInitialPrompt {
    /// The request did not carry an initial prompt.
    Absent,
    /// The initial prompt entered harness-owned preprocessing.
    Queued,
}

/// Stable reason why a [`UiCreateAgent`] request was rejected.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiCreateAgentRejection {
    /// The correlation id was empty or exceeded the protocol bound.
    InvalidRequestId,
    /// The request names a session other than the harness binding.
    StaleSession,
    /// The requested role is unknown or disabled.
    RoleUnavailable,
    /// The requested effort is not a legal absolute portable value.
    InvalidEffort,
    /// Initial metadata failed structural or size validation.
    InvalidMetadata,
    /// The requested parent is not loaded in the current session.
    ParentNotLoaded,
    /// The harness could not commit the new agent.
    CreationFailed,
    /// The agent exists but its initial prompt could not be admitted.
    InitialPromptFailed,
}

impl UiCreateAgentRejection {
    /// Return the stable snake-case wire label for this rejection.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequestId => "invalid_request_id",
            Self::StaleSession => "stale_session",
            Self::RoleUnavailable => "role_unavailable",
            Self::InvalidEffort => "invalid_effort",
            Self::InvalidMetadata => "invalid_metadata",
            Self::ParentNotLoaded => "parent_not_loaded",
            Self::CreationFailed => "creation_failed",
            Self::InitialPromptFailed => "initial_prompt_failed",
        }
    }
}

impl fmt::Display for UiCreateAgentRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Terminal admission outcome for one [`UiCreateAgent`] request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UiCreateAgentOutcome {
    /// The agent exists and its optional initial prompt was admitted.
    Created {
        /// Harness-minted identity of the created agent.
        agent_id: AgentId,
        /// Admission state of the request's optional initial prompt.
        initial_prompt: UiCreateAgentInitialPrompt,
    },
    /// The request could not complete admission.
    Rejected {
        /// Stable rejection category.
        reason: UiCreateAgentRejection,
        /// Bounded user-facing diagnostic.
        message: String,
        /// Created agent identity when creation committed before prompt
        /// rejection.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_id: Option<AgentId>,
    },
}

/// Requester-directed terminal result for [`UiCreateAgent`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiCreateAgentResult {
    /// Correlation identifier copied from the request.
    pub request_id: String,
    /// Session identifier copied from the request.
    pub session_id: SessionId,
    /// Authoritative creation and initial-prompt admission outcome.
    pub outcome: UiCreateAgentOutcome,
}

/// Initial metadata value requested while creating a new UI-owned agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentInitialMetadata {
    /// Metadata key to publish for the new agent.
    pub key: AgentMetadataKey,
    /// Metadata value to publish for the new agent.
    pub value: CborValue,
    /// Whether the metadata should be inherited by child agents.
    #[serde(default, skip_serializing_if = "is_false")]
    pub inheritable: bool,
}

/// UI request to set an agent display name.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiSetAgentDisplayName {
    /// Session in which the target agent must be loaded or known.
    pub session_id: SessionId,
    /// Agent whose display name should be changed.
    pub agent_id: AgentId,
    /// New human-friendly display name.
    pub display_name: String,
}

/// The user typed `:tree <target>`: move an agent's head pointer to a
/// user-facing prompt anchor, root, or explicit raw node.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiNavigateTree {
    pub session_id: SessionId,
    /// Target agent tree to navigate. `None` leaves selection to the harness's
    /// current/default conversation state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_agent_id: Option<AgentId>,
    /// User-facing or explicit expert navigation target.
    pub target: UiTreeNavigationTarget,
}

/// The user typed `:compact`: force a provider-side compaction pass on
/// the target agent history before the next prompt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiCompactRequest {
    pub session_id: SessionId,
    /// Target agent conversation to compact. `None` leaves selection to the
    /// harness's current/default conversation state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_agent_id: Option<AgentId>,
}

/// Stop advancing an in-flight prompt at the next harness boundary.
///
/// The optional prompt id identifies the requested target on input and
/// the prompt selected by the harness on a routed stop.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiCancelPrompt {
    /// Session whose active or queued prompt should be cancelled.
    pub session_id: SessionId,
    /// Target agent conversation to cancel. `None` leaves selection to the
    /// harness's current/default conversation state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_agent_id: Option<AgentId>,
    /// Optional target. See struct doc.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_prompt_id: Option<AgentPromptId>,
}

/// Maximum encoded length of a manual provider-retry correlation identifier.
pub const MAX_RETRY_PROMPT_REQUEST_ID_LEN: usize = 64;

/// Correlation identifier for one manual provider-retry request.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RetryPromptRequestId(String);

impl RetryPromptRequestId {
    /// Validates and constructs a bounded, path-safe correlation identifier.
    pub fn parse(value: impl Into<String>) -> Result<Self, &'static str> {
        let value = value.into();
        if value.is_empty() {
            return Err("retry prompt request id must not be empty");
        }
        if value.len() > MAX_RETRY_PROMPT_REQUEST_ID_LEN {
            return Err("retry prompt request id is too long");
        }
        if !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err("retry prompt request id contains invalid characters");
        }
        Ok(Self(value))
    }

    /// Returns the validated wire representation.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RetryPromptRequestId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<RetryPromptRequestId> for String {
    fn from(value: RetryPromptRequestId) -> Self {
        value.0
    }
}

/// Request that a selected prompt's provider-owned delayed retry run now.
///
/// UIs leave [`Self::agent_prompt_id`] empty. The harness resolves and fills it
/// before directing the request to the provider that owns the prompt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiRetryPrompt {
    /// Correlates the provider result with the invoking UI.
    pub request_id: RetryPromptRequestId,
    /// Session captured when the UI submitted the command.
    pub session_id: SessionId,
    /// Agent captured when the UI submitted the command.
    pub target_agent_id: Option<AgentId>,
    /// Exact logical prompt, filled only by the harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_prompt_id: Option<AgentPromptId>,
}

/// Authoritative outcome of a provider scheduler's atomic ownership check.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryPromptStatus {
    /// The parked job was transferred to the normal runnable queue.
    Accepted,
    /// The scheduler did not own a parked job with this prompt id.
    NotParked,
}

/// Provider-authored `provider.retry_prompt_result_reported` payload for a
/// targeted [`UiRetryPrompt`]. The harness validates its private correlation
/// and sends the requester a [`UiRetryPromptResult`]; there is no canonical
/// provider event.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderRetryPromptResult {
    /// Correlation identifier copied from the request.
    pub request_id: RetryPromptRequestId,
    /// Exact logical prompt checked by the provider scheduler.
    pub agent_prompt_id: AgentPromptId,
    /// Result of the atomic ownership check.
    pub status: RetryPromptStatus,
}

/// Requester-directed outcome of a manual retry command.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiRetryPromptResult {
    /// Correlation identifier copied from the request.
    pub request_id: RetryPromptRequestId,
    /// Agent captured by the request, when one was resolvable.
    pub target_agent_id: Option<AgentId>,
    /// Stable display label captured before asynchronous provider work.
    pub target_label: String,
    /// Authoritative scheduler result, or `None` for harness rejection.
    pub status: Option<RetryPromptStatus>,
    /// User-facing result text.
    pub message: String,
}

/// Absolute navigation-mode mutation requested by a UI.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiAgentNavigationModeAction {
    /// Set the mode to [`AgentNavigationMode::Active`].
    SetActive,
    /// Set the mode to [`AgentNavigationMode::ActiveAuto`].
    SetActiveAuto,
    /// Set the mode to [`AgentNavigationMode::Suspended`].
    SetSuspended,
}

/// Request to change one loaded agent's shared navigation mode.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiSetAgentNavigationMode {
    /// Correlates the requester-directed result with this request.
    pub request_id: String,
    /// Session captured when the UI submitted the request.
    pub session_id: SessionId,
    /// Loaded agent whose mode should change.
    pub agent_id: AgentId,
    /// Absolute mode to apply.
    pub action: UiAgentNavigationModeAction,
}

/// Stable reason why a navigation-mode mutation was rejected.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiSetAgentNavigationModeRejection {
    /// The request names a session other than the harness binding.
    StaleSession,
    /// The target is not currently loaded.
    AgentNotLoaded,
}

/// Outcome of a navigation-mode mutation request.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UiSetAgentNavigationModeOutcome {
    /// The absolute write was accepted at one event-loop position.
    Applied,
    /// The request did not mutate shared state.
    Rejected {
        /// Stable rejection reason.
        reason: UiSetAgentNavigationModeRejection,
    },
}

/// Requester-directed acknowledgement of a navigation-mode mutation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiSetAgentNavigationModeResult {
    /// Correlation identifier copied from the request.
    pub request_id: String,
    /// Session copied from the request.
    pub session_id: SessionId,
    /// Agent copied from the request.
    pub agent_id: AgentId,
    /// Authoritative acceptance or rejection at processing time.
    pub outcome: UiSetAgentNavigationModeOutcome,
}

/// Attachment-local correlation for editing a recalled prompt, not
/// authorization.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecallIntent {
    /// Random identity of the requesting UI attachment.
    pub attachment: [u8; 16],
    /// Local selection at request time.
    pub epoch: u64,
}

/// Request that the harness remove and return the most recently queued user
/// prompt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiRecallQueuedPrompt {
    /// UI intent echoed unchanged by the harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recall_intent: Option<RecallIntent>,
    /// Session whose conversation queue should be recalled from.
    pub session_id: SessionId,
    /// Target agent conversation to recall from. The harness ignores requests
    /// without a target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_agent_id: Option<AgentId>,
}

/// Which stream a [`ShellCommandProgress`] chunk came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellStream {
    Stdout,
    Stderr,
}

/// The user submitted a `!`/`!!` shell command.
///
/// Retained for historical decoding and local UI projection only. Live harness
/// intake rejects this event. Endpoint codecs live in `tau-shell-interaction`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiShellCommand {
    pub session_id: SessionId,
    /// Historical or local UI lifecycle correlation id.
    pub command_id: crate::ShellCommandId,
    pub command: String,
    pub include_in_context: bool,
    /// Original target, if present. Live endpoints never ask the harness to
    /// infer a target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_agent_id: Option<AgentId>,
}

/// A chunk of output from a running user-initiated shell command.
/// Correlated to the request by `command_id`.
///
/// Retained for historical decoding and endpoint-local renderer projection.
/// Live first-party progress and report events are rejected by the harness.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShellCommandProgress {
    /// Historical correlation or endpoint-local UI lifecycle id.
    pub command_id: crate::ShellCommandId,
    pub stream: ShellStream,
    pub chunk: String,
    /// Original target, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_agent_id: Option<AgentId>,
}

/// A user-initiated shell command completed (exited or was cancelled).
///
/// Historical journal facts retain this self-contained terminal payload. Live
/// endpoints also use it as local renderer data, but never publish the old
/// first-party event. New durable output is
/// [`crate::AgentPassiveContextAppended`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShellCommandFinished {
    /// Historical correlation or endpoint-local UI lifecycle id.
    pub command_id: crate::ShellCommandId,
    pub session_id: SessionId,
    pub command: String,
    pub include_in_context: bool,
    /// Original target, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_agent_id: Option<AgentId>,
    /// Native user-shell text in observed read order. Historical journals may
    /// contain separate stdout and `[stderr]` sections.
    /// When the 10 KiB visible bound truncates it, the final suffix is a
    /// `[tau-output-metadata]` block containing `truncated`, complete
    /// `total_lines`/`total_bytes`, a warning, and exactly one full, partial,
    /// or unavailable saved-output field set.
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub cancelled: bool,
}

// ---------------------------------------------------------------------------
// Term events — terminal-output side effects directed at the UI
// ---------------------------------------------------------------------------

/// Ask the UI to write an iTerm2 OSC 1337 `SetUserVar` escape sequence
/// to its terminal. The terminal emulator interprets it as setting
/// the named user variable (visible from terminal multiplexers and
/// scripts watching status); the visible terminal output does not
/// change. Useful for surfacing notifications, build status, or any
/// other state to terminal-side tooling.
///
/// Producers should validate `name` before emitting the event. The terminal UI
/// validates again and skips invalid names instead of writing malformed escape
/// sequences. The UI base64-encodes `value` and emits the appropriate escape
/// sequence form (plain, or `\x1bPtmux;...\x1b\\` wrapped when running inside
/// `tmux`). Components without access to a terminal — or running through a UI
/// that ignores the event — are no-ops.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Osc1337SetUserVar {
    /// User-variable name. Must be printable ASCII without `=` or
    /// control characters. Terminal UIs validate and skip invalid names as
    /// defense in depth.
    pub name: String,
    /// Value to associate with `name`. Arbitrary bytes are fine — the
    /// UI base64-encodes before transmission.
    pub value: String,
}

/// Ask the UI to write an ASCII BEL (`\x07`) to its terminal. Terminal
/// behavior depends on the user's terminal settings: it may play a sound,
/// flash, raise a desktop notification, or do nothing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TermBell {}

// ---------------------------------------------------------------------------
// Agent transcript/runtime events
// ---------------------------------------------------------------------------

/// One UTF-8 byte range in a prompt that only the harness may project as an
/// internal envelope.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TrustedInternalSpan {
    /// Producer-selected authority retained independently of presentation.
    pub authority: crate::ContextAuthority,
    /// Semantic presentation selected by the harness. Old records retain their
    /// historical generic internal projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub envelope: Option<crate::SemanticEnvelope>,
    /// Inclusive byte offset in the owning prompt text.
    pub start: u32,
    /// Exclusive byte offset in the owning prompt text.
    pub end: u32,
}

/// A prompt was accepted into a concrete agent transcript.
///
/// This is the durable agent-owned counterpart to the transient
/// [`UiPromptSubmitted`] request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentPromptSubmitted {
    /// Original extension content for UI projection and optional provider
    /// audio; never grants authority. Absent on historical facts and after
    /// intercepted text replacement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_content: Option<crate::InternalPromptContent>,
    /// Harness-owned decision that a visible response completed after UI
    /// submission.
    #[serde(default, skip_serializing_if = "is_false")]
    pub delayed: bool,
    /// Agent transcript receiving the prompt.
    pub agent_id: AgentId,
    /// Harness-owned immutable activation marker. True creates
    /// checkpoint-governed inference work; false is passive or legacy context
    /// and cannot independently wake inference during replay.
    #[serde(default, skip_serializing_if = "is_false")]
    pub inference_activation: bool,
    /// Prompt text.
    pub text: String,
    /// Harness-authenticated spans in [`Self::text`] that project as internal
    /// model input. An absent span list treats every byte as untrusted payload.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_internal_spans: Vec<TrustedInternalSpan>,
    /// Whether this prompt text is user-authored or internal control text.
    #[serde(default)]
    pub message_class: PromptMessageClass,
    /// Harness-owned subtype selecting specialized internal-prompt UI
    /// treatment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_kind: Option<InternalPromptKind>,
    /// Who initiated the prompt.
    #[serde(default)]
    pub originator: PromptOriginator,
    /// Harness-stamped provenance of this accepted prompt.
    pub submission_source: PromptSubmissionSource,
    /// Human-friendly display name known when the prompt was submitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Echo of [`UiPromptSubmitted::ctx_id`] when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx_id: Option<String>,
}

/// The harness queued a prompt because the agent cannot dispatch it yet.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentPromptQueued {
    /// Agent whose queue owns the prompt.
    pub agent_id: AgentId,
    /// Queued prompt text.
    pub text: String,
    /// Whether this prompt text is user-authored or hidden internal control
    /// text.
    #[serde(default)]
    pub message_class: PromptMessageClass,
    /// Whether the harness retains this reserved slot at the user-cancel
    /// queue cut. This does not describe later dispatch or terminal cleanup.
    #[serde(default, skip_serializing_if = "is_false")]
    pub retain_on_user_cancel: bool,
}

/// The harness recalled a previously queued user prompt for editing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentPromptRecalled {
    /// UI intent echoed unchanged by the harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recall_intent: Option<RecallIntent>,
    /// Agent whose queue the prompt was recalled from.
    pub agent_id: AgentId,
    /// Recalled prompt text.
    pub text: String,
}

/// The harness rejected a previously queued prompt before provider dispatch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentPromptRejected {
    /// Index within the queued items of this message class immediately before
    /// removal. Absent for legacy head-only rejections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_index: Option<usize>,
    /// Agent whose queue owned the prompt.
    pub agent_id: AgentId,
    /// Whether this prompt text is user-authored or hidden internal control
    /// text.
    #[serde(default)]
    pub message_class: PromptMessageClass,
    /// Actionable reason why the prompt could not be dispatched.
    pub message: String,
}

/// A durable provider-visible manual or automatic compaction request was
/// inserted into an agent transcript.
///
/// This records the user-facing fact that compaction was requested. It is not
/// a lifecycle/status event: providers translate the folded
/// [`ContextItem::CompactionTrigger`] into inline context management, while
/// standalone-capable providers receive an explicit compact operation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentCompactionTriggered {
    /// Agent transcript receiving the compaction trigger.
    pub agent_id: AgentId,
    /// Who requested the trigger.
    #[serde(default)]
    pub originator: PromptOriginator,
    /// Whether the harness scheduled this boundary before an already-published
    /// user turn and must resume inference after successful compaction.
    #[serde(default, skip_serializing_if = "is_false")]
    pub resume_inference: bool,
}

/// Why a standalone compaction transaction ended without an accepted window.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandaloneCompactionFailureReason {
    /// The provider returned a terminal error.
    ProviderError,
    /// Bounded transient retries ended before any semantic compact output.
    /// A fresh ordinary inference terminal may authorize another transaction.
    TransientCompactionExhausted,
    /// A clean, private local-summary terminal contained no usable narrative.
    /// Bounded strict-prefix retreat or a fresh ordinary terminal may retry it.
    LocalSummaryUnusable,
    /// The provider returned a malformed replacement window.
    InvalidWindow,
    /// The provider exhausted its output-token budget before completing a
    /// replacement window.
    OutputLengthExceeded,
    /// No matching provider route accepted the request.
    RouteFailed,
    /// The operation was explicitly cancelled.
    Cancelled,
    /// The selected transcript branch changed while compaction was running.
    StaleBranch,
    /// Replay found a started transaction with no durable outcome.
    Interrupted,
    /// Legacy terminal reason for a prefix that did not fit a local byte bound.
    PrefixTooLarge,
    /// The provider canonically rejected this compact request for context size.
    ContextWindowExceeded,
    /// The selected request exceeded a local byte limit or received peer 1009.
    MessageTooLarge,
    /// No smaller useful provider-closed prefix remains after context
    /// rejection.
    ContextIrreducible,
}

impl StandaloneCompactionFailureReason {
    /// Whether the failure permits a smaller provider-closed input prefix.
    #[must_use]
    pub const fn is_capacity_rejection(self) -> bool {
        matches!(self, Self::ContextWindowExceeded | Self::MessageTooLarge)
    }

    /// Fixed human-readable failure detail, independent of provider error
    /// prose.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::ProviderError => "provider error",
            Self::TransientCompactionExhausted => "transient compaction retries exhausted",
            Self::LocalSummaryUnusable => "local summary contained no usable narrative",
            Self::InvalidWindow => "invalid compaction output",
            Self::OutputLengthExceeded => "summary output limit reached",
            Self::RouteFailed => "provider route unavailable",
            Self::Cancelled => "cancelled",
            Self::StaleBranch => "transcript branch changed",
            Self::Interrupted => "interrupted before completion",
            Self::PrefixTooLarge => "compaction prefix too large",
            Self::ContextWindowExceeded => "provider context window exceeded",
            Self::MessageTooLarge => "compaction input too large",
            Self::ContextIrreducible => "no smaller compaction prefix",
        }
    }
}

/// Durable start record for one standalone-compaction transaction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentStandaloneCompactionStarted {
    /// Agent whose transcript is being compacted.
    pub agent_id: AgentId,
    /// Unique transaction correlation identifier.
    pub transaction_id: CompactionTransactionId,
    /// Provider prompt id pre-minted before the durable start commits.
    pub compact_prompt_id: AgentPromptId,
    /// Immutable last node included in the compact request.
    pub cut: AgentHead,
    /// Last already-committed activation owed an inference, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_through: Option<AgentHead>,
    /// Model semantics captured when the transaction started.
    pub model: ModelId,
    /// Provider operation captured for this transaction.
    pub operation: PromptOperation,
    /// Originator semantics captured when the transaction started.
    pub originator: PromptOriginator,
    /// Earlier failed transaction explicitly replaced by this attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<CompactionTransactionId>,
    /// Cause that created this transaction and, for reactive recovery, the
    /// rejected inference prompt it uniquely claims.
    pub trigger: StandaloneCompactionTrigger,
}

/// Model tool that initiated a durable manual compaction request.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualCompactionTool {
    /// The caller requested compaction of its own complete tool round.
    Compact,
    /// The caller requested compaction of another loaded agent.
    AgentCompact,
}

/// Authority-specific durable manual-compaction correlation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ManualCompactionSource {
    /// The human UI requested `:compact`.
    UiCompact {
        /// UI-only scheduling and automatic-chain correlation.
        ui_compact: UiManualCompactionSource,
    },
    /// A model tool requested self or cross-agent compaction.
    Tool(ManualToolCompactionSource),
}

/// UI-only durable manual-compaction correlation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UiManualCompactionSource {
    /// Automatic transaction active when the request was accepted, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eligible_automatic_transaction_id: Option<CompactionTransactionId>,
    /// Role identity used to resolve the captured model at acceptance.
    ///
    /// This is replay correlation, not an independent stale-role policy: a
    /// role change that still resolves to the captured model remains valid.
    pub target_role: String,
}

/// Model-tool-only durable manual-compaction correlation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ManualToolCompactionSource {
    /// Public id of the tool-call owner.
    pub caller_agent_id: AgentId,
    /// Prompt snapshot that authorized the tool call.
    pub initiating_agent_prompt_id: AgentPromptId,
    /// Original tool call completed when compaction terminates.
    pub initiating_tool_call_id: ToolCallId,
    /// Exact separately authorized tool used by the caller.
    pub initiating_tool_name: ManualCompactionTool,
    /// Prompt-visible name retained for terminal background correlation.
    pub visible_tool_name: ToolName,
    /// Whether successful compaction owes continuation inference.
    pub resume_inference: bool,
}

/// Target-owned materialized prompt generation captured by durable compaction.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MaterializedPromptGeneration(u64);

impl MaterializedPromptGeneration {
    /// Returns the initial materialized-prompt generation.
    #[must_use]
    pub const fn initial() -> Self {
        Self(0)
    }

    /// Creates a durable prompt generation at its owning inference boundary.
    #[must_use]
    pub const fn from_inference_generation(generation: u64) -> Self {
        Self(generation)
    }

    /// Returns the scalar representation for diagnostics and foreign
    /// boundaries.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Harness-owned durable acceptance fact for a manual compaction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentManualCompactionRequested {
    /// Stable identifier within the target agent journal.
    pub request_id: CompactionRequestId,
    /// Public id that completes the durable request identity and names the
    /// agent whose transcript will be compacted.
    pub target_agent_id: AgentId,
    /// Human or model-tool authority and its variant-specific correlation.
    #[serde(flatten)]
    pub source: ManualCompactionSource,
    /// Target branch head observed at acceptance.
    pub requested_target_head: AgentHead,
    /// Target-owned materialized prompt generation observed at acceptance.
    pub target_generation: MaterializedPromptGeneration,
    /// Provider-qualified model observed at acceptance.
    pub model: ModelId,
}

impl AgentManualCompactionRequested {
    /// Returns whether this request came from the human UI.
    #[must_use]
    pub fn is_ui_request(&self) -> bool {
        matches!(self.source, ManualCompactionSource::UiCompact { .. })
    }

    /// Returns model-tool correlation for a tool-originated request.
    #[must_use]
    pub fn tool_source(&self) -> Option<&ManualToolCompactionSource> {
        match &self.source {
            ManualCompactionSource::Tool(source) => Some(source),
            ManualCompactionSource::UiCompact { .. } => None,
        }
    }

    /// Returns UI scheduling correlation for a UI-originated request.
    #[must_use]
    pub fn ui_source(&self) -> Option<&UiManualCompactionSource> {
        match &self.source {
            ManualCompactionSource::UiCompact { ui_compact } => Some(ui_compact),
            ManualCompactionSource::Tool(_) => None,
        }
    }

    /// Returns tool correlation and panics when called for a UI request.
    ///
    /// Harness internals use this after discriminating the durable source.
    #[must_use]
    pub fn required_tool_source(&self) -> &ManualToolCompactionSource {
        self.tool_source()
            .expect("manual compaction request must be tool-originated")
    }

    /// Returns mutable tool correlation and panics when called for a UI
    /// request.
    #[must_use]
    pub fn required_tool_source_mut(&mut self) -> &mut ManualToolCompactionSource {
        match &mut self.source {
            ManualCompactionSource::Tool(source) => source,
            ManualCompactionSource::UiCompact { .. } => {
                panic!("manual compaction request must be tool-originated")
            }
        }
    }
}

/// Safe categorical reason an accepted request could not start.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualCompactionRequestFailureReason {
    /// Legacy pre-start reason for a prefix that did not fit a local byte
    /// bound.
    PrefixTooLarge,
    /// The original background tool call was cancelled.
    Cancelled,
    /// The target left the loaded session before dispatch.
    TargetUnloaded,
    /// The target's selected model changed after acceptance.
    ModelChanged,
    /// The selected model no longer supports standalone compaction.
    Unsupported,
    /// The captured provider route disappeared before dispatch.
    RouteFailed,
    /// The captured branch is no longer a safe compaction boundary.
    StaleBranch,
}

/// Durable terminal failure before a manual request became a transaction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentManualCompactionRequestFailed {
    /// Request that reached this one terminal pre-start outcome.
    pub request_id: CompactionRequestId,
    /// Target agent owning the durable request.
    pub target_agent_id: AgentId,
    /// Safe bounded failure category.
    pub reason: ManualCompactionRequestFailureReason,
}

/// Durable terminal showing that automatic compaction satisfied a queued UI
/// request without redundant provider work.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentManualCompactionRequestSatisfied {
    /// Queued UI request that was consumed.
    pub request_id: CompactionRequestId,
    /// Target agent that owned the queued request.
    pub target_agent_id: AgentId,
    /// Successful automatic transaction that satisfied the intent.
    pub transaction_id: CompactionTransactionId,
}

/// Durable cause of a standalone compaction transaction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum StandaloneCompactionTrigger {
    /// Explicit manual compaction used by direct recovery paths.
    Manual,
    /// Exact-evidence proactive threshold root.
    AutomaticThresholdEvidence {
        /// Exact provider observation and configured threshold claimed once by
        /// this proactive root.
        evidence: ProactiveCompactionEvidence,
    },
    /// Canonical standalone rejection authorized one strict predecessor retry.
    AutomaticContextRetreat {
        /// Failed transaction that pre-minted this successor, for any
        /// entrypoint.
        failed_transaction_id: CompactionTransactionId,
        /// Historical chain correlation retained for replay; never authorizes
        /// another summary after success.
        roll_through: AgentHead,
    },
    /// Resume a provisional local summary at the same original historical cut.
    AutomaticOutputLengthContinuation {
        /// Failed attempt whose committed plan uniquely authorizes this start.
        failed_transaction_id: CompactionTransactionId,
    },
    /// Legacy start that must settle its recorded failure without provider
    /// work.
    AutomaticPreflightFailure {
        /// Terminal-owned automatic decision claimed by this failure, when any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision_id: Option<CompactionTransactionId>,
        /// Durable local failure to commit without provider dispatch.
        reason: StandaloneCompactionFailureReason,
    },
    /// Eager automatic compaction claiming terminal-owned durable authority.
    AutomaticPolicy {
        /// Decision and transaction identity carried by the canonical terminal.
        decision_id: CompactionTransactionId,
    },
    /// Explicit compaction requested by a model-callable harness tool.
    ManualAgentTool {
        /// Durable request uniquely claimed by this transaction.
        request_id: CompactionRequestId,
        /// Public id of the agent that owned the tool call.
        caller_agent_id: AgentId,
        /// Tool call completed when this transaction reaches a terminal state.
        initiating_tool_call_id: ToolCallId,
    },
    /// Explicit compaction queued by the human UI.
    ManualUi {
        /// Durable UI request uniquely claimed by this transaction.
        request_id: CompactionRequestId,
    },
    /// Automatic recovery of one canonically rejected ordinary inference.
    ReactiveContextOverflow {
        /// Failed inference prompt uniquely claimed by this transaction.
        failed_agent_prompt_id: AgentPromptId,
    },
    /// Legacy reactive start that must settle without provider work.
    ReactivePreflightFailure {
        /// Failed inference prompt uniquely claimed by this transaction.
        failed_agent_prompt_id: AgentPromptId,
        /// Durable local reason repeated by the matching terminal.
        reason: StandaloneCompactionFailureReason,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
enum StandaloneCompactionTriggerWire {
    Manual,
    AutomaticThresholdEvidence {
        evidence: ProactiveCompactionEvidence,
    },
    AutomaticContextRetreat {
        failed_transaction_id: CompactionTransactionId,
        roll_through: AgentHead,
    },
    AutomaticOutputLengthContinuation {
        failed_transaction_id: CompactionTransactionId,
    },
    AutomaticPreflightFailure {
        #[serde(default)]
        decision_id: Option<CompactionTransactionId>,
        reason: StandaloneCompactionFailureReason,
    },
    AutomaticPolicy {
        decision_id: CompactionTransactionId,
    },
    ManualAgentTool {
        request_id: CompactionRequestId,
        caller_agent_id: AgentId,
        initiating_tool_call_id: ToolCallId,
    },
    ManualUi {
        request_id: CompactionRequestId,
    },
    ReactiveContextOverflow {
        failed_agent_prompt_id: AgentPromptId,
    },
    ReactivePreflightFailure {
        failed_agent_prompt_id: AgentPromptId,
        reason: StandaloneCompactionFailureReason,
    },
}

impl<'de> Deserialize<'de> for StandaloneCompactionTrigger {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        if value.get("kind").and_then(serde_json::Value::as_str)
            == Some("automatic_preflight_failure")
            && value.get("previous_transaction_id").is_some()
        {
            return Err(path_serde_de::Error::custom(
                "obsolete automatic preflight predecessor correlation",
            ));
        }
        let wire = serde_json::from_value::<StandaloneCompactionTriggerWire>(value)
            .map_err(path_serde_de::Error::custom)?;
        Ok(match wire {
            StandaloneCompactionTriggerWire::Manual => Self::Manual,
            StandaloneCompactionTriggerWire::AutomaticThresholdEvidence { evidence } => {
                Self::AutomaticThresholdEvidence { evidence }
            }
            StandaloneCompactionTriggerWire::AutomaticContextRetreat {
                failed_transaction_id,
                roll_through,
            } => Self::AutomaticContextRetreat {
                failed_transaction_id,
                roll_through,
            },
            StandaloneCompactionTriggerWire::AutomaticOutputLengthContinuation {
                failed_transaction_id,
            } => Self::AutomaticOutputLengthContinuation {
                failed_transaction_id,
            },
            StandaloneCompactionTriggerWire::AutomaticPreflightFailure {
                decision_id,
                reason,
            } => Self::AutomaticPreflightFailure {
                decision_id,
                reason,
            },
            StandaloneCompactionTriggerWire::AutomaticPolicy { decision_id } => {
                Self::AutomaticPolicy { decision_id }
            }
            StandaloneCompactionTriggerWire::ManualAgentTool {
                request_id,
                caller_agent_id,
                initiating_tool_call_id,
            } => Self::ManualAgentTool {
                request_id,
                caller_agent_id,
                initiating_tool_call_id,
            },
            StandaloneCompactionTriggerWire::ManualUi { request_id } => {
                Self::ManualUi { request_id }
            }
            StandaloneCompactionTriggerWire::ReactiveContextOverflow {
                failed_agent_prompt_id,
            } => Self::ReactiveContextOverflow {
                failed_agent_prompt_id,
            },
            StandaloneCompactionTriggerWire::ReactivePreflightFailure {
                failed_agent_prompt_id,
                reason,
            } => Self::ReactivePreflightFailure {
                failed_agent_prompt_id,
                reason,
            },
        })
    }
}

/// Durable terminal failure of one standalone-compaction transaction.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentStandaloneCompactionFailed {
    /// Agent that owned the transaction.
    pub agent_id: AgentId,
    /// Transaction that failed.
    pub transaction_id: CompactionTransactionId,
    /// Immutable compact request cut.
    pub cut: AgentHead,
    /// Safe categorical failure reason.
    pub reason: StandaloneCompactionFailureReason,
    /// Display-only provider classification; never affects retry or recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_category: Option<ProviderErrorCategory>,
    /// Last activation still owed an inference, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_through: Option<AgentHead>,
    /// Exact automatic successor plan committed before a strict retreat start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_retreat: Option<ContextRetreatPlan>,
    /// Same-cut successor authorized by validated provisional local output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_length_continuation: Option<LocalSummaryContinuationPlan>,
    /// Canonical public Responses or Chat Completions local-summary
    /// output-limit terminal retained without installing provisional output
    /// as context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete_response: Option<Box<StandaloneCompactionIncomplete>>,
}

impl AgentStandaloneCompactionFailed {
    /// Returns a fixed, content-free description of the terminal failure.
    #[must_use]
    pub const fn description(&self) -> &'static str {
        match (self.reason, self.error_category) {
            (StandaloneCompactionFailureReason::ProviderError, category) => match category {
                Some(category) => category.description(),
                None => ProviderErrorCategory::Unknown.description(),
            },
            _ => self.reason.description(),
        }
    }
}

/// Pre-minted successor for one output-limited local-summary attempt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalSummaryContinuationPlan {
    /// Unique successor transaction identity.
    pub transaction_id: CompactionTransactionId,
    /// Unique successor provider prompt identity.
    pub compact_prompt_id: AgentPromptId,
}

/// Durable non-context projection of one output-limited standalone response.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StandaloneCompactionIncomplete {
    /// Provider prompt that produced the incomplete response.
    pub agent_prompt_id: AgentPromptId,
    /// Validated partial provider output, excluded from transcript context.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_items: Vec<ContextItem>,
    /// Provider-reported usage retained for accounting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ProviderTokenUsage>,
    /// Provider response identifier retained for diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_response_id: Option<String>,
    /// Finite provider attempt that produced this terminal.
    #[serde(default, skip_serializing_if = "ProviderAttempt::is_one")]
    pub provider_attempt: ProviderAttempt,
    /// Public Responses or Chat Completions backend that produced this
    /// terminal.
    pub backend: ProviderBackend,
}

/// Maximum extra strict-prefix successors authorized by unusable local
/// summaries in one compaction episode. Capacity, length, and transport limits
/// are separate.
pub const LOCAL_SUMMARY_UNUSABLE_MAX_SUCCESSORS: usize = 4;

/// Pre-minted strict-predecessor successor for a recoverable standalone
/// rejection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ContextRetreatPlan {
    /// Successor transaction identity.
    pub transaction_id: CompactionTransactionId,
    /// Successor provider prompt identity.
    pub compact_prompt_id: AgentPromptId,
    /// Immediate previous useful provider-closed cut.
    pub cut: AgentHead,
    /// Historical chain correlation, not a successful-pass scheduling target.
    pub roll_through: AgentHead,
    /// Captured provider-qualified model.
    pub model: ModelId,
    /// Captured prompt originator.
    pub originator: PromptOriginator,
    /// Preserved owed inference watermark.
    pub resume_through: Option<AgentHead>,
}

/// Durable checkpoint committed before an inference leaves the harness.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentInferenceDispatchStarted {
    /// Agent whose activation snapshot is acknowledged.
    pub agent_id: AgentId,
    /// Compaction transaction that enabled this inference, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction_id: Option<CompactionTransactionId>,
    /// Provider prompt correlation identifier.
    pub agent_prompt_id: AgentPromptId,
    /// Immutable transcript head represented by the provider prompt.
    pub through: AgentHead,
    /// Provider-qualified model captured before dispatch.
    pub model: ModelId,
    /// Provider operation captured before dispatch.
    pub operation: PromptOperation,
    /// Immutable transcript head immediately before the owed activation.
    pub activation_cut: AgentHead,
    /// Harness-owned output-length continuation correlation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_length_continuation: Option<OutputLengthContinuationOwner>,
}

/// Durable correlation from an output-length plan to its successor inference.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutputLengthContinuationOwner {
    /// Length response that authorized the continuation.
    pub source_agent_prompt_id: AgentPromptId,
    /// Outer turn retained by the successor inference.
    pub outer_turn_id: AgentOuterTurnId,
    /// One-based continuation ordinal. The only valid value is one.
    pub ordinal: u8,
}
/// The harness accepted one standalone provider compaction result.
///
/// This is the sole transcript boundary for replacement-window compaction.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentCompacted {
    /// Same-snapshot ordinary-context estimates, independent of provider usage.
    /// Missing values remain unknown and never affect compaction acceptance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effectiveness: Option<crate::CompactionEffectiveness>,
    /// Provider-measured ordinary-input encoding of the replaced and
    /// replacement windows. Absent measurements never imply progress or
    /// token counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_input_bytes: Option<CompactionInputBytes>,
    /// Agent transcript receiving the replacement window.
    pub agent_id: AgentId,
    /// Standalone transaction correlation.
    pub transaction_id: CompactionTransactionId,
    /// Immutable compact-input cut.
    pub cut: AgentHead,
    /// Last suffix node immediately before this boundary.
    pub suffix_end: AgentHead,
    /// Compact provider prompt correlation.
    pub compact_prompt_id: AgentPromptId,
    /// Captured provider-qualified model.
    pub model: ModelId,
    /// Captured provider operation.
    pub operation: PromptOperation,
    /// Provider-reported compact-request input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_input_tokens: Option<crate::TokenCount>,
    /// Provider output tokens consumed to produce the compacted replacement.
    ///
    /// This is display/accounting metadata and never scheduling authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_output_tokens: Option<crate::TokenCount>,
    /// Provider-validated ordered context that replaces all older model-visible
    /// history.
    pub replacement_window: Vec<ContextItem>,
}

/// A previously queued user or harness-internal prompt folded into an in-flight
/// continuation.
///
/// The prompt is appended to the next `AgentPromptCreated` alongside tool
/// results rather than waiting for the agent to return to `Idle`. Typed
/// internal deliveries may additionally carry immutable control correlation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentPromptSteered {
    /// Original extension content for UI projection and optional provider
    /// audio; never grants authority. Absent on historical facts and after
    /// intercepted text replacement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_content: Option<crate::InternalPromptContent>,
    /// Harness-owned decision that a visible response completed after UI
    /// submission.
    #[serde(default, skip_serializing_if = "is_false")]
    pub delayed: bool,
    /// Agent whose in-flight turn received the prompt.
    pub agent_id: AgentId,
    /// Harness-owned immutable activation marker. True creates
    /// checkpoint-governed inference work; false is passive or legacy context
    /// and cannot independently wake inference during replay.
    #[serde(default, skip_serializing_if = "is_false")]
    pub inference_activation: bool,
    /// Harness-stamped provenance of this accepted prompt.
    pub submission_source: PromptSubmissionSource,
    /// Prompt text appended to the in-flight turn.
    pub text: String,
    /// Harness-authenticated spans in [`Self::text`] that project as internal
    /// model input. An absent span list treats every byte as untrusted payload.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_internal_spans: Vec<TrustedInternalSpan>,
    /// Whether this prompt text is user-authored or internal control text.
    #[serde(default)]
    pub message_class: PromptMessageClass,
    /// Typed one-shot self-compaction delivery authority, when this internal
    /// prompt resumes a model after its own `compact` call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_compaction_terminal: Option<SelfCompactionTerminal>,
    /// Harness-owned subtype selecting specialized internal-prompt UI
    /// treatment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_kind: Option<InternalPromptKind>,
    /// Echo of the original queued prompt correlation id, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx_id: Option<String>,
}

/// Closed terminal outcome delivered directly after a self-compaction request.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum SelfCompactionTerminalOutcome {
    /// A replacement context window committed.
    Compacted,
    /// A started standalone transaction failed.
    Failed {
        /// Safe bounded transaction failure category.
        reason: StandaloneCompactionFailureReason,
    },
    /// An accepted request failed before transaction start.
    RequestFailed {
        /// Safe bounded pre-start failure category.
        reason: ManualCompactionRequestFailureReason,
    },
}

/// Durable typed correlation for one model-visible self-compaction terminal.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SelfCompactionTerminal {
    /// Accepted request whose terminal is delivered.
    pub request_id: CompactionRequestId,
    /// Original self-`compact` tool call.
    pub tool_call_id: ToolCallId,
    /// Started transaction, absent only for a pre-start request failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction_id: Option<CompactionTransactionId>,
    /// Closed bounded terminal outcome.
    pub outcome: SelfCompactionTerminalOutcome,
}

/// A synthetic user message injected into an agent transcript by the harness
/// (not authored by the human user directly). Sources include shell command
/// output and eager AGENTS.md context preambles.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentUserMessageInjected {
    /// Canonical passive discovery body and receipt, rendered without
    /// duplicating its content in `text`. When present, `text` must be
    /// empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery_context: Option<crate::DiscoveryContextDelivery>,
    /// Agent transcript receiving the injected message.
    pub agent_id: AgentId,
    /// Harness-owned immutable activation marker. True creates
    /// checkpoint-governed inference work; false is passive or legacy context
    /// and cannot independently wake inference during replay.
    #[serde(default, skip_serializing_if = "is_false")]
    pub inference_activation: bool,
    pub text: String,
    /// Whether this prompt text is user-authored or hidden internal control
    /// text.
    #[serde(default)]
    pub message_class: PromptMessageClass,
}

// ---------------------------------------------------------------------------
// Session lifecycle/membership events
// ---------------------------------------------------------------------------

/// Why a `SessionStarted` was published.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStartReason {
    /// The harness eagerly initialized this session at startup.
    Initial,
    /// The user resumed an existing session by id.
    Resume,
}

/// The harness initialized its immutable bound session. Extensions that
/// subscribe react by performing session setup (e.g. discovering AGENTS.md) and
/// signal completion with `ExtensionSessionContextReady`. Per-agent providers
/// instead react to `SessionAgentLoaded` and use `ExtensionContextReady`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionStarted {
    pub session_id: SessionId,
    #[serde(default = "default_session_start_reason")]
    pub reason: SessionStartReason,
}

fn default_session_start_reason() -> SessionStartReason {
    SessionStartReason::Initial
}

/// The harness is shutting down its immutable session before final teardown.
/// Extensions that hold per-session state subscribe to flush or drop it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionShutdown {
    pub session_id: SessionId,
}

/// Who initiated the prompt — the human user via the UI, or a side query from
/// an extension or harness-owned tool via [`StartAgentRequest`].
///
/// The provider's only obligation is to copy the originator from the
/// incoming [`AgentPromptCreated`] onto its outgoing
/// [`ProviderResponseFinished`]. The harness reads it on the way back
/// to decide whether the response is a normal turn (route to UI,
/// keep `default_conversation` advancing) or a side-query reply
/// (route an [`StartAgentResult`] to the requester and tear the conversation
/// down).
///
/// UIs filter on `originator.is_user()` to ignore side conversations.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PromptOriginator {
    /// Default — interactive prompt submitted through the UI.
    #[default]
    User,
    /// Side prompt requested by an extension or harness-owned tool via
    /// [`StartAgentRequest`]. The harness uses `__harness__` here for its own
    /// tools.
    Extension {
        name: ExtensionName,
        query_id: String,
    },
}

impl PromptOriginator {
    /// True iff this prompt is the user's interactive turn.
    #[must_use]
    pub const fn is_user(&self) -> bool {
        matches!(self, Self::User)
    }
}

/// Reference to tool definitions carried by an earlier prompt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PromptToolsRef {
    /// Prompt whose materialized tools contain the full tool list.
    pub base_agent_prompt_id: AgentPromptId,
}

/// Transient provider work request materialized by the harness.
///
/// Carries the assembled conversation context for the provider's normal
/// response path. Semantic journals must never persist this payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentPromptCreated {
    /// Optional JSON Schema hint for one tool-free inference. This is
    /// transient guidance only; the requester must still validate the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_schema: Option<Box<serde_json::Value>>,
    /// Admission time of the original standalone transaction for summary
    /// framing. Fresh live summary requests supply the nonzero original
    /// admission clock, including retries and continuations. Ordinary inference
    /// has no summary transaction, and missing historical clocks remain unknown
    /// (`None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_time: Option<crate::UnixMicros>,
    /// Provisional local-summary attempts, outside original transcript context.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_summary_continuation: Vec<crate::LocalSummaryContinuationStep>,
    pub agent_prompt_id: AgentPromptId,
    /// Agent transcript this prompt belongs to.
    pub agent_id: AgentId,
    /// Session where this request was first made.
    pub session_id: SessionId,
    /// System prompt sent alongside the item timeline.
    pub system_prompt: String,
    /// Byte length of the reusable leading section certified by the template
    /// renderer. Absent for unpartitioned prompts. The full text remains
    /// authoritative for every provider and for undelivered request refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reusable_system_prompt_bytes: Option<usize>,
    /// Fully materialized prompt context for this turn.
    pub context: PromptContext,
    /// Tool definitions, or empty when [`Self::tools_ref`] is set.
    pub tools: Vec<ToolDefinition>,
    /// Optional reference to full tool definitions from an earlier prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_ref: Option<PromptToolsRef>,
    /// Provider-hosted tools selected once for this materialized prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosted_tools: Vec<HostedToolDefinition>,
    /// Currently selected model as `"provider/model_id"`.
    pub model: ModelId,
    /// Per-prompt model knobs (reasoning effort, output verbosity,
    /// thinking-summary mode). The harness stamps in its current
    /// selection on every prompt; backends pass each field through
    /// only when the provider advertises support for it.
    #[serde(default)]
    pub model_params: ModelParams,
    /// Whether tool calls are allowed on this turn. Defaults to
    /// `Auto`; the harness flips to `None` for non-tool extension
    /// side queries (e.g. idle-summary) so they cannot trigger
    /// destructive tools. Backends emit this as `tool_choice: "none"`
    /// on the upstream request body.
    #[serde(default, skip_serializing_if = "ToolChoice::is_default")]
    pub tool_choice: ToolChoice,
    /// Who asked for this prompt. Defaults to [`PromptOriginator::User`]
    /// for backward compatibility with old persisted events.
    #[serde(default)]
    pub originator: PromptOriginator,
    /// Echo of [`UiPromptSubmitted::ctx_id`] when this prompt was
    /// initiated by a UI submission. Tool-result follow-up
    /// `AgentPromptCreated` events for the same chain do not
    /// inherit it — only the first one does — so a correlator should
    /// capture the resulting [`Self::agent_prompt_id`] and track
    /// the rest of the chain by spid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx_id: Option<String>,
    /// Server-side context-management compaction request metadata for providers
    /// that support compaction. When present without a threshold, the provider
    /// should opt in to its server default behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<PromptCompactionContext>,
    /// Provider operation requested for this prompt.
    #[serde(default, skip_serializing_if = "PromptOperation::is_inference")]
    pub operation: PromptOperation,
}

impl AgentPromptCreated {
    /// Detects typed references in ordinary history and private summary
    /// continuations.
    #[must_use]
    pub fn has_image_references(&self) -> bool {
        self.context.has_image_references()
            || self.local_summary_continuation.iter().any(|step| {
                crate::context_items_have_image_references(&step.response.output_items)
                    || crate::context_items_have_image_references(&step.steer.items)
            })
    }

    /// Removes image bytes and fetchable keys from every owned prompt carrier.
    pub fn clear_provider_image_payloads(&mut self) {
        self.context.clear_provider_image_bytes();
        for step in &mut self.local_summary_continuation {
            crate::clear_context_items_provider_image_bytes(&mut step.response.output_items);
            crate::clear_context_items_provider_image_bytes(&mut step.steer.items);
        }
    }
}

/// Provider operation represented by an [`AgentPromptCreated`] work request.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptOperation {
    /// Produce a normal assistant response.
    #[default]
    Inference,
    /// Replace the model-visible transcript through a unary compact endpoint.
    StandaloneCompaction,
}

impl PromptOperation {
    /// Returns whether this is the default inference operation.
    #[must_use]
    pub const fn is_inference(&self) -> bool {
        matches!(self, Self::Inference)
    }
}

/// How one provider-declared wait call blocks.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolWaitMode {
    /// Wait for one exact declared call.
    Exact {
        /// Exact target call.
        target: ToolCallRef,
    },
    /// Wait transactionally for a bounded ordered set of exact declared calls.
    ExactAll {
        /// Exact target calls in provider request order.
        #[serde(deserialize_with = "deserialize_wait_all_targets")]
        targets: Vec<ToolCallRef>,
    },
    /// Exact target syntax was valid but no declared target call resolved.
    ExactUnresolved,
    /// Plural exact syntax was valid but the complete target set did not
    /// resolve.
    ExactAllUnresolved,
    /// Wait for the next retained background completion.
    NextBackground,
    /// Wait for activating input up to the effective runtime timeout.
    ActivatingInput {
        /// Clamped timeout used by the runtime.
        effective_timeout_minutes: u16,
    },
    /// Wait arguments were malformed and could not produce a runtime mode.
    InvalidArguments,
}

/// Content-free observation that the harness dispatched a declared call.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentToolDispatchObserved {
    /// Dispatched call.
    pub call: ToolCallRef,
}

/// Content-free observation that the harness decided a declared call continues
/// in the background.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentToolBackgroundedObserved {
    /// Call moved to background execution.
    pub call: ToolCallRef,
}

/// Content-free observation that the runtime recognized a successfully parsed
/// wait invocation before resolving it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentToolWaitObserved {
    /// Declared wait call.
    pub wait_call: ToolCallRef,
    /// Parsed wait mode.
    pub mode: ToolWaitMode,
}

/// Content-free observation that the runtime installed a waiter.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentToolWaitRegistered {
    /// Observation of the parsed wait invocation.
    pub wait_observation: ObservationId,
    /// Declared wait call.
    pub wait_call: ToolCallRef,
    /// Installed wait mode.
    pub mode: ToolWaitMode,
}

/// Classification of one queued activating input.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivationKind {
    /// Visible user input.
    VisibleUser,
    /// Inter-agent message.
    AgentMessage,
    /// Canonical external message.
    ExternalMessage,
    /// Harness-internal prompt.
    InternalPrompt,
    /// Timer wakeup.
    Timer,
    /// Watched-agent notification.
    WatchNotification,
    /// Loop guard wakeup.
    LoopGuard,
    /// Background completion notice.
    BackgroundCompletion,
    /// Other activating input.
    Other,
}

/// Content-free observation that activating input entered an agent queue.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentActivationQueued {
    /// Activating input class.
    pub kind: ActivationKind,
    /// Durable source observation, when one already exists.
    pub source_observation: Option<ObservationId>,
    /// Source call, when the activation came from tool work.
    pub source_call: Option<ToolCallRef>,
}

/// Phase of a source completion delivered by a wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSourcePhase {
    /// Source completed before background transition.
    Foreground,
    /// Source completed after background transition.
    Background,
}

/// Envelope applied by a wait around source-owned output.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutputEnvelope {
    /// Wait delivered source output unchanged.
    Identity,
    /// Wait added the original-tool-call-id header.
    OriginalToolCallIdHeader,
}

/// Maximum number of exact calls in one transactional plural wait.
pub const MAX_WAIT_ALL_MEMBERS: usize = 64;

/// One source completion delivered by a transactional plural wait.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WaitDeliveredSource {
    /// Exact source call.
    pub source_call: ToolCallRef,
    /// Canonical source terminal observation.
    pub source_terminal: ObservationId,
    /// Source terminal phase.
    pub source_phase: ToolSourcePhase,
    /// Wait envelope applied around source-owned output.
    pub envelope: ToolOutputEnvelope,
}

fn validate_wait_all_len<E>(len: usize) -> Result<(), E>
where
    E: path_serde_de::Error,
{
    if !(1..=MAX_WAIT_ALL_MEMBERS).contains(&len) {
        return Err(E::custom(format!(
            "plural wait members must contain 1..={MAX_WAIT_ALL_MEMBERS} entries"
        )));
    }
    Ok(())
}

fn deserialize_wait_all_targets<'de, D>(deserializer: D) -> Result<Vec<ToolCallRef>, D::Error>
where
    D: path_serde_de::Deserializer<'de>,
{
    let targets = Vec::<ToolCallRef>::deserialize(deserializer)?;
    validate_wait_all_len::<D::Error>(targets.len())?;
    let mut seen = HashSet::with_capacity(targets.len());
    if targets.iter().any(|target| !seen.insert(*target)) {
        return Err(path_serde_de::Error::custom(
            "plural wait targets must be distinct",
        ));
    }
    Ok(targets)
}

fn deserialize_wait_all_sources<'de, D>(
    deserializer: D,
) -> Result<Vec<WaitDeliveredSource>, D::Error>
where
    D: path_serde_de::Deserializer<'de>,
{
    let sources = Vec::<WaitDeliveredSource>::deserialize(deserializer)?;
    validate_wait_all_len::<D::Error>(sources.len())?;
    let mut seen = HashSet::with_capacity(sources.len());
    if sources
        .iter()
        .any(|source| !seen.insert(source.source_call))
    {
        return Err(path_serde_de::Error::custom(
            "plural wait delivered sources must be distinct",
        ));
    }
    Ok(sources)
}

/// Structured reason that a wait invocation was rejected.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitRejectionReason {
    /// Arguments were malformed.
    InvalidArguments,
    /// Exact target was unknown.
    UnknownTarget,
    /// An exact wait was already active.
    DuplicateExactWait,
    /// A next-background wait was already active.
    DuplicateAnyWait,
    /// An activating-input wait was already active.
    DuplicateInputWait,
    /// Target had already returned in the foreground.
    TargetReturnedForegroundBeforeWait,
    /// Retained completion was already consumed.
    ResultAlreadyConsumed,
    /// No background candidate exists.
    NoBackgroundCandidate,
}

/// Explicit runtime outcome of one wait invocation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ToolWaitOutcome {
    /// A source completion was delivered.
    CompletionDelivered {
        /// Source call.
        source_call: ToolCallRef,
        /// Canonical source terminal observation.
        source_terminal: ObservationId,
        /// Source terminal phase.
        source_phase: ToolSourcePhase,
        /// Wait envelope applied around source-owned output.
        envelope: ToolOutputEnvelope,
    },
    /// A bounded ordered set of source completions was delivered atomically.
    CompletionsDelivered {
        /// Delivered sources in provider request order.
        #[serde(deserialize_with = "deserialize_wait_all_sources")]
        sources: Vec<WaitDeliveredSource>,
    },
    /// Unrelated activating input interrupted the wait.
    InterruptedByActivation {
        /// Selected activation observation.
        activation: ObservationId,
    },
    /// Activating input satisfied an input wait.
    InputAvailable {
        /// Selected activation observation.
        activation: ObservationId,
    },
    /// Runtime deadline elapsed.
    TimedOut,
    /// Runtime rejected the invocation.
    Rejected {
        /// Structured rejection reason.
        reason: WaitRejectionReason,
    },
    /// Wait call was cancelled.
    Cancelled,
    /// Agent lifecycle ended before settlement.
    LifecycleAborted,
}

/// Content-free observation linking a wait terminal to runtime settlement.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentToolWaitSettled {
    /// Observation of the parsed wait invocation.
    pub wait_observation: ObservationId,
    /// Declared wait call.
    pub wait_call: ToolCallRef,
    /// Registration observation, absent for immediate settlement.
    pub registration: Option<ObservationId>,
    /// Canonical wait terminal observation.
    pub wait_terminal: ObservationId,
    /// Explicit settlement outcome.
    pub outcome: ToolWaitOutcome,
}

/// Content-free observation that an accepted cancel call targeted another call.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentToolCancellationRequested {
    /// Accepted cancel call.
    pub cancel_call: ToolCallRef,
    /// Target call.
    pub target_call: ToolCallRef,
}

/// Explicit cause assigned to a canonical terminal.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ToolTerminalCause {
    /// Normal completion.
    Completed,
    /// Tool-reported error.
    ToolError,
    /// Accepted cancellation caused the terminal.
    Cancellation {
        /// Cancellation-request observation.
        request: ObservationId,
    },
    /// Provider disconnected.
    ProviderDisconnected,
    /// Agent lifecycle teardown.
    LifecycleTeardown,
    /// Cold-restart repair.
    RestartRepair,
    /// Cause is unavailable.
    Unknown,
}

/// Content-free classification of one canonical call terminal.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentToolTerminalClassified {
    /// Terminal call.
    pub call: ToolCallRef,
    /// Canonical terminal observation.
    pub terminal: ObservationId,
    /// Explicit terminal cause.
    pub cause: ToolTerminalCause,
}

/// Durable, content-free fact that one provider prompt was materialized.
///
/// This mirrors the routing and provenance metadata from
/// [`AgentPromptCreated`] without carrying the materialized provider prompt
/// (`system_prompt`, context, or tool definitions). Consumers that only need to
/// track in-flight prompt state should subscribe to this event instead of
/// `agent.prompt_created`.
///
/// The harness commits this fact after the durable dispatch owner and before
/// the matching transient [`AgentPromptCreated`] provider work request.
/// Historical subscriber catch-up delivers it when selected, without recreating
/// provider work. Consumers tracking only current activity should select it
/// live.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentPromptStarted {
    /// Available compacted-prefix archive for this materialized inference.
    /// Presentation only; absence does not imply failed compaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_recall_blob: Option<crate::CompactionRecallBlob>,
    /// Prompt that was materialized; this does not assert provider receipt.
    pub agent_prompt_id: AgentPromptId,
    /// Agent transcript this prompt belongs to.
    pub agent_id: AgentId,
    /// Session where this request was first made.
    pub session_id: SessionId,
    /// Currently selected model as `"provider/model_id"`.
    pub model: ModelId,
    /// Captured model dispatch parameters, authoritative for historical
    /// accounting. `None` identifies a pre-accounting legacy fact.
    #[serde(default)]
    pub model_params: Option<ModelParams>,
    /// Owning ordinary outer turn; absent for standalone work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outer_turn_id: Option<AgentOuterTurnId>,
    /// Provider operation materialized for this dispatch.
    pub operation: PromptOperation,
    /// Who asked for this prompt.
    #[serde(default)]
    pub originator: PromptOriginator,
    /// Echo of [`UiPromptSubmitted::ctx_id`] when this prompt was initiated by
    /// a UI submission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx_id: Option<String>,
}

impl From<&AgentPromptCreated> for AgentPromptStarted {
    fn from(prompt: &AgentPromptCreated) -> Self {
        Self {
            compaction_recall_blob: None,
            agent_prompt_id: prompt.agent_prompt_id.clone(),
            agent_id: prompt.agent_id.clone(),
            session_id: prompt.session_id.clone(),
            model: prompt.model.clone(),
            model_params: Some(prompt.model_params),
            outer_turn_id: None,
            operation: prompt.operation,
            originator: prompt.originator.clone(),
            ctx_id: prompt.ctx_id.clone(),
        }
    }
}

/// Request metadata for provider/server-side context compaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PromptCompactionContext {
    /// Token threshold at which automatic server-side compaction should run.
    /// `None` means use the provider/server default behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_threshold: Option<crate::TokenCount>,
}

/// Why a prompt ended without a provider response being accepted.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPromptTerminationReason {
    /// A later prompt superseded this response before the harness accepted it.
    Stale,
    /// The harness cancelled or preempted the prompt.
    Canceled,
}

/// The harness ended a prompt without publishing `provider.response_finished`.
///
/// Marked ordinary inference owners persist this exact-prompt fact so canceled
/// or stale placement closes identically during cold replay. Other prompt
/// lifecycles may still publish it transiently. It never adds provider context.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentPromptTerminated {
    /// Agent whose prompt is no longer in flight.
    pub agent_id: AgentId,
    /// Prompt that is no longer in flight.
    pub agent_prompt_id: AgentPromptId,
    /// Why no provider response will be published for this prompt.
    pub reason: AgentPromptTerminationReason,
    /// Who asked for this prompt.
    #[serde(default)]
    pub originator: PromptOriginator,
    /// Harness-authored eager automatic-compaction authority selected while
    /// terminalizing this prompt without a provider response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_compaction_decision: Option<AutomaticCompactionDecision>,
}

/// Stage at which an accepted initial prompt failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPromptFailureStage {
    /// Harness-owned prompt preprocessing failed.
    Preprocessing,
    /// Canonical prompt submission failed before provider materialization.
    Submission,
    /// The accepted queued prompt was canceled or recalled.
    Canceled,
    /// Agent or session teardown discarded the accepted queued prompt.
    LifecycleTeardown,
}

impl AgentPromptFailureStage {
    /// Return the stable snake-case wire label for this failure stage.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Preprocessing => "preprocessing",
            Self::Submission => "submission",
            Self::Canceled => "canceled",
            Self::LifecycleTeardown => "lifecycle_teardown",
        }
    }
}

impl fmt::Display for AgentPromptFailureStage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Transient terminal failure for an accepted initial prompt that has not yet
/// produced an [`AgentPromptCreated`] identity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentPromptFailed {
    /// A separate recall owns queue removal and editor recovery.
    #[serde(default, skip_serializing_if = "is_false")]
    pub recalled: bool,
    /// Create request that introduced this initial prompt.
    pub request_id: String,
    /// Created agent that owns the prompt.
    pub agent_id: AgentId,
    /// Prompt-chain correlation copied from [`UiCreateAgent::ctx_id`].
    pub ctx_id: String,
    /// Lifecycle stage that failed.
    pub stage: AgentPromptFailureStage,
    /// Bounded, sanitized user-facing diagnostic.
    pub message: String,
}

/// Best-effort provider-side prompt-cache prewarm request.
///
/// Carries the same stable prefix fields as the first real
/// [`AgentPromptCreated`] but intentionally has no
/// [`AgentPromptId`], no user task prompt, and no
/// `previous_response_id`. Providers that support a non-generating
/// upstream call may send it; all others no-op.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentPromptPrewarmRequested {
    /// Agent whose prompt prefix should be warmed.
    pub agent_id: AgentId,
    pub session_id: SessionId,
    pub system_prompt: String,
    pub context: PromptContext,
    pub tools: Vec<ToolDefinition>,
    /// Provider-hosted definitions from the exact prefix being warmed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosted_tools: Vec<HostedToolDefinition>,
    /// Currently selected model as `"provider/model_id"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    /// Per-prompt model knobs, matching the first real prompt.
    #[serde(default)]
    pub model_params: ModelParams,
    /// Whether tool calls are allowed on the warmed prefix.
    #[serde(default, skip_serializing_if = "ToolChoice::is_default")]
    pub tool_choice: ToolChoice,
    /// Prompt provenance mirrored from the prompt being warmed. First-party
    /// ChatGPT/Codex cache routing is stable per target agent and ignores this
    /// field for cache-bucket selection.
    #[serde(default)]
    pub originator: PromptOriginator,
}

/// Harness-authored directed request for one bounded cache-refresh attempt.
///
/// This sensitive payload is point-to-point only. It must not be broadcast,
/// journaled, replayed, intercepted, or included in generic debug output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentCacheRefreshRequested {
    /// Unique process-local attempt identity.
    pub refresh_id: ProviderCacheRefreshId,
    /// Exact stable-prefix request previously sent on this Provider route.
    pub prompt: AgentPromptPrewarmRequested,
    /// Provider-side fail-safe deadline relative to receipt.
    pub stop_after_millis: NonZeroU32,
}

/// Why the harness invalidated an in-flight cache refresh.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderCacheRefreshCancelReason {
    /// A real prompt preempted speculative work.
    RealPrompt,
    /// The finite admission opportunity ended.
    WaitEnded,
    /// The exact monotonic stop elapsed.
    Deadline,
    /// Session identity changed.
    SessionChanged,
    /// Target agent unloaded.
    AgentUnloaded,
    /// Provider connection generation changed.
    ProviderRotated,
    /// Selected model changed.
    ModelChanged,
    /// Tool prefix changed.
    ToolsChanged,
    /// System prompt changed.
    SystemPromptChanged,
    /// Another Provider-visible prefix field changed.
    PrefixChanged,
    /// Published or operator policy changed.
    PolicyChanged,
    /// Harness shutdown began.
    Shutdown,
}

/// Harness-authored directed cancellation for one cache-refresh attempt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentCacheRefreshCancelRequested {
    /// Exact attempt to invalidate.
    pub refresh_id: ProviderCacheRefreshId,
    /// Closed invalidation cause.
    pub reason: ProviderCacheRefreshCancelReason,
}

/// Content-free terminal status reported by the exact Provider owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderCacheRefreshStatus {
    /// Prefix installation succeeded.
    Succeeded,
    /// Attempt failed without retry.
    Failed,
    /// Cooperative cancellation ended the attempt.
    Cancelled,
    /// Route cannot perform non-generating refresh.
    Unsupported,
    /// Provider fail-safe deadline elapsed.
    DeadlineExceeded,
}

/// Provider-authored terminal observation for a cache-refresh attempt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderCacheRefreshFinished {
    /// Exact attempt terminalized by its owning Provider.
    pub refresh_id: ProviderCacheRefreshId,
    /// Closed content-free outcome.
    pub status: ProviderCacheRefreshStatus,
}

// ---------------------------------------------------------------------------
// Provider execution payloads — reports and canonical harness facts
// ---------------------------------------------------------------------------

/// The provider accepted a prompt and began processing it.
///
/// Provider extensions submit this payload as
/// `provider.prompt_submitted_reported`; the harness publishes the validated
/// canonical `provider.prompt_submitted` fact.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderPromptSubmitted {
    /// Prompt id the provider accepted.
    pub agent_prompt_id: AgentPromptId,
    /// Echo of [`AgentPromptCreated::originator`]. UIs and other
    /// extensions filter on `originator.is_user()` so provider work for a side
    /// conversation doesn't trigger user-facing
    /// effects like clearing an idle deadline.
    #[serde(default)]
    pub originator: PromptOriginator,
}

/// The provider has newly appended displayable response output for a prompt.
///
/// Each update is a transient append-delta event. Providers send only newly
/// appended assistant/reasoning text in `deltas`; ordinary inference retains
/// its complete durable response in [`ProviderResponseFinished::output_items`].
/// Successful local-summary compaction instead consumes its private terminal
/// envelope into the canonical compaction replacement window. Some updates are
/// status- or compaction-only and therefore have empty `deltas`.
/// Provider extensions submit this payload as
/// `provider.response_updated_reported`; the harness publishes the validated
/// canonical `provider.response_updated` fact.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderResponseUpdated {
    /// Prompt id whose response changed.
    pub agent_prompt_id: AgentPromptId,
    /// Agent transcript this in-flight response belongs to.
    pub agent_id: AgentId,
    /// Newly appended displayable assistant/reasoning text chunks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deltas: Vec<ProviderResponseTextDelta>,
    /// Small provider-side compaction lifecycle/status snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<ProviderResponseCompactionUpdate>,
    /// Provider-authored transient status text, such as retry diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ProviderResponseStatusUpdate>,
    /// Public content-free response throughput sample for this prompt.
    ///
    /// Providers own the response byte counter because they observe upstream
    /// response bytes at the backend transport boundary. The harness validates
    /// prompt ownership and broadcasts this sample unchanged; UI clients render
    /// it directly from `provider.response_updated`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_stats: Option<ProviderResponseStats>,
    /// Echo of [`AgentPromptCreated::originator`]. UIs filter on
    /// `originator.is_user()` so the streaming text from a side
    /// conversation doesn't paint into the user's chat window.
    #[serde(default)]
    pub originator: PromptOriginator,
}

/// One prompt-local public throughput update, whose provider ownership is
/// specified by `SPEC-provider-response-streaming`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderResponseStats {
    /// Latest cumulative provider-response statistics sample for this prompt.
    pub current: ProviderResponseStatsSample,
    /// Previously emitted provider-response sample for this prompt.
    pub previous: ProviderResponseStatsSample,
    /// Elapsed time from finite-attempt backend dispatch until the first
    /// synchronously accepted semantic output, in microseconds.
    ///
    /// Absence means the provider does not support this observation or has not
    /// observed qualifying output yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_semantic_output_elapsed_micros: Option<u64>,
}

/// One provider-owned, prompt-local response throughput sample.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderResponseStatsSample {
    /// Monotonic content-free byte count of backend response bytes received for
    /// the current provider prompt before semantic parsing.
    pub response_bytes_received: u64,
    /// Monotonic elapsed time since backend request dispatch for this provider
    /// prompt, in microseconds.
    pub elapsed_micros: u64,
}

/// Newly appended displayable text in a provider response update.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderResponseTextDelta {
    /// The provider suppressed an oversized semantic update. This carries no
    /// text, but loss of its progress evidence must not authorize paid
    /// recovery.
    Suppressed,
    /// Assistant-authored message text appended to one provider output item.
    Message {
        /// Provider output index when available. Backends without native
        /// indices use their local live-output item order.
        output_index: u32,
        /// Newly appended assistant text.
        text: String,
        /// Optional assistant-message phase metadata.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<MessagePhase>,
    },
    /// Displayable reasoning text appended to one provider output item.
    ReasoningText {
        /// Provider output index when available.
        output_index: u32,
        /// Whether this is summary or full reasoning text.
        kind: ReasoningTextKind,
        /// Newly appended reasoning text.
        text: String,
    },
}

/// Provider-side compaction lifecycle/status carried by a transient update.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderResponseCompactionUpdate {
    /// Current compaction status.
    pub status: ProviderResponseCompactionStatus,
    /// Completed activity/work units in this attempt, when known. Units are
    /// backend-defined and must agree with `total`; this is not a percentage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<u64>,
    /// Expected total in the same units as `current`, independently optional.
    /// Omission means unknown, not zero. Neither field establishes completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Provider-reported input-token count for the compact request, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_input_tokens: Option<u64>,
    /// Provider-reported output tokens consumed by the compact request. This is
    /// display/accounting metadata only. Live updates may omit it and rely on
    /// final response metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_output_tokens: Option<u64>,
}

/// Status of provider-side compaction in a transient response update.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderResponseCompactionStatus {
    /// The provider has started compaction.
    Started,
    /// The provider finished compaction successfully.
    Completed,
}

/// Provider-authored transient status text for an in-flight response.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderResponseStatusUpdate {
    /// Human-readable status text to display while the provider continues work.
    pub text: String,
    /// Whether prior live assistant/reasoning deltas for this prompt should be
    /// hidden because the provider is retrying or otherwise replacing work.
    #[serde(default, skip_serializing_if = "is_false")]
    pub clear_response: bool,
    /// Structured retry facts. Raw provider diagnostics must never be placed
    /// here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<ProviderRetryStatus>,
    /// Optional provider-native tool lifecycle rendered separately from
    /// Tau-routed tool execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_tool: Option<ProviderNativeToolStatusUpdate>,
}

/// Transient lifecycle phase for one provider-executed native tool.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderNativeToolPhase {
    /// The provider began executing the native tool.
    Started,
    /// The provider completed the native tool successfully.
    Completed,
}

/// Typed transient presentation for one provider-executed native tool.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderNativeToolStatusUpdate {
    /// Stable provider-owned call identity within the prompt.
    pub call_id: String,
    /// Provider-visible native tool name.
    pub tool_name: ToolName,
    /// Generic model-independent display descriptor.
    pub display: ToolUseState,
    /// Current lifecycle phase.
    pub phase: ProviderNativeToolPhase,
}

/// The provider finished processing a prompt.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderStopReason {
    /// The model completed the turn without requesting any tool work.
    #[default]
    EndTurn,
    /// The model stopped because it emitted tool calls that Tau should run.
    ToolCalls,
    /// The response completed successfully but explicitly requests another
    /// sampling in the same outer turn, without synthetic user or tool input.
    Continue,
    /// The model stopped because the provider output-token cap was reached.
    Length,
    /// The turn ended with a provider/runtime error.
    Error,
    /// The provider aborted a tight exact streaming repetition.
    RepetitionDetected,
}

impl ProviderStopReason {
    #[must_use]
    pub const fn requests_tool_calls(self) -> bool {
        matches!(self, Self::ToolCalls)
    }
}

/// Machine-readable category for a terminal provider request failure.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderFailureKind {
    /// A completed response could not fit the applicable output envelope.
    OutputTooLarge,
    /// Exact stream repetition exhausted its bounded generation allowance.
    RepetitionDetected,
    /// The provider rejected the unchanged request because its context was too
    /// large.
    ContextWindowExceeded,
    /// A peer closed the WebSocket with code 1009 before semantic output.
    WebSocketMessageTooLarge,
    /// The selected encoded request exceeded the adapter's local byte limit.
    EncodedMessageTooLarge,
    /// The provider deterministically rejected the unchanged request for
    /// another reason.
    RequestRejected,
    /// Standalone compaction exhausted bounded transient retries without
    /// accepting semantic output in any failed attempt.
    TransientCompactionExhausted,
    /// A completed no-tool local summary contained only bounded private
    /// reasoning or empty text, with no publishable narrative. Not native
    /// compact output.
    LocalSummaryUnusable,
    /// A terminal provider failure without a more specific safe classification.
    Unknown,
}

impl ProviderFailureKind {
    /// Whether a no-output terminal can authorize capacity prefix retreat.
    /// Callers must separately validate operation, ownership and semantic
    /// progress.
    #[must_use]
    pub const fn is_capacity_rejection(self) -> bool {
        matches!(
            self,
            Self::ContextWindowExceeded
                | Self::WebSocketMessageTooLarge
                | Self::EncodedMessageTooLarge
        )
    }
}

/// Display-only provider failure evidence, never retry or recovery authority.
/// Unknown future wire values deliberately degrade to an unclassified failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorCategory {
    /// Network I/O or connection establishment failed.
    Transport,
    /// A transport or operation deadline expired.
    Timeout,
    /// Authentication or authorization failed.
    Authentication,
    /// A response violated the provider's wire or output contract.
    InvalidResponse,
    /// The provider rejected the request.
    RequestRejected,
    /// The provider rejected the prompt as invalid.
    InvalidPrompt,
    /// The model stopped before closing its thinking block.
    IncompleteThinking,
    /// The provider said it flagged the prompt under its usage policy.
    PromptFlagged,
    /// No more specific display-safe category is available.
    #[serde(other)]
    Unknown,
}

impl ProviderErrorCategory {
    /// Fixed safe text for human-facing diagnostics; never includes provider
    /// prose.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Transport => "transport/network failure",
            Self::Timeout => "request timed out",
            Self::Authentication => "authentication/authorization failure",
            Self::InvalidResponse => "invalid provider response",
            Self::RequestRejected => "provider rejected the request",
            Self::InvalidPrompt => "provider rejected the prompt as invalid",
            Self::IncompleteThinking => {
                "model stopped before closing its thinking block (incomplete_thinking)"
            }
            Self::PromptFlagged => "provider flagged prompt under its usage policy",
            Self::Unknown => "unclassified provider failure",
        }
    }
}

/// Content-free evidence captured when a provider rejects a prompt for context
/// length. This is durable diagnostic telemetry, not an automatic calibration
/// command: advertised limits and policy thresholds remain configuration-owned.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ContextLimitTelemetry {
    /// Provider-qualified model selected for the rejected prompt.
    pub model: ModelId,
    /// Operation rejected by the provider.
    pub operation: PromptOperation,
    /// Serialized transcript growth since the usage baseline. This byte count
    /// is intentionally not labeled or interpreted as provider tokens. It is
    /// absent when any suffix entry is not JSON-representable or the exact
    /// total cannot be represented.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_delta_bytes: Option<crate::ByteCount>,
    /// Effective legal input limit observed for this exact model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertised_context_window: Option<crate::TokenCount>,
    /// Provider-reported input usage attached to the rejection, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_input_tokens: Option<crate::TokenCount>,
    /// Explicit role/model compaction threshold active at dispatch, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_threshold: Option<crate::TokenCount>,
    /// Explicit compaction policy active for the role at dispatch.
    pub compaction_policy: ContextLimitCompactionPolicy,
    /// Whether all reactive-recovery gates were satisfied.
    pub recovery_eligible: bool,
    /// Harness recovery action chosen after validating operation, capability,
    /// policy, branch, and output-safety gates.
    pub action: ContextLimitAction,
    /// Bounded interpretation of the evidence.
    pub observation: ContextLimitObservation,
}

/// Bounded harness action associated with context-limit evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextLimitAction {
    /// No automatic recovery was authorized.
    Terminal,
    /// Exactly one reactive standalone compaction was durably planned.
    ReactiveCompactionPlanned,
}

/// Sanitized role compaction policy active at dispatch.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextLimitCompactionPolicy {
    /// Provider/model default threshold policy.
    ProviderDefault,
    /// Explicit configured threshold.
    Threshold,
    /// Automatic compaction disabled.
    Disabled,
}

/// Sanitized interpretation of one context-limit rejection.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextLimitObservation {
    /// Nonzero provider input usage was below the positive advertised window,
    /// indicating hidden overhead or provider/model limit drift.
    RejectedBelowAdvertisedLimit,
    /// Nonzero provider input usage reached or exceeded the positive advertised
    /// limit.
    RejectedAtOrAboveAdvertisedLimit,
    /// Provider input usage or advertised model-limit evidence was absent or
    /// zero.
    InsufficientEvidence,
}

/// Harness-authored durable disposition of a terminal provider response.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextRecoveryDisposition {
    /// No automatic context recovery was authorized.
    #[default]
    None,
    /// The matching rejected inference must be claimed by one standalone
    /// compaction transaction.
    ReactiveCompactionPlanned,
    /// Renewed capacity need stopped recursion because the preceding accepted
    /// replacement grew in the provider's ordinary-input byte encoding.
    CompactionGrowthStopped,
    /// A local, unsent oversized delivery authorized compaction. Its digest
    /// identifies effective ordinary input, not transport/attempt identity.
    #[serde(skip)]
    OversizedDeliveryCompactionPlanned([u8; 32]),
}

impl ContextRecoveryDisposition {
    /// Disposition visible to observers independently of private loop evidence.
    pub const fn without_delivery_digest(self) -> Self {
        match self {
            Self::OversizedDeliveryCompactionPlanned(_) => Self::ReactiveCompactionPlanned,
            other => other,
        }
    }
    /// Whether the failed inference owes a uniquely correlated compact start.
    pub fn plans_compaction(self) -> bool {
        matches!(
            self,
            Self::ReactiveCompactionPlanned | Self::OversizedDeliveryCompactionPlanned(_)
        )
    }
}

/// Harness-authored disposition for an output-length terminal.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum OutputLengthDisposition {
    /// The response does not own output-length continuation work.
    #[default]
    None,
    /// One replay-safe reasoning continuation must be claimed.
    ContinuationPlanned {
        /// Outer turn retained by the successor inference.
        outer_turn_id: AgentOuterTurnId,
        /// Pre-minted correlation for the successor inference.
        successor_agent_prompt_id: AgentPromptId,
        /// One-based continuation ordinal. The only valid value is one.
        ordinal: u8,
        /// Per-outer-turn continuation limit. The only valid value is one.
        limit: u8,
    },
    /// The reserved continuation reached a durable terminal.
    ContinuationTerminal {
        /// Outer turn retained from the source inference.
        outer_turn_id: AgentOuterTurnId,
        /// Length response that authorized this continuation.
        source_agent_prompt_id: AgentPromptId,
        /// One-based continuation ordinal. The only valid value is one.
        ordinal: u8,
        /// Semantic terminal outcome.
        outcome: OutputLengthContinuationOutcome,
        /// Whether replay may repair a missing settled outer-turn finish.
        outer_turn_finish_owed: bool,
    },
}

impl OutputLengthDisposition {
    fn is_none(value: &Self) -> bool {
        matches!(value, Self::None)
    }
}

/// Semantic outcome of a harness-owned output-length continuation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputLengthContinuationOutcome {
    /// A normal semantic response completed the continuation.
    Completed,
    /// The continuation also reached its output cap.
    Incomplete,
    /// The continuation failed before semantic completion.
    Failed,
    /// Cancellation terminated the continuation.
    Cancelled,
}

impl ContextRecoveryDisposition {
    fn is_none(value: &Self) -> bool {
        matches!(value, Self::None)
    }
}

impl ProviderFailureKind {
    /// Stable wire-compatible label used in safe presentation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RepetitionDetected => "repetition_detected",
            Self::TransientCompactionExhausted => "transient_compaction_exhausted",
            Self::LocalSummaryUnusable => "local_summary_unusable",
            Self::ContextWindowExceeded => "context_window_exceeded",
            Self::WebSocketMessageTooLarge => "websocket_message_too_large",
            Self::EncodedMessageTooLarge => "encoded_message_too_large",
            Self::OutputTooLarge => "output_too_large",
            Self::RequestRejected => "request_rejected",
            Self::Unknown => "unknown",
        }
    }
}

/// Finite one-based transport attempt that produced a terminal provider
/// response.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProviderAttempt(std::num::NonZeroU32);

impl ProviderAttempt {
    /// First finite transport attempt.
    pub const ONE: Self = Self(NonZeroU32::MIN);

    /// Creates a finite one-based transport attempt.
    #[must_use]
    pub const fn new(value: u32) -> Option<Self> {
        match NonZeroU32::new(value) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    /// Returns the one-based wire value.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0.get()
    }

    fn is_one(&self) -> bool {
        *self == Self::ONE
    }
}

impl Default for ProviderAttempt {
    fn default() -> Self {
        Self::ONE
    }
}

/// Closed usage observation for one canonical standalone backend attempt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status", content = "usage")]
pub enum StandaloneExecutionUsage {
    /// The provider supplied response-local token and cache counters.
    Known(ProviderTokenUsage),
    /// The provider supplied no usage counters for the backend attempt.
    Unknown,
}

/// Semantic disposition of the standalone output, independent of billing.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandaloneExecutionOutput {
    /// The output was accepted as a compaction replacement.
    Accepted,
    /// The output was rejected or the provider attempt failed.
    Rejected,
}

/// Whether an initial standalone accounting observation can receive one live
/// provider-terminal correction.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandaloneExecutionAccountingFinality {
    /// The initial observation is complete and cannot be corrected.
    Final,
    /// Local cancellation closed the attempt before provider usage arrived.
    AwaitingCancelledTerminal,
}

/// Durable canonical accounting for one standalone backend attempt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderStandaloneExecutionAccounted {
    /// Session whose live and restored ledgers own this attempt.
    pub session_id: SessionId,
    /// Agent whose standalone transaction dispatched the attempt.
    pub agent_id: AgentId,
    /// Provider prompt identifying the logical backend request.
    pub agent_prompt_id: AgentPromptId,
    /// Logical attempt 1..=65; paired with the prompt id for idempotency.
    pub logical_attempt: ProviderAttempt,
    /// Standalone compaction transaction that owns the prompt.
    pub transaction_id: CompactionTransactionId,
    /// Provider-qualified model captured by the transaction.
    pub model: ModelId,
    /// Backend observed on the terminal response, when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<ProviderBackend>,
    /// Explicit known-or-unknown normalized response usage.
    pub usage: StandaloneExecutionUsage,
    /// Harness-captured effective rates required for every dispatched attempt.
    pub estimated_api_cost_rates: Option<crate::EstimatedApiCostRates>,
    /// Harness-calculated response-local increment, present exactly for known
    /// usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_api_cost_increment: Option<crate::EstimatedApiCost>,
    /// Whether Tau accepted or rejected the provider's compaction output.
    pub output: StandaloneExecutionOutput,
    /// Whether one same-generation canceled terminal may correct this fact.
    pub finality: StandaloneExecutionAccountingFinality,
}

/// Final durable correction for one cancellation-time standalone observation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderStandaloneExecutionAccountingCorrected {
    /// Session whose live and restored ledgers own this attempt.
    pub session_id: SessionId,
    /// Agent whose standalone transaction dispatched the attempt.
    pub agent_id: AgentId,
    /// Provider prompt identifying the logical backend request.
    pub agent_prompt_id: AgentPromptId,
    /// Frozen logical attempt corrected by this terminal.
    pub logical_attempt: ProviderAttempt,
    /// Standalone compaction transaction that owns the prompt.
    pub transaction_id: CompactionTransactionId,
    /// Provider-qualified model captured by the transaction.
    pub model: ModelId,
    /// Backend observed on the late canceled terminal, when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<ProviderBackend>,
    /// Final known-or-unknown normalized response usage.
    pub usage: StandaloneExecutionUsage,
    /// Harness-captured effective rates, identical to the initial observation.
    pub estimated_api_cost_rates: Option<crate::EstimatedApiCostRates>,
    /// Exact response-local increment, present exactly for known usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_api_cost_increment: Option<crate::EstimatedApiCost>,
    /// Always rejected because local cancellation already owns the outcome.
    pub output: StandaloneExecutionOutput,
}

/// Provider-authored terminal observation, before harness correlation and
/// policy.
///
/// This retains the existing report wire shape, including untrusted legacy
/// policy fields which the harness clears and rederives. It deliberately has no
/// final-status decision: only the canonical response can carry that authority.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderResponseFinishedReport {
    /// Provider monotonic microseconds from first dispatch to first semantic
    /// output for this inference attempt, when observed. Accounting only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_to_first_semantic_us: Option<u64>,
    /// Optional provider-owned measurement of an accepted compact replacement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_input_bytes: Option<CompactionInputBytes>,
    /// Prompt whose provider execution ended.
    pub agent_prompt_id: AgentPromptId,
    /// Reported agent, validated against the live prompt owner.
    pub agent_id: AgentId,
    /// Provider output to normalize before canonical publication.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_items: Vec<ContextItem>,
    /// Provider's reason for ending this inference.
    pub stop_reason: ProviderStopReason,
    /// Display-only error detail, never assistant prompt content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Typed provider failure category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<ProviderFailureKind>,
    /// Optional display-only evidence. It grants no retry or recovery
    /// authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_category: Option<ProviderErrorCategory>,
    /// Untrusted telemetry claim, cleared and rederived by the harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_limit_telemetry: Option<ContextLimitTelemetry>,
    /// Untrusted recovery claim, cleared and rederived by the harness.
    #[serde(default, skip_serializing_if = "ContextRecoveryDisposition::is_none")]
    pub recovery_disposition: ContextRecoveryDisposition,
    /// Untrusted continuation claim, cleared and rederived by the harness.
    #[serde(default, skip_serializing_if = "OutputLengthDisposition::is_none")]
    pub output_length_disposition: OutputLengthDisposition,
    /// Untrusted transport-attempt claim, rederived by the harness.
    #[serde(default, skip_serializing_if = "ProviderAttempt::is_one")]
    pub provider_attempt: ProviderAttempt,
    /// Untrusted compaction claim, cleared and rederived by the harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_compaction_decision: Option<AutomaticCompactionDecision>,
    /// Echo of the submitted prompt's originator.
    #[serde(default)]
    pub originator: PromptOriginator,
    /// Response-local provider usage, when observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ProviderTokenUsage>,
    /// Untrusted price claim, cleared and rederived by the harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_api_cost_rates: Option<crate::EstimatedApiCostRates>,
    /// Untrusted cost claim, cleared and rederived by the harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_api_cost_increment: Option<crate::EstimatedApiCost>,
    /// Observed compact-request input count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_original_input_tokens: Option<u64>,
    /// Observed compact-request output count, not scheduling authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_output_tokens: Option<u64>,
    /// Backend and transport which handled the inference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<ProviderBackend>,
    /// Backend response identifier, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_response_id: Option<String>,
    /// Response-local WebSocket pool counters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_pool_delta: Option<WsPoolDelta>,
}

impl ProviderResponseFinishedReport {
    /// Discard output and transport metadata, never the attempt or its
    /// response-local billable counters. The harness owns model attribution,
    /// cumulative totals and pricing.
    pub fn discard_oversized_output(&mut self) {
        self.output_items.clear();
        self.stop_reason = ProviderStopReason::Error;
        self.error = Some("Provider output was too large to deliver.".to_owned());
        self.failure_kind = Some(ProviderFailureKind::OutputTooLarge);
        self.error_category = None;
        self.context_limit_telemetry = None;
        self.recovery_disposition = ContextRecoveryDisposition::None;
        self.output_length_disposition = OutputLengthDisposition::None;
        self.automatic_compaction_decision = None;
        self.estimated_api_cost_rates = None;
        self.estimated_api_cost_increment = None;
        self.compaction_original_input_tokens = None;
        self.compaction_output_tokens = None;
        self.compaction_input_bytes = None;
        self.backend = None;
        self.provider_response_id = None;
        self.ws_pool_delta = None;
        if let Some(usage) = &mut self.usage {
            usage.model = None;
        }
    }

    /// Move an observation into the harness terminal pipeline without cloning
    /// provider output. The caller supplies policy authority, never the report.
    #[must_use]
    pub fn into_canonical(
        self,
        final_status_disposition: FinalStatusDisposition,
    ) -> ProviderResponseFinished {
        ProviderResponseFinished {
            dispatch_to_first_semantic_us: self.dispatch_to_first_semantic_us,
            interrupted_retry: false,
            accepted_trailer_text: Vec::new(),
            full_tool_call_displays: Vec::new(),
            streamed_tool_items: Vec::new(),
            final_status_disposition,
            agent_prompt_id: self.agent_prompt_id,
            agent_id: self.agent_id,
            output_items: self.output_items,
            stop_reason: self.stop_reason,
            error: self.error,
            failure_kind: self.failure_kind,
            error_category: self.error_category,
            context_limit_telemetry: self.context_limit_telemetry,
            recovery_disposition: self.recovery_disposition,
            output_length_disposition: self.output_length_disposition,
            provider_attempt: self.provider_attempt,
            automatic_compaction_decision: self.automatic_compaction_decision,
            originator: self.originator,
            usage: self.usage,
            estimated_api_cost_rates: self.estimated_api_cost_rates,
            estimated_api_cost_increment: self.estimated_api_cost_increment,
            compaction_original_input_tokens: self.compaction_original_input_tokens,
            compaction_output_tokens: self.compaction_output_tokens,
            compaction_input_bytes: self.compaction_input_bytes,
            backend: self.backend,
            provider_response_id: self.provider_response_id,
            ws_pool_delta: self.ws_pool_delta,
        }
    }
}

impl From<ProviderResponseFinished> for ProviderResponseFinishedReport {
    fn from(response: ProviderResponseFinished) -> Self {
        Self {
            agent_prompt_id: response.agent_prompt_id,
            agent_id: response.agent_id,
            output_items: response.output_items,
            stop_reason: response.stop_reason,
            error: response.error,
            failure_kind: response.failure_kind,
            error_category: response.error_category,
            context_limit_telemetry: response.context_limit_telemetry,
            recovery_disposition: response.recovery_disposition.without_delivery_digest(),
            output_length_disposition: response.output_length_disposition,
            provider_attempt: response.provider_attempt,
            automatic_compaction_decision: response.automatic_compaction_decision,
            originator: response.originator,
            usage: response.usage,
            estimated_api_cost_rates: response.estimated_api_cost_rates,
            estimated_api_cost_increment: response.estimated_api_cost_increment,
            compaction_original_input_tokens: response.compaction_original_input_tokens,
            compaction_output_tokens: response.compaction_output_tokens,
            compaction_input_bytes: response.compaction_input_bytes,
            backend: response.backend,
            provider_response_id: response.provider_response_id,
            ws_pool_delta: response.ws_pool_delta,
            dispatch_to_first_semantic_us: response.dispatch_to_first_semantic_us,
        }
    }
}

/// Content-free comparison using the provider's ordinary full-history
/// input-array encoding on both sides, excluding the compact trigger and
/// unchanged controls.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CompactionInputBytes {
    /// Encoded bytes of exactly the replaced prefix.
    pub before: u64,
    /// Encoded bytes of exactly the accepted replacement.
    pub after: u64,
}

impl CompactionInputBytes {
    /// Strict growth blocks another automatically needed compaction, not this
    /// accepted replacement. Equality deliberately does not count as growth.
    #[must_use]
    pub const fn grew(self) -> bool {
        self.after > self.before
    }
}

/// Harness decision whether the final-status guard withheld this response.
///
/// Acceptance only excludes a status challenge; startup, tools, recovery, and
/// outstanding-input checks still determine whether delegated work completed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinalStatusDisposition {
    /// The status guard did not withhold this response.
    Accepted,
    /// This durable candidate must not prove delegated completion.
    Challenged,
}

/// Presentation-only invocation data for one provider output item.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FullToolCallDisplay {
    /// Index of the corresponding tool call in the provider terminal's output.
    pub item_index: u32,
    /// Short invocation label shown next to the tool name.
    pub label: String,
    /// For structured arguments, selects the text to display below the row.
    /// Raw text arguments can be displayed directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_argument: Option<String>,
}

/// Harness-canonical `provider.response_finished` fact.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderResponseFinished {
    /// Harness-authored invocation displays shown only in full tool mode.
    /// Entries are ordered by increasing output item index. Source text
    /// remains in the corresponding call rather than being repeated here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub full_tool_call_displays: Vec<FullToolCallDisplay>,
    /// Provider monotonic microseconds from first dispatch to first semantic
    /// output for this inference attempt, when observed. Accounting only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_to_first_semantic_us: Option<u64>,
    /// Harness-owned text omitted from the human transcript. Restore these
    /// fragments when materializing provider history, never as live actions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted_trailer_text: Vec<crate::response_trailer::OmittedText>,
    /// Harness-owned output policy frozen from tool specs and explicit
    /// Python exec monitor options. Indices identify calls in `output_items`,
    /// in strictly increasing order. This policy remains authoritative for
    /// silent calls and restart repair; later registry changes cannot alter
    /// it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub streamed_tool_items: Vec<u32>,
    /// Optional ordinary-input byte comparison for an accepted compact result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_input_bytes: Option<CompactionInputBytes>,
    /// Harness-only recovery obligation for eligible inference interrupted
    /// by restart. No provider output or accounting is inferred. The exact
    /// checkpoint remains owed until a fresh checkpoint claims its activation.
    #[serde(default, skip_serializing_if = "is_false")]
    pub interrupted_retry: bool,
    /// Harness-authored status-guard decision fixed before canonical
    /// publication. Required even on historical records: missing authority
    /// is not recoverable from status reports, current tools, or later
    /// continuation events.
    pub final_status_disposition: FinalStatusDisposition,
    /// Prompt id the provider finished.
    pub agent_prompt_id: AgentPromptId,
    /// Agent transcript this response belongs to.
    pub agent_id: AgentId,
    /// Final provider output, including assistant messages, reasoning,
    /// compaction payloads, and/or requested tool calls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_items: Vec<ContextItem>,
    /// Why the provider stopped this turn.
    pub stop_reason: ProviderStopReason,
    /// Human-readable provider/runtime error detail for clients to display.
    /// This is not assistant output and must not be replayed into future
    /// provider prompts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Typed terminal failure category, independent of display-oriented error
    /// prose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<ProviderFailureKind>,
    /// Optional display-only evidence. It grants no retry or recovery
    /// authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_category: Option<ProviderErrorCategory>,
    /// Sanitized harness-authored context-limit diagnostic on canonical
    /// responses. Reports may carry an untrusted value, which the terminal
    /// pipeline discards and rederives before canonical publication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_limit_telemetry: Option<ContextLimitTelemetry>,
    /// Harness-authored recovery decision on canonical responses. Provider
    /// reports may carry an untrusted value, which the terminal pipeline
    /// discards and rederives before canonical publication.
    #[serde(flatten, with = "canonical_recovery_fields")]
    pub recovery_disposition: ContextRecoveryDisposition,
    /// Harness-owned output-length continuation decision. Provider reports may
    /// carry an untrusted value, which the terminal pipeline clears and
    /// rederives before canonical publication.
    #[serde(default, skip_serializing_if = "OutputLengthDisposition::is_none")]
    pub output_length_disposition: OutputLengthDisposition,
    /// Harness-authored finite transport attempt that produced this terminal
    /// response. Provider reports may carry an untrusted value, which the
    /// terminal pipeline clears and rederives before canonical publication.
    ///
    /// This is independent of an output-length continuation ordinal.
    #[serde(default, skip_serializing_if = "ProviderAttempt::is_one")]
    pub provider_attempt: ProviderAttempt,
    /// Harness-authored automatic-compaction authority selected at this exact
    /// canonical terminal boundary. Provider reports may carry an untrusted
    /// value, which the terminal pipeline clears and rederives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_compaction_decision: Option<AutomaticCompactionDecision>,
    /// Echo of [`AgentPromptCreated::originator`]. The provider must
    /// copy this from the prompt; the harness routes the response
    /// based on it.
    #[serde(default)]
    pub originator: PromptOriginator,
    /// Provider-reported usage for this response, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ProviderTokenUsage>,
    /// Harness-captured effective price rates for this accepted response.
    /// Missing when accepted provider usage is unavailable; providers never
    /// author this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_api_cost_rates: Option<crate::EstimatedApiCostRates>,
    /// Harness-calculated cost from this response's local usage counters.
    /// Missing when accepted provider usage is unavailable. A calculated zero
    /// remains present as zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_api_cost_increment: Option<crate::EstimatedApiCost>,
    /// Provider-reported input-token count for this compact request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_original_input_tokens: Option<u64>,
    /// Provider-reported output-token count for this compact request. This is
    /// display/accounting metadata, not future scheduling authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_output_tokens: Option<u64>,
    /// Which LLM backend handled this turn. Recorded once per turn
    /// (instead of in a trace line) so offline inspection of the
    /// event log can correlate cache-miss / retry patterns with the
    /// backend that produced them — e.g. distinguishing OpenAI
    /// public-API behavior from the ChatGPT Codex Responses backend.
    /// `None` for turns that never reached a backend (e.g. an
    /// provider-side resolution failure or the in-process echo provider).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<ProviderBackend>,
    /// Provider-supplied response id for this turn, when the backend
    /// exposed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_response_id: Option<String>,
    /// Per-turn delta of the provider's Codex WS pool counters. `Some(_)`
    /// is used when a Responses backend can report WebSocket pool stats for
    /// the turn. `None` for Chat Completions, Responses configs that do not
    /// use WebSocket, and turns that fail before a WebSocket pool delta can be
    /// computed. Transport selection is recorded separately in
    /// `ProviderBackend::transport`; WebSocket-capable configs must not be
    /// silently or permanently flipped to HTTP/SSE after WebSocket failures.
    /// Lets offline analysis attribute a low `cached_tokens` to a chain-strip
    /// event (the Codex chain cache is connection-local; a fresh socket or a
    /// silent reconnect drops the in-request `previous_response_id`,
    /// collapsing `cached_tokens` to the static system+tools baseline).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_pool_delta: Option<WsPoolDelta>,
}

impl ProviderResponseFinished {
    /// Classify a canonical output-free standalone rejection that must commit
    /// before its failure and any strict-prefix successor. Callers must
    /// separately establish standalone ownership; this method grants no
    /// inference authority.
    #[must_use]
    pub fn standalone_rejection_reason(&self) -> Option<StandaloneCompactionFailureReason> {
        if self.stop_reason != ProviderStopReason::Error || !self.output_items.is_empty() {
            return None;
        }
        match self.failure_kind? {
            ProviderFailureKind::ContextWindowExceeded => {
                Some(StandaloneCompactionFailureReason::ContextWindowExceeded)
            }
            ProviderFailureKind::WebSocketMessageTooLarge
            | ProviderFailureKind::EncodedMessageTooLarge => {
                Some(StandaloneCompactionFailureReason::MessageTooLarge)
            }
            ProviderFailureKind::LocalSummaryUnusable
                if self.backend.as_ref().is_some_and(|backend| {
                    matches!(
                        backend.kind,
                        ProviderBackendKind::ChatCompletions
                            | ProviderBackendKind::PublicResponses
                            | ProviderBackendKind::Responses
                    )
                }) =>
            {
                Some(StandaloneCompactionFailureReason::LocalSummaryUnusable)
            }
            _ => None,
        }
    }

    /// Returns whether this terminal contains only the provider-native
    /// reasoning representation that its backend can replay losslessly.
    #[must_use]
    pub fn has_replay_safe_reasoning_only_output(&self) -> bool {
        let Some(backend) = self.backend.as_ref() else {
            return false;
        };
        let mut has_authoritative_reasoning = false;
        let only_reasoning = self
            .output_items
            .iter()
            .all(|item| match (backend.kind, item) {
                (ProviderBackendKind::PublicResponses, ContextItem::Reasoning(reasoning)) => {
                    let valid = public_responses_plain_reasoning_is_replayable(reasoning);
                    has_authoritative_reasoning |= valid;
                    valid
                }
                (
                    ProviderBackendKind::PublicResponses,
                    ContextItem::ReasoningText(crate::ReasoningTextItem {
                        kind: crate::ReasoningTextKind::Full,
                        text,
                    }),
                ) => !text.is_empty(),
                (
                    ProviderBackendKind::ChatCompletions,
                    ContextItem::ReasoningText(crate::ReasoningTextItem {
                        kind: crate::ReasoningTextKind::Full,
                        text,
                    }),
                ) => {
                    has_authoritative_reasoning |= !text.is_empty();
                    !text.is_empty()
                }
                (
                    ProviderBackendKind::ChatCompletions | ProviderBackendKind::Responses,
                    ContextItem::Message(_)
                    | ContextItem::ToolCall(_)
                    | ContextItem::ToolResult(_)
                    | ContextItem::Reasoning(_)
                    | ContextItem::ReasoningText(_)
                    | ContextItem::Compaction(_)
                    | ContextItem::CompactionTrigger
                    | ContextItem::LocalCompactionNarrative(_)
                    | ContextItem::UnknownProviderItem(_),
                )
                | (
                    ProviderBackendKind::PublicResponses,
                    ContextItem::Message(_)
                    | ContextItem::ToolCall(_)
                    | ContextItem::ToolResult(_)
                    | ContextItem::ReasoningText(_)
                    | ContextItem::Compaction(_)
                    | ContextItem::CompactionTrigger
                    | ContextItem::LocalCompactionNarrative(_)
                    | ContextItem::UnknownProviderItem(_),
                ) => false,
            });
        only_reasoning && has_authoritative_reasoning
    }
}

/// Mirrors the public Responses adapter's durable plain-reasoning replay
/// contract without granting authority to encrypted or summary-only items.
fn public_responses_plain_reasoning_is_replayable(item: &crate::OpaqueProviderItem) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(item.raw_json()) else {
        return false;
    };
    value.get("type").and_then(serde_json::Value::as_str) == Some("reasoning")
        && value.get("encrypted_content").is_none()
        && value.get("id").is_none_or(serde_json::Value::is_string)
        && value.get("summary").is_none_or(
            |summary| matches!(summary, serde_json::Value::Array(parts) if parts.is_empty()),
        )
        && value
            .get("content")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|parts| {
                !parts.is_empty()
                    && parts.iter().all(|part| {
                        part.get("type").and_then(serde_json::Value::as_str)
                            == Some("reasoning_text")
                            && part.get("text").is_some_and(serde_json::Value::is_string)
                    })
            })
}

/// Bounded durable authority for one coalesced eager automatic compaction.
///
/// A canonical response's resulting assistant node, or a canceled prompt
/// terminal's durable parent, supplies the immutable cut. Rule labels and the
/// agent's general work-status state are deliberately not durable.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AutomaticCompactionDecision {
    /// Identity later claimed by the matching standalone transaction.
    pub transaction_id: CompactionTransactionId,
    /// Outer turn whose finish makes this decision runnable.
    pub outer_turn_id: AgentOuterTurnId,
    /// Provider-qualified model resolved while finalizing the terminal.
    pub model: ModelId,
    /// Lowest resolved threshold among all matching named policies.
    pub threshold: crate::TokenCount,
    /// Replay-verifiable provider observation that crossed this threshold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<ProactiveCompactionEvidence>,
}

/// Source of one exact proactive compaction threshold.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum CompactionThresholdSource {
    /// Threshold published by the selected provider model.
    ProviderDefault,
    /// Legacy role-wide explicit threshold.
    RoleThreshold,
    /// Named automatic-compaction policy.
    NamedPolicy {
        /// Configured policy name used to resolve the threshold.
        name: String,
    },
    /// Coalesced exact named policies evaluated at one scheduling point.
    NamedPolicies {
        /// Configured policy names in deterministic role order.
        names: Vec<String>,
    },
}

/// Exact ordinary provider-input observation claimed by proactive compaction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProactiveCompactionEvidence {
    /// Ordinary provider prompt whose accepted usage supplied the count.
    pub provider_prompt_id: AgentPromptId,
    /// Nonzero provider-reported ordinary request input.
    pub provider_input_tokens: crate::TokenCount,
    /// Exact configured threshold crossed by the observation.
    pub threshold: crate::TokenCount,
    /// Configuration seam that supplied the threshold.
    pub threshold_source: CompactionThresholdSource,
}

/// Per-turn delta of the provider's Codex WebSocket pool counters. The
/// counters are monotonic-since-process-start in the provider; the harness
/// records the *delta* incurred by a single turn so offline analysis can
/// attribute cache misses to WS-layer events.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsPoolDelta {
    /// Fresh sockets opened this turn. Counts every reason: cold
    /// pool, server-age purge, bearer rotation, silent-reconnect
    /// recovery.
    pub upgrades: u32,
    /// Cached sockets that died mid-turn and triggered the silent
    /// reopen-and-replay-without-chain-id recovery this turn.
    pub silent_reconnects: u32,
}

/// Cache diagnostic payload submitted as
/// `provider.cache_miss_diagnostic_reported` and republished canonically by the
/// harness after prompt-owner validation.
///
/// Diagnostic emitted when a prompt with a previous provider response reports
/// unexpectedly low provider cache reuse. Provider extensions derive it from
/// the original [`AgentPromptCreated`] plus final [`ProviderResponseFinished`]
/// token usage and the harness accepts it only from the provider that owns the
/// prompt. Offline analysis can use it to spot suspicious cache misses and then
/// inspect the dumped provider request JSON for exact wire details.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderCacheMissDiagnostic {
    /// Prompt id whose cache behavior looked unexpectedly low.
    pub agent_prompt_id: AgentPromptId,
    /// Currently selected model as `"provider/model_id"`.
    pub model: ModelId,
    /// Prompt originator copied from the finished provider response.
    #[serde(default)]
    pub originator: PromptOriginator,
    /// Tool-choice mode used by the request that produced this diagnostic.
    #[serde(default, skip_serializing_if = "ToolChoice::is_default")]
    pub tool_choice: ToolChoice,
    /// WebSocket-pool turn delta, when the backend can report one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_pool_delta: Option<WsPoolDelta>,
    /// Input tokens reported by the current response.
    pub input_tokens: u64,
    /// Provider-cache-hit input tokens reported by the current response.
    pub cached_tokens: u64,
    /// Input tokens reported by the previous chained response.
    pub previous_input_tokens: u64,
    /// Estimated cacheable prefix tokens after correcting for request growth.
    pub cacheable_input_tokens: u64,
    /// Corrected cache-hit ratio for the cacheable prefix.
    pub corrected_cache_efficiency: f32,
}

/// Identifies the LLM backend that handled an
/// [`ProviderResponseFinished`].
///
/// Kind discriminates Chat Completions, generic public full-replay Responses,
/// and private ChatGPT/Codex Responses. `base_url` pins down the specific
/// configured endpoint within that family for offline cache and rate-limit
/// analysis.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderBackend {
    /// Provider API family used for the turn.
    pub kind: ProviderBackendKind,
    /// Base URL or origin of the upstream provider endpoint.
    pub base_url: String,
    /// Wire transport the turn was sent over. Defaults to
    /// `HttpSse` for backwards compatibility with sessions recorded
    /// before this field existed.
    #[serde(default)]
    pub transport: ProviderBackendTransport,
    /// The backend retried a rejected `previous_response_id` as a full replay.
    /// Surfaced here so the harness and offline tools can tell a successful
    /// response still paid the stale-chain recovery cost.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stale_chain_fallback: bool,
}

/// The provider protocol and replay family an [`ProviderBackend`] talks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderBackendKind {
    ChatCompletions,
    /// Generic public Responses API with full local transcript replay.
    PublicResponses,
    /// Private ChatGPT/Codex Responses API.
    Responses,
}

/// Transport the provider used to deliver one turn. `HttpSse` covers
/// both the Chat Completions path and the HTTP+SSE Responses path
/// (kind discriminates which API); `Websocket` is the Codex
/// Responses persistent-WS path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderBackendTransport {
    /// One-shot HTTP request with Server-Sent Events streaming.
    /// Default — covers Chat Completions and Responses endpoints that do not
    /// use WebSocket.
    #[default]
    HttpSse,
    /// Persistent WebSocket. Only Codex Responses today.
    Websocket,
}

// ---------------------------------------------------------------------------
// Top-level event envelope
// ---------------------------------------------------------------------------

/// Top-level event envelope used on the wire.
///
/// When adding, renaming, or changing default durability for an event, update
/// `docs/events.md` in the same change so extension authors do not learn a
/// stale wire contract.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "payload")]
pub enum Event {
    // Tools
    #[serde(rename = "tool.registration_declared")]
    ToolRegistrationDeclared(ToolRegistrationDeclared),
    #[serde(rename = "tool.unregistration_declared")]
    ToolUnregistrationDeclared(ToolUnregistrationDeclared),
    #[serde(rename = "tool.register")]
    ToolRegister(ToolRegister),
    #[serde(rename = "tool.unregister")]
    ToolUnregister(ToolUnregister),
    #[serde(rename = "tool.request")]
    ToolRequest(ToolRequest),
    #[serde(rename = "tool.started")]
    ToolStarted(ToolStarted),
    #[serde(rename = "tool.rejected")]
    ToolRejected(ToolRejected),
    /// Peer-authored successful completion awaiting routed-call validation.
    #[serde(rename = "tool.result_reported")]
    ToolResultReported(ToolResult),
    /// Harness-authored canonical successful completion.
    #[serde(rename = "tool.result")]
    ToolResult(ToolResult),
    /// Harness-authored payload-free presentation for UI consumers.
    #[serde(rename = "tool.result_display")]
    ToolResultDisplay(ToolResultDisplay),
    /// Peer-authored failed completion awaiting routed-call validation.
    #[serde(rename = "tool.error_reported")]
    ToolErrorReported(ToolError),
    /// Harness-authored canonical failed completion.
    #[serde(rename = "tool.error")]
    ToolError(ToolError),
    #[serde(rename = "tool.background_result")]
    ToolBackgroundResult(ToolBackgroundResult),
    /// Payload-free presentation of a committed background result.
    #[serde(rename = "tool.background_result_display")]
    ToolBackgroundResultDisplay(ToolBackgroundResultDisplay),
    #[serde(rename = "tool.background_error")]
    ToolBackgroundError(ToolBackgroundError),
    /// Peer-authored observation awaiting routed-call validation.
    #[serde(rename = "tool.progress_reported")]
    ToolProgressReported(ToolProgress),
    /// Configured producer's bounded nonterminal output observation.
    #[serde(rename = "tool.output_reported")]
    ToolOutputReported(crate::ToolOutputReport),
    /// Accepted ordered output; does not settle the logical invocation.
    #[serde(rename = "tool.output_updated")]
    ToolOutputUpdated(crate::ToolOutputUpdate),
    /// Harness-authored canonical progress fact.
    #[serde(rename = "tool.progress")]
    ToolProgress(ToolProgress),
    #[serde(rename = "tool.cancel_request")]
    ToolCancelRequest(ToolCancelRequest),
    /// Informational only; the harness alone owns the cancellation timer.
    #[serde(rename = "tool.cancellation_scheduled")]
    ToolCancellationScheduled(ToolCancellationScheduled),
    /// Peer-authored cancellation awaiting routed-call validation.
    #[serde(rename = "tool.cancelled_reported")]
    ToolCancelledReported(ToolCancelled),
    /// Harness-authored canonical foreground cancellation.
    #[serde(rename = "tool.cancelled")]
    ToolCancelled(ToolCancelled),
    // Extension-provided UI actions
    /// Peer-authored complete Action schema snapshot.
    #[serde(rename = "action.schema_declared")]
    ActionSchemaDeclared(ActionSchemaDeclared),
    /// Harness-authored canonical current Action schema.
    #[serde(rename = "action.schema_published")]
    ActionSchemaPublished(ActionSchemaPublished),
    #[serde(rename = "action.invoke")]
    ActionInvoke(ActionInvoke),
    /// Peer-authored successful outcome awaiting exact invocation correlation.
    #[serde(rename = "action.result_reported")]
    ActionResultReported(ActionResult),
    /// Harness-authored canonical successful outcome.
    #[serde(rename = "action.result")]
    ActionResult(ActionResult),
    /// Peer-authored failed outcome awaiting exact invocation correlation.
    #[serde(rename = "action.error_reported")]
    ActionErrorReported(ActionError),
    /// Harness-authored canonical failed outcome.
    #[serde(rename = "action.error")]
    ActionError(ActionError),

    // Harness-authored canonical external-message facts
    #[serde(rename = "message.delivered")]
    MessageDelivered(MessageDelivered),
    #[serde(rename = "message.edited")]
    MessageEdited(MessageEdited),
    #[serde(rename = "message.deleted")]
    MessageDeleted(MessageDeleted),
    #[serde(rename = "message.moved")]
    MessageMoved(MessageMoved),
    #[serde(rename = "message.reaction_added")]
    MessageReactionAdded(MessageReactionAdded),
    #[serde(rename = "message.reaction_removed")]
    MessageReactionRemoved(MessageReactionRemoved),
    #[serde(rename = "message.sent")]
    MessageSent(MessageSent),

    // Extension-published external-message reports
    #[serde(rename = "message.delivered_reported")]
    MessageDeliveredReported(MessageDelivered<crate::RawMessagePublisherId>),
    #[serde(rename = "message.edited_reported")]
    MessageEditedReported(MessageEdited<crate::RawMessagePublisherId>),
    #[serde(rename = "message.deleted_reported")]
    MessageDeletedReported(MessageDeleted<crate::RawMessagePublisherId>),
    #[serde(rename = "message.moved_reported")]
    MessageMovedReported(MessageMoved<crate::RawMessagePublisherId>),
    #[serde(rename = "message.reaction_added_reported")]
    MessageReactionAddedReported(MessageReactionAdded<crate::RawMessagePublisherId>),
    #[serde(rename = "message.reaction_removed_reported")]
    MessageReactionRemovedReported(MessageReactionRemoved<crate::RawMessagePublisherId>),
    #[serde(rename = "message.sent_reported")]
    MessageSentReported(MessageSent<crate::RawMessagePublisherId>),

    // Extension supervision
    #[serde(rename = "extension.starting")]
    ExtensionStarting(ExtensionStarting),
    #[serde(rename = "extension.ready")]
    ExtensionReady(ExtensionReady),
    #[serde(rename = "extension.exited")]
    ExtensionExited(ExtensionExited),
    #[serde(rename = "extension.restarting")]
    ExtensionRestarting(ExtensionRestarting),
    #[serde(rename = "extension.session_discovery_snapshot_declared")]
    ExtensionSessionDiscoverySnapshotDeclared(ExtensionSessionDiscoverySnapshotDeclared),
    #[serde(rename = "extension.agent_discovery_snapshot_declared")]
    ExtensionAgentDiscoverySnapshotDeclared(ExtensionAgentDiscoverySnapshotDeclared),
    #[serde(rename = "harness.agent_discovery_refresh_requested")]
    HarnessAgentDiscoveryRefreshRequested(crate::HarnessAgentDiscoveryRefreshRequested),
    #[serde(rename = "extension.context_provider_register")]
    ExtensionContextProviderRegister(ExtensionContextProviderRegister),
    #[serde(rename = "extension.session_context_provider_register")]
    ExtensionSessionContextProviderRegister(ExtensionSessionContextProviderRegister),
    #[serde(rename = "extension.context_ready")]
    ExtensionContextReady(ExtensionContextReady),
    #[serde(rename = "extension.session_context_ready")]
    ExtensionSessionContextReady(ExtensionSessionContextReady),
    #[serde(rename = "extension.agent_context_publish")]
    ExtAgentContextPublish(ExtAgentContextPublish),
    #[serde(rename = "extension.prompt_fragment_publish")]
    ExtPromptFragmentPublish(ExtPromptFragmentPublish),
    #[serde(rename = "extension.internal_prompt_submit_request")]
    ExtInternalPromptSubmitRequest(ExtInternalPromptSubmitRequest),
    #[serde(rename = "extension.activity_lease_request")]
    ExtActivityLeaseRequest(crate::ExtActivityLeaseRequest),
    #[serde(rename = "extension.activity_lease_result")]
    ExtActivityLeaseResult(crate::ExtActivityLeaseResult),
    #[serde(rename = "extension.passive_context_append_request")]
    ExtPassiveContextAppendRequest(crate::ExtPassiveContextAppendRequest),
    #[serde(rename = "extension.passive_context_append_result")]
    ExtPassiveContextAppendResult(crate::ExtPassiveContextAppendResult),
    #[serde(rename = "agent.passive_context_appended")]
    AgentPassiveContextAppended(crate::AgentPassiveContextAppended),
    #[serde(rename = "agent.start_request")]
    StartAgentRequest(StartAgentRequest),
    #[serde(rename = "agent.start_accepted")]
    StartAgentAccepted(StartAgentAccepted),
    #[serde(rename = "agent.start_failed")]
    AgentStartFailed(AgentStartFailed),
    #[serde(rename = "agent.start_result")]
    StartAgentResult(StartAgentResult),
    #[serde(rename = "agent.initialization_context_set")]
    AgentInitializationContextSet(AgentInitializationContextSet),
    #[serde(rename = "agent.timer_presets_applied")]
    AgentTimerPresetsApplied(crate::timer_preset::AgentTimerPresetsApplied),
    /// Live-only release of restored timers after installation was rejected.
    #[serde(rename = "agent.timer_presets_abandoned")]
    AgentTimerPresetsAbandoned(crate::timer_preset::AgentTimerPresetsAbandoned),
    #[serde(rename = "agent.message_sent")]
    AgentMessageSent(AgentMessageSent),
    #[serde(rename = "agent.message_received")]
    AgentMessageReceived(AgentMessageReceived),
    #[serde(rename = "agent.peer_message_review_updated")]
    PeerMessageReviewUpdated(PeerMessageReviewUpdated),
    #[serde(rename = "extension.event")]
    ExtensionEvent(CustomEvent),
    #[serde(rename = "provider.models_declared")]
    ProviderModelsDeclared(ProviderModelsDeclared),
    #[serde(rename = "provider.models_updated")]
    ProviderModelsUpdated(ProviderModelsUpdated),
    #[serde(rename = "provider.model_declaration_diagnostic")]
    ProviderModelDeclarationDiagnostic(ProviderModelDeclarationDiagnostic),
    /// Provider-authored full quota observation awaiting harness validation.
    #[serde(rename = "provider.quota_replace_reported")]
    ProviderQuotaReplaceReported(ProviderQuotaReplace),
    /// Provider-authored sparse quota observation awaiting harness validation.
    #[serde(rename = "provider.quota_patch_reported")]
    ProviderQuotaPatchReported(ProviderQuotaPatch),
    /// Provider-authored quota-clear observation awaiting harness validation.
    #[serde(rename = "provider.quota_clear_reported")]
    ProviderQuotaClearReported(ProviderQuotaClear),
    #[serde(rename = "provider.tool_result")]
    ProviderToolResult(ToolResult),
    #[serde(rename = "provider.tool_error")]
    ProviderToolError(ToolError),

    // Harness notices
    #[serde(rename = "harness.notice")]
    HarnessNotice(HarnessNotice),
    #[serde(rename = "harness.session_dir")]
    HarnessSessionDir(HarnessSessionDir),
    #[serde(rename = "harness.ui_dir")]
    HarnessUiDir(HarnessUiDir),
    #[serde(rename = "harness.models_available")]
    HarnessModelsAvailable(HarnessModelsAvailable),
    #[serde(rename = "harness.roles_available")]
    HarnessRolesAvailable(HarnessRolesAvailable),
    #[serde(rename = "harness.agent_context_initialized")]
    HarnessAgentContextInitialized(HarnessAgentContextInitialized),
    #[serde(rename = "harness.session_skills_available")]
    HarnessSessionSkillsAvailable(HarnessSessionSkillsAvailable),
    #[serde(rename = "harness.role_selected")]
    HarnessRoleSelected(HarnessRoleSelected),
    #[serde(rename = "harness.context_usage_changed")]
    HarnessContextUsageChanged(HarnessContextUsageChanged),
    #[serde(rename = "harness.provider_quota_changed")]
    HarnessProviderQuotaChanged(HarnessProviderQuotaChanged),
    #[serde(rename = "harness.agent_context_usage_changed")]
    HarnessAgentContextUsageChanged(HarnessAgentContextUsageChanged),
    #[serde(rename = "agent.state")]
    AgentState(AgentStateChanged),
    #[serde(rename = "agent.watches_updated")]
    AgentWatchesUpdated(AgentWatchesUpdated),
    #[serde(rename = "agent.stats_updated")]
    AgentStatsUpdated(AgentStatsUpdated),
    #[serde(rename = "agent.runtime_indicators_declared")]
    AgentRuntimeIndicatorsDeclared(AgentRuntimeIndicatorsDeclared),
    #[serde(rename = "harness.efforts_available")]
    HarnessEffortsAvailable(HarnessEffortsAvailable),
    #[serde(rename = "harness.verbosities_available")]
    HarnessVerbositiesAvailable(HarnessVerbositiesAvailable),
    #[serde(rename = "harness.thinking_summaries_available")]
    HarnessThinkingSummariesAvailable(HarnessThinkingSummariesAvailable),

    // UI
    #[serde(rename = "ui.prompt_submitted")]
    UiPromptSubmitted(UiPromptSubmitted),
    #[serde(rename = "ui.prompt_draft")]
    UiPromptDraft(UiPromptDraft),
    #[serde(rename = "ui.focus_changed")]
    UiFocusChanged(UiFocusChanged),
    #[serde(rename = "ui.role_select")]
    UiRoleSelect(UiRoleSelect),
    #[serde(rename = "ui.agent_model_select")]
    UiAgentModelSelect(UiAgentModelSelect),
    #[serde(rename = "ui.agent_effort_select")]
    UiAgentEffortSelect(UiAgentEffortSelect),
    #[serde(rename = "ui.role_update")]
    UiRoleUpdate(UiRoleUpdate),
    #[serde(rename = "ui.shell_command")]
    UiShellCommand(UiShellCommand),
    #[serde(rename = "ui.create_agent")]
    UiCreateAgent(UiCreateAgent),
    #[serde(rename = "ui.create_agent_result")]
    UiCreateAgentResult(UiCreateAgentResult),
    #[serde(rename = "ui.navigate_tree")]
    UiNavigateTree(UiNavigateTree),
    #[serde(rename = "ui.compact_request")]
    UiCompactRequest(UiCompactRequest),
    #[serde(rename = "ui.cancel_prompt")]
    UiCancelPrompt(UiCancelPrompt),
    #[serde(rename = "ui.retry_prompt")]
    UiRetryPrompt(UiRetryPrompt),
    #[serde(rename = "ui.retry_prompt_result")]
    UiRetryPromptResult(UiRetryPromptResult),
    #[serde(rename = "ui.set_agent_navigation_mode")]
    UiSetAgentNavigationMode(UiSetAgentNavigationMode),
    #[serde(rename = "ui.set_agent_navigation_mode_result")]
    UiSetAgentNavigationModeResult(UiSetAgentNavigationModeResult),
    #[serde(rename = "ui.recall_queued_prompt")]
    UiRecallQueuedPrompt(UiRecallQueuedPrompt),
    #[serde(rename = "ui.set_agent_display_name")]
    UiSetAgentDisplayName(UiSetAgentDisplayName),

    // Term (terminal-output side effects)
    #[serde(rename = "term.osc1337_set_user_var")]
    Osc1337SetUserVar(Osc1337SetUserVar),
    #[serde(rename = "term.bell")]
    TermBell(TermBell),

    // Historical shell events; never admitted as live publications.
    /// Historical peer-authored progress.
    #[serde(rename = "shell.command_progress_reported")]
    ShellCommandProgressReported(ShellCommandProgress),
    /// Historical canonical progress or endpoint-local UI projection.
    #[serde(rename = "shell.command_progress")]
    ShellCommandProgress(ShellCommandProgress),
    /// Historical peer-authored completion.
    #[serde(rename = "shell.command_finished_reported")]
    ShellCommandFinishedReported(ShellCommandFinished),
    /// Historical canonical terminal or endpoint-local UI projection.
    #[serde(rename = "shell.command_finished")]
    ShellCommandFinished(ShellCommandFinished),

    // Agent transcript/runtime
    #[serde(rename = "agent.prompt_submitted")]
    AgentPromptSubmitted(AgentPromptSubmitted),
    #[serde(rename = "agent.prompt_queued")]
    AgentPromptQueued(AgentPromptQueued),
    #[serde(rename = "agent.prompt_recalled")]
    AgentPromptRecalled(AgentPromptRecalled),
    #[serde(rename = "agent.prompt_rejected")]
    AgentPromptRejected(AgentPromptRejected),
    #[serde(rename = "agent.prompt_steered")]
    AgentPromptSteered(AgentPromptSteered),
    #[serde(rename = "agent.compaction_triggered")]
    AgentCompactionTriggered(AgentCompactionTriggered),
    #[serde(rename = "agent.compacted")]
    AgentCompacted(AgentCompacted),
    #[serde(rename = "agent.compaction_archive_ready")]
    AgentCompactionArchiveReady(crate::AgentCompactionArchiveReady),
    #[serde(rename = "agent.standalone_compaction_started")]
    AgentStandaloneCompactionStarted(AgentStandaloneCompactionStarted),
    #[serde(rename = "agent.manual_compaction_requested")]
    AgentManualCompactionRequested(AgentManualCompactionRequested),
    #[serde(rename = "agent.manual_compaction_request_failed")]
    AgentManualCompactionRequestFailed(AgentManualCompactionRequestFailed),
    #[serde(rename = "agent.manual_compaction_request_satisfied")]
    AgentManualCompactionRequestSatisfied(AgentManualCompactionRequestSatisfied),
    #[serde(rename = "agent.standalone_compaction_failed")]
    AgentStandaloneCompactionFailed(AgentStandaloneCompactionFailed),
    #[serde(rename = "agent.inference_dispatch_started")]
    AgentInferenceDispatchStarted(AgentInferenceDispatchStarted),
    #[serde(rename = "agent.tool_dispatch_observed")]
    AgentToolDispatchObserved(AgentToolDispatchObserved),
    #[serde(rename = "agent.tool_backgrounded_observed")]
    AgentToolBackgroundedObserved(AgentToolBackgroundedObserved),
    #[serde(rename = "agent.tool_wait_observed")]
    AgentToolWaitObserved(AgentToolWaitObserved),
    #[serde(rename = "agent.tool_wait_registered")]
    AgentToolWaitRegistered(AgentToolWaitRegistered),
    #[serde(rename = "agent.activation_queued")]
    AgentActivationQueued(AgentActivationQueued),
    #[serde(rename = "agent.tool_wait_settled")]
    AgentToolWaitSettled(AgentToolWaitSettled),
    #[serde(rename = "agent.tool_cancellation_requested")]
    AgentToolCancellationRequested(AgentToolCancellationRequested),
    #[serde(rename = "agent.tool_terminal_classified")]
    AgentToolTerminalClassified(AgentToolTerminalClassified),
    #[serde(rename = "agent.prompt_created")]
    AgentPromptCreated(AgentPromptCreated),
    /// Content-free finite-attempt admission, directed to one provider.
    #[serde(rename = "agent.provider_attempt_prepare_requested")]
    AgentProviderAttemptPrepareRequested(crate::ProviderAttemptPreparation),
    /// Single-use grant carrying the freshly materialized request.
    #[serde(rename = "agent.provider_attempt_execute_requested")]
    AgentProviderAttemptExecuteRequested(crate::ProviderAttemptExecute),
    /// Release unused provider preparation or ready capacity.
    #[serde(rename = "agent.provider_attempt_release_requested")]
    AgentProviderAttemptReleaseRequested(crate::ProviderAttemptRelease),
    #[serde(rename = "agent.prompt_started")]
    AgentPromptStarted(AgentPromptStarted),
    #[serde(rename = "agent.prompt_terminated")]
    AgentPromptTerminated(AgentPromptTerminated),
    #[serde(rename = "agent.prompt_failed")]
    AgentPromptFailed(AgentPromptFailed),
    #[serde(rename = "agent.prompt_prewarm_requested")]
    AgentPromptPrewarmRequested(AgentPromptPrewarmRequested),
    #[serde(rename = "agent.cache_refresh_requested")]
    AgentCacheRefreshRequested(AgentCacheRefreshRequested),
    #[serde(rename = "agent.cache_refresh_cancel_requested")]
    AgentCacheRefreshCancelRequested(AgentCacheRefreshCancelRequested),
    #[serde(rename = "agent.user_message_injected")]
    AgentUserMessageInjected(AgentUserMessageInjected),
    #[serde(rename = "agent.head_moved")]
    AgentHeadMoved(AgentHeadMoved),
    #[serde(rename = "agent.started")]
    AgentStarted(AgentStarted),
    #[serde(rename = "agent.outer_turn_started")]
    AgentOuterTurnStarted(AgentOuterTurnStarted),
    #[serde(rename = "agent.exec_final")]
    AgentExecFinal(AgentExecFinal),
    #[serde(rename = "agent.outer_turn_finished")]
    AgentOuterTurnFinished(AgentOuterTurnFinished),
    #[serde(rename = "agent.user_interaction_recorded")]
    AgentUserInteractionRecorded(AgentUserInteractionRecorded),
    #[serde(rename = "agent.attention_requested")]
    AgentAttentionRequested(AgentAttentionRequested),
    #[serde(rename = "agent.display_name_set")]
    AgentDisplayNameSet(AgentDisplayNameSet),
    /// Durable harness-authored canonical metadata-set fact.
    #[serde(rename = "agent.metadata_set")]
    AgentMetadataSet(AgentMetadataSet),
    /// Durable harness-authored canonical metadata-unset fact.
    #[serde(rename = "agent.metadata_unset")]
    AgentMetadataUnset(AgentMetadataUnset),
    /// Transient-by-default peer request whose commit does not imply
    /// acceptance.
    ///
    /// A valid request may produce [`Event::AgentMetadataSet`].
    #[serde(rename = "agent.metadata_set_request")]
    AgentMetadataSetRequest(AgentMetadataSet),
    /// Transient-by-default peer request whose commit does not imply
    /// acceptance.
    ///
    /// A valid request may produce [`Event::AgentMetadataUnset`].
    #[serde(rename = "agent.metadata_unset_request")]
    AgentMetadataUnsetRequest(AgentMetadataUnset),
    #[serde(rename = "agent.replay_complete")]
    AgentReplayComplete(AgentReplayComplete),

    // Session lifecycle/membership
    #[serde(rename = "session.started")]
    SessionStarted(SessionStarted),
    #[serde(rename = "session.shutdown")]
    SessionShutdown(SessionShutdown),
    /// Harness-owned change to a stable bridge assignment.
    #[serde(rename = "session.channel_route_changed")]
    SessionChannelRouteChanged(Box<crate::channel_route::SessionChannelRouteChanged>),
    /// One side's content-free decision on a connected peer lane.
    #[serde(rename = "session.peer_consent_changed")]
    SessionPeerConsentChanged(Box<crate::peer_consent::SessionPeerConsentChanged>),
    /// Exact receiver-local assignment of an authenticated remote sender.
    #[serde(rename = "session.peer_lane_changed")]
    SessionPeerLaneChanged(Box<crate::peer_lane::SessionPeerLaneChanged>),
    #[serde(rename = "session.agent_loaded")]
    SessionAgentLoaded(SessionAgentLoaded),
    #[serde(rename = "session.agent_unloaded")]
    SessionAgentUnloaded(SessionAgentUnloaded),
    #[serde(rename = "agent.runtime_unavailable")]
    AgentRuntimeUnavailable(AgentRuntimeUnavailable),
    #[serde(rename = "session.replay_complete")]
    SessionReplayComplete(SessionReplayComplete),

    // Provider execution
    /// Provider-authored prompt-acceptance observation awaiting harness
    /// validation.
    #[serde(rename = "provider.prompt_submitted_reported")]
    ProviderPromptSubmittedReported(ProviderPromptSubmitted),
    #[serde(rename = "provider.prompt_submitted")]
    ProviderPromptSubmitted(ProviderPromptSubmitted),
    /// Provider-authored streaming observation awaiting harness validation.
    #[serde(rename = "provider.response_updated_reported")]
    ProviderResponseUpdatedReported(ProviderResponseUpdated),
    #[serde(rename = "provider.response_updated")]
    ProviderResponseUpdated(ProviderResponseUpdated),
    /// Provider-authored terminal observation awaiting harness validation.
    #[serde(rename = "provider.response_finished_reported")]
    ProviderResponseFinishedReported(ProviderResponseFinishedReport),
    #[serde(rename = "provider.response_finished")]
    ProviderResponseFinished(ProviderResponseFinished),
    /// Provider observation of a retry-safe unsuccessful finite attempt.
    #[serde(rename = "provider.attempt_failed_reported")]
    ProviderAttemptFailedReported(crate::ProviderAttemptFailedReport),
    /// Harness-owned failed-attempt boundary and durable retry obligation.
    #[serde(rename = "provider.attempt_failed")]
    ProviderAttemptFailed(crate::ProviderAttemptFailed),
    /// Exact-source credential and worker-capacity admission observation.
    #[serde(rename = "provider.attempt_admission_reported")]
    ProviderAttemptAdmissionReported(crate::ProviderAttemptAdmissionReport),
    /// Credential-free profile epoch replacement observation.
    #[serde(rename = "provider.profile_epoch_reported")]
    ProviderProfileEpochReported(crate::ProviderProfileEpochReport),
    /// Harness-canonical durable standalone execution accounting.
    #[serde(rename = "provider.standalone_execution_accounted")]
    ProviderStandaloneExecutionAccounted(ProviderStandaloneExecutionAccounted),
    /// Final correction for cancellation-time standalone accounting.
    #[serde(rename = "provider.standalone_execution_accounting_corrected")]
    ProviderStandaloneExecutionAccountingCorrected(ProviderStandaloneExecutionAccountingCorrected),
    /// Provider-authored manual-retry outcome awaiting harness correlation.
    #[serde(rename = "provider.retry_prompt_result_reported")]
    ProviderRetryPromptResultReported(ProviderRetryPromptResult),
    /// Provider-authored cache observation awaiting harness validation.
    #[serde(rename = "provider.cache_miss_diagnostic_reported")]
    ProviderCacheMissDiagnosticReported(ProviderCacheMissDiagnostic),
    #[serde(rename = "provider.cache_miss_diagnostic")]
    ProviderCacheMissDiagnostic(ProviderCacheMissDiagnostic),
    /// Provider-authored cache-refresh terminal awaiting owner validation.
    #[serde(rename = "provider.cache_refresh_finished_reported")]
    ProviderCacheRefreshFinishedReported(ProviderCacheRefreshFinished),
    /// Harness-canonical content-free cache-refresh terminal.
    #[serde(rename = "provider.cache_refresh_finished")]
    ProviderCacheRefreshFinished(ProviderCacheRefreshFinished),
}

impl Event {
    /// Convert an exactly authenticated extension message report into its
    /// canonical fact shape.
    ///
    /// Conversion requires a byte-exact match between the raw top-level claim
    /// and `publisher`, then replaces that claim with the validated canonical
    /// identity. Mismatched claims and non-report events return `None`.
    #[must_use]
    pub fn into_stamped_canonical_message_fact(
        self,
        publisher: crate::MessagePublisherId,
    ) -> Option<Self> {
        match self {
            Self::MessageDeliveredReported(report)
                if report.publisher_extension_id.as_str() == publisher.as_str() =>
            {
                Some(Self::MessageDelivered(report.with_publisher(publisher)))
            }
            Self::MessageEditedReported(report)
                if report.publisher_extension_id.as_str() == publisher.as_str() =>
            {
                Some(Self::MessageEdited(report.with_publisher(publisher)))
            }
            Self::MessageDeletedReported(report)
                if report.publisher_extension_id.as_str() == publisher.as_str() =>
            {
                Some(Self::MessageDeleted(report.with_publisher(publisher)))
            }
            Self::MessageMovedReported(report)
                if report.publisher_extension_id.as_str() == publisher.as_str() =>
            {
                Some(Self::MessageMoved(report.with_publisher(publisher)))
            }
            Self::MessageReactionAddedReported(report)
                if report.publisher_extension_id.as_str() == publisher.as_str() =>
            {
                Some(Self::MessageReactionAdded(report.with_publisher(publisher)))
            }
            Self::MessageReactionRemovedReported(report)
                if report.publisher_extension_id.as_str() == publisher.as_str() =>
            {
                Some(Self::MessageReactionRemoved(
                    report.with_publisher(publisher),
                ))
            }
            Self::MessageSentReported(report)
                if report.publisher_extension_id.as_str() == publisher.as_str() =>
            {
                Some(Self::MessageSent(report.with_publisher(publisher)))
            }
            _ => None,
        }
    }

    /// Return whether this event is an extension-authored message report.
    #[must_use]
    pub const fn is_message_report(&self) -> bool {
        matches!(
            self,
            Self::MessageDeliveredReported(_)
                | Self::MessageEditedReported(_)
                | Self::MessageDeletedReported(_)
                | Self::MessageMovedReported(_)
                | Self::MessageReactionAddedReported(_)
                | Self::MessageReactionRemovedReported(_)
                | Self::MessageSentReported(_)
        )
    }

    /// Return source timing advice without granting activation authority.
    #[must_use]
    pub fn delivery_delay(&self) -> Option<std::time::Duration> {
        match self {
            Self::AgentMessageReceived(message) => message.delivery_delay,
            Self::MessageDelivered(fact) => fact.delivery_delay,
            Self::MessageEdited(fact) => fact.delivery_delay,
            Self::MessageDeleted(fact) => fact.delivery_delay,
            Self::MessageMoved(fact) => fact.delivery_delay,
            Self::MessageReactionAdded(fact) => fact.delivery_delay,
            Self::MessageReactionRemoved(fact) => fact.delivery_delay,
            _ => None,
        }
    }

    /// Return the raw claimed transcript target for a message fact.
    #[must_use]
    pub fn message_agent_target(&self) -> Option<&crate::MessageAgentTarget> {
        match self {
            Self::MessageDelivered(fact) => Some(&fact.agent_id),
            Self::MessageEdited(fact) => Some(&fact.agent_id),
            Self::MessageDeleted(fact) => Some(&fact.agent_id),
            Self::MessageMoved(fact) => Some(&fact.agent_id),
            Self::MessageReactionAdded(fact) => Some(&fact.agent_id),
            Self::MessageReactionRemoved(fact) => Some(&fact.agent_id),
            Self::MessageSent(fact) => Some(&fact.agent_id),
            _ => None,
        }
    }

    /// Replace a message fact's claimed publisher with authenticated
    /// provenance.
    ///
    /// Returns false when this event is not a message fact.
    pub fn stamp_message_publisher(&mut self, publisher: crate::MessagePublisherId) -> bool {
        let target = match self {
            Self::MessageDelivered(fact) => &mut fact.publisher_extension_id,
            Self::MessageEdited(fact) => &mut fact.publisher_extension_id,
            Self::MessageDeleted(fact) => &mut fact.publisher_extension_id,
            Self::MessageMoved(fact) => &mut fact.publisher_extension_id,
            Self::MessageReactionAdded(fact) => &mut fact.publisher_extension_id,
            Self::MessageReactionRemoved(fact) => &mut fact.publisher_extension_id,
            Self::MessageSent(fact) => &mut fact.publisher_extension_id,
            _ => return false,
        };
        *target = publisher;
        true
    }

    /// Returns the dotted event name carried by this envelope.
    #[must_use]
    pub fn name(&self) -> EventName {
        if let Self::ExtensionEvent(event) = self {
            return event.name().clone();
        }
        if let Some(name) = self.tool_event_name() {
            return name;
        }
        if let Some(name) = self.action_event_name() {
            return name;
        }
        if let Some(name) = self.message_event_name() {
            return name;
        }
        if let Some(name) = self.extension_and_delegation_event_name() {
            return name;
        }
        if let Some(name) = self.provider_capability_event_name() {
            return name;
        }
        if let Some(name) = self.harness_event_name() {
            return name;
        }
        if let Some(name) = self.ui_event_name() {
            return name;
        }
        if let Some(name) = self.terminal_and_shell_event_name() {
            return name;
        }
        if let Some(name) = self.agent_event_name() {
            return name;
        }
        if let Some(name) = self.session_event_name() {
            return name;
        }
        if let Some(name) = self.provider_execution_event_name() {
            return name;
        }
        unreachable!("all Event variants must map to an EventName")
    }

    fn tool_event_name(&self) -> Option<EventName> {
        match self {
            Self::ToolRegistrationDeclared(_) => EventName::TOOL_REGISTRATION_DECLARED,
            Self::ToolUnregistrationDeclared(_) => EventName::TOOL_UNREGISTRATION_DECLARED,
            Self::ToolRegister(_) => EventName::TOOL_REGISTER,
            Self::ToolUnregister(_) => EventName::TOOL_UNREGISTER,
            Self::ToolRequest(_) => EventName::TOOL_REQUEST,
            Self::ToolStarted(_) => EventName::TOOL_STARTED,
            Self::ToolRejected(_) => EventName::TOOL_REJECTED,
            Self::ToolResultReported(_) => EventName::TOOL_RESULT_REPORTED,
            Self::ToolResult(_) => EventName::TOOL_RESULT,
            Self::ToolResultDisplay(_) => EventName::TOOL_RESULT_DISPLAY,
            Self::ToolErrorReported(_) => EventName::TOOL_ERROR_REPORTED,
            Self::ToolError(_) => EventName::TOOL_ERROR,
            Self::ToolBackgroundResult(_) => EventName::TOOL_BACKGROUND_RESULT,
            Self::ToolBackgroundResultDisplay(_) => EventName::TOOL_BACKGROUND_RESULT_DISPLAY,
            Self::ToolBackgroundError(_) => EventName::TOOL_BACKGROUND_ERROR,
            Self::ToolProgressReported(_) => EventName::TOOL_PROGRESS_REPORTED,
            Self::ToolOutputReported(_) => EventName::TOOL_OUTPUT_REPORTED,
            Self::ToolOutputUpdated(_) => EventName::TOOL_OUTPUT_UPDATED,
            Self::ToolProgress(_) => EventName::TOOL_PROGRESS,
            Self::ToolCancelRequest(_) => EventName::TOOL_CANCEL_REQUEST,
            Self::ToolCancellationScheduled(_) => EventName::TOOL_CANCELLATION_SCHEDULED,
            Self::ToolCancelledReported(_) => EventName::TOOL_CANCELLED_REPORTED,
            Self::ToolCancelled(_) => EventName::TOOL_CANCELLED,
            _ => return None,
        }
        .into()
    }

    fn action_event_name(&self) -> Option<EventName> {
        match self {
            Self::ActionSchemaDeclared(_) => EventName::ACTION_SCHEMA_DECLARED,
            Self::ActionSchemaPublished(_) => EventName::ACTION_SCHEMA_PUBLISHED,
            Self::ActionInvoke(_) => EventName::ACTION_INVOKE,
            Self::ActionResultReported(_) => EventName::ACTION_RESULT_REPORTED,
            Self::ActionResult(_) => EventName::ACTION_RESULT,
            Self::ActionErrorReported(_) => EventName::ACTION_ERROR_REPORTED,
            Self::ActionError(_) => EventName::ACTION_ERROR,
            _ => return None,
        }
        .into()
    }

    fn message_event_name(&self) -> Option<EventName> {
        match self {
            Self::MessageDelivered(_) => EventName::MESSAGE_DELIVERED,
            Self::MessageDeliveredReported(_) => EventName::MESSAGE_DELIVERED_REPORTED,
            Self::MessageEdited(_) => EventName::MESSAGE_EDITED,
            Self::MessageEditedReported(_) => EventName::MESSAGE_EDITED_REPORTED,
            Self::MessageDeleted(_) => EventName::MESSAGE_DELETED,
            Self::MessageMoved(_) => EventName::MESSAGE_MOVED,
            Self::MessageDeletedReported(_) => EventName::MESSAGE_DELETED_REPORTED,
            Self::MessageMovedReported(_) => EventName::MESSAGE_MOVED_REPORTED,
            Self::MessageReactionAdded(_) => EventName::MESSAGE_REACTION_ADDED,
            Self::MessageReactionAddedReported(_) => EventName::MESSAGE_REACTION_ADDED_REPORTED,
            Self::MessageReactionRemoved(_) => EventName::MESSAGE_REACTION_REMOVED,
            Self::MessageReactionRemovedReported(_) => EventName::MESSAGE_REACTION_REMOVED_REPORTED,
            Self::MessageSent(_) => EventName::MESSAGE_SENT,
            Self::MessageSentReported(_) => EventName::MESSAGE_SENT_REPORTED,
            _ => return None,
        }
        .into()
    }

    fn extension_and_delegation_event_name(&self) -> Option<EventName> {
        match self {
            Self::ExtensionStarting(_) => EventName::EXTENSION_STARTING,
            Self::ExtensionReady(_) => EventName::EXTENSION_READY,
            Self::ExtensionExited(_) => EventName::EXTENSION_EXITED,
            Self::ExtensionRestarting(_) => EventName::EXTENSION_RESTARTING,
            Self::ExtensionSessionDiscoverySnapshotDeclared(_) => {
                EventName::EXTENSION_SESSION_DISCOVERY_SNAPSHOT_DECLARED
            }
            Self::ExtensionAgentDiscoverySnapshotDeclared(_) => {
                EventName::EXTENSION_AGENT_DISCOVERY_SNAPSHOT_DECLARED
            }
            Self::HarnessAgentDiscoveryRefreshRequested(_) => {
                EventName::HARNESS_AGENT_DISCOVERY_REFRESH_REQUESTED
            }
            Self::ExtensionContextProviderRegister(_) => {
                EventName::EXTENSION_CONTEXT_PROVIDER_REGISTER
            }
            Self::ExtensionSessionContextProviderRegister(_) => {
                EventName::EXTENSION_SESSION_CONTEXT_PROVIDER_REGISTER
            }
            Self::ExtensionContextReady(_) => EventName::EXTENSION_CONTEXT_READY,
            Self::ExtensionSessionContextReady(_) => EventName::EXTENSION_SESSION_CONTEXT_READY,
            Self::ExtAgentContextPublish(_) => EventName::EXTENSION_AGENT_CONTEXT_PUBLISH,
            Self::ExtPromptFragmentPublish(_) => EventName::EXTENSION_PROMPT_FRAGMENT_PUBLISH,
            Self::ExtInternalPromptSubmitRequest(_) => {
                EventName::EXTENSION_INTERNAL_PROMPT_SUBMIT_REQUEST
            }
            Self::StartAgentRequest(_) => EventName::AGENT_START_REQUEST,
            Self::StartAgentAccepted(_) => EventName::AGENT_START_ACCEPTED,
            Self::AgentStartFailed(_) => EventName::AGENT_START_FAILED,
            Self::StartAgentResult(_) => EventName::AGENT_START_RESULT,
            Self::AgentMessageSent(_) => EventName::AGENT_MESSAGE_SENT,
            Self::AgentMessageReceived(_) => EventName::AGENT_MESSAGE_RECEIVED,
            Self::PeerMessageReviewUpdated(_) => EventName::AGENT_PEER_MESSAGE_REVIEW_UPDATED,
            _ => return None,
        }
        .into()
    }

    fn provider_capability_event_name(&self) -> Option<EventName> {
        match self {
            Self::ProviderModelsDeclared(_) => EventName::PROVIDER_MODELS_DECLARED,
            Self::ProviderModelsUpdated(_) => EventName::PROVIDER_MODELS_UPDATED,
            Self::ProviderModelDeclarationDiagnostic(_) => {
                EventName::PROVIDER_MODEL_DECLARATION_DIAGNOSTIC
            }
            Self::ProviderQuotaReplaceReported(_) => EventName::PROVIDER_QUOTA_REPLACE_REPORTED,
            Self::ProviderQuotaPatchReported(_) => EventName::PROVIDER_QUOTA_PATCH_REPORTED,
            Self::ProviderQuotaClearReported(_) => EventName::PROVIDER_QUOTA_CLEAR_REPORTED,
            Self::ProviderToolResult(_) => EventName::PROVIDER_TOOL_RESULT,
            Self::ProviderToolError(_) => EventName::PROVIDER_TOOL_ERROR,
            _ => return None,
        }
        .into()
    }

    fn harness_event_name(&self) -> Option<EventName> {
        match self {
            Self::HarnessNotice(_) => EventName::HARNESS_NOTICE,
            Self::HarnessSessionDir(_) => EventName::HARNESS_SESSION_DIR,
            Self::HarnessUiDir(_) => EventName::HARNESS_UI_DIR,
            Self::HarnessModelsAvailable(_) => EventName::HARNESS_MODELS_AVAILABLE,
            Self::HarnessRolesAvailable(_) => EventName::HARNESS_ROLES_AVAILABLE,
            Self::HarnessAgentContextInitialized(_) => EventName::HARNESS_AGENT_CONTEXT_INITIALIZED,
            Self::HarnessSessionSkillsAvailable(_) => EventName::HARNESS_SESSION_SKILLS_AVAILABLE,
            Self::HarnessRoleSelected(_) => EventName::HARNESS_ROLE_SELECTED,
            Self::HarnessContextUsageChanged(_) => EventName::HARNESS_CONTEXT_USAGE_CHANGED,
            Self::HarnessProviderQuotaChanged(_) => EventName::HARNESS_PROVIDER_QUOTA_CHANGED,
            Self::HarnessAgentContextUsageChanged(_) => {
                EventName::HARNESS_AGENT_CONTEXT_USAGE_CHANGED
            }
            Self::AgentState(_) => EventName::AGENT_STATE,
            Self::AgentWatchesUpdated(_) => EventName::AGENT_WATCHES_UPDATED,
            Self::AgentStatsUpdated(_) => EventName::AGENT_STATS_UPDATED,
            Self::AgentRuntimeIndicatorsDeclared(_) => EventName::AGENT_RUNTIME_INDICATORS_DECLARED,
            Self::HarnessEffortsAvailable(_) => EventName::HARNESS_EFFORTS_AVAILABLE,
            Self::HarnessVerbositiesAvailable(_) => EventName::HARNESS_VERBOSITIES_AVAILABLE,
            Self::HarnessThinkingSummariesAvailable(_) => {
                EventName::HARNESS_THINKING_SUMMARIES_AVAILABLE
            }
            _ => return None,
        }
        .into()
    }

    fn ui_event_name(&self) -> Option<EventName> {
        match self {
            Self::UiPromptSubmitted(_) => EventName::UI_PROMPT_SUBMITTED,
            Self::UiPromptDraft(_) => EventName::UI_PROMPT_DRAFT,
            Self::UiFocusChanged(_) => EventName::UI_FOCUS_CHANGED,
            Self::UiRoleSelect(_) => EventName::UI_ROLE_SELECT,
            Self::UiAgentModelSelect(_) => EventName::UI_AGENT_MODEL_SELECT,
            Self::UiAgentEffortSelect(_) => EventName::UI_AGENT_EFFORT_SELECT,
            Self::UiRoleUpdate(_) => EventName::UI_ROLE_UPDATE,
            Self::UiShellCommand(_) => EventName::UI_SHELL_COMMAND,
            Self::UiCreateAgent(_) => EventName::UI_CREATE_AGENT,
            Self::UiCreateAgentResult(_) => EventName::UI_CREATE_AGENT_RESULT,
            Self::UiNavigateTree(_) => EventName::UI_NAVIGATE_TREE,
            Self::UiCompactRequest(_) => EventName::UI_COMPACT_REQUEST,
            Self::UiCancelPrompt(_) => EventName::UI_CANCEL_PROMPT,
            Self::UiRetryPrompt(_) => EventName::UI_RETRY_PROMPT,
            Self::UiRetryPromptResult(_) => EventName::UI_RETRY_PROMPT_RESULT,
            Self::UiSetAgentNavigationMode(_) => EventName::UI_SET_AGENT_NAVIGATION_MODE,
            Self::UiSetAgentNavigationModeResult(_) => {
                EventName::UI_SET_AGENT_NAVIGATION_MODE_RESULT
            }
            Self::UiRecallQueuedPrompt(_) => EventName::UI_RECALL_QUEUED_PROMPT,
            Self::UiSetAgentDisplayName(_) => EventName::UI_SET_AGENT_DISPLAY_NAME,
            _ => return None,
        }
        .into()
    }

    fn terminal_and_shell_event_name(&self) -> Option<EventName> {
        match self {
            Self::Osc1337SetUserVar(_) => EventName::TERM_OSC1337_SET_USER_VAR,
            Self::TermBell(_) => EventName::TERM_BELL,
            Self::ShellCommandProgressReported(_) => EventName::SHELL_COMMAND_PROGRESS_REPORTED,
            Self::ShellCommandProgress(_) => EventName::SHELL_COMMAND_PROGRESS,
            Self::ShellCommandFinishedReported(_) => EventName::SHELL_COMMAND_FINISHED_REPORTED,
            Self::ShellCommandFinished(_) => EventName::SHELL_COMMAND_FINISHED,
            _ => return None,
        }
        .into()
    }

    fn agent_event_name(&self) -> Option<EventName> {
        match self {
            Self::AgentPromptSubmitted(_) => EventName::AGENT_PROMPT_SUBMITTED,
            Self::AgentPromptQueued(_) => EventName::AGENT_PROMPT_QUEUED,
            Self::AgentPromptRecalled(_) => EventName::AGENT_PROMPT_RECALLED,
            Self::AgentPromptRejected(_) => EventName::AGENT_PROMPT_REJECTED,
            Self::AgentPromptSteered(_) => EventName::AGENT_PROMPT_STEERED,
            Self::AgentCompactionTriggered(_) => EventName::AGENT_COMPACTION_TRIGGERED,
            Self::AgentCompacted(_) => EventName::AGENT_COMPACTED,
            Self::AgentCompactionArchiveReady(_) => EventName::AGENT_COMPACTION_ARCHIVE_READY,
            Self::AgentStandaloneCompactionStarted(_) => {
                EventName::AGENT_STANDALONE_COMPACTION_STARTED
            }
            Self::AgentManualCompactionRequested(_) => EventName::AGENT_MANUAL_COMPACTION_REQUESTED,
            Self::AgentManualCompactionRequestFailed(_) => {
                EventName::AGENT_MANUAL_COMPACTION_REQUEST_FAILED
            }
            Self::AgentManualCompactionRequestSatisfied(_) => {
                EventName::AGENT_MANUAL_COMPACTION_REQUEST_SATISFIED
            }
            Self::AgentStandaloneCompactionFailed(_) => {
                EventName::AGENT_STANDALONE_COMPACTION_FAILED
            }
            Self::AgentInferenceDispatchStarted(_) => EventName::AGENT_INFERENCE_DISPATCH_STARTED,
            Self::AgentToolDispatchObserved(_) => EventName::AGENT_TOOL_DISPATCH_OBSERVED,
            Self::AgentToolBackgroundedObserved(_) => EventName::AGENT_TOOL_BACKGROUNDED_OBSERVED,
            Self::AgentToolWaitObserved(_) => EventName::AGENT_TOOL_WAIT_OBSERVED,
            Self::AgentToolWaitRegistered(_) => EventName::AGENT_TOOL_WAIT_REGISTERED,
            Self::AgentActivationQueued(_) => EventName::AGENT_ACTIVATION_QUEUED,
            Self::AgentToolWaitSettled(_) => EventName::AGENT_TOOL_WAIT_SETTLED,
            Self::AgentToolCancellationRequested(_) => EventName::AGENT_TOOL_CANCELLATION_REQUESTED,
            Self::AgentToolTerminalClassified(_) => EventName::AGENT_TOOL_TERMINAL_CLASSIFIED,
            Self::AgentPromptCreated(_) => EventName::AGENT_PROMPT_CREATED,
            Self::AgentProviderAttemptPrepareRequested(_) => {
                EventName::AGENT_PROVIDER_ATTEMPT_PREPARE_REQUESTED
            }
            Self::AgentProviderAttemptExecuteRequested(_) => {
                EventName::AGENT_PROVIDER_ATTEMPT_EXECUTE_REQUESTED
            }
            Self::AgentProviderAttemptReleaseRequested(_) => {
                EventName::AGENT_PROVIDER_ATTEMPT_RELEASE_REQUESTED
            }
            Self::AgentPromptStarted(_) => EventName::AGENT_PROMPT_STARTED,
            Self::AgentOuterTurnStarted(_) => EventName::AGENT_OUTER_TURN_STARTED,
            Self::AgentExecFinal(_) => EventName::AGENT_EXEC_FINAL,
            Self::AgentOuterTurnFinished(_) => EventName::AGENT_OUTER_TURN_FINISHED,
            Self::AgentPromptTerminated(_) => EventName::AGENT_PROMPT_TERMINATED,
            Self::AgentPromptFailed(_) => EventName::AGENT_PROMPT_FAILED,
            Self::AgentPromptPrewarmRequested(_) => EventName::AGENT_PROMPT_PREWARM_REQUESTED,
            Self::AgentCacheRefreshRequested(_) => EventName::AGENT_CACHE_REFRESH_REQUESTED,
            Self::AgentCacheRefreshCancelRequested(_) => {
                EventName::AGENT_CACHE_REFRESH_CANCEL_REQUESTED
            }
            Self::AgentUserMessageInjected(_) => EventName::AGENT_USER_MESSAGE_INJECTED,
            Self::ExtPassiveContextAppendRequest(_) => {
                EventName::EXT_PASSIVE_CONTEXT_APPEND_REQUEST
            }
            Self::ExtActivityLeaseRequest(_) => EventName::EXT_ACTIVITY_LEASE_REQUEST,
            Self::ExtActivityLeaseResult(_) => EventName::EXT_ACTIVITY_LEASE_RESULT,
            Self::ExtPassiveContextAppendResult(_) => EventName::EXT_PASSIVE_CONTEXT_APPEND_RESULT,
            Self::AgentPassiveContextAppended(_) => EventName::AGENT_PASSIVE_CONTEXT_APPENDED,
            Self::AgentHeadMoved(_) => EventName::AGENT_HEAD_MOVED,
            Self::AgentStarted(_) => EventName::AGENT_STARTED,
            Self::AgentUserInteractionRecorded(_) => EventName::AGENT_USER_INTERACTION_RECORDED,
            Self::AgentAttentionRequested(_) => EventName::AGENT_ATTENTION_REQUESTED,
            Self::AgentDisplayNameSet(_) => EventName::AGENT_DISPLAY_NAME_SET,
            Self::AgentMetadataSet(_) => EventName::AGENT_METADATA_SET,
            Self::AgentMetadataUnset(_) => EventName::AGENT_METADATA_UNSET,
            Self::AgentMetadataSetRequest(_) => EventName::AGENT_METADATA_SET_REQUEST,
            Self::AgentMetadataUnsetRequest(_) => EventName::AGENT_METADATA_UNSET_REQUEST,
            Self::AgentInitializationContextSet(_) => EventName::AGENT_INITIALIZATION_CONTEXT_SET,
            Self::AgentTimerPresetsApplied(_) => EventName::AGENT_TIMER_PRESETS_APPLIED,
            Self::AgentTimerPresetsAbandoned(_) => EventName::AGENT_TIMER_PRESETS_ABANDONED,
            Self::AgentReplayComplete(_) => EventName::AGENT_REPLAY_COMPLETE,
            _ => return None,
        }
        .into()
    }

    fn session_event_name(&self) -> Option<EventName> {
        match self {
            Self::SessionStarted(_) => EventName::SESSION_STARTED,
            Self::SessionShutdown(_) => EventName::SESSION_SHUTDOWN,
            Self::SessionChannelRouteChanged(_) => EventName::SESSION_CHANNEL_ROUTE_CHANGED,
            Self::SessionPeerConsentChanged(_) => EventName::SESSION_PEER_CONSENT_CHANGED,
            Self::SessionPeerLaneChanged(_) => EventName::SESSION_PEER_LANE_CHANGED,
            Self::SessionAgentLoaded(_) => EventName::SESSION_AGENT_LOADED,
            Self::SessionAgentUnloaded(_) => EventName::SESSION_AGENT_UNLOADED,
            Self::AgentRuntimeUnavailable(_) => EventName::AGENT_RUNTIME_UNAVAILABLE,
            Self::SessionReplayComplete(_) => EventName::SESSION_REPLAY_COMPLETE,
            _ => return None,
        }
        .into()
    }

    fn provider_execution_event_name(&self) -> Option<EventName> {
        match self {
            Self::ProviderPromptSubmittedReported(_) => {
                EventName::PROVIDER_PROMPT_SUBMITTED_REPORTED
            }
            Self::ProviderPromptSubmitted(_) => EventName::PROVIDER_PROMPT_SUBMITTED,
            Self::ProviderResponseUpdatedReported(_) => {
                EventName::PROVIDER_RESPONSE_UPDATED_REPORTED
            }
            Self::ProviderResponseUpdated(_) => EventName::PROVIDER_RESPONSE_UPDATED,
            Self::ProviderResponseFinishedReported(_) => {
                EventName::PROVIDER_RESPONSE_FINISHED_REPORTED
            }
            Self::ProviderResponseFinished(_) => EventName::PROVIDER_RESPONSE_FINISHED,
            Self::ProviderAttemptFailedReported(_) => EventName::PROVIDER_ATTEMPT_FAILED_REPORTED,
            Self::ProviderAttemptFailed(_) => EventName::PROVIDER_ATTEMPT_FAILED,
            Self::ProviderAttemptAdmissionReported(_) => {
                EventName::PROVIDER_ATTEMPT_ADMISSION_REPORTED
            }
            Self::ProviderProfileEpochReported(_) => EventName::PROVIDER_PROFILE_EPOCH_REPORTED,
            Self::ProviderStandaloneExecutionAccounted(_) => {
                EventName::PROVIDER_STANDALONE_EXECUTION_ACCOUNTED
            }
            Self::ProviderStandaloneExecutionAccountingCorrected(_) => {
                EventName::PROVIDER_STANDALONE_EXECUTION_ACCOUNTING_CORRECTED
            }
            Self::ProviderRetryPromptResultReported(_) => {
                EventName::PROVIDER_RETRY_PROMPT_RESULT_REPORTED
            }
            Self::ProviderCacheMissDiagnosticReported(_) => {
                EventName::PROVIDER_CACHE_MISS_DIAGNOSTIC_REPORTED
            }
            Self::ProviderCacheMissDiagnostic(_) => EventName::PROVIDER_CACHE_MISS_DIAGNOSTIC,
            Self::ProviderCacheRefreshFinishedReported(_) => {
                EventName::PROVIDER_CACHE_REFRESH_FINISHED_REPORTED
            }
            Self::ProviderCacheRefreshFinished(_) => EventName::PROVIDER_CACHE_REFRESH_FINISHED,
            _ => return None,
        }
        .into()
    }

    /// Returns true for protocol events that request persistence by default
    /// when sent directly without an explicit [`crate::Emit`] durability
    /// override.
    #[must_use]
    pub const fn defaults_to_persist(&self) -> bool {
        if let Self::ShellCommandFinished(finished) = self {
            return finished.include_in_context;
        }
        !matches!(
            self,
            Self::ToolRegistrationDeclared(_)
                | Self::ToolCancellationScheduled(_)
                | Self::AgentRuntimeIndicatorsDeclared(_)
                | Self::ToolUnregistrationDeclared(_)
                | Self::ToolRegister(_)
                | Self::ToolUnregister(_)
                | Self::ToolResultReported(_)
                | Self::ToolErrorReported(_)
                | Self::ToolCancelledReported(_)
                | Self::ToolCancelled(_)
                | Self::ToolResultDisplay(_)
                | Self::ToolBackgroundResultDisplay(_)
                | Self::MessageDeliveredReported(_)
                | Self::MessageEditedReported(_)
                | Self::MessageDeletedReported(_)
                | Self::MessageMovedReported(_)
                | Self::MessageReactionAddedReported(_)
                | Self::MessageReactionRemovedReported(_)
                | Self::MessageSentReported(_)
                | Self::ProviderModelsDeclared(_)
                | Self::ProviderModelsUpdated(_)
                | Self::ProviderModelDeclarationDiagnostic(_)
                | Self::ProviderPromptSubmittedReported(_)
                | Self::ProviderResponseUpdatedReported(_)
                | Self::ProviderResponseFinishedReported(_)
                | Self::ProviderAttemptFailedReported(_)
                | Self::ProviderAttemptAdmissionReported(_)
                | Self::ProviderProfileEpochReported(_)
                | Self::ProviderRetryPromptResultReported(_)
                | Self::ProviderCacheMissDiagnosticReported(_)
                | Self::ProviderCacheRefreshFinishedReported(_)
                | Self::ProviderCacheRefreshFinished(_)
                | Self::AgentCacheRefreshRequested(_)
                | Self::AgentCacheRefreshCancelRequested(_)
                | Self::ProviderResponseUpdated(_)
                | Self::ProviderQuotaReplaceReported(_)
                | Self::ProviderQuotaPatchReported(_)
                | Self::ProviderQuotaClearReported(_)
                | Self::HarnessProviderQuotaChanged(_)
                | Self::ProviderPromptSubmitted(_)
                | Self::ToolProgressReported(_)
                | Self::ToolOutputReported(_)
                | Self::ToolProgress(_)
                | Self::ToolError(_)
                | Self::ActionSchemaDeclared(_)
                | Self::ActionSchemaPublished(_)
                | Self::ActionInvoke(_)
                | Self::ActionResultReported(_)
                | Self::ActionResult(_)
                | Self::ActionErrorReported(_)
                | Self::ActionError(_)
                | Self::ExtPromptFragmentPublish(_)
                | Self::ExtensionSessionDiscoverySnapshotDeclared(_)
                | Self::ExtensionAgentDiscoverySnapshotDeclared(_)
                | Self::HarnessAgentDiscoveryRefreshRequested(_)
                | Self::ExtensionSessionContextProviderRegister(_)
                | Self::ExtensionSessionContextReady(_)
                | Self::ExtensionContextProviderRegister(_)
                | Self::ExtensionContextReady(_)
                | Self::ExtAgentContextPublish(_)
                | Self::ExtInternalPromptSubmitRequest(_)
                | Self::ExtActivityLeaseRequest(_)
                | Self::ExtActivityLeaseResult(_)
                | Self::ExtPassiveContextAppendRequest(_)
                | Self::ExtPassiveContextAppendResult(_)
                | Self::StartAgentRequest(_)
                | Self::StartAgentAccepted(_)
                | Self::AgentStartFailed(_)
                | Self::AgentMetadataSetRequest(_)
                | Self::AgentMetadataUnsetRequest(_)
                | Self::ShellCommandProgressReported(_)
                | Self::ShellCommandProgress(_)
                | Self::ShellCommandFinishedReported(_)
                | Self::UiPromptSubmitted(_)
                | Self::UiAgentEffortSelect(_)
                | Self::AgentPromptQueued(_)
                | Self::AgentPromptRecalled(_)
                | Self::AgentPromptRejected(_)
                | Self::AgentPromptCreated(_)
                | Self::AgentProviderAttemptPrepareRequested(_)
                | Self::AgentProviderAttemptExecuteRequested(_)
                | Self::AgentProviderAttemptReleaseRequested(_)
                | Self::AgentPromptStarted(_)
                | Self::AgentPromptTerminated(_)
                | Self::AgentPromptFailed(_)
                | Self::AgentPromptPrewarmRequested(_)
                | Self::AgentState(_)
                | Self::AgentWatchesUpdated(_)
                | Self::AgentAttentionRequested(_)
                | Self::AgentStatsUpdated(_)
                | Self::AgentRuntimeUnavailable(_)
                | Self::HarnessAgentContextInitialized(_)
                | Self::HarnessSessionSkillsAvailable(_)
                | Self::AgentReplayComplete(_)
                | Self::AgentTimerPresetsAbandoned(_)
                | Self::SessionReplayComplete(_)
                | Self::UiCompactRequest(_)
                | Self::UiCreateAgent(_)
                | Self::UiCreateAgentResult(_)
                | Self::UiPromptDraft(_)
                | Self::UiFocusChanged(_)
                | Self::UiSetAgentNavigationMode(_)
                | Self::UiSetAgentNavigationModeResult(_)
                | Self::UiSetAgentDisplayName(_)
        )
    }
}

impl Event {
    /// Strip prompt audio before generic delivery, replay or diagnostics.
    pub fn clear_prompt_audio(&mut self) {
        let content = match self {
            Self::ExtInternalPromptSubmitRequest(request) => Some(&mut request.content),
            Self::AgentPromptSubmitted(prompt) => prompt.internal_content.as_mut(),
            Self::AgentPromptSteered(prompt) => prompt.internal_content.as_mut(),
            _ => None,
        };
        if let Some(content) = content {
            content.clear_audio();
        }
    }
}
