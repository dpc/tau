//! Restricted Python uses the caller's frozen model surface, not configured
//! peer authority. Inner results have runtime correlation only.

use std::sync::Arc;

use super::*;
use crate::codemode::{Admission, Intent};

/// Private origin for one independently intercepted nested publication.
pub(super) enum ExecPublication {
    Request(Arc<Intent>),
    Start {
        expected: Box<tau_proto::ToolStarted>,
        connection: ConnectionId,
    },
}

pub(crate) struct Target {
    /// Declaration captured for the calling snippet's provider prompt.
    spec: tau_proto::ToolSpec,
    /// Exact surviving extension route.
    pub(crate) connection: ConnectionId,
    /// Hidden provider restrictions frozen with that declaration.
    policy: tau_proto::ToolInvocationPolicy,
    /// Shell tools expose bounded source updates and an aggregate result.
    shell: bool,
}

impl Target {
    /// Signature of this authorized target under the calling prompt's name.
    pub(crate) fn signature(&self, visible: &ToolName) -> String {
        crate::codemode::signature(visible, &self.spec)
    }
}

impl Harness {
    pub(crate) fn enqueue_exec_request(&mut self, request: ToolRequest, intent: Arc<Intent>) {
        self.enqueue_exec_publication(
            Event::ToolRequest(request),
            ExecPublication::Request(intent),
        );
    }

    /// An interceptor may deny the start; it cannot transfer a VM's authority
    /// to a different operation. Validate the exact original before any
    /// broadcast.
    pub(super) fn admit_exec_start_publication(
        &mut self,
        context: &interception::PeerPublicationContext,
        event: &Event,
    ) -> bool {
        let Some(ExecPublication::Start {
            expected,
            connection,
        }) = context.exec.as_deref()
        else {
            return true;
        };
        if matches!(event, Event::ToolStarted(actual) if actual == expected.as_ref())
            && self.runtime_io.codemode.owns_live_source(&expected.call_id)
            && self
                .tool_routing
                .registry
                .resolve_provider(expected.tool_name.as_str())
                .is_some_and(|p| &p.connection_id == connection)
            && self
                .tool_routing
                .tool_runtime
                .pending_tool_providers
                .get(&expected.call_id)
                == Some(connection)
            && self
                .tool_routing
                .tool_runtime
                .exec_inner_calls
                .contains(&expected.call_id)
        {
            return true;
        }
        self.reject_dropped_exec_publication(context);
        false
    }

    /// Only the original start owns this non-transcript terminal; a request
    /// dropped before admission has no handle, and dropping its sender resumes
    /// Python.
    pub(super) fn reject_dropped_exec_publication(
        &mut self,
        context: &interception::PeerPublicationContext,
    ) {
        let Some(ExecPublication::Start { expected, .. }) = context.exec.as_deref() else {
            return;
        };
        if !self
            .tool_routing
            .tool_runtime
            .exec_inner_calls
            .contains(&expected.call_id)
        {
            return;
        }
        self.publish_terminal_tool_error(
            None,
            Some(harness_connection_id()),
            ToolError {
                captured_output: None,
                presentation: Default::default(),
                call_id: expected.call_id.clone(),
                tool_name: expected.tool_name.clone(),
                tool_type: ToolType::Function,
                message: "nested tool start was rejected".into(),
                details: None,
                display: None,
                originator: expected.originator.clone(),
            },
        );
    }

    /// Resolve only ordinary structured function tools. Image admission and
    /// ordered source streaming require a native provider declaration.
    pub(crate) fn exec_target(
        &self,
        cid: &AgentId,
        outer: &ToolCallId,
        visible: &ToolName,
    ) -> Result<Target, &'static str> {
        let prompt = self
            .prompt_coordination
            .prompt_runtime
            .tool_call_prompt(outer)
            .ok_or("exec prompt retired")?;
        let spec = self
            .resolve_enabled_tool_spec_for_prompt(visible, prompt)
            .ok_or("tool not enabled for this snippet")?;
        let provider = self
            .tool_routing
            .registry
            .resolve_provider(spec.name.as_str())
            .ok_or("tool backing unavailable inside exec")?;
        let shell = self
            .exec_eligible(spec, provider, Some(cid))
            .ok_or("tool unavailable inside exec")?;
        if self
            .prompt_coordination
            .prompt_runtime
            .backing_tool_connections
            .get(prompt)
            .and_then(|deps| deps.get(&spec.name))
            .is_some_and(|id| *id != provider.connection_id)
        {
            return Err("tool backing changed");
        }
        if self
            .resolve_enabled_tool_spec_for_agent(visible, cid)
            .as_ref()
            .map(|s| &s.name)
            != Some(&spec.name)
        {
            return Err("current role does not enable this tool");
        }
        let policy = self
            .prompt_coordination
            .prompt_runtime
            .tool_invocation_policies
            .get(prompt)
            .and_then(|p| p.get(&spec.name))
            .cloned()
            .unwrap_or_default();
        Ok(Target {
            spec: spec.clone(),
            connection: provider.connection_id.clone(),
            policy,
            shell,
        })
    }

    /// Shared by prompt assembly and live dispatch. The flag selects shell
    /// aggregation; all other eligible functions use the ordinary projection.
    pub(super) fn exec_eligible(
        &self,
        spec: &tau_proto::ToolSpec,
        provider: &tau_core::ToolProvider,
        cid: Option<&AgentId>,
    ) -> Option<bool> {
        let suffix = spec.exec_signature.as_deref()?;
        let shell = spec.tags.iter().any(|tag| {
            matches!(
                tag.as_str(),
                "shell:exec:generic" | "shell:exec:shell_command"
            )
        });
        (provider.kind == tau_core::ToolProviderKind::Extension
            && provider.tool == *spec
            && suffix.starts_with('(')
            && !suffix.contains(char::is_control)
            && self.tool_identity_is_authorized(&spec.name, cid)
            && spec.tool_type == ToolType::Function
            && !spec.tags.iter().any(|tag| {
                tag.as_str() == "provider-content:image"
                    || (tag.as_str() == tau_proto::TOOL_OUTPUT_STREAM_TAG && !shell)
            }))
        .then_some(shell)
    }

    /// Convert the Python keyword map and validate it against the frozen
    /// schema.
    pub(crate) fn prepare_exec_request(
        &self,
        cid: &AgentId,
        visible: &ToolName,
        args: serde_json::Value,
        target: &Target,
    ) -> Result<ToolRequest, &'static str> {
        let arguments = tau_proto::json_to_cbor(&args);
        validate_tool_arguments(&target.spec, &arguments).map_err(|_| "invalid tool arguments")?;
        Ok(ToolRequest {
            call_id: format!("exec-{:032x}", rand::random::<u128>()).into(),
            tool_name: visible.clone(),
            tool_type: ToolType::Function,
            arguments,
            agent_id: self.tool_owner_agent_id(cid),
            originator: self.tool_owner_originator(cid),
        })
    }

    /// Install report ownership after the immutable intent commits; never
    /// attribute a replacement request to the VM or retry a retired call.
    pub(super) fn route_committed_exec_request(&mut self, intent: &Intent, event: &Event) {
        let result = self.admit_committed_exec(intent, event);
        let reply = match result {
            Ok(handle) => serde_json::json!({"ok":handle}),
            Err(error) => serde_json::json!({"error":error}),
        };
        let _ = intent.reply.try_send(reply);
    }

    fn admit_committed_exec(
        &mut self,
        intent: &Intent,
        event: &Event,
    ) -> Result<u64, &'static str> {
        let Event::ToolRequest(request) = event else {
            return Err("exec request replaced");
        };
        if request != &intent.request || self.extension_tool_request_rejection(request).is_some() {
            return Err("exec request no longer admissible");
        }
        let target = self.exec_target(intent.owner(), intent.outer(), &intent.visible)?;
        if target.connection != intent.connection {
            return Err("tool backing changed");
        }
        let mut inner = request.clone();
        inner.tool_name = target.spec.name.clone();
        let mut route = self
            .tool_routing
            .registry
            .route_tool_request(inner)
            .map_err(|_| "exec tool unavailable")?;
        if route.target != ToolRouteTarget::Extension(target.connection.clone()) {
            return Err("tool route changed");
        }
        let session_full = self.tool_routing.tool_runtime.exec_inner_calls.len()
            >= self.runtime_io.codemode.nested_call_limit();
        let handle =
            match self
                .runtime_io
                .codemode
                .admit_source(intent, target.shell, session_full)?
            {
                Admission::Rejected(handle) => return Ok(handle),
                Admission::Live(handle) => handle,
            };
        route.invoke.parent_call_id = Some(intent.outer().clone());
        route.invoke.model_visible_name =
            (intent.visible != target.spec.name).then(|| intent.visible.clone());
        route.invoke.invocation_policy = target.policy;
        let runtime = &mut self.tool_routing.tool_runtime;
        runtime.pending_tools.insert(
            request.call_id.clone(),
            PendingTool {
                cancellable: target.spec.cancellable,
                name: intent.visible.clone(),
                internal_name: target.spec.name,
                tool_type: ToolType::Function,
                allows_provider_image: false,
                image_storage: Default::default(),
            },
        );
        runtime
            .peer_internal_tool_agents
            .insert(request.call_id.clone(), intent.owner().clone());
        runtime.exec_inner_calls.insert(request.call_id.clone());
        runtime.peer_tool_requests.insert(request.call_id.clone());
        runtime
            .pending_tool_providers
            .insert(request.call_id.clone(), target.connection.clone());
        self.bump_tools_started_for(intent.owner());
        self.ensure_tool_started_subscription(&target.connection);
        self.enqueue_exec_publication(
            Event::ToolStarted(route.invoke.clone()),
            ExecPublication::Start {
                expected: Box::new(route.invoke),
                connection: target.connection,
            },
        );
        Ok(handle)
    }
}
