//! Agent-only export of scoped, durable trace evidence to an ordinary blob.

use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use tau_proto::{
    AgentId, BackgroundSupport, BlobError, CborValue, Event, SessionId, ToolGroup, ToolGroupName,
    ToolName, ToolSpec, ToolType,
};
use tau_session_inspect::ScopedTraceFormat;

use crate::blob_store::BlobStore;
use crate::blob_worker::Permit;
use crate::internal_tools::AgentOwnedInternalToolCall;
use crate::{HarnessError, InternalToolHandler, InternalToolHost};

/// Reserved model-facing name.
pub(crate) const NAME: &str = "agent_trace_export";

/// Strict agent-supplied request; scope comes from the harness alone.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportArguments {
    /// Exact target journal, never an arbitrary filesystem path.
    agent_id: AgentId,
    /// A content-free projection unless the caller explicitly requests tools.
    #[serde(default)]
    format: ScopedTraceFormat,
}

/// Reserved model-facing name for direct outer-turn summaries.
pub(crate) const SUMMARY: &str = "agent_trace_summary";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SummaryArguments {
    /// Optional exact agent or session/agent (defaults to the calling agent).
    agent_id: Option<String>,
    /// Defaults to including local creator descendants.
    include_descendants: Option<bool>,
}

/// Typed request after validating the separate tools' wire contracts.
pub(crate) enum Arguments {
    Export {
        agent_id: AgentId,
        format: ScopedTraceFormat,
    },
    Summary {
        agent_id: AgentId,
        qualifier: Option<SessionId>,
        descendants: bool,
    },
}

impl Arguments {
    fn parse(call: &AgentOwnedInternalToolCall, own_id: &AgentId) -> Option<Self> {
        if call.call().name.as_str() == SUMMARY {
            let args: SummaryArguments = call.call().arguments.deserialized().ok()?;
            let target = args.agent_id.as_deref().unwrap_or(own_id.as_str());
            let (qualifier, agent) = match target.split_once('/') {
                Some((s, a)) => (Some(s.parse().ok()?), a),
                None => (None, target),
            };
            Some(Self::Summary {
                agent_id: agent.parse().ok()?,
                qualifier,
                descendants: args.include_descendants.unwrap_or(true),
            })
        } else {
            let ExportArguments { agent_id, format } = call.call().arguments.deserialized().ok()?;
            Some(Self::Export { agent_id, format })
        }
    }
}

/// Immutable policy and typed inputs for an off-loop trace read.
pub(crate) struct Request {
    /// Captured model-owned declaration and reply route.
    pub(crate) owner: AgentOwnedInternalToolCall,
    /// Root configured by the harness, not supplied in the call.
    pub(crate) agents_dir: PathBuf,
    /// Immutable calling session.
    pub(crate) session: SessionId,
    /// Canonical startup project of the reading harness.
    pub(crate) reader_root: PathBuf,
    /// Accepted outbound authority, independent of messaging settings.
    pub(crate) policy: tau_config::settings::AgentTraceExportPolicy,
    /// Effective ordinary blob size limit.
    pub(crate) limit: usize,
    /// Validated selection.
    pub(crate) args: Arguments,
    /// Candidate local creator edges, parent before child.
    pub(crate) edges: Vec<(AgentId, AgentId)>,
}

impl Request {
    /// Finish authorization and projection before publishing any readable
    /// bytes.
    pub(crate) fn run(&self, store: &mut BlobStore) -> Result<CborValue, BlobError> {
        let (agent_id, format) = match &self.args {
            Arguments::Export { agent_id, format } => (agent_id, *format),
            Arguments::Summary {
                agent_id,
                qualifier,
                ..
            } => {
                return tau_session_inspect::scoped_turn_summary(
                    &self.agents_dir,
                    agent_id,
                    &self.session,
                    self.policy.for_reader(&self.reader_root),
                    qualifier.as_ref(),
                    &self.edges,
                )
                .map(CborValue::Text)
                .map_err(|_| BlobError::Unavailable);
            }
        };
        let trace = tau_session_inspect::scoped_agent_trace(
            &self.agents_dir,
            agent_id,
            &self.session,
            self.policy.for_reader(&self.reader_root),
            format,
            self.limit,
        )
        .map_err(|_| BlobError::Unavailable)?;
        let descriptor = store.put_original(
            "internal-agent-trace",
            "trace.jsonl",
            "application/x-ndjson",
            &trace.bytes,
            &|| false,
        )?;
        Ok(CborValue::Map(vec![
            ("blob".into(), descriptor.key.to_string().into()),
            ("bytes".into(), descriptor.size.get().into()),
            (
                "selected_records".into(),
                (trace.selected_records as u64).into(),
            ),
            ("first_selected_seq".into(), trace.source_range.0.into()),
            ("last_selected_seq".into(), trace.source_range.1.into()),
            ("truncated".into(), trace.truncated.into()),
        ]))
    }
}

/// Private worker reply charged until the event loop consumes it.
pub(crate) struct Completed {
    /// Original agent call, including its exact declaration reference.
    pub(crate) owner: AgentOwnedInternalToolCall,
    /// Public result or a content-free failure.
    pub(crate) result: Result<CborValue, BlobError>,
    /// Outstanding worker budget.
    pub(crate) _permit: Permit,
}

struct Handler;

impl InternalToolHandler for Handler {
    fn tool_group(&self, internal_tool_name: &ToolName) -> Option<ToolGroup> {
        self.handles(internal_tool_name).then(|| ToolGroup {
            name: ToolGroupName::new("agent_tracing"),
            prompt_fragment: None,
        })
    }

    fn tool_specs(&self) -> Vec<ToolSpec> {
        let export = ToolSpec {
            exec_signature: Some(concat!(
                "(*, agent_id: str, format: 'agent-performance-jsonl' | 'agent-tools-jsonl' = ...) -> ",
                "{blob: str, bytes: int, selected_records: int, first_selected_seq: int, last_selected_seq: int, truncated: bool}; ",
                "defaults to content-free performance; tools JSONL includes text, arguments and output that may contain secrets"
            ).into()),
            name: ToolName::new(NAME),
            model_visible_name: None,
            description: Some("Export a named agent's authorized durable trace as a shareable blob. Defaults to content-free performance. Tools JSONL includes bounded text, arguments and output that may contain secrets.".into()),
            tool_type: ToolType::Function,
            parameters: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "agent_id": {"type":"string"},
                    "format": {"type":"string", "enum":["agent-performance-jsonl","agent-tools-jsonl"]}
                },
                "required": ["agent_id"],
                "additionalProperties": false
            })),
            format: None,
            tags: vec![],
            enabled_by_default: true,
            background_support: Some(BackgroundSupport::Never),
            cancellable: false,
            provider_scope: None,
            examples: vec![],
        };
        let summary = ToolSpec {
            exec_signature: Some("(*, agent_id: str = ..., include_descendants: bool = ...) -> str; bounded outer-turn log for agent or session/agent; defaults to self and local descendants".into()),
            name: ToolName::new(SUMMARY),
            description: Some("Read a bounded outer-turn log for an agent and its local descendants. Defaults to yourself. Use agent_id for an agent or session/agent; include_descendants=false for the named agent alone. Uses agent_trace_export permissions.".into()),
            parameters: Some(serde_json::json!({
                "type": "object",
                "properties": {"agent_id":{"type":"string"}, "include_descendants":{"type":"boolean"}},
                "additionalProperties": false
            })),
            ..export.clone()
        };
        vec![export, summary]
    }
    fn handles(&self, name: &ToolName) -> bool {
        matches!(name.as_str(), NAME | SUMMARY)
    }
    fn handle_event(
        &self,
        host: &mut InternalToolHost<'_>,
        event: &Event,
    ) -> Result<(), HarnessError> {
        let Event::ToolStarted(started) = event else {
            return Ok(());
        };
        let Some((cid, call, visible)) = host.internal_started_call(started) else {
            return Ok(());
        };
        let result = host
            .agent_owned_internal_started_call(started)
            .ok_or("Only an agent can read traces.")
            .and_then(|owner| {
                let args = Arguments::parse(&owner, owner.conversation_id())
                    .ok_or("Invalid trace arguments.")?;
                host.submit_trace_export(owner, args)
                    .map_err(|_| "Trace unavailable.")
            });
        if let Err(message) = result {
            host.finish_tool_with_error(
                &cid,
                call.id,
                visible,
                call.tool_type,
                message.into(),
                None,
            );
        }
        Ok(())
    }
}

/// Build the intrinsic handler installed in each harness.
pub(crate) fn handler() -> Arc<dyn InternalToolHandler> {
    Arc::new(Handler)
}
