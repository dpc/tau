//! Project a named agent's attributable work, without inspecting sibling
//! journals.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use serde::Deserialize;
use tau_core::{AgentJournalSnapshot, AgentStoreError, PersistedAgentEvent};
use tau_proto::{AgentId, AgentPromptId, Event, SessionId};

use super::jsonl_prefix::JsonlPrefix;
use super::source::{CallVisibility, TraceSource};
use super::{AgentTraceMode, agent_tools, performance};
use crate::{AgentTraceError, InspectError};

/// The only projections available through an agent call.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
pub enum ScopedTraceFormat {
    /// Body-free timing and accounting evidence.
    #[default]
    #[serde(rename = "agent-performance-jsonl")]
    Performance,
    /// Lite semantic timeline with bounded argument and output detail.
    #[serde(rename = "agent-tools-jsonl")]
    Tools,
}

/// A finite scoped JSONL prefix, ready for ordinary blob publication.
pub struct ScopedTrace {
    /// Valid JSONL, including the ordinary projection header.
    pub bytes: Vec<u8>,
    /// Number of attributable source records retained for projection.
    pub selected_records: usize,
    /// Inclusive first and last journal sequences used for projection, possibly
    /// with gaps.
    pub source_range: (u64, u64),
    /// Whether input or output limits shortened this export.
    pub truncated: bool,
}

/// Keeps CLI correlation logic unchanged while withholding unauthorized
/// occurrences.
struct Selection<'a> {
    /// Only journal consulted for this request.
    id: &'a AgentId,
    /// Calls excluded before expanding their arguments into JSON.
    oversized_calls: HashSet<tau_proto::ToolCallRef>,
    /// Attributable occurrences in original journal order.
    selected: Vec<PersistedAgentEvent>,
}

impl TraceSource for Selection<'_> {
    fn call_visibility(
        &self,
        reference: tau_proto::ToolCallRef,
        tool: &tau_proto::ToolName,
    ) -> CallVisibility {
        if self.oversized_calls.contains(&reference) {
            CallVisibility::Omit
        } else if tool.as_str() == "exec" {
            // Even a later snippet can return a saved trace receipt without
            // naming the trace tool. Retain outcome and timing, not output.
            CallVisibility::WithoutOutput
        } else {
            CallVisibility::Include
        }
    }
    fn agent_ids(&self) -> impl Iterator<Item = &AgentId> {
        std::iter::once(self.id)
    }
    fn records(
        &self,
        id: &AgentId,
    ) -> Result<impl Iterator<Item = Result<PersistedAgentEvent, AgentStoreError>>, AgentStoreError>
    {
        debug_assert_eq!(id, self.id);
        Ok(self.selected.iter().cloned().map(Ok))
    }
}

/// Capture a validated prefix and project only authorized records. Legacy
/// prompt attribution is valid only for the caller's own session, never for a
/// project glob.
pub fn scoped_agent_trace(
    agents_dir: &Path,
    id: &AgentId,
    caller: &SessionId,
    policy: tau_config::trace_policy::TraceReader<'_>,
    format: ScopedTraceFormat,
    output_limit: usize,
) -> Result<ScopedTrace, InspectError> {
    let snapshot =
        AgentJournalSnapshot::capture_bounded(agents_dir, id.clone(), 128 * 1024 * 1024)?;
    let mut source = Selection {
        id,
        selected: Vec::new(),
        oversized_calls: HashSet::new(),
    };
    let mut prompts = HashSet::<AgentPromptId>::new();
    let mut truncated = false;
    let mut reader = snapshot.records(id)?;
    let mut retained_bytes = 0;
    loop {
        let before = reader.consumed_bytes();
        let Some(mut record) = reader.next().transpose()? else {
            break;
        };
        let selected = select_record(&record, id, caller, policy, &mut prompts);
        if !selected {
            continue;
        }
        retained_bytes += reader.consumed_bytes() - before;
        if retained_bytes > 16 * 1024 * 1024 || source.selected.len() >= 16_384 {
            truncated = true;
            break;
        }
        if let Event::ProviderResponseFinished(v) = &mut record.event {
            for (index, item) in v.output_items.iter_mut().enumerate() {
                if let tau_proto::ContextItem::ToolCall(call) = item
                    && matches!(format, ScopedTraceFormat::Tools)
                    && tau_core::encoded_size_with_limit(
                        &call.arguments,
                        super::jsonl_prefix::ROW_LIMIT as u64,
                    )
                    .is_none()
                {
                    source.oversized_calls.insert(tau_proto::ToolCallRef {
                        declaration: record.observation_id,
                        item_index: index as u32,
                    });
                    truncated = true;
                }
                if let tau_proto::ContextItem::Message(msg) = item {
                    // Only response-local assistant text, never injected
                    // harness text or a synthetic compaction summary of an
                    // earlier window.
                    msg.content
                        .retain(|part| matches!(part, tau_proto::ContentPart::Text { .. }));
                }
            }
        }
        source.selected.push(record);
    }
    restrict_tool_edges(&mut source.selected);
    let source_range = (
        source.selected.first().ok_or_else(unavailable)?.seq.get(),
        source.selected.last().ok_or_else(unavailable)?.seq.get(),
    );
    let mut projected = JsonlPrefix::new(output_limit.min(4 * 1024 * 1024));
    match format {
        ScopedTraceFormat::Tools => {
            agent_tools::write_jsonl(id, &source, AgentTraceMode::Lite, &mut projected)?
        }
        ScopedTraceFormat::Performance => performance::write_jsonl(id, &source, &mut projected)?,
    }
    truncated |= projected.truncated;
    let bytes = projected.bytes;
    if bytes.is_empty() {
        return Err(unavailable());
    }
    Ok(ScopedTrace {
        bytes,
        selected_records: source.selected.len(),
        source_range,
        truncated,
    })
}

/// Match writer attribution before exposing any semantic payload to a
/// projector.
pub(super) fn select_record(
    record: &PersistedAgentEvent,
    id: &AgentId,
    caller: &SessionId,
    policy: tau_config::trace_policy::TraceReader<'_>,
    prompts: &mut HashSet<AgentPromptId>,
) -> bool {
    let stamped = stamped_authority(record, caller, policy);
    // Recovery can finish earlier work after a move. Both the declaring
    // prompt and the terminal writer must be permitted, not just the
    // latter.
    match &record.event {
        Event::AgentPromptStarted(v) => {
            let authorized = v.agent_id == *id
                && v.operation.is_inference()
                && match &record.trace_origin {
                    Some(origin) => stamped == Some(true) && origin.session_id == v.session_id,
                    None => v.session_id == *caller,
                };
            if authorized {
                prompts.insert(v.agent_prompt_id.clone());
            } else {
                prompts.remove(&v.agent_prompt_id);
            }
            authorized
        }
        Event::ProviderResponseFinished(v) => {
            stamped == Some(true) && v.agent_id == *id && prompts.remove(&v.agent_prompt_id)
        }
        Event::ProviderAttemptFailed(v) => {
            stamped == Some(true) && v.agent_id == *id && prompts.remove(&v.agent_prompt_id)
        }
        Event::AgentOuterTurnStarted(v) => {
            record
                .trace_origin
                .as_ref()
                .is_none_or(|origin| origin.session_id == v.session_id)
                && stamped.unwrap_or(v.session_id == *caller)
                && v.agent_id == *id
        }
        Event::AgentOuterTurnFinished(v) => {
            record
                .trace_origin
                .as_ref()
                .is_none_or(|origin| origin.session_id == v.session_id)
                && stamped.unwrap_or(v.session_id == *caller)
                && v.agent_id == *id
        }
        Event::AgentMessageSent(_)
        | Event::AgentMessageReceived(_)
        | Event::AgentToolDispatchObserved(_)
        | Event::AgentToolBackgroundedObserved(_)
        | Event::AgentToolWaitObserved(_)
        | Event::AgentToolWaitRegistered(_)
        | Event::AgentToolWaitSettled(_)
        | Event::AgentToolTerminalClassified(_)
        | Event::AgentToolCancellationRequested(_)
        | Event::ProviderToolResult(_)
        | Event::ProviderToolError(_)
        | Event::ToolCancelled(_)
        | Event::ToolBackgroundResult(_)
        | Event::ToolBackgroundError(_) => stamped == Some(true),
        // In particular, never select folded context or compaction
        // replacements.
        _ => false,
    }
}

pub(super) fn stamped_authority(
    record: &PersistedAgentEvent,
    caller: &SessionId,
    policy: tau_config::trace_policy::TraceReader<'_>,
) -> Option<bool> {
    record.trace_origin.as_ref().map(|origin| {
        origin.session_id == *caller
            || policy.allows(Path::new(OsStr::from_bytes(&origin.project_root)))
    })
}

pub(super) fn unavailable() -> InspectError {
    InspectError::Trace(AgentTraceError::Projection("trace unavailable".into()))
}

/// Tool display IDs can be reused after a move. Only exact selected declaration
/// generations and terminal classifications authorize a rendered terminal.
/// Wait receipts can carry earlier output; omit their bodies rather than use a
/// wait's session as proof of ownership of everything it delivered.
fn restrict_tool_edges(records: &mut Vec<PersistedAgentEvent>) {
    use tau_proto::{ContextItem, ToolCallRef};
    let mut calls = HashSet::new();
    let mut withheld_terminals = HashSet::new();
    for record in records.iter() {
        match &record.event {
            Event::ProviderResponseFinished(v) => {
                for (i, item) in v.output_items.iter().enumerate() {
                    if let ContextItem::ToolCall(call) = item {
                        let reference = ToolCallRef {
                            declaration: record.observation_id,
                            item_index: i as u32,
                        };
                        calls.insert(reference);
                        if matches!(
                            call.name.as_str(),
                            "wait" | "agent_trace_export" | "agent_trace_summary"
                        ) {
                            withheld_terminals.insert(reference);
                        }
                    }
                }
            }
            Event::AgentToolWaitObserved(v) => {
                withheld_terminals.insert(v.wait_call);
            }
            _ => (),
        }
    }
    let ordinary = |call: &ToolCallRef| calls.contains(call) && !withheld_terminals.contains(call);
    let terminals = records
        .iter()
        .filter_map(|r| match &r.event {
            Event::AgentToolTerminalClassified(v)
                if ordinary(&v.call)
                    && !matches!(v.cause, tau_proto::ToolTerminalCause::Cancellation { .. }) =>
            {
                Some(v.terminal)
            }
            _ => None,
        })
        .collect::<HashSet<_>>();
    records.retain(|r| match &r.event {
        Event::AgentToolDispatchObserved(v) => calls.contains(&v.call),
        Event::AgentToolBackgroundedObserved(v) => calls.contains(&v.call),
        Event::AgentToolTerminalClassified(v) => {
            ordinary(&v.call) && terminals.contains(&v.terminal)
        }
        Event::ProviderToolResult(_)
        | Event::ProviderToolError(_)
        | Event::ToolCancelled(_)
        | Event::ToolBackgroundResult(_)
        | Event::ToolBackgroundError(_) => terminals.contains(&r.observation_id),
        Event::AgentToolWaitObserved(_)
        | Event::AgentToolWaitRegistered(_)
        | Event::AgentToolWaitSettled(_)
        | Event::AgentToolCancellationRequested(_) => false,
        _ => true,
    });
}
