//! Built-in internal tools for `tau-harness`.
//!
//! This crate is the architectural boundary for tools that are bundled with
//! Tau but still should behave like normal tools. Keep as much tool-specific
//! logic here as is practical, especially parsing, per-tool state, and
//! reactions to committed events. When a tool is genuinely tangled with harness
//! state, use [`InternalToolHost`] as a narrow synchronized facade instead of
//! adding harness special cases. Host calls run inside the harness event-log
//! handling loop, so handlers can access the exposed state without races while
//! still driving their work from normal `ToolRequest` / `ToolStarted` / result
//! events.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};

mod channel_route;
mod message_release;
mod owner_skill_query;
mod response_trailer;

use tau_harness::internal_tools::{InternalAgentState, InternalSkill, InternalSkillSource};
use tau_harness::{AgentId, AgentToolCall, HarnessError, InternalToolHandler, InternalToolHost};
use tau_proto::{
    BackgroundSupport, CborValue, Event, StartAgentRequest, ToolCallId, ToolName, ToolSpec,
    ToolStarted, ToolType, ToolUsePayload, ToolUseState, ToolUseStats, ToolUseStatus,
};
use tau_skills::MAX_SKILL_CONTENT_BYTES;

const SKILL_TOOL_NAME: &str = "skill";
const AGENT_START_TOOL_NAME: &str = "agent_start";
const WAIT_TOOL_NAME: &str = "wait";
const CANCEL_TOOL_NAME: &str = "cancel";
const MESSAGE_TOOL_NAME: &str = "message";
const MESSAGE_RELEASE_TOOL_NAME: &str = "message_release";
const MESSAGE_REJECT_TOOL_NAME: &str = "message_reject";
const AGENT_WATCH_TOOL_NAME: &str = "agent_watch";
const COMPACT_TOOL_NAME: &str = "compact";
const AGENT_COMPACT_TOOL_NAME: &str = "agent_compact";
const SESSION_LIST_TOOL_NAME: &str = "session_list";
const AGENT_LIST_TOOL_NAME: &str = "agent_list";
const STATUS_TOOL_NAME: &str = "status";
const REQUEST_ATTENTION_TOOL_NAME: &str = "request_attention";
const DISCOVERY_MAX_RESULTS: usize = 50;
const WAIT_DISPLAY_TARGET_LIMIT: usize = 4;

/// Return handlers for Tau's built-in harness-process tools.
pub fn builtin_handlers() -> Vec<Arc<dyn InternalToolHandler>> {
    vec![Arc::new(BuiltinTools::default())]
}

#[derive(Default)]
struct BuiltinTools {
    state: Mutex<BuiltinState>,
}

#[derive(Default)]
struct BuiltinState {
    next_delegate_query_id: u64,
    pending_delegate_acceptance: HashMap<String, PendingDelegateAcceptance>,
}

struct PendingDelegateAcceptance {
    conversation_id: AgentId,
    call_id: ToolCallId,
    tool_name: ToolName,
    tool_type: ToolType,
    self_agent_id: String,
    agent_id: String,
    /// Original role and delegation intent retained through acceptance.
    display: ToolUseState,
}

impl BuiltinState {
    fn clear_session_runtime_state(&mut self) {
        self.pending_delegate_acceptance.clear();
    }

    fn record_runtime_bookkeeping_event(&mut self, event: &Event) {
        if matches!(event, Event::SessionShutdown(_)) {
            self.clear_session_runtime_state();
        }
    }

    #[cfg(test)]
    fn initial_display(&self, call: &AgentToolCall) -> Option<ToolUseState> {
        self.initial_display_with_timeout(
            call,
            tau_harness::normalized_wait_timeout_minutes(&call.arguments)
                .ok()
                .flatten(),
            &|_| None,
        )
    }

    fn initial_display_with_timeout(
        &self,
        call: &AgentToolCall,
        input_wait_timeout_minutes: Option<u64>,
        target_tool_name: &impl Fn(&str) -> Option<ToolName>,
    ) -> Option<ToolUseState> {
        let (args, status_text, payload) = match call.name.as_str() {
            SKILL_TOOL_NAME => {
                let query = extract_skill_search_query(&call.arguments).ok();
                let terms = query
                    .as_ref()
                    .map_or(&[][..], |query| query.terms.as_slice());
                let search_content = query.as_ref().is_some_and(|query| {
                    query
                        .extract_search_content(&call.arguments)
                        .unwrap_or(false)
                });
                let scope = if search_content { " [content]" } else { "" };
                (
                    format!("{}{scope}", terms.join(" ")),
                    tau_proto::PROGRESS_INDICATOR_TEXT,
                    None,
                )
            }
            AGENT_START_TOOL_NAME => {
                let parsed = parse_delegate_args(&call.arguments).ok()?;
                return Some(agent_start_display(&parsed.role, &parsed.prompt));
            }
            WAIT_TOOL_NAME => (
                self.wait_initial_display_args(
                    &call.arguments,
                    input_wait_timeout_minutes,
                    target_tool_name,
                ),
                tau_proto::PROGRESS_INDICATOR_TEXT,
                None,
            ),
            MESSAGE_TOOL_NAME => match parse_message_args(&call.arguments) {
                Ok(parsed) => (
                    parsed.recipient_id,
                    tau_proto::PROGRESS_INDICATOR_TEXT,
                    Some(ToolUsePayload::Text {
                        text: parsed.message,
                    }),
                ),
                Err(_) => (String::new(), tau_proto::PROGRESS_INDICATOR_TEXT, None),
            },
            AGENT_WATCH_TOOL_NAME => (
                agent_watch_display_args(&call.arguments),
                tau_proto::PROGRESS_INDICATOR_TEXT,
                None,
            ),
            CANCEL_TOOL_NAME => {
                return Some(cancel_display(
                    &call.arguments,
                    ToolUseStatus::InProgress,
                    tau_proto::PROGRESS_INDICATOR_TEXT,
                ));
            }
            _ => return None,
        };
        Some(ToolUseState {
            args,
            stats: if call.name.as_str() == MESSAGE_TOOL_NAME {
                message_display_stats(&call.arguments)
            } else {
                ToolUseStats::default()
            },
            status: ToolUseStatus::InProgress,
            status_text: status_text.to_owned(),
            payload,
            ..Default::default()
        })
    }

    fn wait_initial_display_args(
        &self,
        arguments: &CborValue,
        input_wait_timeout_minutes: Option<u64>,
        target_tool_name: &impl Fn(&str) -> Option<ToolName>,
    ) -> String {
        if let Some(minutes) = input_wait_timeout_minutes {
            return format!("{minutes}m");
        }
        if cbor_map_field(arguments, "timeout_minutes").is_some()
            && (wait_target_call_id(arguments).is_some()
                || wait_target_call_ids(arguments).is_some())
        {
            return String::new();
        }
        if let Some(call_id) = wait_target_call_id(arguments) {
            return target_tool_name(call_id)
                .map_or_else(|| "tool".to_owned(), |name| name.to_string());
        }
        if let Some(call_ids) = wait_target_call_ids(arguments) {
            let remaining = call_ids.len().saturating_sub(WAIT_DISPLAY_TARGET_LIMIT);
            let mut targets = call_ids
                .into_iter()
                .take(WAIT_DISPLAY_TARGET_LIMIT)
                .map(|call_id| {
                    target_tool_name(call_id)
                        .map_or_else(|| "tool".to_owned(), |name| name.to_string())
                })
                .collect::<Vec<_>>();
            if remaining != 0 {
                targets.push(format!("+{remaining}"));
            }
            return targets.join(", ");
        }
        if matches!(arguments, CborValue::Map(entries) if entries.is_empty()) {
            return "background".to_owned();
        }
        String::new()
    }
}

impl InternalToolHandler for BuiltinTools {
    fn tool_specs(&self) -> Vec<ToolSpec> {
        vec![
            skill_tool_spec(),
            agent_start_tool_spec(),
            wait_tool_spec(),
            cancel_tool_spec(),
            message_tool_spec(),
            channel_route::tool_spec(),
            channel_route::session_connect_spec(),
            channel_route::action_spec(),
            message_release::tool_spec(false),
            message_release::tool_spec(true),
            agent_watch_tool_spec(),
            compact_tool_spec(),
            agent_compact_tool_spec(),
            session_list_tool_spec(),
            agent_list_tool_spec(),
            response_trailer::tool_spec(true),
            response_trailer::tool_spec(false),
        ]
    }

    fn hide_from_model(&self, internal_tool_name: &ToolName) -> bool {
        response_trailer::handles(internal_tool_name)
    }

    fn tool_group(&self, internal_tool_name: &ToolName) -> Option<tau_proto::ToolGroup> {
        let name = match internal_tool_name.as_str() {
            COMPACT_TOOL_NAME => "compaction",
            AGENT_COMPACT_TOOL_NAME => "cross_agent_compaction",
            SESSION_LIST_TOOL_NAME => "session_discovery",
            AGENT_LIST_TOOL_NAME => "agent_discovery",
            _ => return None,
        };
        Some(tau_proto::ToolGroup {
            name: tau_proto::ToolGroupName::new(name),
            prompt_fragment: None,
        })
    }

    fn tool_prompt_fragment(
        &self,
        internal_tool_name: &ToolName,
    ) -> Option<tau_proto::PromptFragment> {
        if internal_tool_name.as_str() == REQUEST_ATTENTION_TOOL_NAME {
            return Some(tau_proto::PromptFragment::new(
                "agent.attention",
                tau_proto::PromptPriority::new(0),
                "### Requesting user attention\n\n\
                 When you need the user to act or decide, {{#if capabilities.tools.exec_attention}}call `request_attention` in `exec` or {{/if}}append `tau-request-attention: <short sentence saying what you need>` on its own line. Put all trailer lines together at the end, in any order.",
            ));
        }
        (internal_tool_name.as_str() == STATUS_TOOL_NAME).then(|| tau_proto::PromptFragment::new(
            "agent.work-status",
            tau_proto::PromptPriority::new(0),
             "### Reporting work status\n\n\
             For substantive work, report `working` once at the start. \
             {{#if capabilities.tools.exec_status}}\
             If using `exec`, include \
             {{#if capabilities.tools.exec_scheme}}`(wait ((import-tool \"functions\" \"status\") 'state \"working\" 'description \"Reviewing the change\"))`\
             {{else}}`await tools.status(state='working', description='Reviewing the change')`{{/if}} \
             in your first snippet, adapting the description. Otherwise use a commentary trailer. \
             {{else}}Use a commentary trailer. {{/if}}\
             Skip the start report for very short tasks.\n\n\
             `tau-status: <state> - <description>`\n\n\
             Report `done` only when the requested work is complete. In between, report only meaningful changes, such as `waiting` (you expect an event), `blocked` (you need external help), or returning to `working`. \
             {{#if capabilities.tools.exec_status}}When already calling `exec`, prefer its `status` tool to a separate status message. {{/if}}\
             If you are still `working` and need to yield, report the actual transition to `waiting`, `blocked`, or `done` first. If you are not `working` and a routine update needs neither a reply nor a status change, end the turn without text or a status trailer. Keep descriptions short and understandable on their own. End each trailer line immediately after the last visible character.",
        ))
    }

    fn handles(&self, internal_tool_name: &ToolName) -> bool {
        matches!(
            internal_tool_name.as_str(),
            SKILL_TOOL_NAME
                | AGENT_START_TOOL_NAME
                | WAIT_TOOL_NAME
                | CANCEL_TOOL_NAME
                | MESSAGE_TOOL_NAME
                | "route"
                | "session_connect"
                | "channel_action"
                | MESSAGE_RELEASE_TOOL_NAME
                | MESSAGE_REJECT_TOOL_NAME
                | AGENT_WATCH_TOOL_NAME
                | COMPACT_TOOL_NAME
                | AGENT_COMPACT_TOOL_NAME
                | SESSION_LIST_TOOL_NAME
                | AGENT_LIST_TOOL_NAME
                | STATUS_TOOL_NAME
                | REQUEST_ATTENTION_TOOL_NAME
        )
    }

    fn handle_event(
        &self,
        host: &mut InternalToolHost<'_>,
        event: &Event,
    ) -> Result<(), HarnessError> {
        match event {
            Event::ToolStarted(started) if host.try_handle_channel_route(started) => Ok(()),
            Event::ToolStarted(started) if response_trailer::handles(&started.tool_name) => {
                response_trailer::handle_started(host, started);
                Ok(())
            }
            Event::ToolStarted(started) => {
                let Some((conversation_id, call, visible_tool_name)) = started_call(host, started)
                else {
                    return Ok(());
                };
                let display = {
                    let state = self.state.lock().expect("builtin tool state poisoned");
                    state.initial_display_with_timeout(
                        &call,
                        host.normalized_wait_timeout_minutes(&call.arguments)
                            .ok()
                            .flatten(),
                        &|target| host.wait_target_tool_name(&conversation_id, &target.into()),
                    )
                };
                if let Some(display) = display {
                    host.publish_tool_progress(
                        &conversation_id,
                        call.id.clone(),
                        visible_tool_name.clone(),
                        display,
                    );
                }
                match call.name.as_str() {
                    SKILL_TOOL_NAME => {
                        handle_skill_tool_call(host, &conversation_id, &call, visible_tool_name)
                    }
                    AGENT_START_TOOL_NAME => self.handle_delegate_tool_call(
                        host,
                        &conversation_id,
                        &call,
                        visible_tool_name,
                    ),
                    WAIT_TOOL_NAME => {
                        host.handle_wait_tool_call(&conversation_id, &call, visible_tool_name)
                    }
                    MESSAGE_TOOL_NAME => {
                        handle_message_tool_call(host, &conversation_id, &call, visible_tool_name)
                    }
                    MESSAGE_RELEASE_TOOL_NAME | MESSAGE_REJECT_TOOL_NAME => {
                        message_release::handle_tool_call(
                            host,
                            &conversation_id,
                            &call,
                            visible_tool_name,
                            call.name.as_str() == MESSAGE_REJECT_TOOL_NAME,
                        )
                    }
                    AGENT_WATCH_TOOL_NAME => self.handle_agent_watch_tool_call(
                        host,
                        &conversation_id,
                        &call,
                        visible_tool_name,
                    ),
                    CANCEL_TOOL_NAME => self.handle_cancel_tool_call(
                        host,
                        &conversation_id,
                        &call,
                        visible_tool_name,
                    ),
                    COMPACT_TOOL_NAME | AGENT_COMPACT_TOOL_NAME => {
                        let target = parse_compaction_args(call.name.as_str(), &call.arguments);
                        match target {
                            Ok(target) => host.request_agent_tool_compaction(
                                &conversation_id,
                                &call,
                                visible_tool_name,
                                target.as_ref(),
                            ),
                            Err(message) => {
                                host.finish_tool_with_error(
                                    &conversation_id,
                                    call.id,
                                    visible_tool_name,
                                    call.tool_type,
                                    "invalid-arguments".to_owned(),
                                    error_output(message),
                                );
                                Ok(())
                            }
                        }
                    }
                    SESSION_LIST_TOOL_NAME => handle_session_list_tool_call(
                        host,
                        &conversation_id,
                        &call,
                        visible_tool_name,
                    ),
                    AGENT_LIST_TOOL_NAME => handle_agent_list_tool_call(
                        host,
                        &conversation_id,
                        &call,
                        visible_tool_name,
                    ),
                    _ => Ok(()),
                }
            }
            Event::StartAgentResult(result) => {
                let pending = self
                    .state
                    .lock()
                    .expect("builtin tool state poisoned")
                    .pending_delegate_acceptance
                    .remove(&result.query_id);
                if let Some(pending) = pending
                    && let Some(error) = result.error.as_ref()
                {
                    let display = agent_start_error_display(pending.display, error);
                    host.finish_tool_with_display_error(
                        &pending.conversation_id,
                        pending.call_id,
                        pending.tool_name,
                        pending.tool_type,
                        "agent-start-failed".to_owned(),
                        error_output(error.clone()),
                        Some(display),
                    );
                }
                Ok(())
            }
            Event::ToolCancelRequest(_) => Ok(()),
            Event::StartAgentAccepted(accepted) => {
                let pending = self
                    .state
                    .lock()
                    .expect("builtin tool state poisoned")
                    .pending_delegate_acceptance
                    .remove(&accepted.query_id);
                if let Some(pending) = pending {
                    if accepted.agent_id.as_str() != pending.agent_id {
                        return Err(HarnessError::Participant(
                            "committed delegate acceptance changed the reserved agent".to_owned(),
                        ));
                    }
                    host.try_set_agent_watch(
                        &pending.self_agent_id,
                        &pending.agent_id,
                        true,
                        tau_proto::AgentWatchUpdateCause::AgentStart,
                    )
                    .map_err(HarnessError::Participant)?;
                    finish_agent_start_success(
                        host,
                        &pending.conversation_id,
                        pending.call_id,
                        pending.tool_name,
                        pending.tool_type,
                        AgentStartSuccess {
                            self_agent_id: &pending.self_agent_id,
                            agent_id: &pending.agent_id,
                            display: pending.display,
                        },
                    );
                }
                Ok(())
            }
            _ => {
                self.state
                    .lock()
                    .expect("builtin tool state poisoned")
                    .record_runtime_bookkeeping_event(event);
                Ok(())
            }
        }
    }
}

impl BuiltinTools {
    fn handle_delegate_tool_call(
        &self,
        host: &mut InternalToolHost<'_>,
        cid: &AgentId,
        call: &AgentToolCall,
        visible_tool_name: ToolName,
    ) -> Result<(), HarnessError> {
        let call_id = call.id.clone();
        host.ensure_internal_tool_tracking(cid, call, &visible_tool_name);
        let parsed = match parse_delegate_args(&call.arguments) {
            Ok(parsed) => parsed,
            Err(message) => {
                host.finish_tool_with_error(
                    cid,
                    call_id,
                    visible_tool_name,
                    call.tool_type,
                    "invalid-arguments".to_owned(),
                    error_output(message),
                );
                return Ok(());
            }
        };
        let display = agent_start_display(&parsed.role, &parsed.prompt);
        let Some(self_agent_id) = host.ensure_agent_id_for_agent(cid) else {
            let message = "sender conversation no longer exists";
            host.finish_tool_with_display_error(
                cid,
                call_id,
                visible_tool_name,
                call.tool_type,
                "agent-start-failed".to_owned(),
                error_output(message),
                Some(agent_start_error_display(display, message)),
            );
            return Ok(());
        };
        let query_id = loop {
            let query_id = {
                let mut state = self.state.lock().expect("builtin tool state poisoned");
                let query_id = format!("delegate-{}", state.next_delegate_query_id);
                state.next_delegate_query_id = state.next_delegate_query_id.wrapping_add(1);
                query_id
            };
            if host.agent_id_for_harness_start_query(&query_id).is_none() {
                break query_id;
            }
        };
        let prompt_stats = ToolUseStats::for_text(&parsed.prompt);
        let start_request = delegate_start_request(
            query_id.clone(),
            &self_agent_id,
            call_id.clone(),
            prompt_stats,
            parsed,
        );
        let agent_id = match host.enqueue_start_agent_request_without_draining(start_request) {
            Ok(agent_id) => agent_id,
            Err(message) => {
                let display = agent_start_error_display(display, &message);
                host.finish_tool_with_display_error(
                    cid,
                    call_id,
                    visible_tool_name,
                    call.tool_type,
                    "agent-start-failed".to_owned(),
                    error_output(message),
                    Some(display),
                );
                return Ok(());
            }
        };
        self.state
            .lock()
            .expect("builtin tool state poisoned")
            .pending_delegate_acceptance
            .insert(
                query_id,
                PendingDelegateAcceptance {
                    conversation_id: cid.clone(),
                    call_id,
                    tool_name: visible_tool_name,
                    tool_type: call.tool_type,
                    self_agent_id,
                    agent_id,
                    display,
                },
            );
        host.drain_start_agent_requests()
    }

    fn handle_agent_watch_tool_call(
        &self,
        host: &mut InternalToolHost<'_>,
        conversation_id: &AgentId,
        call: &AgentToolCall,
        visible_tool_name: ToolName,
    ) -> Result<(), HarnessError> {
        let call_id = call.id.clone();
        host.ensure_internal_tool_tracking(conversation_id, call, &visible_tool_name);
        let result = parse_agent_watch_args(&call.arguments).and_then(|parsed| {
            let self_agent_id = host
                .ensure_agent_id_for_agent(conversation_id)
                .ok_or_else(|| "sender conversation no longer exists".to_owned())?;
            if parsed.agent_id.as_str() == self_agent_id {
                return Err("`agent_id` must identify another agent".to_owned());
            }
            agent_watch_tool_result(&self_agent_id, &parsed, |watcher_id, watched_id, enable| {
                if !enable && !host.is_known_agent_id(watched_id) {
                    return Err(format!("unknown agent: `{watched_id}`"));
                }
                host.try_set_agent_watch(
                    watcher_id,
                    watched_id,
                    enable,
                    if enable {
                        tau_proto::AgentWatchUpdateCause::AgentWatchEnable
                    } else {
                        tau_proto::AgentWatchUpdateCause::AgentWatchDisable
                    },
                )?;
                Ok(enable
                    .then(|| host.agent_watch_provider_status_summary(watched_id))
                    .flatten())
            })
        });
        match result {
            Ok(message) => finish_agent_watch_success(
                host,
                conversation_id,
                call_id,
                visible_tool_name,
                call.tool_type,
                &call.arguments,
                message,
            ),
            Err(message) => {
                finish_agent_watch_error(
                    host,
                    conversation_id,
                    call_id,
                    visible_tool_name,
                    call.tool_type,
                    &call.arguments,
                    message,
                );
            }
        }
        Ok(())
    }
}

fn agent_watch_tool_result(
    self_agent_id: &str,
    parsed: &AgentWatchArgs,
    mut try_set: impl FnMut(&str, &str, bool) -> Result<Option<String>, String>,
) -> Result<CborValue, String> {
    let snapshot = try_set(self_agent_id, &parsed.agent_id, parsed.enable)?;
    if parsed.enable {
        Ok(agent_watch_enabled_result(
            &parsed.agent_id,
            snapshot.as_deref(),
        ))
    } else {
        Ok(CborValue::Map(Vec::new()))
    }
}

fn agent_watch_enabled_result(_agent_id: &str, current_status: Option<&str>) -> CborValue {
    let mut headers = Vec::new();
    if let Some(status) = current_status {
        headers.push((
            CborValue::Text("provider_status".to_owned()),
            CborValue::Text(status.to_owned()),
        ));
    }
    CborValue::Map(headers)
}

trait AgentWatchFinisher {
    fn finish_agent_watch_success(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        result: CborValue,
        display: Option<ToolUseState>,
    );

    #[allow(clippy::too_many_arguments)]
    fn finish_agent_watch_error(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        message: String,
        details: Option<CborValue>,
        display: Option<ToolUseState>,
    );
}

impl AgentWatchFinisher for InternalToolHost<'_> {
    fn finish_agent_watch_success(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        result: CborValue,
        display: Option<ToolUseState>,
    ) {
        self.finish_tool_with_cbor_result(
            conversation_id,
            call_id,
            tool_name,
            tool_type,
            result,
            display,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_agent_watch_error(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        message: String,
        details: Option<CborValue>,
        display: Option<ToolUseState>,
    ) {
        self.finish_tool_with_display_error(
            conversation_id,
            call_id,
            tool_name,
            tool_type,
            message,
            details,
            display,
        );
    }
}

fn finish_agent_watch_success(
    finisher: &mut impl AgentWatchFinisher,
    conversation_id: &AgentId,
    call_id: ToolCallId,
    tool_name: ToolName,
    tool_type: ToolType,
    arguments: &CborValue,
    result: CborValue,
) {
    finisher.finish_agent_watch_success(
        conversation_id,
        call_id,
        tool_name,
        tool_type,
        result,
        Some(agent_watch_success_display(arguments)),
    );
}

/// Keep diagnostics in the semantic payload rather than the error identifier.
fn error_output(message: impl Into<String>) -> Option<CborValue> {
    Some(
        tau_proto::ToolOutput::new()
            .body(message)
            .into_cbor()
            .expect("valid diagnostic output"),
    )
}

fn finish_agent_watch_error(
    finisher: &mut impl AgentWatchFinisher,
    conversation_id: &AgentId,
    call_id: ToolCallId,
    tool_name: ToolName,
    tool_type: ToolType,
    arguments: &CborValue,
    message: String,
) {
    let display = agent_watch_error_display(arguments, &message);
    finisher.finish_agent_watch_error(
        conversation_id,
        call_id,
        tool_name,
        tool_type,
        if message.starts_with("unknown agent:") {
            "unknown-agent".to_owned()
        } else {
            "invalid-agent-watch".to_owned()
        },
        (!message.starts_with("unknown agent:")).then(|| {
            tau_proto::ToolOutput::new()
                .body(message)
                .into_cbor()
                .expect("valid agent watch diagnostic")
        }),
        Some(display),
    );
}

trait AgentStartSuccessFinisher {
    fn finish_agent_start_success(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        result: CborValue,
        display: Option<ToolUseState>,
    );
}

impl AgentStartSuccessFinisher for InternalToolHost<'_> {
    fn finish_agent_start_success(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        result: CborValue,
        display: Option<ToolUseState>,
    ) {
        self.finish_tool_with_cbor_result(
            conversation_id,
            call_id,
            tool_name,
            tool_type,
            result,
            display,
        );
    }
}

struct AgentStartSuccess<'a> {
    self_agent_id: &'a str,
    agent_id: &'a str,
    /// Submitted role and prompt; terminal descriptors replace pending ones.
    display: ToolUseState,
}

fn finish_agent_start_success(
    finisher: &mut impl AgentStartSuccessFinisher,
    conversation_id: &AgentId,
    call_id: ToolCallId,
    tool_name: ToolName,
    tool_type: ToolType,
    success: AgentStartSuccess<'_>,
) {
    finisher.finish_agent_start_success(
        conversation_id,
        call_id,
        tool_name,
        tool_type,
        delegate_result_value(success.self_agent_id, success.agent_id),
        Some(agent_start_success_display(
            success.agent_id,
            success.display,
        )),
    );
}

/// Describe submitted delegation intent using the standard text payload.
fn agent_start_display(role: &str, prompt: &str) -> ToolUseState {
    ToolUseState {
        args: role.to_owned(),
        stats: ToolUseStats::for_text(prompt),
        payload: Some(ToolUsePayload::Text {
            text: prompt.to_owned(),
        }),
        status: ToolUseStatus::InProgress,
        status_text: tau_proto::PROGRESS_INDICATOR_TEXT.to_owned(),
        ..Default::default()
    }
}

fn agent_start_success_display(agent_id: &str, mut display: ToolUseState) -> ToolUseState {
    display.info_chips.push(format!("@{agent_id}"));
    display.status = ToolUseStatus::Success;
    display.status_text = "ok".to_owned();
    display
}

/// Preserve delegation intent when startup rejects a validated request.
fn agent_start_error_display(mut display: ToolUseState, message: &str) -> ToolUseState {
    display.status = ToolUseStatus::Error;
    display.status_text = message
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("err")
        .to_owned();
    display
}
fn started_call(
    host: &mut InternalToolHost<'_>,
    started: &ToolStarted,
) -> Option<(AgentId, AgentToolCall, ToolName)> {
    host.internal_started_call(started)
}

const MAX_SKILL_SEARCH_MATCHES: usize = 50;

fn handle_skill_tool_call(
    host: &mut InternalToolHost<'_>,
    conversation_id: &AgentId,
    call: &AgentToolCall,
    visible_tool_name: ToolName,
) -> Result<(), HarnessError> {
    let call_id = call.id.clone();
    host.ensure_internal_tool_tracking(conversation_id, call, &visible_tool_name);
    if owner_skill_query::start(host, conversation_id, call, &visible_tool_name) {
        return Ok(());
    }
    let result = handle_skill_query(host, conversation_id, &call.arguments);
    finish_skill_query(
        host,
        conversation_id,
        call_id,
        visible_tool_name,
        call.tool_type,
        result,
    );
    Ok(())
}

type SkillOutput = (CborValue, Option<ToolUseState>);
type LoadedSkillOutput = (Vec<(CborValue, CborValue)>, ToolUseState);
type SkillResult<T = SkillOutput> = Result<T, (String, Option<ToolUseState>)>;

fn finish_skill_query(
    host: &mut InternalToolHost<'_>,
    conversation_id: &AgentId,
    call_id: ToolCallId,
    visible_tool_name: ToolName,
    tool_type: ToolType,
    result: SkillResult,
) {
    match result {
        Ok((result, display)) => host.finish_tool_with_cbor_result(
            conversation_id,
            call_id,
            visible_tool_name,
            tool_type,
            result,
            display,
        ),
        Err((message, display)) => host.finish_tool_with_display_error(
            conversation_id,
            call_id,
            visible_tool_name,
            tool_type,
            "skill-failed".to_owned(),
            error_output(message),
            display,
        ),
    }
}

#[allow(clippy::result_large_err)]
fn handle_skill_query(
    host: &mut InternalToolHost<'_>,
    conversation_id: &AgentId,
    arguments: &CborValue,
) -> SkillResult {
    let query = extract_skill_search_query(arguments).map_err(|message| {
        (
            message.clone(),
            Some(skill_error_display("search:", &message)),
        )
    })?;
    let search_content = query.extract_search_content(arguments).map_err(|message| {
        (
            message.clone(),
            Some(skill_error_display("search:", &message)),
        )
    })?;
    let skills = host.discovered_skills(conversation_id);
    let outcome = search_discovered_skills(&skills, &query, search_content);
    for warning in &outcome.warnings {
        host.emit_info_important(warning);
    }
    for (source, warning) in &outcome.frontmatter_warnings {
        host.emit_context_frontmatter_warning(source, warning);
    }
    if let Some(message) = outcome.incomplete {
        return Err((
            message.clone(),
            Some(skill_error_display("search:", &message)),
        ));
    }
    let loaded = outcome
        .auto_load_name
        .as_deref()
        .map(|name| read_skill_by_name(host, &skills, name))
        .transpose()?;
    Ok(skill_search_result(&query, search_content, outcome, loaded))
}

#[allow(clippy::result_large_err)]
fn read_skill_by_name(
    host: &mut InternalToolHost<'_>,
    skills: &[InternalSkill],
    name: &str,
) -> SkillResult<LoadedSkillOutput> {
    let Some(skill) = skills.iter().find(|skill| skill.name == name) else {
        let message = format!("unknown skill: {name}");
        return Err((message.clone(), Some(skill_error_display(name, &message))));
    };
    let read = read_skill_source_prefix(&skill.source, MAX_SKILL_CONTENT_BYTES).map_err(|e| {
        let message = format!("failed to read skill file: {e}");
        (message.clone(), Some(skill_error_display(name, &message)))
    })?;
    render_loaded_skill(host, skill, read)
}

#[allow(clippy::result_large_err)]
fn render_loaded_skill(
    host: &mut InternalToolHost<'_>,
    skill: &InternalSkill,
    read: tau_skills::LoadedSkillContent,
) -> SkillResult<LoadedSkillOutput> {
    let name = skill.name.as_str();
    let source_label = skill.source.label();
    let prepared = read
        .prepare_for_invocation()
        .map_err(|message| (message.clone(), Some(skill_error_display(name, &message))))?;
    if let Some(warning) = &prepared.frontmatter_warning {
        host.emit_context_frontmatter_warning(&source_label, warning);
    }
    let mut body = prepared.model_body;
    if prepared.truncated {
        host.emit_info_important(&format!(
            "skill too long: {source_label} truncated to {MAX_SKILL_CONTENT_BYTES} bytes while loading {name}",
        ));
        body.push_str(&format!(
            "\n\n[skill content truncated at {MAX_SKILL_CONTENT_BYTES} bytes; file has {} bytes]",
            prepared.total_bytes
        ));
    }
    let mut display = skill_ok_display(name);
    display.stats = text_stats_for_skill(&body);
    let mut fields = vec![
        (
            CborValue::Text("name".to_owned()),
            CborValue::Text(name.to_owned()),
        ),
        (
            CborValue::Text("description".to_owned()),
            CborValue::Text(skill.description.clone()),
        ),
        (CborValue::Text("content".to_owned()), CborValue::Text(body)),
        (
            CborValue::Text("truncated".to_owned()),
            CborValue::Bool(prepared.truncated),
        ),
        (
            CborValue::Text("total_bytes".to_owned()),
            CborValue::Integer(prepared.total_bytes.into()),
        ),
    ];
    if let InternalSkillSource::File(path) | InternalSkillSource::Owner { path, .. } = &skill.source
        && let Some(path) = path.to_str()
    {
        fields.push((
            CborValue::Text("reference_path".to_owned()),
            CborValue::Text(path.to_owned()),
        ));
    }
    Ok((fields, display))
}

struct SkillSearchHit {
    matched_terms: usize,
    matched_fields: Vec<String>,
    name: String,
    description: String,
}
struct SkillSearchOutcome {
    incomplete: Option<String>,
    /// Malformed live headers requiring alerts even when no search result
    /// matches.
    frontmatter_warnings: Vec<(String, String)>,
    hits: Vec<SkillSearchHit>,
    total_matches: usize,
    auto_load_name: Option<String>,
    warnings: Vec<String>,
}

fn search_discovered_skills(
    skills: &[InternalSkill],
    query: &SkillSearchQuery,
    search_content: bool,
) -> SkillSearchOutcome {
    search_skill_inputs(skills, query, search_content, |skill| {
        read_skill_source_prefix(&skill.source, MAX_SKILL_CONTENT_BYTES)
    })
}

fn search_skill_inputs(
    skills: &[InternalSkill],
    query: &SkillSearchQuery,
    search_content: bool,
    mut read_skill: impl FnMut(&InternalSkill) -> std::io::Result<tau_skills::LoadedSkillContent>,
) -> SkillSearchOutcome {
    let mut warnings = Vec::new();
    let mut frontmatter_warnings = Vec::new();
    let mut hits = Vec::new();
    let mut total_matches = 0;
    let mut incomplete = None;
    let mut exact_hit_name = None;
    for skill in skills {
        let lower_name = skill.name.to_lowercase();
        let lower_desc = skill.description.to_lowercase();
        let mut body: Option<String> = None;
        let mut matched_fields = Vec::new();
        let mut matched_terms = 0;
        for needle in &query.terms {
            if query.is_name_prefix {
                if lower_name.starts_with(needle) {
                    matched_terms += 1;
                    push_matched_field(&mut matched_fields, "name");
                }
                continue;
            }
            let mut matched = false;
            if lower_name.contains(needle) {
                matched = true;
                push_matched_field(&mut matched_fields, "name");
            }
            if lower_desc.contains(needle) {
                matched = true;
                push_matched_field(&mut matched_fields, "description");
            }
            if search_content {
                let body = body.get_or_insert_with(|| match read_skill(skill) {
                    Ok(read) => match read.prepare_for_invocation() {
                        Ok(prepared) => {
                            if let Some(warning) = prepared.frontmatter_warning {
                                frontmatter_warnings.push((skill.source.label(), warning));
                            }
                            if prepared.truncated {
                                warnings.push(format!("skill too long: {} truncated to {MAX_SKILL_CONTENT_BYTES} bytes while content-searching {}", skill.source.label(), skill.name));
                            }
                            prepared.body.to_lowercase()
                        }
                        Err(message) => { incomplete = Some(format!("incomplete skill search: {}: {message}", skill.source.label())); String::new() }
                    },
                    Err(error) => { incomplete = Some(format!("incomplete skill search: {}: {error}", skill.source.label())); String::new() },
                });
                if body.contains(needle) {
                    matched = true;
                    push_matched_field(&mut matched_fields, "content");
                }
            }
            if matched {
                matched_terms += 1;
            }
        }
        if matched_terms == 0 {
            continue;
        }
        total_matches += 1;
        if skill.name == query.trimmed_name {
            exact_hit_name = Some(skill.name.clone());
        }
        hits.push(SkillSearchHit {
            matched_terms,
            matched_fields,
            name: skill.name.clone(),
            description: tau_skills::truncate_description(&skill.description).into_owned(),
        });
        sort_skill_hits(&mut hits);
        if MAX_SKILL_SEARCH_MATCHES < hits.len() {
            hits.truncate(MAX_SKILL_SEARCH_MATCHES);
        }
    }
    SkillSearchOutcome {
        frontmatter_warnings,
        auto_load_name: if incomplete.is_none() {
            select_skill_hit(&hits, exact_hit_name.as_deref()).map(str::to_owned)
        } else {
            None
        },
        hits,
        total_matches,
        incomplete,
        warnings,
    }
}

/// Select an exact name or the only hit with the best score. The name sort
/// makes the list stable; it doesn't break ties for loading.
fn select_skill_hit<'a>(hits: &'a [SkillSearchHit], exact: Option<&'a str>) -> Option<&'a str> {
    exact.or(match hits {
        [best] => Some(best.name.as_str()),
        [best, next, ..] if best.matched_terms > next.matched_terms => Some(best.name.as_str()),
        _ => None,
    })
}

fn skill_search_result(
    query: &SkillSearchQuery,
    search_content: bool,
    outcome: SkillSearchOutcome,
    loaded: Option<LoadedSkillOutput>,
) -> SkillOutput {
    let total_matches = outcome.total_matches;
    let has_winner = loaded.is_some();
    let mut fields = match loaded {
        Some((fields, display)) if total_matches == 1 => {
            return (CborValue::Map(fields), Some(display));
        }
        Some((fields, _)) => fields,
        None => Vec::new(),
    };
    let scope_label = if search_content { " [content]" } else { "" };
    let display_args = format!("{}{scope_label}", query.terms.join(" "));
    let mut display = skill_ok_display(&display_args);
    display.stats = skill_search_stats(&outcome.hits);
    let matches = CborValue::Array(
        outcome
            .hits
            .into_iter()
            .map(|hit| {
                CborValue::Map(vec![
                    (
                        CborValue::Text("name".to_owned()),
                        CborValue::Text(hit.name),
                    ),
                    (
                        CborValue::Text("description".to_owned()),
                        CborValue::Text(hit.description),
                    ),
                    (
                        CborValue::Text("matched_terms".to_owned()),
                        CborValue::Integer((hit.matched_terms as u64).into()),
                    ),
                    (
                        CborValue::Text("matched_fields".to_owned()),
                        CborValue::Array(
                            hit.matched_fields
                                .into_iter()
                                .map(CborValue::Text)
                                .collect(),
                        ),
                    ),
                ])
            })
            .collect(),
    );
    if total_matches == 0 {
        let guidance = if query.is_name_prefix {
            "No skill names matched the prefix. Try a shorter prefix or search by keyword."
                .to_owned()
        } else {
            skill_search_guidance(total_matches, search_content)
        };
        return (
            tau_proto::ToolOutput::new()
                .body(guidance)
                .into_cbor()
                .expect("valid skill search guidance"),
            Some(display),
        );
    }
    fields.extend([
        (
            CborValue::Text("queries".to_owned()),
            CborValue::Array(query.terms.iter().cloned().map(CborValue::Text).collect()),
        ),
        (
            CborValue::Text("search_content".to_owned()),
            CborValue::Bool(search_content),
        ),
        (CborValue::Text("matches".to_owned()), matches),
        (
            CborValue::Text("total_matches".to_owned()),
            CborValue::Integer((total_matches as u64).into()),
        ),
    ]);
    if !has_winner {
        fields.push((
            CborValue::Text("guidance".to_owned()),
            CborValue::Text(skill_search_guidance(total_matches, search_content)),
        ));
    }
    (CborValue::Map(fields), Some(display))
}

fn read_skill_source_prefix(
    source: &InternalSkillSource,
    max_bytes: usize,
) -> std::io::Result<tau_skills::LoadedSkillContent> {
    match source {
        InternalSkillSource::File(path) => tau_skills::read_skill_file_prefix(path, max_bytes),
        InternalSkillSource::Owner { .. } => Err(io::Error::other("skill requires an owner read")),
        InternalSkillSource::BuiltIn { content } => Ok(tau_skills::read_skill_text_prefix(
            content.as_ref(),
            max_bytes,
        )),
    }
}
fn sort_skill_hits(hits: &mut [SkillSearchHit]) {
    hits.sort_by(|a, b| {
        b.matched_terms
            .cmp(&a.matched_terms)
            .then_with(|| a.name.cmp(&b.name))
    });
}
fn skill_ok_display(args: &str) -> ToolUseState {
    ToolUseState {
        args: args.to_owned(),
        status: ToolUseStatus::Success,
        status_text: "ok".to_owned(),
        ..Default::default()
    }
}
fn skill_error_display(args: &str, message: &str) -> ToolUseState {
    ToolUseState {
        args: args.to_owned(),
        status: ToolUseStatus::Error,
        status_text: error_chip_text(message),
        ..Default::default()
    }
}
fn text_stats_for_skill(text: &str) -> ToolUseStats {
    if text.is_empty() {
        return ToolUseStats::default();
    }
    ToolUseStats {
        matches: None,
        lines: Some(text.lines().count() as u64),
        bytes: Some(text.len() as u64),
    }
}
fn skill_search_stats(matches: &[SkillSearchHit]) -> ToolUseStats {
    let output = matches
        .iter()
        .map(|hit| format!("{}: {}", hit.name, hit.description))
        .collect::<Vec<_>>()
        .join("\n");
    let mut stats = text_stats_for_skill(&output);
    stats.matches = Some(matches.len() as u64);
    stats
}
fn skill_search_guidance(total_matches: usize, search_content: bool) -> String {
    if total_matches == 0 && search_content {
        return "No skills matched. Try different terms or fewer terms.".to_owned();
    }
    if total_matches == 0 {
        return include_str!("prompts/skill_search_guidance_empty.md").to_owned();
    }
    include_str!("prompts/skill_search_guidance_ambiguous.md").to_owned()
}
fn push_matched_field(fields: &mut Vec<String>, field: &str) {
    if !fields.iter().any(|existing| existing == field) {
        fields.push(field.to_owned());
    }
}
fn error_chip_text(message: &str) -> String {
    message
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_owned()
}
#[derive(Debug)]
struct SkillSearchQuery {
    /// Deduplicated keywords, or one literal name prefix.
    terms: Vec<String>,
    /// The case-folded input, with punctuation intact for exact-name selection.
    trimmed_name: String,
    /// Match only the start of skill names, not descriptions or bodies.
    is_name_prefix: bool,
}

impl SkillSearchQuery {
    fn parse(raw_query: &str) -> Result<Self, String> {
        let trimmed_name = raw_query.trim().to_ascii_lowercase();
        let prefix = trimmed_name.strip_suffix('*').unwrap_or(&trimmed_name);
        // Recognize only a standalone `name-` or `name-*`, not a glob.
        let is_name_prefix = prefix
            .strip_suffix('-')
            .is_some_and(tau_skills::is_valid_skill_name);
        let terms = if is_name_prefix {
            vec![prefix.to_owned()]
        } else {
            normalized_skill_query_terms(raw_query)
        };
        if terms.is_empty() {
            return Err("query must include at least one non-empty term".to_owned());
        }
        Ok(Self {
            terms,
            trimmed_name,
            is_name_prefix,
        })
    }

    fn extract_search_content(&self, arguments: &CborValue) -> Result<bool, String> {
        let requested = extract_optional_bool(arguments, "search_content")?.unwrap_or(false);
        Ok(requested && !self.is_name_prefix)
    }
}

fn extract_skill_search_query(arguments: &CborValue) -> Result<SkillSearchQuery, String> {
    let raw = cbor_map_field(arguments, "query")
        .ok_or_else(|| "missing required argument: query".to_owned())?;
    let CborValue::Text(raw_query) = raw else {
        return Err("query must be a string".to_owned());
    };
    SkillSearchQuery::parse(raw_query)
}
fn extract_optional_bool(arguments: &CborValue, key: &str) -> Result<Option<bool>, String> {
    let Some(value) = cbor_map_field(arguments, key) else {
        return Ok(None);
    };
    let CborValue::Bool(value) = value else {
        return Err(format!("{key} must be a boolean"));
    };
    Ok(Some(*value))
}
fn cbor_map_field<'a>(arguments: &'a CborValue, key: &str) -> Option<&'a CborValue> {
    let CborValue::Map(entries) = arguments else {
        return None;
    };
    entries.iter().find_map(|(k, v)| match k {
        CborValue::Text(k) if k == key => Some(v),
        _ => None,
    })
}

fn wait_target_call_id(arguments: &CborValue) -> Option<&str> {
    match cbor_map_field(arguments, "tool_call_id") {
        Some(CborValue::Text(id)) if !id.trim().is_empty() => Some(id.as_str()),
        _ => None,
    }
}

fn wait_target_call_ids(arguments: &CborValue) -> Option<Vec<&str>> {
    let CborValue::Array(values) = cbor_map_field(arguments, "tool_call_ids")? else {
        return None;
    };
    values
        .iter()
        .map(|value| match value {
            CborValue::Text(id) if !id.trim().is_empty() => Some(id.as_str()),
            _ => None,
        })
        .collect()
}

fn normalized_skill_query_terms(raw_query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut current = String::new();
    for ch in raw_query.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() || ch == '-' {
            current.push(ch);
        } else {
            push_normalized_skill_term(&mut terms, &mut current);
        }
    }
    push_normalized_skill_term(&mut terms, &mut current);
    terms
}
fn push_normalized_skill_term(terms: &mut Vec<String>, current: &mut String) {
    let term = current.trim_matches('-');
    if !term.is_empty() && !terms.iter().any(|existing| existing == term) {
        terms.push(term.to_owned());
    }
    current.clear();
}

fn handle_message_tool_call(
    host: &mut InternalToolHost<'_>,
    conversation_id: &AgentId,
    call: &AgentToolCall,
    visible_tool_name: ToolName,
) -> Result<(), HarnessError> {
    let call_id = call.id.clone();
    host.ensure_internal_tool_tracking(conversation_id, call, &visible_tool_name);
    let result = parse_message_args(&call.arguments).and_then(|parsed| {
        if parsed.recipient_id.starts_with("!cli-") {
            return host
                .publish_cli_response(&parsed.recipient_id, parsed.message)
                .map(|()| MessageToolFlow::CliResponse);
        }
        match parse_message_recipient(&parsed.recipient_id, &host.current_session_id())? {
            MessageRecipientAddress::LocalAgent(agent_id) => host
                .publish_agent_message(conversation_id, agent_id.to_string(), parsed.message, None)
                .map(MessageToolFlow::Finished),
            MessageRecipientAddress::LocalSession => host
                .publish_local_peer_message(
                    conversation_id,
                    parsed.message,
                    call_id.clone(),
                    visible_tool_name.clone(),
                    call.tool_type,
                    message_success_display(&call.arguments),
                    None,
                )
                .map(|()| MessageToolFlow::PendingPeer),
            MessageRecipientAddress::OtherSession {
                session_id,
                recipient,
            } => {
                host.publish_external_agent_message(
                    conversation_id,
                    session_id,
                    recipient,
                    parsed.message,
                    call_id.clone(),
                    visible_tool_name.clone(),
                    call.tool_type,
                    call.arguments.clone(),
                    None,
                )?;
                Ok(MessageToolFlow::PendingExternal)
            }
        }
    });
    match result {
        Ok(MessageToolFlow::CliResponse) => host.finish_tool_with_cbor_result(
            conversation_id,
            call_id,
            visible_tool_name,
            call.tool_type,
            CborValue::Text(
                "Final response accepted for the CLI caller; reply address consumed".to_owned(),
            ),
            Some(message_success_display(&call.arguments)),
        ),
        Ok(MessageToolFlow::Finished(message_id)) => finish_message_success(
            host,
            conversation_id,
            call_id,
            visible_tool_name,
            call.tool_type,
            &call.arguments,
            message_id,
        ),
        Ok(MessageToolFlow::PendingPeer | MessageToolFlow::PendingExternal) => {}
        Err(message) => finish_message_error(
            host,
            conversation_id,
            call_id,
            visible_tool_name,
            call.tool_type,
            &call.arguments,
            message,
        ),
    }
    Ok(())
}

enum MessageToolFlow {
    CliResponse,
    Finished(tau_proto::AgentMessageId),
    PendingPeer,
    PendingExternal,
}

trait MessageToolFinisher {
    fn finish_message_success(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        result: CborValue,
        display: Option<ToolUseState>,
    );

    #[allow(clippy::too_many_arguments)]
    fn finish_message_error(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        message: String,
        details: Option<CborValue>,
        display: Option<ToolUseState>,
    );
}

impl MessageToolFinisher for InternalToolHost<'_> {
    fn finish_message_success(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        result: CborValue,
        display: Option<ToolUseState>,
    ) {
        self.finish_tool_with_cbor_result(
            conversation_id,
            call_id,
            tool_name,
            tool_type,
            result,
            display,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_message_error(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        message: String,
        details: Option<CborValue>,
        display: Option<ToolUseState>,
    ) {
        self.finish_tool_with_display_error(
            conversation_id,
            call_id,
            tool_name,
            tool_type,
            message,
            details,
            display,
        );
    }
}

fn finish_message_success(
    finisher: &mut impl MessageToolFinisher,
    conversation_id: &AgentId,
    call_id: ToolCallId,
    tool_name: ToolName,
    tool_type: ToolType,
    arguments: &CborValue,
    message_id: tau_proto::AgentMessageId,
) {
    finisher.finish_message_success(
        conversation_id,
        call_id,
        tool_name,
        tool_type,
        tau_harness::message_committed_receipt(&message_id),
        Some(message_success_display(arguments)),
    );
}

fn finish_message_error(
    finisher: &mut impl MessageToolFinisher,
    conversation_id: &AgentId,
    call_id: ToolCallId,
    tool_name: ToolName,
    tool_type: ToolType,
    arguments: &CborValue,
    message: String,
) {
    let display = message_error_display(arguments, &message);
    let (message, details) = if message == "unsupported-message-recipient"
        || message.starts_with("unsupported message recipient:")
    {
        ("unsupported-message-recipient".to_owned(), None)
    } else {
        (
            message_error_identifier(&message).to_owned(),
            error_output(message),
        )
    };
    finisher.finish_message_error(
        conversation_id,
        call_id,
        tool_name,
        tool_type,
        message,
        details,
        Some(display),
    );
}

/// Classify a routing or validation failure while preserving its recovery
/// detail.
fn message_error_identifier(message: &str) -> &'static str {
    if message.starts_with("unknown message recipient:") {
        "unknown-message-recipient"
    } else if message.starts_with("stopped message recipient:")
        || message.starts_with("recipient is unavailable")
    {
        "message-recipient-unavailable"
    } else if message.contains("recipient_id")
        || message.starts_with("invalid message recipient")
        || message.starts_with("invalid inter-session")
        || message.starts_with("inter-session recipient")
    {
        "invalid-message-recipient"
    } else if message.starts_with("`message`") {
        "invalid-message-body"
    } else {
        "message-delivery-failed"
    }
}

impl BuiltinTools {
    fn handle_cancel_tool_call(
        &self,
        host: &mut InternalToolHost<'_>,
        conversation_id: &AgentId,
        call: &AgentToolCall,
        visible_tool_name: ToolName,
    ) -> Result<(), HarnessError> {
        let call_id = call.id.clone();
        host.ensure_internal_tool_tracking(conversation_id, call, &visible_tool_name);
        let result = parse_cancel_args(&call.arguments).and_then(|target| {
            let timeout = parse_cancel_timeout(&call.arguments)?;
            host.schedule_tool_cancellation_for(
                conversation_id,
                call,
                visible_tool_name.clone(),
                target,
                timeout,
            )
        });
        match result {
            Ok(()) => {}
            Err(message) => {
                let display = cancel_display(&call.arguments, ToolUseStatus::Error, &message);
                host.finish_tool_with_display_error(
                    conversation_id,
                    call_id,
                    visible_tool_name,
                    call.tool_type,
                    "cancel-failed".to_owned(),
                    error_output(message),
                    Some(display),
                );
            }
        }
        Ok(())
    }
}

/// Retain only the parsed cancellation target, never the raw argument payload.
/// Success acknowledges a request; it does not claim the target has terminated.
fn cancel_display(arguments: &CborValue, status: ToolUseStatus, status_text: &str) -> ToolUseState {
    ToolUseState {
        args: parse_cancel_args(arguments)
            .map(|target| target.to_string())
            .unwrap_or_default(),
        status,
        status_text: status_text.to_owned(),
        ..Default::default()
    }
}

use tau_harness::message_arguments::parse_message_args;

/// Count only the message body, using the shared text-statistics convention.
fn message_display_stats(arguments: &CborValue) -> ToolUseStats {
    tau_harness::message_tool_display(arguments).stats
}

fn message_success_display(arguments: &CborValue) -> ToolUseState {
    tau_harness::message_tool_display(arguments)
}

fn message_error_display(arguments: &CborValue, message: &str) -> ToolUseState {
    ToolUseState {
        status: ToolUseStatus::Error,
        status_text: error_chip_text(message),
        ..tau_harness::message_tool_display(arguments)
    }
}

#[derive(Default)]
struct DiscoveryArgs {
    query: Option<String>,
    role: Option<String>,
    group: Option<String>,
    state: Option<InternalAgentState>,
    limit: usize,
}

fn parse_discovery_args(arguments: &CborValue, agent_list: bool) -> Result<DiscoveryArgs, String> {
    let CborValue::Map(entries) = arguments else {
        return Err("arguments must be an object".to_owned());
    };
    let mut parsed = DiscoveryArgs {
        limit: DISCOVERY_MAX_RESULTS,
        ..DiscoveryArgs::default()
    };
    for (key, value) in entries {
        let CborValue::Text(key) = key else {
            return Err("argument names must be strings".to_owned());
        };
        match (key.as_str(), value) {
            ("query", CborValue::Text(value)) => parsed.query = Some(value.clone()),
            ("role", CborValue::Text(value)) if agent_list => parsed.role = Some(value.clone()),
            ("group", CborValue::Text(value)) if agent_list => parsed.group = Some(value.clone()),
            ("state", CborValue::Text(value)) if agent_list => {
                parsed.state = Some(InternalAgentState::parse(value).ok_or_else(|| {
                    "`state` must be `pending`, `idle`, `running`, `restored_unavailable`, or \
                     `stopped`"
                        .to_owned()
                })?);
            }
            ("limit", CborValue::Integer(value)) => {
                let limit: u64 = (*value)
                    .try_into()
                    .map_err(|_| "`limit` must be a positive integer".to_owned())?;
                if limit == 0 {
                    return Err("`limit` must be a positive integer".to_owned());
                }
                parsed.limit = usize::try_from(limit)
                    .unwrap_or(usize::MAX)
                    .min(DISCOVERY_MAX_RESULTS);
            }
            ("query" | "role" | "group" | "state", _) => {
                return Err(format!("`{key}` must be a string"));
            }
            ("limit", _) => return Err("`limit` must be a positive integer".to_owned()),
            _ => return Err(format!("unknown discovery filter `{key}`")),
        }
    }
    for (name, value) in [
        ("query", parsed.query.as_ref()),
        ("role", parsed.role.as_ref()),
        ("group", parsed.group.as_ref()),
    ] {
        if value.is_some_and(|value| value.len() > 256) {
            return Err(format!("`{name}` exceeds 256 bytes"));
        }
    }
    Ok(parsed)
}

fn handle_session_list_tool_call(
    host: &mut InternalToolHost<'_>,
    conversation_id: &AgentId,
    call: &AgentToolCall,
    visible_tool_name: ToolName,
) -> Result<(), HarnessError> {
    match parse_discovery_args(&call.arguments, false) {
        Ok(parsed) => host.start_session_discovery(
            conversation_id,
            call,
            visible_tool_name,
            parsed.query,
            parsed.limit,
        ),
        Err(message) => {
            host.ensure_internal_tool_tracking(conversation_id, call, &visible_tool_name);
            host.finish_tool_with_error(
                conversation_id,
                call.id.clone(),
                visible_tool_name,
                call.tool_type,
                "invalid-arguments".to_owned(),
                error_output(message),
            );
        }
    }
    Ok(())
}

fn handle_agent_list_tool_call(
    host: &mut InternalToolHost<'_>,
    conversation_id: &AgentId,
    call: &AgentToolCall,
    visible_tool_name: ToolName,
) -> Result<(), HarnessError> {
    host.ensure_internal_tool_tracking(conversation_id, call, &visible_tool_name);
    let parsed = match parse_discovery_args(&call.arguments, true) {
        Ok(parsed) => parsed,
        Err(message) => {
            host.finish_tool_with_error(
                conversation_id,
                call.id.clone(),
                visible_tool_name,
                call.tool_type,
                "invalid-arguments".to_owned(),
                error_output(message),
            );
            return Ok(());
        }
    };
    let self_id = host
        .ensure_agent_id_for_agent(conversation_id)
        .ok_or_else(|| HarnessError::Participant("calling agent no longer exists".to_owned()))?;
    let needle = parsed.query.map(|query| query.to_lowercase());
    let mut agents = host
        .current_agent_summaries()
        .into_iter()
        .filter(|agent| {
            needle
                .as_ref()
                .is_none_or(|needle| agent.agent_id.to_lowercase().contains(needle))
                && parsed.role.as_ref().is_none_or(|role| role == &agent.role)
                && parsed
                    .group
                    .as_ref()
                    .is_none_or(|group| group == &agent.group)
                && parsed.state.is_none_or(|state| agent.state == state)
        })
        .collect::<Vec<_>>();
    let truncated = agents.len() > parsed.limit;
    agents.truncate(parsed.limit);
    let result = CborValue::Map(vec![
        (
            CborValue::Text("agents".to_owned()),
            CborValue::Array(
                agents
                    .into_iter()
                    .map(|agent| {
                        CborValue::Map(vec![
                            (
                                CborValue::Text("agent_id".to_owned()),
                                CborValue::Text(agent.agent_id.clone()),
                            ),
                            (
                                CborValue::Text("role".to_owned()),
                                CborValue::Text(agent.role),
                            ),
                            (
                                CborValue::Text("group".to_owned()),
                                CborValue::Text(agent.group),
                            ),
                            (
                                CborValue::Text("state".to_owned()),
                                CborValue::Text(agent.state.as_str().to_owned()),
                            ),
                            (
                                CborValue::Text("self".to_owned()),
                                CborValue::Bool(agent.agent_id == self_id),
                            ),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            CborValue::Text("truncated".to_owned()),
            CborValue::Bool(truncated),
        ),
    ]);
    let display = tau_harness::discovery_tool_display(&result, tau_harness::DiscoveryKind::Agents);
    host.finish_tool_with_cbor_result(
        conversation_id,
        call.id.clone(),
        visible_tool_name,
        call.tool_type,
        result,
        Some(display),
    );
    Ok(())
}

enum MessageRecipientAddress {
    LocalAgent(tau_proto::AgentId),
    LocalSession,
    OtherSession {
        session_id: tau_proto::SessionId,
        recipient: tau_proto::ExternalAgentMessageRecipient,
    },
}

fn parse_message_recipient(
    raw: &str,
    current_session_id: &tau_proto::SessionId,
) -> Result<MessageRecipientAddress, String> {
    if matches!(raw, "user" | "@user") {
        return Err("unsupported message recipient: `user`".to_owned());
    }
    let address = raw.strip_prefix('&').unwrap_or(raw);
    let slash_count = address.matches('/').count();
    if slash_count == 0 {
        if raw.starts_with('&') {
            let session_id = parse_recipient_session_id(address)?;
            return Ok(if &session_id == current_session_id {
                MessageRecipientAddress::LocalSession
            } else {
                MessageRecipientAddress::OtherSession {
                    session_id,
                    recipient: tau_proto::ExternalAgentMessageRecipient::BareEntrypoint,
                }
            });
        }
        return tau_proto::AgentId::parse_reference(raw)
            .map(MessageRecipientAddress::LocalAgent)
            .map_err(|err| format!("invalid message recipient agent id `{raw}`: {err}"));
    }
    if slash_count != 1 {
        return Err("inter-session recipient must have exactly one `/`".to_owned());
    }
    let (session, agent) = address
        .split_once('/')
        .expect("one slash checked before split_once");
    let agent = agent.strip_prefix('@').unwrap_or(agent);
    if session.is_empty() || agent.is_empty() {
        return Err("inter-session recipient must be `[&]<session-id>/[@]<agent-id>`".to_owned());
    }
    let agent_id = tau_proto::AgentId::parse(agent)
        .map_err(|err| format!("invalid inter-session agent id `{agent}`: {err}"))?;
    let session_id = parse_recipient_session_id(session)?;
    if &session_id == current_session_id {
        return Ok(MessageRecipientAddress::LocalAgent(agent_id));
    }
    Ok(MessageRecipientAddress::OtherSession {
        session_id,
        recipient: tau_proto::ExternalAgentMessageRecipient::Exact(agent_id),
    })
}

fn parse_recipient_session_id(raw: &str) -> Result<tau_proto::SessionId, String> {
    tau_proto::SessionId::parse(raw)
        .map_err(|error| format!("invalid inter-session session id `{raw}`: {error}"))
}

#[derive(Debug)]
struct AgentWatchArgs {
    agent_id: tau_proto::AgentId,
    enable: bool,
}

fn parse_agent_watch_args(arguments: &CborValue) -> Result<AgentWatchArgs, String> {
    let CborValue::Map(entries) = arguments else {
        return Err("arguments must be an object".to_owned());
    };
    let mut agent_id = None;
    let mut enable = None;
    for (k, v) in entries {
        let CborValue::Text(name) = k else { continue };
        match name.as_str() {
            "agent_id" => match v {
                CborValue::Text(text) => agent_id = Some(text.clone()),
                _ => return Err("`agent_id` must be a string".to_owned()),
            },
            "enable" => match v {
                CborValue::Bool(value) => enable = Some(*value),
                _ => return Err("`enable` must be a boolean".to_owned()),
            },
            _ => {}
        }
    }
    let agent_id = agent_id.ok_or_else(|| "`agent_id` is required".to_owned())?;
    if agent_id.trim().is_empty() {
        return Err("`agent_id` must not be empty".to_owned());
    }
    let agent_id = tau_proto::AgentId::parse_reference(&agent_id)
        .map_err(|err| format!("invalid `agent_id`: {err}"))?;
    let enable = enable.ok_or_else(|| "`enable` is required".to_owned())?;
    Ok(AgentWatchArgs { agent_id, enable })
}

fn agent_watch_display_args(arguments: &CborValue) -> String {
    match parse_agent_watch_args(arguments) {
        Ok(parsed) => {
            format_agent_watch_display_args(Some(parsed.enable), Some(parsed.agent_id.as_str()))
        }
        Err(_) => fallback_agent_watch_display_args(arguments),
    }
}

fn agent_watch_success_display(arguments: &CborValue) -> ToolUseState {
    ToolUseState {
        args: agent_watch_display_args(arguments),
        status: ToolUseStatus::Success,
        status_text: "ok".to_owned(),
        ..Default::default()
    }
}

fn agent_watch_error_display(arguments: &CborValue, message: &str) -> ToolUseState {
    ToolUseState {
        args: agent_watch_display_args(arguments),
        status: ToolUseStatus::Error,
        status_text: error_chip_text(message),
        ..Default::default()
    }
}

fn fallback_agent_watch_display_args(arguments: &CborValue) -> String {
    format_agent_watch_display_args(
        tau_proto::cbor_bool_field(arguments, "enable"),
        sanitized_display_agent_id(arguments).as_deref(),
    )
}

fn format_agent_watch_display_args(enable: Option<bool>, agent_id: Option<&str>) -> String {
    match (enable, agent_id) {
        (Some(true), Some(agent_id)) => format!("watch {agent_id}"),
        (Some(false), Some(agent_id)) => format!("unwatch {agent_id}"),
        (Some(true), None) => "watch".to_owned(),
        (Some(false), None) => "unwatch".to_owned(),
        (None, Some(agent_id)) => agent_id.to_owned(),
        (None, None) => String::new(),
    }
}

fn sanitized_display_agent_id(arguments: &CborValue) -> Option<String> {
    let agent_id = tau_proto::cbor_text_field(arguments, "agent_id")?;
    tau_proto::AgentId::parse(&agent_id)
        .ok()
        .map(tau_proto::AgentId::into_string)
}

#[derive(Debug)]
struct DelegateArgs {
    prompt: String,
    role: String,
}

fn parse_delegate_args(arguments: &CborValue) -> Result<DelegateArgs, String> {
    let CborValue::Map(entries) = arguments else {
        return Err("arguments must be an object".to_owned());
    };
    let mut prompt = None;
    let mut role = None;
    for (k, v) in entries {
        let CborValue::Text(name) = k else { continue };
        match name.as_str() {
            "prompt" => match v {
                CborValue::Text(text) => prompt = Some(text.clone()),
                _ => return Err("`prompt` must be a string".to_owned()),
            },
            "role" => match v {
                CborValue::Text(text) => role = Some(text.clone()),
                _ => return Err("`role` must be a string".to_owned()),
            },
            _ => {}
        }
    }
    let prompt = prompt.ok_or_else(|| "missing string argument: prompt".to_owned())?;
    if prompt.trim().is_empty() {
        return Err("`prompt` must not be empty".to_owned());
    }
    let role = role.ok_or_else(|| "missing string argument: role".to_owned())?;
    if role.trim().is_empty() {
        return Err("`role` must not be empty".to_owned());
    }
    Ok(DelegateArgs { prompt, role })
}

fn delegate_bootstrap_prefix(self_agent_id: &str) -> String {
    format!(
        include_str!("../release-resources/delegate_prefix.md"),
        self_agent_id = self_agent_id,
        prompt = "",
    )
}

/// Builds the start request for the public `agent_start` tool.
///
/// `task_name` deliberately remains absent: the child owns its visible work
/// title through `status`, while display names originate from their independent
/// presentation metadata.
fn delegate_start_request(
    query_id: String,
    self_agent_id: &str,
    call_id: ToolCallId,
    input_stats: ToolUseStats,
    args: DelegateArgs,
) -> StartAgentRequest {
    let prefix = delegate_bootstrap_prefix(self_agent_id);
    let instruction = format!("{prefix}{}", args.prompt);
    StartAgentRequest {
        parent_agent: None,
        query_id,
        trusted_internal_spans: vec![tau_proto::TrustedInternalSpan {
            authority: tau_proto::ContextAuthority::System,
            envelope: Some(tau_proto::SemanticEnvelope::AgentContext),
            start: 0,
            end: u32::try_from(prefix.len()).expect("delegate bootstrap prefix fits u32"),
        }],
        instruction,
        role: Some(args.role),
        input_stats,
        tool_call_id: Some(call_id),
        task_name: None,
    }
}

fn delegate_result_value(_self_agent_id: &str, agent_id: &str) -> CborValue {
    CborValue::Map(vec![(
        CborValue::Text("sub_agent_id".to_owned()),
        CborValue::Text(agent_id.to_owned()),
    )])
}

/// Validate a bounded whole-second delay without coercion or silent clamping.
fn parse_cancel_timeout(arguments: &CborValue) -> Result<u64, String> {
    let CborValue::Map(entries) = arguments else {
        return Err("arguments must be an object".to_owned());
    };
    let mut timeout = None;
    for (key, value) in entries {
        if key != &CborValue::Text("timeout".to_owned()) {
            continue;
        }
        if timeout.is_some() {
            return Err("duplicate `timeout`".to_owned());
        }
        let CborValue::Integer(value) = value else {
            return Err("`timeout` must be a nonnegative integer number of seconds".to_owned());
        };
        let value =
            u64::try_from(*value).map_err(|_| "`timeout` must be nonnegative".to_owned())?;
        if 31_536_000 < value {
            return Err("`timeout` must not exceed 31536000 seconds".to_owned());
        }
        timeout = Some(value);
    }
    Ok(timeout.unwrap_or(0))
}

fn parse_cancel_args(arguments: &CborValue) -> Result<ToolCallId, String> {
    let CborValue::Map(entries) = arguments else {
        return Err("arguments must be an object".to_owned());
    };
    for (k, v) in entries {
        let CborValue::Text(name) = k else { continue };
        if name == "tool_call_id" {
            return match v {
                CborValue::Text(text) if !text.trim().is_empty() => Ok(text.clone().into()),
                CborValue::Text(_) => Err("`tool_call_id` must not be empty".to_owned()),
                _ => Err("`tool_call_id` must be a string".to_owned()),
            };
        }
    }
    Err("`tool_call_id` is required".to_owned())
}

fn skill_tool_spec() -> ToolSpec {
    ToolSpec {
        exec_signature: Some(concat!(
            "(*, query: str, search_content: bool = ...) -> dict | str; ",
            "a loaded skill has top-level {name, description, content, truncated, total_bytes}; ",
            "if present, reference_path is the skill file; resolve relative links from its parent on the owning filesystem. ",
            "multiple matches also return {queries, search_content, matches, total_matches}, ",
            "with guidance instead of skill fields if there is no winner; ",
            "no match returns guidance text. Set search_content=True to search bodies."
        ).into()),
        cancellable: true,
        provider_scope: None,
        name: ToolName::new(SKILL_TOOL_NAME),
        model_visible_name: None,
        description: Some("Find and load skills. An exact name or a single highest-scoring match returns its body in top-level `content` (up to 64 KiB). If present, `reference_path` is the skill file; resolve relative links from its parent on the owning filesystem. If several skills match, the result also lists up to 50 ranked matches. Query terms are case-insensitive and split on punctuation, preserving hyphenated names. Use `name-` or `name-*` for a name prefix.".to_owned()),
        tool_type: ToolType::Function,
        parameters: Some(serde_json::json!({"type":"object","properties":{"query":{"type":"string","description":"An exact skill name to load, or keywords to search skill names and descriptions."},"search_content":{"type":"boolean","description":"When true, also search the first 64 KiB of the skill file (except the frontmatter) for keywords. Default false."}},"required":["query"],"additionalProperties":false})),
        format: None,
        tags: Vec::new(),
        enabled_by_default: true,
        background_support: None,
        examples: Vec::new(),
    }
}

fn agent_start_tool_spec() -> ToolSpec {
    ToolSpec {
        exec_signature: Some(
            "(*, role: str, prompt: str) -> {sub_agent_id: str}; automatically watches the child"
                .into(),
        ),
        cancellable: false,
        provider_scope: None,
        name: ToolName::new(AGENT_START_TOOL_NAME),
        model_visible_name: None,
        description: Some("Start a sub-agent".to_owned()),
        tool_type: ToolType::Function,
        parameters: Some(
            serde_json::json!({"type":"object","properties":{"prompt":{"type":"string","description":"Initial prompt for the sub-agent."},"role":{"type":"string","description":"Sub-agent role to use."}},"required":["prompt","role"],"additionalProperties":false}),
        ),
        format: None,
        tags: Vec::new(),
        enabled_by_default: true,
        background_support: Some(BackgroundSupport::Never),
        examples: Vec::new(),
    }
}

fn message_tool_spec() -> ToolSpec {
    const NATIVE_DISCOVERY: &str = "Use only advertised native options. If channel_action is listed, use operation=\"describe\" with destination set to recipient_id to discover options and attachment modes.";
    ToolSpec { exec_signature: Some(format!("(*, recipient_id: str, message: str = ..., attachments: list[{{blob: str, filename?: str, content_type?: str}}] = ..., attachment_mode: 'reference' | 'upload' = ..., options: dict = ...) -> object; @agent or &session[/@agent]: attachments take only {{blob: Tau blob ID}}, default to reference; !bridge/room: set mode explicitly for attachments; one-shot CLI address: final text only. {NATIVE_DISCOVERY}")), cancellable: false, provider_scope: None, name: ToolName::new(MESSAGE_TOOL_NAME), model_visible_name: None, description: Some("Send a message. Use `@<agent-id>` in this session, `&<session-id>` for another session, `&<session-id>/@<agent-id>` to address a peer agent, or a recipient identifier supplied by another protocol. Without a receiving assignment, an authorized peer message lands at the session main. The receipt names the actual recipient.".into()), tool_type: ToolType::Function, parameters: Some(serde_json::json!({
        "type":"object",
        "properties":{
            "recipient_id":{"type":"string","description":"Agent address or native address such as !bridge/room. Use a supplied one-shot CLI address only for the final response."},
            "message":{"type":"string","description":"Supply nonblank text or at least one attachment."},
            "attachments":{"type":"array","maxItems":10,"description":"For @agent and &session[/@agent], each object takes only a blob key (a Tau blob ID or tau-blob: reference). Optional filename and content_type are native attachment metadata.","items":{"type":"object","properties":{"blob":{"type":"string","pattern":tau_proto::BLOB_ARGUMENT_PATTERN},"filename":{"type":"string","maxLength":255},"content_type":{"type":"string","maxLength":255}},"required":["blob"],"additionalProperties":false}},
            "attachment_mode":{"type":"string","enum":["reference","upload"],"description":"Agent attachments only support reference, the default. Set an advertised mode explicitly when attaching to !bridge/room."},
            "options":{"type":"object","description":NATIVE_DISCOVERY}
        },
        "required":["recipient_id"],"additionalProperties":false
    })), format: None, tags: Vec::new(), enabled_by_default: true, background_support: Some(BackgroundSupport::Never), examples: Vec::new() }
}

fn agent_watch_tool_spec() -> ToolSpec {
    ToolSpec {
        exec_signature: Some("(*, agent_id: str, enable: bool) -> {provider_status?: str}; toggle response and event notifications for a bare agent ID or @agent".into()),
        cancellable: false,
        provider_scope: None,
        name: ToolName::new(AGENT_WATCH_TOOL_NAME),
        model_visible_name: None,
        description: Some(
            "Enable or disable notifications for an agent's responses and important events."
                .to_owned(),
        ),
        tool_type: ToolType::Function,
        parameters: Some(
            serde_json::json!({"type":"object","properties":{"agent_id":{"type":"string","maxLength": tau_proto::AGENT_ID_MAX_LEN + 1, "pattern": "^@?[A-Za-z0-9_-]{1,64}$", "description":"Bare agent ID or @agent to watch or stop watching. The ID itself must contain only ASCII letters, digits, `_`, or `-`."},"enable":{"type":"boolean","description":"True to enable watching, false to disable it."}},"required":["agent_id","enable"],"additionalProperties":false}),
        ),
        format: None,
        tags: Vec::new(),
        enabled_by_default: true,
        background_support: Some(BackgroundSupport::Never),
        examples: Vec::new(),
    }
}

fn session_list_tool_spec() -> ToolSpec {
    ToolSpec {
        exec_signature: Some(concat!(
            "(*, query: str = ..., limit: int = ...) -> {sessions: list[{session_id: str, current: bool, project?: str}], ",
            "truncated: bool, scan_truncated: bool}; up to 50 live sessions matching id or project"
        ).into()),
        cancellable: false,
        provider_scope: None,
        name: ToolName::new(SESSION_LIST_TOOL_NAME),
        model_visible_name: None,
        description: Some(
            "List live Tau sessions available for inter-session messaging.".to_owned(),
        ),
        tool_type: ToolType::Function,
        parameters: Some(
            serde_json::json!({"type":"object","properties":{"query":{"type":"string","maxLength":256,"description":"Optional case-insensitive literal match over session id or project label."},"limit":{"type":"integer","minimum":1,"maximum":DISCOVERY_MAX_RESULTS}},"additionalProperties":false}),
        ),
        format: None,
        tags: vec![tau_proto::ToolTag::new("harness:discovery:session")],
        enabled_by_default: false,
        background_support: Some(BackgroundSupport::Never),
        examples: Vec::new(),
    }
}

fn agent_list_tool_spec() -> ToolSpec {
    ToolSpec {
        exec_signature: Some(concat!(
            "(*, query: str = ..., role: str = ..., group: str = ..., ",
            "state: 'pending' | 'idle' | 'running' | 'restored_unavailable' | 'stopped' = ..., ",
            "limit: int = ...) -> {agents: list[{agent_id: str, role: str, group: str, state: str, self: bool}], ",
            "truncated: bool}; current session, up to 50 agents"
        ).into()),
        cancellable: false,
        provider_scope: None,
        name: ToolName::new(AGENT_LIST_TOOL_NAME),
        model_visible_name: None,
        description: Some("List a bounded, redacted, current-session-only snapshot of pending, resumable live, restored-unavailable, and stopped agents. Results are racy and sorted by agent id.".to_owned()),
        tool_type: ToolType::Function,
        parameters: Some(serde_json::json!({"type":"object","properties":{"query":{"type":"string","maxLength":256,"description":"Optional case-insensitive literal match over agent id."},"role":{"type":"string","maxLength":256,"description":"Exact creation-role filter."},"group":{"type":"string","maxLength":256,"description":"Exact creation-role-group filter."},"state":{"type":"string","maxLength":256,"enum":["pending","idle","running","restored_unavailable","stopped"]},"limit":{"type":"integer","minimum":1,"maximum":DISCOVERY_MAX_RESULTS}},"additionalProperties":false})),
        format: None,
        tags: vec![tau_proto::ToolTag::new("harness:discovery:agent")],
        enabled_by_default: false,
        background_support: Some(BackgroundSupport::Never),
        examples: Vec::new(),
    }
}

fn cancel_tool_spec() -> ToolSpec {
    ToolSpec {
        exec_signature: Some(concat!(
            "(*, handle: int = ..., tool_call_id: str = ..., timeout: int = 0) -> {}; ",
            "choose one live VM handle or another owned outer call ID. Replace the delay ",
            "(0..31536000 seconds) before cooperative cancellation. Wait separately for the outcome."
        ).into()),
        cancellable: false,
        provider_scope: None,
        name: ToolName::new(CANCEL_TOOL_NAME),
        model_visible_name: None,
        description: Some(
            "Set or replace the cancellation delay for an owned running tool. The harness requests cooperative cancellation when the delay expires; completion still depends on the tool. An effective request cannot be retracted.".to_owned(),
        ),
        tool_type: ToolType::Function,
        parameters: Some(
            serde_json::json!({"type":"object","properties":{"tool_call_id":{"type":"string","description":"Required tool_call_id to cancel."},"timeout":{"type":"integer","minimum":0,"maximum":31536000,"description":"Seconds from acceptance until cancellation is requested. Defaults to 0 (immediate). Replaces any pending delay."}},"required":["tool_call_id"],"additionalProperties":false}),
        ),
        format: None,
        tags: Vec::new(),
        enabled_by_default: true,
        background_support: Some(BackgroundSupport::Never),
        examples: Vec::new(),
    }
}

fn wait_tool_spec() -> ToolSpec {
    ToolSpec {
        exec_signature: None,
        cancellable: false,
        provider_scope: None,
        name: ToolName::new(WAIT_TOOL_NAME),
        model_visible_name: None,
        description: Some(
            "Wait runs last. Batch calls with one selector-free wait to join all your outstanding \
             calls, including same-turn calls, without first collecting IDs. This includes \
             unconsumed completions but excludes calls already returned in foreground and waits. \
             With no candidates or more than 64 it fails; split large sets with tool_call_ids. \
             Multiple receipts are ordered by call ID. Alternatively wait for one call with \
             tool_call_id, all listed calls with tool_call_ids, or activating input with \
             timeout_minutes. Selectors are mutually exclusive. Plural waits accept 1–64 distinct \
             nonempty IDs and settle only after every member terminates, returning receipts in \
             request order. All completion receipts are successful synchronization results with \
             outcome completed, error, or canceled; they never repeat target output. \
             Output arrives separately in ordered tool-origin context. \
             Input timeouts are positive \
             minutes clamped to configured bounds (normally 1–1,440), and consume no input or \
             completion. Activating input may interrupt any wait successfully without consuming \
             a completion or reserved member. Already-queued eligible input is also actionable. \
             complete_only defaults to false; while true, this wait suppresses nonterminal tool \
             update wakeups owner-wide, including already-queued updates, but does not suppress \
             capture or context. User input, messages, timers and normal terminal notifications \
             keep their usual behavior. Completion notices do not consume receipts; interrupted \
             plural waits restore only undelivered notices."
                .to_owned(),
        ),
        tool_type: ToolType::Function,
        parameters: Some(serde_json::json!({
            "type": "object",
            "properties": {
                "tool_call_id": {"type": "string", "description": "Wait for this agent's specific background call."},
                "tool_call_ids": {
                    "type": "array", "minItems": 1, "maxItems": tau_proto::MAX_WAIT_ALL_MEMBERS,
                    "uniqueItems": true, "items": {"type": "string", "minLength": 1},
                    "description": "Wait transactionally for all listed calls in request order."
                },
                "timeout_minutes": {"type": "integer", "minimum": 1, "description": "Wait for activating input up to this many minutes, clamped to configured bounds."},
                "complete_only": {"type": "boolean", "default": false, "description": "Suppress only nonterminal tool-update wakeups while this wait is active; valid in every wait mode."}
            },
            "additionalProperties": false
        })),
        format: None,
        tags: vec![tau_proto::ToolTag::new(tau_proto::TURN_WAIT_TOOL_TAG)],
        enabled_by_default: true,
        background_support: Some(BackgroundSupport::Never),
        examples: Vec::new(),
    }
}

fn compact_tool_spec() -> ToolSpec {
    ToolSpec {
        exec_signature: None,
        cancellable: false,
        provider_scope: None,
        name: ToolName::new(COMPACT_TOOL_NAME),
        model_visible_name: None,
        description: Some("Compact your context.".to_owned()),
        tool_type: ToolType::Function,
        parameters: Some(
            serde_json::json!({"type":"object","properties":{},"additionalProperties":false}),
        ),
        format: None,
        tags: vec![
            tau_proto::ToolTag::new("harness:compaction"),
            tau_proto::ToolTag::new("harness:compaction:self"),
        ],
        enabled_by_default: false,
        background_support: Some(BackgroundSupport::Instant),
        examples: Vec::new(),
    }
}

fn agent_compact_tool_spec() -> ToolSpec {
    ToolSpec {
        exec_signature: None,
        cancellable: false,
        provider_scope: None,
        name: ToolName::new(AGENT_COMPACT_TOOL_NAME),
        model_visible_name: None,
        description: Some("Request durable standalone compaction of another loaded agent. Possession of this tool is the cross-agent authority. The accepted result is asynchronous and can be awaited with wait.".to_owned()),
        tool_type: ToolType::Function,
        parameters: Some(serde_json::json!({"type":"object","properties":{"agent_id":{"type":"string","maxLength":tau_proto::AGENT_ID_MAX_LEN,"pattern":"^[A-Za-z0-9_-]{1,64}$","description":"Required loaded non-self agent to compact."}},"required":["agent_id"],"additionalProperties":false})),
        format: None,
        tags: vec![tau_proto::ToolTag::new("harness:compaction"), tau_proto::ToolTag::new("harness:compaction:cross-agent"), tau_proto::ToolTag::new("harness:agent-control")],
        enabled_by_default: false,
        background_support: Some(BackgroundSupport::Instant),
        examples: Vec::new(),
    }
}

fn parse_compaction_args(
    tool: &str,
    arguments: &CborValue,
) -> Result<Option<tau_proto::AgentId>, String> {
    let CborValue::Map(entries) = arguments else {
        return Err("arguments must be an object".to_owned());
    };
    if tool == COMPACT_TOOL_NAME {
        return entries
            .is_empty()
            .then_some(None)
            .ok_or_else(|| "`compact` accepts no arguments".to_owned());
    }
    if entries.len() != 1 {
        return Err("`agent_compact` requires only `agent_id`".to_owned());
    }
    let (CborValue::Text(key), CborValue::Text(value)) = &entries[0] else {
        return Err("`agent_id` must be a string".to_owned());
    };
    if key != "agent_id" {
        return Err("`agent_compact` requires only `agent_id`".to_owned());
    }
    tau_proto::AgentId::parse(value)
        .map(Some)
        .map_err(|err| format!("invalid `agent_id`: {err}"))
}

#[cfg(test)]
mod tests;
