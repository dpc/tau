//! Agent-only export of scoped, durable trace evidence to an ordinary blob.

use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use tau_proto::{
    AgentId, BackgroundSupport, BlobError, CborValue, Event, SessionId, ToolName, ToolSpec,
    ToolType,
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
pub(crate) struct Arguments {
    /// Exact target journal, never an arbitrary filesystem path.
    agent_id: AgentId,
    /// A content-free projection unless the caller explicitly requests tools.
    #[serde(default)]
    format: ScopedTraceFormat,
}

/// Immutable policy and typed inputs for an off-loop trace read.
pub(crate) struct Request {
    /// Captured model-owned declaration and reply route.
    pub(crate) owner: AgentOwnedInternalToolCall,
    /// Root configured by the harness, not supplied in the call.
    pub(crate) agents_dir: PathBuf,
    /// Immutable calling session.
    pub(crate) session: SessionId,
    /// Accepted outbound authority, independent of messaging settings.
    pub(crate) policy: tau_config::settings::AgentTraceExportPolicy,
    /// Effective ordinary blob size limit.
    pub(crate) limit: usize,
    /// Validated selection.
    pub(crate) args: Arguments,
}

impl Request {
    /// Finish authorization and projection before publishing any readable
    /// bytes.
    pub(crate) fn run(&self, store: &mut BlobStore) -> Result<CborValue, BlobError> {
        let trace = tau_session_inspect::scoped_agent_trace(
            &self.agents_dir,
            &self.args.agent_id,
            &self.session,
            &self.policy,
            self.args.format,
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
    fn tool_specs(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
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
        }]
    }
    fn handles(&self, name: &ToolName) -> bool {
        name.as_str() == NAME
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
            .ok_or("Only an agent can export traces.")
            .and_then(|owner| {
                let args = owner
                    .call()
                    .arguments
                    .deserialized()
                    .map_err(|_| "Invalid trace arguments.")?;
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
