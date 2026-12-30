//! Harness-owned runtime self-information tool.

use std::fmt::Write as _;
use std::sync::Arc;

use tau_proto::{
    AgentWorkStatusPhase, BackgroundSupport, CborValue, ProgressCounter, ProgressUnit, ToolName,
    ToolSpec, ToolType, ToolUsePayload, ToolUseState,
};

use crate::internal_tools::InternalSelfInfo;
use crate::{AgentOwnedInternalToolCall, HarnessError, InternalToolHandler, InternalToolHost};

/// Model-visible name of the harness-owned self-information tool.
pub(crate) const SELF_INFO_TOOL_NAME: &str = "self_info";

/// Stateless harness-owned self-information handler.
struct SelfInfoTool;

impl SelfInfoTool {
    /// Build the model-visible self-information tool contract.
    fn tool_spec() -> ToolSpec {
        ToolSpec {
            exec_signature: Some("() -> str; agent and session identity, model, effort, context and provider quota usage".into()),
            cancellable: false,
            provider_scope: None,
            name: ToolName::new(SELF_INFO_TOOL_NAME),
            model_visible_name: None,
            description: Some(
                "Report your agent and session identity, Tau version, current model, effort, context usage, and any available provider quota for that model."
                    .to_owned(),
            ),
            tool_type: ToolType::Function,
            parameters: Some(serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            })),
            format: None,
            tags: Vec::new(),
            enabled_by_default: false,
            background_support: Some(BackgroundSupport::Never),
            examples: Vec::new(),
        }
    }

    /// Validate and serve one self-information call.
    fn handle_tool_call(host: &mut InternalToolHost<'_>, owner: &AgentOwnedInternalToolCall) {
        let call = owner.call();
        let conversation_id = owner.conversation_id().clone();
        let visible_tool_name = owner.visible_tool_name().clone();
        let info = host.self_info(owner);
        match resolve_result(&call.arguments, info.as_ref()) {
            Ok(result) => host.finish_tool_with_cbor_result(
                &conversation_id,
                call.id.clone(),
                visible_tool_name,
                call.tool_type,
                CborValue::Text(result),
                info.as_ref().map(self_info_display),
            ),
            Err(message) => host.finish_tool_with_error(
                &conversation_id,
                call.id.clone(),
                visible_tool_name,
                call.tool_type,
                "self-info-failed".to_owned(),
                Some(
                    tau_proto::ToolOutput::new()
                        .body(message)
                        .into_cbor()
                        .expect("valid self-info diagnostic"),
                ),
            ),
        }
    }
}

/// Project authoritative identity and model accounting without exposing config.
fn self_info_display(info: &InternalSelfInfo) -> ToolUseState {
    let mut display = ToolUseState {
        status_text: "ok".to_owned(),
        payload: Some(ToolUsePayload::Text {
            text: format!(
                "agent: {}\nsession: {}\ntau: {}\nmodel: {}",
                info.agent_id,
                info.session_id,
                tau_version_label(),
                info.model.model,
            ),
        }),
        ..Default::default()
    };
    if info.context.input_tokens.is_some() || info.context.input_token_limit.is_some() {
        display.progress_counters.push(ProgressCounter {
            label: Some("ctx".to_owned()),
            unit: ProgressUnit::Tokens,
            complete: info.context.input_tokens.map(tau_proto::TokenCount::get),
            total: info
                .context
                .input_token_limit
                .map(tau_proto::TokenCount::get),
        });
    }
    display
}
impl InternalToolHandler for SelfInfoTool {
    fn tool_specs(&self) -> Vec<ToolSpec> {
        vec![Self::tool_spec()]
    }

    fn handles(&self, internal_tool_name: &ToolName) -> bool {
        internal_tool_name.as_str() == SELF_INFO_TOOL_NAME
    }

    fn handle_event(
        &self,
        host: &mut InternalToolHost<'_>,
        event: &tau_proto::Event,
    ) -> Result<(), HarnessError> {
        let tau_proto::Event::ToolStarted(started) = event else {
            return Ok(());
        };
        let Some((conversation_id, call, visible_tool_name)) = host.internal_started_call(started)
        else {
            return Ok(());
        };
        if call.name.as_str() != SELF_INFO_TOOL_NAME {
            return Ok(());
        }
        let Some(owner) = host.agent_owned_internal_started_call(started) else {
            host.finish_tool_with_error(
                &conversation_id,
                call.id,
                visible_tool_name,
                call.tool_type,
                "unsupported-caller".to_owned(),
                Some(
                    tau_proto::ToolOutput::new()
                        .body("configured extensions cannot invoke `self_info`")
                        .into_cbor()
                        .expect("valid self-info diagnostic"),
                ),
            );
            return Ok(());
        };
        Self::handle_tool_call(host, &owner);
        Ok(())
    }
}

/// Return the intrinsic handler installed by every harness.
pub(crate) fn handler() -> Arc<dyn InternalToolHandler> {
    Arc::new(SelfInfoTool)
}

/// Resolve the production result contract without publishing its terminal.
fn resolve_result(
    arguments: &CborValue,
    info: Option<&InternalSelfInfo>,
) -> Result<String, &'static str> {
    if arguments != &CborValue::Map(Vec::new()) {
        return Err("self_info arguments must be an empty object");
    }
    info.map(format_headers)
        .ok_or("self_info metadata is unavailable for this call")
}

/// Format the stable line-oriented self-information result.
fn format_headers(info: &InternalSelfInfo) -> String {
    let InternalSelfInfo {
        agent_id,
        session_id,
        session_dir,
        model,
        effort,
        context,
        compaction,
        provider_quota,
        work_status,
        extensions,
    } = info;
    let session_dir = session_dir.as_deref().map_or_else(
        || "(none)".to_owned(),
        |path| escape_header_bytes(path.as_os_str().as_encoded_bytes()),
    );
    let task_name = work_status.title().unwrap_or("(none)");
    let tau = tau_version_label();
    let mut output = format!(
        "agent_id: {}\nsession_id: {}\nsession_dir: {session_dir}\ntau: {tau}\nmodel: {}\neffort_requested: {}\neffort_effective: {}\nstatus: {}\nstatus_task_name: {task_name}",
        agent_id,
        session_id,
        escape_header_bytes(model.model.as_str().as_bytes()),
        effort.requested,
        effort
            .effective
            .native()
            .map_or_else(|| effort.effective.to_string(), |level| level.to_string()),
        status_name(work_status.phase()),
    );
    append_context(&mut output, context);
    for extension in extensions {
        let release = extension
            .build_identity
            .as_ref()
            .map_or("unknown", |info| info.release.as_str());
        let revision = extension
            .build_identity
            .as_ref()
            .and_then(|info| info.revision.as_deref())
            .unwrap_or("unknown");
        let _ = write!(
            output,
            "\nextension: {} instance={} restart={} release={} build={}",
            extension.name,
            extension.instance_id,
            extension.restart_attempt,
            escape_header_bytes(release.as_bytes()),
            escape_header_bytes(revision.as_bytes()),
        );
    }
    if let Some(inference) = &compaction.inference {
        let _ = write!(output, "\ncompaction: {inference}");
    }
    if compaction.overflow {
        output.push_str("\ncompaction: on_context_overflow");
    }
    for policy in compaction
        .named
        .iter()
        .filter(|policy| policy.state == "enabled")
    {
        use tau_config::settings::ContextPolicyPoint;

        let at = match policy.at {
            ContextPolicyPoint::Idle => "idle",
            ContextPolicyPoint::AfterResponse => "after_response",
            ContextPolicyPoint::BeforeInference => "before_inference",
            ContextPolicyPoint::OuterTurnStarting => "outer_turn_starting",
            ContextPolicyPoint::OuterTurnFinished => "outer_turn_finished",
        };
        if let Some(threshold) = policy.threshold {
            let _ = write!(
                output,
                "\ncompaction: threshold={} at={at}",
                threshold.get()
            );
            if let Some(delay) = policy.idle {
                let _ = write!(output, " idle={}s", delay.duration().as_secs());
            }
        }
    }
    append_provider_quota(&mut output, provider_quota.as_ref());
    output
}

/// Return the running harness version and build in the UI's compact shape.
pub(crate) fn tau_version_label() -> String {
    let revision = crate::version::build_revision();
    match crate::version::build_last_modified() {
        Some(date) => format!("{} ({revision}, {date})", env!("CARGO_PKG_VERSION")),
        None => format!("{} ({revision})", env!("CARGO_PKG_VERSION")),
    }
}

/// Append one current model-qualified provider input estimate when complete.
fn append_context(output: &mut String, context: &crate::internal_tools::InternalSelfContext) {
    if let (Some(input), Some(capacity)) = (context.input_tokens, context.input_token_limit) {
        let _ = write!(
            output,
            "\ncontext_usage: {}/{}",
            input.get(),
            capacity.get()
        );
    }
}

/// Append bounded provider-neutral quota state when the current provider has
/// it.
fn append_provider_quota(
    output: &mut String,
    quota: Option<&crate::internal_tools::InternalSelfProviderQuota>,
) {
    let Some(quota) = quota else {
        return;
    };
    let windows = quota
        .windows
        .iter()
        .filter(|window| window.applies_to_model)
        .collect::<Vec<_>>();
    let discriminator = quota_discriminator(&windows);
    for window in windows {
        let _ = write!(
            output,
            "\nprovider_quota_usage: {}.{:02}%",
            window.used_basis_points / 100,
            window.used_basis_points % 100,
        );
        match discriminator {
            QuotaDiscriminator::None => {}
            QuotaDiscriminator::Window => {
                let _ = write!(output, " window={}", window.window_id);
            }
            QuotaDiscriminator::Pool => {
                let _ = write!(output, " pool={}", window.limit_id);
            }
            QuotaDiscriminator::PoolAndWindow => {
                let _ = write!(
                    output,
                    " pool={} window={}",
                    window.limit_id, window.window_id
                );
            }
        }
        if let Some(remaining) = window.remaining_seconds {
            let _ = write!(output, " resets_seconds={remaining}");
        }
    }
}

/// Minimum identity needed to distinguish several applicable quota windows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum QuotaDiscriminator {
    /// A single applicable window needs no identity.
    None,
    /// Window identifiers alone distinguish every entry.
    Window,
    /// Pool identifiers alone distinguish every entry.
    Pool,
    /// Both identifiers are required to distinguish every entry.
    PoolAndWindow,
}

/// Choose the shortest deterministic discriminator for applicable windows.
fn quota_discriminator(
    windows: &[&crate::internal_tools::InternalSelfProviderQuotaWindow],
) -> QuotaDiscriminator {
    if windows.len() <= 1 {
        return QuotaDiscriminator::None;
    }
    let unique_windows = windows
        .iter()
        .map(|window| &window.window_id)
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        == windows.len();
    if unique_windows {
        return QuotaDiscriminator::Window;
    }
    let unique_pools = windows
        .iter()
        .map(|window| &window.limit_id)
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        == windows.len();
    if unique_pools {
        QuotaDiscriminator::Pool
    } else {
        QuotaDiscriminator::PoolAndWindow
    }
}

/// Encode arbitrary bytes as one unambiguous header-line value.
///
/// Printable ASCII stays literal except for doubled backslashes. Every other
/// byte uses `\xNN`, preserving non-UTF-8 paths and preventing control bytes
/// from creating apparent headers.
fn escape_header_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut escaped = String::with_capacity(bytes.len());
    for byte in bytes {
        match byte {
            b'\\' => escaped.push_str("\\\\"),
            0x20..=0x7e => escaped.push(char::from(*byte)),
            _ => write!(&mut escaped, "\\x{byte:02X}").expect("writing to String cannot fail"),
        }
    }
    escaped
}

fn status_name(status: AgentWorkStatusPhase) -> &'static str {
    match status {
        AgentWorkStatusPhase::Unreported => "unreported",
        AgentWorkStatusPhase::Working => "working",
        AgentWorkStatusPhase::Done => "done",
        AgentWorkStatusPhase::Blocked => "blocked",
        AgentWorkStatusPhase::Waiting => "waiting",
        AgentWorkStatusPhase::Unknown => "unknown",
    }
}

#[cfg(test)]
mod tests;
