use std::collections::BTreeMap;
use std::path::Path;

use serde::de::DeserializeOwned;

use crate::{ClientError, ClientHandle, ClientResult};

/// Context passed to a live tool dispatch handler.
pub struct ToolContext<'a, State> {
    /// Mutable extension state shared by handlers.
    pub state: &'a mut State,
    /// Live `tool.started` payload selected by tool name.
    pub invoke: &'a tau_proto::ToolStarted,
    /// Cloneable handle for sending frames to the harness.
    pub handle: ClientHandle,
    /// Logical/local name declared for this handler.
    pub(crate) local_tool_name: &'a tau_proto::ToolName,
    /// Stop flag checked by the runner after this handler returns.
    pub(crate) stop_requested: &'a mut bool,
}

impl<'a, State> ToolContext<'a, State> {
    /// Returns the live `tool.started` payload selected by tool name.
    #[must_use]
    pub fn invoke(&self) -> &tau_proto::ToolStarted {
        self.invoke
    }

    /// Returns a cloneable handle for sending frames to the harness.
    #[must_use]
    pub fn handle(&self) -> ClientHandle {
        self.handle.clone()
    }

    /// Returns the logical/local declared tool name, independent of the
    /// configured wire prefix.
    #[must_use]
    pub fn local_tool_name(&self) -> &tau_proto::ToolName {
        self.local_tool_name
    }

    /// Emits a durable event through the harness.
    pub fn emit(&self, event: tau_proto::Event) -> ClientResult<()> {
        self.handle.emit(event)
    }

    /// Submit a transient successful completion for this routed tool call.
    ///
    /// This contextual helper binds the routed call id, final wire tool name,
    /// and originator from [`Self::invoke`]. The caller still supplies the
    /// result payload, tool type, provider content, kind, and display
    /// metadata.
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn report_result(&self, mut result: tau_proto::ToolResult) -> ClientResult<()> {
        result.call_id = self.invoke.call_id.clone();
        result.tool_name = self.invoke.tool_name.clone();
        result.originator = self.invoke.originator.clone();
        self.handle.report_tool_result(result)
    }

    /// Submit a transient failed completion for this routed tool call.
    ///
    /// This contextual helper binds the routed call id, final wire tool name,
    /// and originator from [`Self::invoke`]. The caller still supplies the
    /// failure payload, tool type, and display metadata.
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn report_error(&self, mut error: tau_proto::ToolError) -> ClientResult<()> {
        error.call_id = self.invoke.call_id.clone();
        error.tool_name = self.invoke.tool_name.clone();
        error.originator = self.invoke.originator.clone();
        self.handle.report_tool_error(error)
    }

    /// Submit a transient cancellation for this routed tool call.
    ///
    /// This contextual helper binds the routed call id and final wire tool name
    /// from [`Self::invoke`]. The caller still supplies the tool type.
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn report_cancelled(&self, mut cancelled: tau_proto::ToolCancelled) -> ClientResult<()> {
        cancelled.call_id = self.invoke.call_id.clone();
        cancelled.tool_name = self.invoke.tool_name.clone();
        self.handle.report_tool_cancelled(cancelled)
    }

    /// Requests that the runner stop after the current message is handled.
    pub fn request_stop(&mut self) {
        *self.stop_requested = true;
    }
}

/// Context passed to a live action dispatch handler.
pub struct ActionContext<'a, State> {
    /// Mutable extension state shared by handlers.
    pub state: &'a mut State,
    /// Live `action.invoke` payload routed by the harness and selected by
    /// action id.
    pub invoke: &'a tau_proto::ActionInvoke,
    /// Cloneable handle for sending frames to the harness.
    pub handle: ClientHandle,
}

impl<'a, State> ActionContext<'a, State> {
    /// Returns the live `action.invoke` payload routed by the harness and
    /// selected by action id.
    #[must_use]
    pub fn invoke(&self) -> &tau_proto::ActionInvoke {
        self.invoke
    }

    /// Returns a cloneable handle for sending frames to the harness.
    #[must_use]
    pub fn handle(&self) -> ClientHandle {
        self.handle.clone()
    }

    /// Emits a durable event through the harness.
    pub fn emit(&self, event: tau_proto::Event) -> ClientResult<()> {
        self.handle.emit(event)
    }
}

/// Context passed to a typed configuration handler.
pub struct ConfigureContext<'a, State, Config> {
    /// Mutable extension state shared by handlers.
    pub state: &'a mut State,
    /// Parsed typed configuration value.
    pub config: Config,
    /// Original configure message metadata from the harness.
    pub configure: &'a tau_proto::Configure,
    /// Cloneable handle for sending frames to the harness.
    pub handle: ClientHandle,
}

/// Context passed to an untyped configuration handler.
pub struct RawConfigureContext<'a, State> {
    /// Mutable extension state shared by handlers.
    pub state: &'a mut State,
    /// Original configure message from the harness.
    pub configure: &'a tau_proto::Configure,
    /// Cloneable handle for sending frames to the harness.
    pub handle: ClientHandle,
}

/// Context passed to a configuration error hook.
pub struct ConfigureErrorContext<'a, State> {
    /// Mutable extension state shared by handlers.
    pub state: &'a mut State,
    /// Original configure message metadata from the harness.
    pub configure: &'a tau_proto::Configure,
    /// Human-readable error message that will be reported as `ConfigError`.
    pub message: &'a str,
    /// Cloneable handle for sending frames to the harness.
    pub handle: ClientHandle,
}

impl<'a, State> RawConfigureContext<'a, State> {
    /// Parses the raw config payload as the requested typed config.
    ///
    /// # Errors
    ///
    /// Returns a handler error containing the configuration decode diagnostic
    /// when the CBOR payload cannot be deserialized as `Config`.
    pub fn parse_config<Config: DeserializeOwned>(&self) -> Result<Config, ClientError> {
        crate::config::parse_config(&self.configure.config).map_err(ClientError::handler)
    }

    /// Returns the configured extension instance name.
    #[must_use]
    pub fn instance_name(&self) -> &tau_proto::ExtensionName {
        &self.configure.instance_name
    }

    /// Returns the harness-assigned extension state directory, if any.
    #[must_use]
    pub fn state_dir(&self) -> Option<&Path> {
        self.configure.state_dir.as_deref()
    }

    /// Returns the secrets authorized for this extension instance.
    #[must_use]
    pub fn secrets(&self) -> &BTreeMap<String, tau_proto::SecretValue> {
        &self.configure.secrets
    }

    /// Returns this instance's declared optional secrets resolved as absent.
    /// An unlisted missing reference must not be treated as optional.
    #[must_use]
    pub fn absent_optional_secrets(&self) -> &std::collections::BTreeSet<String> {
        &self.configure.absent_optional_secrets
    }

    /// Returns a cloneable handle for sending frames to the harness.
    #[must_use]
    pub fn handle(&self) -> ClientHandle {
        self.handle.clone()
    }
}

impl<'a, State> ConfigureErrorContext<'a, State> {
    /// Returns the configured extension instance name.
    #[must_use]
    pub fn instance_name(&self) -> &tau_proto::ExtensionName {
        &self.configure.instance_name
    }

    /// Returns the harness-assigned extension state directory, if any.
    #[must_use]
    pub fn state_dir(&self) -> Option<&Path> {
        self.configure.state_dir.as_deref()
    }

    /// Returns the human-readable error message that will be reported.
    #[must_use]
    pub fn message(&self) -> &str {
        self.message
    }

    /// Returns a cloneable handle for sending frames to the harness.
    #[must_use]
    pub fn handle(&self) -> ClientHandle {
        self.handle.clone()
    }
}

impl<'a, State, Config> ConfigureContext<'a, State, Config> {
    /// Returns the parsed typed configuration value.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Returns the configured extension instance name.
    #[must_use]
    pub fn instance_name(&self) -> &tau_proto::ExtensionName {
        &self.configure.instance_name
    }

    /// Returns the harness-assigned extension state directory, if any.
    #[must_use]
    pub fn state_dir(&self) -> Option<&Path> {
        self.configure.state_dir.as_deref()
    }

    /// Returns the secrets authorized for this extension instance.
    #[must_use]
    pub fn secrets(&self) -> &BTreeMap<String, tau_proto::SecretValue> {
        &self.configure.secrets
    }

    /// Returns this instance's declared optional secrets resolved as absent.
    /// An unlisted missing reference must not be treated as optional.
    #[must_use]
    pub fn absent_optional_secrets(&self) -> &std::collections::BTreeSet<String> {
        &self.configure.absent_optional_secrets
    }

    /// Returns a cloneable handle for sending frames to the harness.
    #[must_use]
    pub fn handle(&self) -> ClientHandle {
        self.handle.clone()
    }
}

/// Context passed to a typed event handler.
pub struct EventContext<'a, State, Payload> {
    /// True when this live tool start is for observation only.
    pub tool_start_observer: bool,
    /// Authenticated original live publisher, absent for legacy/replay input.
    pub publisher: Option<&'a tau_proto::EventPublisher>,
    /// Mutable extension state shared by handlers.
    pub state: &'a mut State,
    /// Typed event payload selected from the delivery.
    pub event: &'a Payload,
    /// True when the delivery is replaying historical state.
    pub replay: bool,
    /// Runtime or historical append timestamp attached to the delivery.
    pub recorded_at: Option<tau_proto::UnixMicros>,
    /// Cloneable handle for sending frames to the harness.
    pub handle: ClientHandle,
}

impl<'a, State, Payload> EventContext<'a, State, Payload> {
    /// Returns the typed event payload selected from the delivery.
    #[must_use]
    pub fn event(&self) -> &Payload {
        self.event
    }

    /// Returns true when this delivery is replaying historical state.
    #[must_use]
    pub fn is_replay(&self) -> bool {
        self.replay
    }

    /// Returns a cloneable handle for sending frames to the harness.
    #[must_use]
    pub fn handle(&self) -> ClientHandle {
        self.handle.clone()
    }
}

/// Context passed to a raw event delivery handler.
pub struct RawEventContext<'a, State> {
    /// Mutable extension state shared by handlers.
    pub state: &'a mut State,
    /// Full event delivery from the harness.
    pub delivery: &'a tau_proto::EventDelivery,
    /// Cloneable handle for sending frames to the harness.
    pub handle: ClientHandle,
}

impl<'a, State> RawEventContext<'a, State> {
    /// Returns the delivered event.
    #[must_use]
    pub fn event(&self) -> &tau_proto::Event {
        self.delivery.event()
    }

    /// Returns true when this delivery is replaying historical state.
    #[must_use]
    pub fn is_replay(&self) -> bool {
        self.delivery.is_replay()
    }

    /// Returns the runtime or historical append timestamp attached to the
    /// delivery.
    #[must_use]
    pub fn recorded_at(&self) -> Option<tau_proto::UnixMicros> {
        self.delivery.recorded_at
    }

    /// Returns a cloneable handle for sending frames to the harness.
    #[must_use]
    pub fn handle(&self) -> ClientHandle {
        self.handle.clone()
    }
}

/// Context passed to an intercept handler.
pub struct InterceptContext<'a, State> {
    /// Mutable extension state shared by handlers.
    pub state: &'a mut State,
    /// Intercept request from the harness.
    pub request: &'a tau_proto::InterceptRequest,
    /// Cloneable handle for sending frames to the harness.
    pub handle: ClientHandle,
}

impl<'a, State> InterceptContext<'a, State> {
    /// Returns the event offered to this interceptor.
    #[must_use]
    pub fn event(&self) -> &tau_proto::Event {
        self.request.event.as_ref()
    }

    /// Returns whether the original publish requested semantic persistence.
    #[must_use]
    pub fn persist(&self) -> bool {
        self.request.persist
    }

    /// Returns a cloneable handle for sending frames to the harness.
    #[must_use]
    pub fn handle(&self) -> ClientHandle {
        self.handle.clone()
    }

    /// Emits a durable event while handling the intercept request.
    pub fn emit(&self, event: tau_proto::Event) -> ClientResult<()> {
        self.handle.emit(event)
    }

    /// Emits a transient event while handling the intercept request.
    pub fn emit_transient(&self, event: tau_proto::Event) -> ClientResult<()> {
        self.handle.emit_transient(event)
    }
}
