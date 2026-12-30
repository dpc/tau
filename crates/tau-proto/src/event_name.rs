//! Event names and subscription selectors.

use std::str::FromStr;
use std::{borrow as path_std_borrow, fmt};

use serde::{Deserialize, Serialize, de as path_serde_de};

/// First segment of a dotted event name.
///
/// The well-known categories are enumerated so that subscription
/// policies, routing, and other category-level logic can branch on a
/// closed set. Unknown categories — e.g. from a future extension that
/// invents its own family — round-trip through [`EventCategory::Other`]
/// without losing fidelity.
#[derive(Clone, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum EventCategory {
    /// Tool execution events.
    Tool,
    /// Extension-provided UI action events.
    Action,
    /// Global agent transcript and command events.
    Agent,
    /// Bridge reports and harness-authored canonical message facts.
    Message,
    /// Extension lifecycle and publication events.
    Extension,
    /// Provider backend events.
    Provider,
    /// Harness status and configuration events.
    Harness,
    /// User-interface request events.
    Ui,
    /// Shell command lifecycle events.
    Shell,
    /// Session lifecycle and membership events.
    Session,
    /// Terminal-output side effects directed at the UI: escape
    /// sequences the UI should write straight through to its
    /// terminal (notifications, OSC user-vars, etc.).
    Term,
    /// Any category we don't recognize, kept verbatim.
    Other(String),
}

impl EventCategory {
    /// The wire string for this category (the part before the first
    /// dot in the dotted name).
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Tool => "tool",
            Self::Action => "action",
            Self::Agent => "agent",
            Self::Message => "message",
            Self::Extension => "extension",
            Self::Provider => "provider",
            Self::Harness => "harness",
            Self::Ui => "ui",
            Self::Shell => "shell",
            Self::Session => "session",
            Self::Term => "term",
            Self::Other(s) => s.as_str(),
        }
    }

    /// Parse a category string. Always succeeds; unknown strings
    /// become [`EventCategory::Other`].
    #[must_use]
    pub fn from_wire(s: &str) -> Self {
        Self::known_from_wire(s).unwrap_or_else(|| Self::Other(s.to_owned()))
    }

    /// Recognize a well-known spelling without allocating for unknown names.
    fn known_from_wire(s: &str) -> Option<Self> {
        Some(match s {
            "tool" => Self::Tool,
            "action" => Self::Action,
            "agent" => Self::Agent,
            "message" => Self::Message,
            "extension" => Self::Extension,
            "provider" => Self::Provider,
            "harness" => Self::Harness,
            "ui" => Self::Ui,
            "shell" => Self::Shell,
            "session" => Self::Session,
            "term" => Self::Term,
            _ => return None,
        })
    }
}

impl fmt::Display for EventCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Second segment of a dotted event name.
///
/// Open-ended: the wire format permits arbitrary identifiers after
/// the first dot, so this is just a string newtype rather than a
/// closed enum. Borrowed `&'static str` for the well-known constants
/// declared on [`EventName`]; owned `String` for anything decoded
/// from the wire or constructed at runtime.
#[derive(Clone, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct EventCall(std::borrow::Cow<'static, str>);

impl EventCall {
    /// Create an event call from a static string.
    pub const fn from_static(s: &'static str) -> Self {
        Self(path_std_borrow::Cow::Borrowed(s))
    }

    /// Create an event call from owned or borrowed text.
    pub fn new(s: impl Into<String>) -> Self {
        Self(path_std_borrow::Cow::Owned(s.into()))
    }

    /// Borrow the call segment as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EventCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&'static str> for EventCall {
    fn from(s: &'static str) -> Self {
        Self::from_static(s)
    }
}

impl From<String> for EventCall {
    fn from(s: String) -> Self {
        Self(path_std_borrow::Cow::Owned(s))
    }
}

/// A dotted event name, split into a category and a call.
///
/// Wire format is `"<category>.<call>"`; serde and `Display` use that
/// form. The well-known protocol events are exposed as `pub const`
/// values directly on this type (`EventName::TOOL_REGISTER`, etc.) so
/// match-arm-style call sites keep their compactness while gaining
/// a typed `category` to branch on. Event names must have exactly two
/// non-empty segments: neither the category nor the call may contain `.`.
#[derive(Clone, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct EventName {
    category: EventCategory,
    call: EventCall,
}

impl EventName {
    /// Create an event name from a category and static call segment.
    const fn from_static(category: EventCategory, call: &'static str) -> Self {
        Self {
            category,
            call: EventCall::from_static(call),
        }
    }

    /// Create an event name from a category and call segment.
    ///
    /// # Panics
    ///
    /// Panics if either segment is empty or contains `.`. Use [`Self::try_new`]
    /// to handle invalid dynamic input without panicking.
    pub fn new(category: EventCategory, call: impl Into<EventCall>) -> Self {
        Self::try_new(category, call).expect("invalid event name segment")
    }

    /// Try to create an event name from validated category and call segments.
    ///
    /// Known category spellings are normalized to their named variants.
    /// Returns `None` when either segment is empty or contains `.`.
    pub fn try_new(category: EventCategory, call: impl Into<EventCall>) -> Option<Self> {
        let call = call.into();
        validate_event_segment(category.as_str())?;
        validate_event_segment(call.as_str())?;
        let category = match category {
            EventCategory::Other(name) => {
                EventCategory::known_from_wire(&name).unwrap_or(EventCategory::Other(name))
            }
            known => known,
        };
        Some(Self { category, call })
    }

    /// Borrow the event category segment.
    #[must_use]
    pub fn category(&self) -> &EventCategory {
        &self.category
    }

    /// Borrow the event call segment.
    #[must_use]
    pub fn call(&self) -> &EventCall {
        &self.call
    }

    /// True iff the dotted form `"<category>.<call>"` starts with
    /// `prefix`. Avoids allocating; handles category-only and
    /// across-the-dot prefixes correctly.
    #[must_use]
    pub fn matches_prefix(&self, prefix: &str) -> bool {
        let cat = self.category.as_str();
        if prefix.len() <= cat.len() {
            return cat.starts_with(prefix);
        }
        // prefix extends past the category — it must include the dot.
        if !prefix.starts_with(cat) {
            return false;
        }
        match prefix.as_bytes().get(cat.len()) {
            Some(&b'.') => self.call.as_str().starts_with(&prefix[cat.len() + 1..]),
            _ => false,
        }
    }

    // -- Well-known event names ----------------------------------------

    pub const TOOL_REGISTRATION_DECLARED: Self =
        Self::from_static(EventCategory::Tool, "registration_declared");
    pub const TOOL_UNREGISTRATION_DECLARED: Self =
        Self::from_static(EventCategory::Tool, "unregistration_declared");
    pub const TOOL_REGISTER: Self = Self::from_static(EventCategory::Tool, "register");
    pub const TOOL_UNREGISTER: Self = Self::from_static(EventCategory::Tool, "unregister");
    pub const TOOL_REQUEST: Self = Self::from_static(EventCategory::Tool, "request");
    pub const TOOL_STARTED: Self = Self::from_static(EventCategory::Tool, "started");
    pub const TOOL_REJECTED: Self = Self::from_static(EventCategory::Tool, "rejected");
    /// Tool-provider success observation submitted for downstream validation.
    pub const TOOL_RESULT_REPORTED: Self =
        Self::from_static(EventCategory::Tool, "result_reported");
    pub const TOOL_RESULT: Self = Self::from_static(EventCategory::Tool, "result");
    /// Payload-free harness projection for UI completion rendering.
    pub const TOOL_RESULT_DISPLAY: Self = Self::from_static(EventCategory::Tool, "result_display");
    /// Tool-provider error observation submitted for downstream validation.
    pub const TOOL_ERROR_REPORTED: Self = Self::from_static(EventCategory::Tool, "error_reported");
    pub const TOOL_ERROR: Self = Self::from_static(EventCategory::Tool, "error");
    pub const TOOL_BACKGROUND_RESULT: Self =
        Self::from_static(EventCategory::Tool, "background_result");
    /// Payload-free harness projection for background completion rendering.
    pub const TOOL_BACKGROUND_RESULT_DISPLAY: Self =
        Self::from_static(EventCategory::Tool, "background_result_display");
    pub const TOOL_BACKGROUND_ERROR: Self =
        Self::from_static(EventCategory::Tool, "background_error");
    /// Tool-provider observation submitted for downstream validation.
    pub const TOOL_PROGRESS_REPORTED: Self =
        Self::from_static(EventCategory::Tool, "progress_reported");
    /// Harness-validated canonical tool progress.
    pub const TOOL_PROGRESS: Self = Self::from_static(EventCategory::Tool, "progress");
    /// Producer-owned nonterminal output observation.
    pub const TOOL_OUTPUT_REPORTED: Self =
        Self::from_static(EventCategory::Tool, "output_reported");
    /// Harness-owned accepted nonterminal output.
    pub const TOOL_OUTPUT_UPDATED: Self = Self::from_static(EventCategory::Tool, "output_updated");
    pub const TOOL_CANCEL_REQUEST: Self = Self::from_static(EventCategory::Tool, "cancel_request");
    /// Informational update to a harness-owned cancellation deadline.
    pub const TOOL_CANCELLATION_SCHEDULED: Self =
        Self::from_static(EventCategory::Tool, "cancellation_scheduled");
    /// Tool-provider cancellation observation submitted for downstream
    /// validation.
    pub const TOOL_CANCELLED_REPORTED: Self =
        Self::from_static(EventCategory::Tool, "cancelled_reported");
    pub const TOOL_CANCELLED: Self = Self::from_static(EventCategory::Tool, "cancelled");
    /// Peer-authored complete Action schema snapshot.
    pub const ACTION_SCHEMA_DECLARED: Self =
        Self::from_static(EventCategory::Action, "schema_declared");
    /// Harness-authored canonical current Action schema.
    pub const ACTION_SCHEMA_PUBLISHED: Self =
        Self::from_static(EventCategory::Action, "schema_published");
    pub const ACTION_INVOKE: Self = Self::from_static(EventCategory::Action, "invoke");
    /// Peer-authored successful Action outcome report.
    pub const ACTION_RESULT_REPORTED: Self =
        Self::from_static(EventCategory::Action, "result_reported");
    pub const ACTION_RESULT: Self = Self::from_static(EventCategory::Action, "result");
    /// Peer-authored failed Action outcome report.
    pub const ACTION_ERROR_REPORTED: Self =
        Self::from_static(EventCategory::Action, "error_reported");
    pub const ACTION_ERROR: Self = Self::from_static(EventCategory::Action, "error");

    /// Canonical external message delivery published by the harness.
    pub const MESSAGE_DELIVERED: Self = Self::from_static(EventCategory::Message, "delivered");
    /// Extension report offering an external message delivery.
    pub const MESSAGE_DELIVERED_REPORTED: Self =
        Self::from_static(EventCategory::Message, "delivered_reported");
    /// Canonical external message edit published by the harness.
    pub const MESSAGE_EDITED: Self = Self::from_static(EventCategory::Message, "edited");
    /// Extension report offering an external message edit.
    pub const MESSAGE_EDITED_REPORTED: Self =
        Self::from_static(EventCategory::Message, "edited_reported");
    /// Canonical external message deletion published by the harness.
    pub const MESSAGE_DELETED: Self = Self::from_static(EventCategory::Message, "deleted");
    /// Extension report offering an external message deletion.
    pub const MESSAGE_DELETED_REPORTED: Self =
        Self::from_static(EventCategory::Message, "deleted_reported");
    /// Canonical external message move published by the harness.
    pub const MESSAGE_MOVED: Self = Self::from_static(EventCategory::Message, "moved");
    /// Extension report offering an external message move.
    pub const MESSAGE_MOVED_REPORTED: Self =
        Self::from_static(EventCategory::Message, "moved_reported");
    /// Canonical external reaction addition published by the harness.
    pub const MESSAGE_REACTION_ADDED: Self =
        Self::from_static(EventCategory::Message, "reaction_added");
    /// Extension report offering an external reaction addition.
    pub const MESSAGE_REACTION_ADDED_REPORTED: Self =
        Self::from_static(EventCategory::Message, "reaction_added_reported");
    /// Canonical external reaction removal published by the harness.
    pub const MESSAGE_REACTION_REMOVED: Self =
        Self::from_static(EventCategory::Message, "reaction_removed");
    /// Extension report offering an external reaction removal.
    pub const MESSAGE_REACTION_REMOVED_REPORTED: Self =
        Self::from_static(EventCategory::Message, "reaction_removed_reported");
    /// Canonical remote send success published by the harness.
    pub const MESSAGE_SENT: Self = Self::from_static(EventCategory::Message, "sent");
    /// Extension report offering a remote send success.
    pub const MESSAGE_SENT_REPORTED: Self =
        Self::from_static(EventCategory::Message, "sent_reported");

    pub const EXTENSION_STARTING: Self = Self::from_static(EventCategory::Extension, "starting");
    pub const EXTENSION_READY: Self = Self::from_static(EventCategory::Extension, "ready");
    pub const EXTENSION_EXITED: Self = Self::from_static(EventCategory::Extension, "exited");
    pub const EXTENSION_RESTARTING: Self =
        Self::from_static(EventCategory::Extension, "restarting");
    /// Complete extension-authored session discovery source snapshot.
    pub const EXTENSION_SESSION_DISCOVERY_SNAPSHOT_DECLARED: Self = Self::from_static(
        EventCategory::Extension,
        "session_discovery_snapshot_declared",
    );
    /// Complete extension-authored agent-initialization discovery source
    /// snapshot.
    pub const EXTENSION_AGENT_DISCOVERY_SNAPSHOT_DECLARED: Self = Self::from_static(
        EventCategory::Extension,
        "agent_discovery_snapshot_declared",
    );
    pub const EXTENSION_CONTEXT_PROVIDER_REGISTER: Self =
        Self::from_static(EventCategory::Extension, "context_provider_register");
    pub const EXTENSION_SESSION_CONTEXT_PROVIDER_REGISTER: Self = Self::from_static(
        EventCategory::Extension,
        "session_context_provider_register",
    );
    pub const EXTENSION_CONTEXT_READY: Self =
        Self::from_static(EventCategory::Extension, "context_ready");
    pub const EXTENSION_SESSION_CONTEXT_READY: Self =
        Self::from_static(EventCategory::Extension, "session_context_ready");
    pub const EXTENSION_AGENT_CONTEXT_PUBLISH: Self =
        Self::from_static(EventCategory::Extension, "agent_context_publish");
    pub const EXTENSION_PROMPT_FRAGMENT_PUBLISH: Self =
        Self::from_static(EventCategory::Extension, "prompt_fragment_publish");
    pub const EXTENSION_INTERNAL_PROMPT_SUBMIT_REQUEST: Self =
        Self::from_static(EventCategory::Extension, "internal_prompt_submit_request");
    pub const AGENT_START_REQUEST: Self = Self::from_static(EventCategory::Agent, "start_request");
    pub const AGENT_START_ACCEPTED: Self =
        Self::from_static(EventCategory::Agent, "start_accepted");
    pub const AGENT_START_FAILED: Self = Self::from_static(EventCategory::Agent, "start_failed");
    pub const AGENT_START_RESULT: Self = Self::from_static(EventCategory::Agent, "start_result");
    pub const AGENT_MESSAGE_SENT: Self = Self::from_static(EventCategory::Agent, "message_sent");
    pub const AGENT_MESSAGE_RECEIVED: Self =
        Self::from_static(EventCategory::Agent, "message_received");
    /// Local coordinator decision or outbound review completion.
    pub const AGENT_PEER_MESSAGE_REVIEW_UPDATED: Self =
        Self::from_static(EventCategory::Agent, "peer_message_review_updated");
    pub const AGENT_STATE: Self = Self::from_static(EventCategory::Agent, "state");
    pub const AGENT_WATCHES_UPDATED: Self =
        Self::from_static(EventCategory::Agent, "watches_updated");
    pub const AGENT_STATS_UPDATED: Self = Self::from_static(EventCategory::Agent, "stats_updated");
    /// Configured-extension complete ambient runtime-indicator declaration.
    pub const AGENT_RUNTIME_INDICATORS_DECLARED: Self =
        Self::from_static(EventCategory::Agent, "runtime_indicators_declared");
    /// Durable harness-authored replacement of initialized agent context.
    pub const AGENT_INITIALIZATION_CONTEXT_SET: Self =
        Self::from_static(EventCategory::Agent, "initialization_context_set");
    /// Harness-authored main agent timer-list initialization.
    pub const AGENT_TIMER_PRESETS_APPLIED: Self =
        Self::from_static(EventCategory::Agent, "timer_presets_applied");
    /// Timer installation failed without replacing restored timers.
    pub const AGENT_TIMER_PRESETS_ABANDONED: Self =
        Self::from_static(EventCategory::Agent, "timer_presets_abandoned");
    pub const PROVIDER_MODELS_DECLARED: Self =
        Self::from_static(EventCategory::Provider, "models_declared");
    pub const PROVIDER_MODELS_UPDATED: Self =
        Self::from_static(EventCategory::Provider, "models_updated");
    pub const PROVIDER_MODEL_DECLARATION_DIAGNOSTIC: Self =
        Self::from_static(EventCategory::Provider, "model_declaration_diagnostic");
    pub const PROVIDER_QUOTA_REPLACE_REPORTED: Self =
        Self::from_static(EventCategory::Provider, "quota_replace_reported");
    pub const PROVIDER_QUOTA_PATCH_REPORTED: Self =
        Self::from_static(EventCategory::Provider, "quota_patch_reported");
    pub const PROVIDER_QUOTA_CLEAR_REPORTED: Self =
        Self::from_static(EventCategory::Provider, "quota_clear_reported");
    pub const PROVIDER_TOOL_RESULT: Self =
        Self::from_static(EventCategory::Provider, "tool_result");
    pub const PROVIDER_TOOL_ERROR: Self = Self::from_static(EventCategory::Provider, "tool_error");
    pub const PROVIDER_PROMPT_SUBMITTED_REPORTED: Self =
        Self::from_static(EventCategory::Provider, "prompt_submitted_reported");
    pub const PROVIDER_PROMPT_SUBMITTED: Self =
        Self::from_static(EventCategory::Provider, "prompt_submitted");
    pub const PROVIDER_RESPONSE_UPDATED_REPORTED: Self =
        Self::from_static(EventCategory::Provider, "response_updated_reported");
    pub const PROVIDER_RESPONSE_UPDATED: Self =
        Self::from_static(EventCategory::Provider, "response_updated");
    pub const PROVIDER_RESPONSE_FINISHED_REPORTED: Self =
        Self::from_static(EventCategory::Provider, "response_finished_reported");
    pub const PROVIDER_RESPONSE_FINISHED: Self =
        Self::from_static(EventCategory::Provider, "response_finished");
    /// Provider observation of a retry-safe unsuccessful finite attempt.
    pub const PROVIDER_ATTEMPT_FAILED_REPORTED: Self =
        Self::from_static(EventCategory::Provider, "attempt_failed_reported");
    /// Harness-canonical failed-attempt boundary and successor obligation.
    pub const PROVIDER_ATTEMPT_FAILED: Self =
        Self::from_static(EventCategory::Provider, "attempt_failed");
    /// Credential and finite-worker capacity admission observation.
    pub const PROVIDER_ATTEMPT_ADMISSION_REPORTED: Self =
        Self::from_static(EventCategory::Provider, "attempt_admission_reported");
    /// Credential-free profile epoch replacement observation.
    pub const PROVIDER_PROFILE_EPOCH_REPORTED: Self =
        Self::from_static(EventCategory::Provider, "profile_epoch_reported");
    pub const PROVIDER_STANDALONE_EXECUTION_ACCOUNTED: Self =
        Self::from_static(EventCategory::Provider, "standalone_execution_accounted");
    pub const PROVIDER_STANDALONE_EXECUTION_ACCOUNTING_CORRECTED: Self = Self::from_static(
        EventCategory::Provider,
        "standalone_execution_accounting_corrected",
    );
    /// Result of an atomic manual delayed-retry ownership check.
    pub const PROVIDER_RETRY_PROMPT_RESULT_REPORTED: Self =
        Self::from_static(EventCategory::Provider, "retry_prompt_result_reported");
    pub const PROVIDER_CACHE_MISS_DIAGNOSTIC_REPORTED: Self =
        Self::from_static(EventCategory::Provider, "cache_miss_diagnostic_reported");
    pub const PROVIDER_CACHE_MISS_DIAGNOSTIC: Self =
        Self::from_static(EventCategory::Provider, "cache_miss_diagnostic");
    pub const PROVIDER_CACHE_REFRESH_FINISHED_REPORTED: Self =
        Self::from_static(EventCategory::Provider, "cache_refresh_finished_reported");
    pub const PROVIDER_CACHE_REFRESH_FINISHED: Self =
        Self::from_static(EventCategory::Provider, "cache_refresh_finished");

    pub const HARNESS_NOTICE: Self = Self::from_static(EventCategory::Harness, "notice");
    pub const HARNESS_SESSION_DIR: Self = Self::from_static(EventCategory::Harness, "session_dir");
    pub const HARNESS_UI_DIR: Self = Self::from_static(EventCategory::Harness, "ui_dir");
    pub const HARNESS_MODELS_AVAILABLE: Self =
        Self::from_static(EventCategory::Harness, "models_available");
    pub const HARNESS_ROLES_AVAILABLE: Self =
        Self::from_static(EventCategory::Harness, "roles_available");
    /// Request to refresh one configured source after committed cwd mutation.
    pub const HARNESS_AGENT_DISCOVERY_REFRESH_REQUESTED: Self =
        Self::from_static(EventCategory::Harness, "agent_discovery_refresh_requested");
    /// Current harness-owned projection for one initialized agent.
    pub const HARNESS_AGENT_CONTEXT_INITIALIZED: Self =
        Self::from_static(EventCategory::Harness, "agent_context_initialized");
    /// Current harness-owned complete session skill snapshot.
    pub const HARNESS_SESSION_SKILLS_AVAILABLE: Self =
        Self::from_static(EventCategory::Harness, "session_skills_available");
    pub const HARNESS_ROLE_SELECTED: Self =
        Self::from_static(EventCategory::Harness, "role_selected");
    pub const HARNESS_CONTEXT_USAGE_CHANGED: Self =
        Self::from_static(EventCategory::Harness, "context_usage_changed");
    pub const HARNESS_PROVIDER_QUOTA_CHANGED: Self =
        Self::from_static(EventCategory::Harness, "provider_quota_changed");
    pub const HARNESS_AGENT_CONTEXT_USAGE_CHANGED: Self =
        Self::from_static(EventCategory::Harness, "agent_context_usage_changed");
    pub const HARNESS_EFFORTS_AVAILABLE: Self =
        Self::from_static(EventCategory::Harness, "efforts_available");
    pub const HARNESS_VERBOSITIES_AVAILABLE: Self =
        Self::from_static(EventCategory::Harness, "verbosities_available");
    pub const HARNESS_THINKING_SUMMARIES_AVAILABLE: Self =
        Self::from_static(EventCategory::Harness, "thinking_summaries_available");

    pub const UI_PROMPT_SUBMITTED: Self = Self::from_static(EventCategory::Ui, "prompt_submitted");
    pub const UI_ROLE_SELECT: Self = Self::from_static(EventCategory::Ui, "role_select");
    pub const UI_AGENT_MODEL_SELECT: Self =
        Self::from_static(EventCategory::Ui, "agent_model_select");
    pub const UI_AGENT_EFFORT_SELECT: Self =
        Self::from_static(EventCategory::Ui, "agent_effort_select");
    pub const UI_ROLE_UPDATE: Self = Self::from_static(EventCategory::Ui, "role_update");
    pub const UI_SHELL_COMMAND: Self = Self::from_static(EventCategory::Ui, "shell_command");
    pub const UI_CREATE_AGENT: Self = Self::from_static(EventCategory::Ui, "create_agent");
    /// Requester-directed terminal result of an agent-creation request.
    pub const UI_CREATE_AGENT_RESULT: Self =
        Self::from_static(EventCategory::Ui, "create_agent_result");
    pub const UI_NAVIGATE_TREE: Self = Self::from_static(EventCategory::Ui, "navigate_tree");
    pub const UI_COMPACT_REQUEST: Self = Self::from_static(EventCategory::Ui, "compact_request");
    pub const UI_PROMPT_DRAFT: Self = Self::from_static(EventCategory::Ui, "prompt_draft");
    pub const UI_FOCUS_CHANGED: Self = Self::from_static(EventCategory::Ui, "focus_changed");
    pub const UI_CANCEL_PROMPT: Self = Self::from_static(EventCategory::Ui, "cancel_prompt");
    /// Request to release one exact delayed provider retry.
    pub const UI_RETRY_PROMPT: Self = Self::from_static(EventCategory::Ui, "retry_prompt");
    /// Requester-directed result of a manual delayed-retry request.
    pub const UI_RETRY_PROMPT_RESULT: Self =
        Self::from_static(EventCategory::Ui, "retry_prompt_result");
    /// Request an absolute shared navigation mode.
    pub const UI_SET_AGENT_NAVIGATION_MODE: Self =
        Self::from_static(EventCategory::Ui, "set_agent_navigation_mode");
    /// Requester-directed result of a shared navigation-mode request.
    pub const UI_SET_AGENT_NAVIGATION_MODE_RESULT: Self =
        Self::from_static(EventCategory::Ui, "set_agent_navigation_mode_result");
    pub const UI_RECALL_QUEUED_PROMPT: Self =
        Self::from_static(EventCategory::Ui, "recall_queued_prompt");
    pub const UI_SET_AGENT_DISPLAY_NAME: Self =
        Self::from_static(EventCategory::Ui, "set_agent_display_name");

    pub const TERM_OSC1337_SET_USER_VAR: Self =
        Self::from_static(EventCategory::Term, "osc1337_set_user_var");
    pub const TERM_BELL: Self = Self::from_static(EventCategory::Term, "bell");

    pub const SHELL_COMMAND_PROGRESS: Self =
        Self::from_static(EventCategory::Shell, "command_progress");
    /// Peer-authored user-shell progress awaiting routed-command validation.
    pub const SHELL_COMMAND_PROGRESS_REPORTED: Self =
        Self::from_static(EventCategory::Shell, "command_progress_reported");
    pub const SHELL_COMMAND_FINISHED: Self =
        Self::from_static(EventCategory::Shell, "command_finished");
    /// Peer-authored user-shell completion awaiting routed-command validation.
    pub const SHELL_COMMAND_FINISHED_REPORTED: Self =
        Self::from_static(EventCategory::Shell, "command_finished_reported");

    pub const AGENT_PROMPT_SUBMITTED: Self =
        Self::from_static(EventCategory::Agent, "prompt_submitted");
    pub const AGENT_PROMPT_QUEUED: Self = Self::from_static(EventCategory::Agent, "prompt_queued");
    pub const AGENT_PROMPT_RECALLED: Self =
        Self::from_static(EventCategory::Agent, "prompt_recalled");
    /// A queued prompt was rejected before provider dispatch.
    pub const AGENT_PROMPT_REJECTED: Self =
        Self::from_static(EventCategory::Agent, "prompt_rejected");
    pub const AGENT_PROMPT_STEERED: Self =
        Self::from_static(EventCategory::Agent, "prompt_steered");
    pub const AGENT_COMPACTION_TRIGGERED: Self =
        Self::from_static(EventCategory::Agent, "compaction_triggered");
    pub const AGENT_COMPACTED: Self = Self::from_static(EventCategory::Agent, "compacted");
    pub const AGENT_COMPACTION_ARCHIVE_READY: Self =
        Self::from_static(EventCategory::Agent, "compaction_archive_ready");
    pub const AGENT_STANDALONE_COMPACTION_STARTED: Self =
        Self::from_static(EventCategory::Agent, "standalone_compaction_started");
    pub const AGENT_MANUAL_COMPACTION_REQUESTED: Self =
        Self::from_static(EventCategory::Agent, "manual_compaction_requested");
    pub const AGENT_MANUAL_COMPACTION_REQUEST_FAILED: Self =
        Self::from_static(EventCategory::Agent, "manual_compaction_request_failed");
    pub const AGENT_MANUAL_COMPACTION_REQUEST_SATISFIED: Self =
        Self::from_static(EventCategory::Agent, "manual_compaction_request_satisfied");
    pub const AGENT_STANDALONE_COMPACTION_FAILED: Self =
        Self::from_static(EventCategory::Agent, "standalone_compaction_failed");
    pub const AGENT_INFERENCE_DISPATCH_STARTED: Self =
        Self::from_static(EventCategory::Agent, "inference_dispatch_started");
    /// Harness observed a declared call enter runtime dispatch.
    pub const AGENT_TOOL_DISPATCH_OBSERVED: Self =
        Self::from_static(EventCategory::Agent, "tool_dispatch_observed");
    /// Harness observed a declared call move to background execution.
    pub const AGENT_TOOL_BACKGROUNDED_OBSERVED: Self =
        Self::from_static(EventCategory::Agent, "tool_backgrounded_observed");
    /// Harness recognized a successfully parsed declared wait invocation.
    pub const AGENT_TOOL_WAIT_OBSERVED: Self =
        Self::from_static(EventCategory::Agent, "tool_wait_observed");
    /// Harness installed an active waiter.
    pub const AGENT_TOOL_WAIT_REGISTERED: Self =
        Self::from_static(EventCategory::Agent, "tool_wait_registered");
    /// Harness queued activating input.
    pub const AGENT_ACTIVATION_QUEUED: Self =
        Self::from_static(EventCategory::Agent, "activation_queued");
    /// Harness settled a wait invocation.
    pub const AGENT_TOOL_WAIT_SETTLED: Self =
        Self::from_static(EventCategory::Agent, "tool_wait_settled");
    /// Harness accepted a cancellation request for a declared call.
    pub const AGENT_TOOL_CANCELLATION_REQUESTED: Self =
        Self::from_static(EventCategory::Agent, "tool_cancellation_requested");
    /// Harness classified the cause of a canonical tool terminal.
    pub const AGENT_TOOL_TERMINAL_CLASSIFIED: Self =
        Self::from_static(EventCategory::Agent, "tool_terminal_classified");
    pub const AGENT_STARTED: Self = Self::from_static(EventCategory::Agent, "started");
    pub const AGENT_USER_INTERACTION_RECORDED: Self =
        Self::from_static(EventCategory::Agent, "user_interaction_recorded");
    pub const AGENT_DISPLAY_NAME_SET: Self =
        Self::from_static(EventCategory::Agent, "display_name_set");
    /// An authorized agent explicitly requested user input.
    pub const AGENT_ATTENTION_REQUESTED: Self =
        Self::from_static(EventCategory::Agent, "attention_requested");
    pub const AGENT_METADATA_SET: Self = Self::from_static(EventCategory::Agent, "metadata_set");
    pub const AGENT_METADATA_UNSET: Self =
        Self::from_static(EventCategory::Agent, "metadata_unset");
    pub const AGENT_METADATA_SET_REQUEST: Self =
        Self::from_static(EventCategory::Agent, "metadata_set_request");
    pub const AGENT_METADATA_UNSET_REQUEST: Self =
        Self::from_static(EventCategory::Agent, "metadata_unset_request");
    pub const AGENT_REPLAY_COMPLETE: Self =
        Self::from_static(EventCategory::Agent, "replay_complete");
    pub const AGENT_RUNTIME_UNAVAILABLE: Self =
        Self::from_static(EventCategory::Agent, "runtime_unavailable");
    /// Stable native route policy on the session control stream.
    pub const SESSION_CHANNEL_ROUTE_CHANGED: Self =
        Self::from_static(EventCategory::Session, "channel_route_changed");
    /// Exact-generation consent decision on the session control stream.
    pub const SESSION_PEER_CONSENT_CHANGED: Self =
        Self::from_static(EventCategory::Session, "peer_consent_changed");
    /// One scoped peer lane on the owning local session's control stream.
    pub const SESSION_PEER_LANE_CHANGED: Self =
        Self::from_static(EventCategory::Session, "peer_lane_changed");
    pub const SESSION_STARTED: Self = Self::from_static(EventCategory::Session, "started");
    pub const SESSION_SHUTDOWN: Self = Self::from_static(EventCategory::Session, "shutdown");
    pub const SESSION_AGENT_LOADED: Self =
        Self::from_static(EventCategory::Session, "agent_loaded");
    pub const SESSION_AGENT_UNLOADED: Self =
        Self::from_static(EventCategory::Session, "agent_unloaded");
    pub const SESSION_REPLAY_COMPLETE: Self =
        Self::from_static(EventCategory::Session, "replay_complete");
    pub const AGENT_PROMPT_CREATED: Self =
        Self::from_static(EventCategory::Agent, "prompt_created");
    /// Content-free provider attempt admission.
    pub const AGENT_PROVIDER_ATTEMPT_PREPARE_REQUESTED: Self =
        Self::from_static(EventCategory::Agent, "provider_attempt_prepare_requested");
    /// Single-use prepared attempt execution grant.
    pub const AGENT_PROVIDER_ATTEMPT_EXECUTE_REQUESTED: Self =
        Self::from_static(EventCategory::Agent, "provider_attempt_execute_requested");
    /// Release unused provider preparation or finite-worker capacity.
    pub const AGENT_PROVIDER_ATTEMPT_RELEASE_REQUESTED: Self =
        Self::from_static(EventCategory::Agent, "provider_attempt_release_requested");
    pub const AGENT_PROMPT_STARTED: Self =
        Self::from_static(EventCategory::Agent, "prompt_started");
    pub const AGENT_OUTER_TURN_STARTED: Self =
        Self::from_static(EventCategory::Agent, "outer_turn_started");
    /// A harness-accepted foreground exec answer.
    pub const AGENT_EXEC_FINAL: Self = Self::from_static(EventCategory::Agent, "exec_final");
    pub const AGENT_OUTER_TURN_FINISHED: Self =
        Self::from_static(EventCategory::Agent, "outer_turn_finished");
    pub const AGENT_PROMPT_TERMINATED: Self =
        Self::from_static(EventCategory::Agent, "prompt_terminated");
    pub const AGENT_PROMPT_FAILED: Self = Self::from_static(EventCategory::Agent, "prompt_failed");
    pub const AGENT_PROMPT_PREWARM_REQUESTED: Self =
        Self::from_static(EventCategory::Agent, "prompt_prewarm_requested");
    pub const AGENT_CACHE_REFRESH_REQUESTED: Self =
        Self::from_static(EventCategory::Agent, "cache_refresh_requested");
    pub const AGENT_CACHE_REFRESH_CANCEL_REQUESTED: Self =
        Self::from_static(EventCategory::Agent, "cache_refresh_cancel_requested");
    pub const AGENT_USER_MESSAGE_INJECTED: Self =
        Self::from_static(EventCategory::Agent, "user_message_injected");
    /// Generic configured-extension passive transcript request.
    pub const EXT_PASSIVE_CONTEXT_APPEND_REQUEST: Self =
        Self::from_static(EventCategory::Extension, "passive_context_append_request");
    /// Request a transient extension-owned activity hold transition.
    pub const EXT_ACTIVITY_LEASE_REQUEST: Self =
        Self::from_static(EventCategory::Extension, "activity_lease_request");
    /// Confirm an actual activity hold disposition.
    pub const EXT_ACTIVITY_LEASE_RESULT: Self =
        Self::from_static(EventCategory::Extension, "activity_lease_result");
    /// Generic passive append outcome.
    pub const EXT_PASSIVE_CONTEXT_APPEND_RESULT: Self =
        Self::from_static(EventCategory::Extension, "passive_context_append_result");
    /// Canonical passive transcript fact.
    pub const AGENT_PASSIVE_CONTEXT_APPENDED: Self =
        Self::from_static(EventCategory::Agent, "passive_context_appended");
    pub const AGENT_HEAD_MOVED: Self = Self::from_static(EventCategory::Agent, "head_moved");
}

fn validate_event_segment(segment: &str) -> Option<()> {
    (!segment.is_empty() && !segment.contains('.')).then_some(())
}

impl fmt::Display for EventName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.category, self.call)
    }
}

impl FromStr for EventName {
    type Err = ParseEventNameError;

    /// Always succeeds for well-formed `"a.b"` input with exactly two
    /// non-empty segments. Unknown categories survive as
    /// [`EventCategory::Other`]; unknown `call` segments survive as owned
    /// strings. Errors on missing-dot input, empty segments, or extra dots.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let Some((cat, call)) = value.split_once('.') else {
            return Err(ParseEventNameError {
                invalid_name: value.to_owned(),
            });
        };
        Self::try_new(EventCategory::from_wire(cat), EventCall::new(call)).ok_or_else(|| {
            ParseEventNameError {
                invalid_name: value.to_owned(),
            }
        })
    }
}

impl Serialize for EventName {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for EventName {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(path_serde_de::Error::custom)
    }
}

/// Error returned when an event-name string lacks the required
/// `<category>.<call>` shape or contains an empty segment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParseEventNameError {
    invalid_name: String,
}

impl ParseEventNameError {
    /// Return the invalid input string.
    #[must_use]
    pub fn invalid_name(&self) -> &str {
        &self.invalid_name
    }
}

impl fmt::Display for ParseEventNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "malformed event name (expected 'category.call'): {}",
            self.invalid_name
        )
    }
}

impl std::error::Error for ParseEventNameError {}

// ---------------------------------------------------------------------------
// Protocol participant types and selectors
// ---------------------------------------------------------------------------

/// The type of participant speaking the protocol.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    /// Provider backend events.
    Provider,
    /// Tool execution events.
    Tool,
    /// Extension-provided UI action events.
    Action,
    /// User-interface request events.
    Ui,
    /// Harness/core protocol participant.
    Core,
    /// External protocol participant outside the harness process.
    External,
}

/// A subscription selector used by [`crate::Subscribe`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum EventSelector {
    /// Match one exact event name.
    Exact(EventName),
    /// Match any event whose dotted name starts with this prefix.
    Prefix(String),
}
