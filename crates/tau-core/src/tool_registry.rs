//! Live tool registration tracking and routing of `tool.request` events
//! to the connection that owns each tool.

use std::collections::HashMap;
use std::error::Error;
use std::fmt;

use tau_proto::{
    ConnectionId, PromptFragment, ToolExampleValidationError, ToolGroup, ToolName, ToolRequest,
    ToolSpec, ToolStarted, validate_tool_examples,
};

use crate::connection::RouteError;

mod signature;

/// Kind of provider registered for a tool name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolProviderKind {
    /// Tool is handled inside the harness after `tool.started` is published.
    Internal,
    /// Tool is handled by the extension connection that registered it.
    Extension,
}

/// Registry input for one harness-accepted tool definition.
///
/// The harness translates a committed peer declaration into this neutral core
/// type only after completing protocol authorship and lifecycle validation.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolRegistration {
    /// Tool metadata made available for routing and prompt assembly.
    pub tool: ToolSpec,
    /// Optional group containing this tool.
    pub tool_group: Option<ToolGroup>,
    /// Optional system-prompt fragment enabled with this tool.
    pub prompt_fragment: Option<PromptFragment>,
}

/// One live provider registered for a tool name.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolProvider {
    /// Connection that registered this tool, or a stable synthetic id for an
    /// internal harness-owned provider.
    pub connection_id: ConnectionId,
    /// Whether this provider is internal to the harness or extension-owned.
    pub kind: ToolProviderKind,
    /// Tool metadata advertised to the model and used for routing.
    pub tool: ToolSpec,
    /// Display metadata derived without modifying the wire declaration.
    signature: signature::Signature,
    /// Optional group this tool belongs to.
    pub tool_group: Option<ToolGroup>,
    /// Optional prompt fragment template contributed while this tool is
    /// enabled.
    pub prompt_fragment: Option<PromptFragment>,
}

/// Error emitted by the tool registry while rejecting a bad registration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolRegistrationError {
    /// A different live connection already owns the final internal name.
    DuplicateName {
        /// Conflicting final internal name.
        tool_name: ToolName,
        /// Stable ids of the current owners.
        existing_provider_ids: Vec<ConnectionId>,
    },
    /// The declaration contains an invalid example.
    InvalidExample(ToolExampleValidationError),
}

impl fmt::Display for ToolRegistrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateName {
                tool_name,
                existing_provider_ids,
            } => write!(
                f,
                "tool `{tool_name}` is already owned by connection(s) {}",
                existing_provider_ids
                    .iter()
                    .map(ConnectionId::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::InvalidExample(error) => error.fmt(f),
        }
    }
}

impl Error for ToolRegistrationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::DuplicateName { .. } => None,
            Self::InvalidExample(error) => Some(error),
        }
    }
}

/// Summary of one registration call.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RegisterToolReport {
    pub errors: Vec<ToolRegistrationError>,
}

/// Error returned when a tool tool request cannot be routed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolRouteError {
    NoProvider { tool_name: ToolName },
    Route(RouteError),
}

impl fmt::Display for ToolRouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoProvider { tool_name } => write!(f, "no live provider for tool: {tool_name}"),
            Self::Route(error) => write!(f, "failed to route tool tool request: {error}"),
        }
    }
}

impl Error for ToolRouteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::NoProvider { .. } => None,
            Self::Route(error) => Some(error),
        }
    }
}

/// Destination selected for a routed tool request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolRouteTarget {
    /// Harness-owned tool. No extension connection owns the call; the harness
    /// handles the later `tool.started` event itself.
    Internal,
    /// Extension connection that registered the selected tool.
    Extension(ConnectionId),
}

/// Summary of one `tool.request` routing decision.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolRouteReport {
    /// Selected destination for the accepted request.
    pub target: ToolRouteTarget,
    pub invoke: ToolStarted,
}

/// Live tool registration state keyed by connection and tool name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolRegistry {
    providers_by_tool: HashMap<ToolName, Vec<ToolProvider>>,
    tools_by_connection: HashMap<ConnectionId, Vec<ToolName>>,
}

impl ToolRegistry {
    /// Creates an empty tool registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers one tool for a live provider connection without a prompt
    /// fragment.
    pub fn register(&mut self, connection_id: &ConnectionId, tool: ToolSpec) -> RegisterToolReport {
        self.register_provider(
            connection_id,
            ToolRegistration {
                tool,
                tool_group: None,
                prompt_fragment: None,
            },
            ToolProviderKind::Extension,
        )
    }

    /// Registers one harness-owned tool without a prompt fragment.
    pub fn register_internal(
        &mut self,
        connection_id: &ConnectionId,
        tool: ToolSpec,
    ) -> RegisterToolReport {
        self.register_internal_with_metadata(
            connection_id,
            ToolRegistration {
                tool,
                tool_group: None,
                prompt_fragment: None,
            },
        )
    }

    /// Registers one harness-owned tool in an independently configurable group.
    pub fn register_internal_with_group(
        &mut self,
        connection_id: &ConnectionId,
        tool: ToolSpec,
        tool_group: tau_proto::ToolGroup,
    ) -> RegisterToolReport {
        self.register_internal_with_metadata(
            connection_id,
            ToolRegistration {
                tool,
                tool_group: Some(tool_group),
                prompt_fragment: None,
            },
        )
    }

    /// Registers a harness-owned tool with its policy group and prompt
    /// guidance.
    pub fn register_internal_with_metadata(
        &mut self,
        connection_id: &ConnectionId,
        registration: ToolRegistration,
    ) -> RegisterToolReport {
        self.register_provider(connection_id, registration, ToolProviderKind::Internal)
    }

    /// Registers one tool for a live provider connection, including any prompt
    /// fragment attached to the registration.
    pub fn register_with_prompt_fragment(
        &mut self,
        connection_id: &ConnectionId,
        registration: ToolRegistration,
    ) -> RegisterToolReport {
        self.register_provider(connection_id, registration, ToolProviderKind::Extension)
    }

    fn register_provider(
        &mut self,
        connection_id: &ConnectionId,
        registration: ToolRegistration,
        kind: ToolProviderKind,
    ) -> RegisterToolReport {
        let ToolRegistration {
            tool,
            tool_group,
            prompt_fragment,
        } = registration;
        let mut report = RegisterToolReport::default();
        if let Err(error) = validate_tool_examples(&tool) {
            report
                .errors
                .push(ToolRegistrationError::InvalidExample(error));
            return report;
        }
        let tool_name = tool.name.clone();
        if kind == ToolProviderKind::Internal {
            let displaced = self
                .providers_by_tool
                .get(&tool_name)
                .into_iter()
                .flatten()
                .filter(|provider| &provider.connection_id != connection_id)
                .map(|provider| provider.connection_id.clone())
                .collect::<Vec<_>>();
            for displaced_id in displaced {
                if let Some(tools) = self.tools_by_connection.get_mut(&displaced_id) {
                    tools.retain(|name| name != &tool_name);
                }
            }
            if let Some(providers) = self.providers_by_tool.get_mut(&tool_name) {
                providers.retain(|provider| &provider.connection_id == connection_id);
            }
        }
        let providers = self.providers_by_tool.entry(tool_name.clone()).or_default();

        let existing_provider_ids = providers
            .iter()
            .filter(|provider| &provider.connection_id != connection_id)
            .map(|provider| provider.connection_id.clone())
            .collect::<Vec<_>>();
        if !existing_provider_ids.is_empty() {
            report.errors.push(ToolRegistrationError::DuplicateName {
                tool_name,
                existing_provider_ids,
            });
            return report;
        }

        let provider = ToolProvider {
            connection_id: connection_id.clone(),
            kind,
            signature: signature::Signature::resolve(&tool),
            tool,
            tool_group,
            prompt_fragment,
        };
        if let Some(existing_provider) = providers
            .iter_mut()
            .find(|provider| &provider.connection_id == connection_id)
        {
            *existing_provider = provider;
        } else {
            providers.push(provider);
        }

        let connection_tools = self
            .tools_by_connection
            .entry(connection_id.clone())
            .or_default();
        if !connection_tools.contains(&tool_name) {
            connection_tools.push(tool_name);
        }

        report
    }

    /// Unregisters one tool from one provider connection.
    pub fn unregister(&mut self, connection_id: &ConnectionId, tool_name: &str) -> bool {
        let mut removed = false;

        if let Some(providers) = self.providers_by_tool.get_mut(tool_name) {
            let initial_len = providers.len();
            providers.retain(|provider| &provider.connection_id != connection_id);
            removed = providers.len() != initial_len;
            if providers.is_empty() {
                self.providers_by_tool.remove(tool_name);
            }
        }

        if removed {
            self.remove_tool_from_connection(connection_id, tool_name);
        }

        removed
    }

    /// Unregisters all tools owned by one disconnected provider connection.
    pub fn unregister_connection(&mut self, connection_id: &ConnectionId) -> Vec<ToolName> {
        let Some(tool_names) = self.tools_by_connection.remove(connection_id) else {
            return Vec::new();
        };

        for tool_name in &tool_names {
            if let Some(providers) = self.providers_by_tool.get_mut(tool_name) {
                providers.retain(|provider| &provider.connection_id != connection_id);
                if providers.is_empty() {
                    self.providers_by_tool.remove(tool_name);
                }
            }
        }

        tool_names
    }

    /// Returns all currently live providers for a tool name.
    #[must_use]
    pub fn providers_for(&self, tool_name: &str) -> Vec<ToolProvider> {
        self.providers_by_tool
            .get(tool_name)
            .cloned()
            .unwrap_or_default()
    }

    /// Returns all unique tool names currently registered.
    #[must_use]
    pub fn all_tool_names(&self) -> Vec<&ToolName> {
        self.providers_by_tool.keys().collect()
    }

    /// Returns all unique tool specs under the single-owner invariant.
    #[must_use]
    pub fn all_tools(&self) -> Vec<&ToolSpec> {
        self.all_tool_providers()
            .into_iter()
            .map(|provider| &provider.tool)
            .collect()
    }

    /// Returns the unique provider for each tool name, sorted by tool name for
    /// deterministic prompt and tool assembly.
    #[must_use]
    pub fn all_tool_providers(&self) -> Vec<&ToolProvider> {
        let mut providers: Vec<_> = self
            .providers_by_tool
            .values()
            .filter_map(|providers| providers.first())
            .collect();
        providers.sort_by(|a, b| a.tool.name.as_str().cmp(b.tool.name.as_str()));
        providers
    }

    /// Returns the sole currently live provider for a tool name.
    #[must_use]
    pub fn resolve_provider(&self, tool_name: &str) -> Option<&ToolProvider> {
        self.providers_by_tool
            .get(tool_name)
            .and_then(|providers| providers.first())
    }

    /// Resolves a `tool.request` to one live provider and builds the
    /// corresponding `tool.started` event.
    ///
    /// Success means the request is accepted and the harness can publish the
    /// started event. Failure means no provider was invoked; the harness
    /// reports that as a rejection event.
    pub fn route_tool_request(
        &self,
        request: ToolRequest,
    ) -> Result<ToolRouteReport, ToolRouteError> {
        self.route_request(request, None)
    }

    /// Dispatch a validated public message to its independently authorized
    /// hidden bridge function on the exact selected connection.
    pub fn route_direct_message(
        &self,
        request: ToolRequest,
        backing: &ToolName,
        connection: &ConnectionId,
    ) -> Result<ToolRouteReport, ToolRouteError> {
        self.route_request(request, Some((backing, connection)))
    }

    fn route_request(
        &self,
        request: ToolRequest,
        direct: Option<(&ToolName, &ConnectionId)>,
    ) -> Result<ToolRouteReport, ToolRouteError> {
        let tool_name = direct.map_or(&request.tool_name, |(name, _)| name).clone();
        // Check the live registration even for a call from an older prompt.
        let provider = self
            .resolve_provider(tool_name.as_str())
            .filter(|p| match direct {
                None => !p.tool.is_route_backing_only(),
                Some((_, connection)) => {
                    request.tool_name.as_str() == "message"
                        && request.tool_type == tau_proto::ToolType::Function
                        && p.kind == ToolProviderKind::Extension
                        && &p.connection_id == connection
                        && p.tool.is_route_backing_only()
                        && p.tool.is_direct_message_backing()
                }
            })
            .ok_or_else(|| ToolRouteError::NoProvider {
                tool_name: tool_name.clone(),
            })?;
        let target = match provider.kind {
            ToolProviderKind::Internal => ToolRouteTarget::Internal,
            ToolProviderKind::Extension => {
                ToolRouteTarget::Extension(provider.connection_id.clone())
            }
        };

        Ok(ToolRouteReport {
            target,
            invoke: ToolStarted {
                model_visible_name: direct.map(|_| request.tool_name),
                parent_call_id: None,
                invocation_policy: tau_proto::ToolInvocationPolicy::default(),
                call_id: request.call_id,
                tool_name,
                arguments: request.arguments,
                agent_id: request.agent_id,
                originator: request.originator,
            },
        })
    }

    fn remove_tool_from_connection(&mut self, connection_id: &ConnectionId, tool_name: &str) {
        if let Some(tool_names) = self.tools_by_connection.get_mut(connection_id) {
            tool_names.retain(|name| name != tool_name);
            if tool_names.is_empty() {
                self.tools_by_connection.remove(connection_id);
            }
        }
    }
}

#[cfg(test)]
mod tests;
