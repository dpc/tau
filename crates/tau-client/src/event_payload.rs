/// Typed event payloads that can be selected from a [`tau_proto::Event`].
///
/// This crate currently provides implementations only for the first-party
/// payloads listed in this module. Downstream crates cannot implement this
/// trait for additional `tau_proto` payloads because both the trait and payload
/// type would be foreign to them; use [`crate::ExtensionBuilder::on_raw`] or
/// [`crate::ExtensionBuilder::on_raw_live`] for unsupported first-party
/// variants or extension-owned custom events.
pub trait EventPayload {
    /// Canonical event name for this payload type.
    const NAME: tau_proto::EventName;

    /// Returns the typed payload when `event` carries this payload type.
    fn from_event(event: &tau_proto::Event) -> Option<&Self>;
}

macro_rules! impl_event_payload {
    ($variant:ident, $name:ident) => {
        impl EventPayload for tau_proto::$variant {
            const NAME: tau_proto::EventName = tau_proto::EventName::$name;

            fn from_event(event: &tau_proto::Event) -> Option<&Self> {
                match event {
                    tau_proto::Event::$variant(payload) => Some(payload),
                    _ => None,
                }
            }
        }
    };
}

impl_event_payload!(ExtActivityLeaseRequest, EXT_ACTIVITY_LEASE_REQUEST);
impl_event_payload!(ExtActivityLeaseResult, EXT_ACTIVITY_LEASE_RESULT);
impl_event_payload!(ToolStarted, TOOL_STARTED);
impl_event_payload!(ToolCancelRequest, TOOL_CANCEL_REQUEST);
impl_event_payload!(ToolCancellationScheduled, TOOL_CANCELLATION_SCHEDULED);
impl_event_payload!(AgentStarted, AGENT_STARTED);
impl_event_payload!(AgentMetadataSet, AGENT_METADATA_SET);
impl_event_payload!(AgentMetadataUnset, AGENT_METADATA_UNSET);
impl_event_payload!(AgentReplayComplete, AGENT_REPLAY_COMPLETE);
impl_event_payload!(AgentPromptSubmitted, AGENT_PROMPT_SUBMITTED);
impl_event_payload!(AgentPromptSteered, AGENT_PROMPT_STEERED);
impl_event_payload!(HarnessNotice, HARNESS_NOTICE);
impl_event_payload!(SessionStarted, SESSION_STARTED);
impl_event_payload!(SessionAgentLoaded, SESSION_AGENT_LOADED);
impl_event_payload!(SessionAgentUnloaded, SESSION_AGENT_UNLOADED);
impl_event_payload!(SessionShutdown, SESSION_SHUTDOWN);
impl_event_payload!(SessionReplayComplete, SESSION_REPLAY_COMPLETE);
impl_event_payload!(
    ExtensionSessionDiscoverySnapshotDeclared,
    EXTENSION_SESSION_DISCOVERY_SNAPSHOT_DECLARED
);
impl_event_payload!(
    ExtensionAgentDiscoverySnapshotDeclared,
    EXTENSION_AGENT_DISCOVERY_SNAPSHOT_DECLARED
);
impl_event_payload!(
    AgentInitializationContextSet,
    AGENT_INITIALIZATION_CONTEXT_SET
);
impl_event_payload!(
    HarnessAgentContextInitialized,
    HARNESS_AGENT_CONTEXT_INITIALIZED
);
impl_event_payload!(
    HarnessAgentDiscoveryRefreshRequested,
    HARNESS_AGENT_DISCOVERY_REFRESH_REQUESTED
);
impl_event_payload!(
    HarnessSessionSkillsAvailable,
    HARNESS_SESSION_SKILLS_AVAILABLE
);
impl_event_payload!(StartAgentAccepted, AGENT_START_ACCEPTED);
impl_event_payload!(AgentStartFailed, AGENT_START_FAILED);
impl_event_payload!(StartAgentResult, AGENT_START_RESULT);
impl_event_payload!(UiCreateAgentResult, UI_CREATE_AGENT_RESULT);
impl_event_payload!(AgentPromptFailed, AGENT_PROMPT_FAILED);
impl_event_payload!(UiShellCommand, UI_SHELL_COMMAND);
