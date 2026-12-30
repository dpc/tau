//! Agent-only export of scoped, durable trace evidence to an ordinary blob.

use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use tau_proto::{
    AgentId, BackgroundSupport, BlobError, CborValue, Event, PROGRESS_INDICATOR_TEXT,
    ProgressCounter, ProgressUnit, SessionId, ToolGroup, ToolGroupName, ToolName, ToolSpec,
    ToolType, ToolUseState, ToolUseStats, ToolUseStatus,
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
    agent_id: String,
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
    fn parse(call: &AgentOwnedInternalToolCall, session: &SessionId) -> Option<Self> {
        if call.call().name.as_str() == SUMMARY {
            let args: SummaryArguments = call.call().arguments.deserialized().ok()?;
            let target = args
                .agent_id
                .as_deref()
                .unwrap_or(call.conversation_id().as_str());
            let (qualifier, agent) = match target.split_once('/') {
                Some((s, a)) => (Some(s.parse().ok()?), a),
                None => (None, target),
            };
            // Only the current session has live creator edges.
            let descendants = args.include_descendants.unwrap_or(true)
                && qualifier.as_ref().is_none_or(|q| q == session);
            Some(Self::Summary {
                agent_id: AgentId::parse_reference(agent).ok()?,
                qualifier,
                descendants,
            })
        } else {
            let ExportArguments { agent_id, format } = call.call().arguments.deserialized().ok()?;
            Some(Self::Export {
                agent_id: AgentId::parse_reference(agent_id).ok()?,
                format,
            })
        }
    }

    /// Project the validated selection for both direct and code-mode calls.
    ///
    /// See the [tool status line
    /// guidelines](tau_proto::ToolUseState#tool-status-line-guidelines).
    pub(crate) fn display(&self, status: ToolUseStatus) -> ToolUseState {
        let (args, mode) = match self {
            Self::Summary {
                agent_id,
                qualifier,
                descendants,
            } => (
                match qualifier {
                    Some(session) => format!("{session}/{agent_id}"),
                    None => agent_id.to_string(),
                },
                if *descendants {
                    "with descendants"
                } else {
                    "agent only"
                },
            ),
            Self::Export { agent_id, format } => (
                agent_id.to_string(),
                match format {
                    ScopedTraceFormat::Performance => "performance",
                    ScopedTraceFormat::Tools => "tools",
                },
            ),
        };
        ToolUseState {
            args,
            mode: mode.into(),
            status,
            status_text: match status {
                ToolUseStatus::Success => "ok",
                ToolUseStatus::InProgress => PROGRESS_INDICATOR_TEXT,
                _ => "",
            }
            .into(),
            ..Default::default()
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
    pub(crate) fn run(
        &self,
        store: &mut BlobStore,
    ) -> Result<(CborValue, ToolUseState), BlobError> {
        let (agent_id, format) = match &self.args {
            Arguments::Export { agent_id, format } => (agent_id, *format),
            Arguments::Summary {
                agent_id,
                qualifier,
                ..
            } => {
                let summary = tau_session_inspect::scoped_turn_summary(
                    &self.agents_dir,
                    agent_id,
                    &self.session,
                    self.policy.for_reader(&self.reader_root),
                    qualifier.as_ref(),
                    &self.edges,
                )
                .map_err(|_| BlobError::Unavailable)?;
                let mut display = self.args.display(ToolUseStatus::Success);
                display.stats = ToolUseStats::for_text(&summary);
                return Ok((CborValue::Text(summary), display));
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
        let bytes = descriptor.size.get();
        let records = trace.selected_records as u64;
        let mut display = self.args.display(ToolUseStatus::Success);
        display.stats.bytes = Some(bytes);
        display.progress_counters.push(ProgressCounter {
            label: Some("records".into()),
            unit: ProgressUnit::Count,
            complete: Some(records),
            total: None,
        });
        if trace.truncated {
            display.info_chips.push("truncated".into());
        }
        let result = CborValue::Map(vec![
            ("blob".into(), descriptor.key.to_string().into()),
            ("bytes".into(), bytes.into()),
            ("selected_records".into(), records.into()),
            ("first_selected_seq".into(), trace.source_range.0.into()),
            ("last_selected_seq".into(), trace.source_range.1.into()),
            ("truncated".into(), trace.truncated.into()),
        ]);
        Ok((result, display))
    }
}

/// Private worker reply charged until the event loop consumes it.
pub(crate) struct Completed {
    /// Original agent call, including its exact declaration reference.
    pub(crate) owner: AgentOwnedInternalToolCall,
    /// Requested selection to retain on failure.
    pub(crate) args: Arguments,
    /// Public result and display or a content-free failure.
    pub(crate) result: Result<(CborValue, ToolUseState), BlobError>,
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
                "use a bare agent ID or @agent; defaults to content-free performance; tools JSONL includes text, arguments and output that may contain secrets"
            ).into()),
            name: ToolName::new(NAME),
            model_visible_name: None,
            description: Some("Export a named agent's authorized durable trace as a shareable blob. Defaults to content-free performance. Tools JSONL includes bounded text, arguments and output that may contain secrets.".into()),
            tool_type: ToolType::Function,
            parameters: Some(serde_json::json!({
                "type": "object",
                "properties": {
                    "agent_id": {"type":"string", "description":"Bare agent ID or @agent."},
                    "format": {"type":"string", "enum":["agent-performance-jsonl","agent-tools-jsonl"]}
                },
                "required": ["agent_id"],
                "additionalProperties": false
            })),
            format: None,
            tags: vec![],
            enabled_by_default: false,
            background_support: Some(BackgroundSupport::Never),
            cancellable: false,
            provider_scope: None,
            examples: vec![],
        };
        let summary = ToolSpec {
            exec_signature: Some("(*, agent_id: str = ..., include_descendants: bool = ...) -> str; bounded outer-turn log for @agent or session/@agent (the @ is optional); defaults to self and local descendants".into()),
            name: ToolName::new(SUMMARY),
            description: Some("Read a bounded outer-turn log for an agent and its local descendants. Defaults to yourself. Use @agent or session/@agent (the @ is optional); include_descendants=false for the named agent alone. Uses agent_trace_export permissions.".into()),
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
                let args = Arguments::parse(&owner, &host.current_session_id())
                    .ok_or("Invalid trace arguments.")?;
                Ok((owner, args))
            });
        match result {
            Err(message) => host.finish_tool_with_error(
                &cid,
                call.id,
                visible,
                call.tool_type,
                message.into(),
                None,
            ),
            Ok((owner, args)) => {
                let mut display = args.display(ToolUseStatus::InProgress);
                if host.submit_trace_export(owner, args).is_ok() {
                    host.publish_tool_progress(&cid, call.id, visible, display);
                } else {
                    display.status = ToolUseStatus::Error;
                    display.status_text.clear();
                    host.finish_tool_with_display_error(
                        &cid,
                        call.id,
                        visible,
                        call.tool_type,
                        "Trace unavailable.".into(),
                        None,
                        Some(display),
                    );
                }
            }
        }
        Ok(())
    }
}

/// Build the intrinsic handler installed in each harness.
pub(crate) fn handler() -> Arc<dyn InternalToolHandler> {
    Arc::new(Handler)
}
