//! Small line-oriented semantic transcript with exact external payload bytes.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use tau_core::{AgentEntry, AgentTree, NodeId};
use tau_proto::{BlobDescriptor, BlobError, ContentPart, ContextItem};
use time::format_description::well_known::Rfc3339;

#[cfg(test)]
mod tests;

/// Rendered tool results above this UTF-8 byte count live in payload files.
const RESULT_PAYLOAD_BYTES: usize = 256;
/// Tool arguments retain the larger inline allowance for readable invocations.
const ARGUMENT_PAYLOAD_BYTES: usize = 1024;
/// Ordinary conversation text retains this larger inline limit.
const TEXT_PAYLOAD_BYTES: usize = 8192;
/// Delivery bodies and status titles at this byte count or larger are
/// externalized.
const MESSAGE_PAYLOAD_BYTES: usize = 256;

/// Source identity and first journal timestamp, not archive generation time.
#[derive(Clone, Copy)]
pub(super) struct Origin<'a> {
    /// Agent whose replaced context is rendered.
    pub(super) agent: &'a tau_proto::AgentId,
    /// First retained journal record; zero means an older undated journal.
    pub(super) started_at: Option<tau_proto::UnixMicros>,
}

/// One directory writer with an aggregate expanded-byte and record budget.
struct Transcript<'a> {
    /// Private staging directory, deleted by the caller on every exit.
    directory: &'a Path,
    /// Main line-oriented file.
    output: File,
    /// Remaining complete-directory logical byte budget.
    remaining: u64,
    /// Generated record number, never chosen by payload text.
    record: usize,
    /// Node provenance combined with each semantic item header.
    context: String,
    /// Historical discovery authority retained off the concise transcript.
    discovery_payload_authority: BTreeMap<String, tau_proto::ContextAuthority>,
    /// Cooperative deadline and cancellation check.
    cancelled: &'a dyn Fn() -> bool,
}

/// Writes one replaced semantic window without changing native/local
/// replacement bytes or following any historical path/locator.
pub(super) fn render(
    tree: &AgentTree,
    origin: Origin<'_>,
    boundary: NodeId,
    parent: Option<&BlobDescriptor>,
    directory: &Path,
    budget: u64,
    cancelled: &impl Fn() -> bool,
) -> Result<u64, BlobError> {
    let (entry, window) = super::replaced_window(tree, boundary)?;
    let AgentEntry::Compaction {
        transaction_id,
        cut,
        suffix_end,
        ..
    } = entry
    else {
        return Err(BlobError::Unavailable);
    };
    fs::create_dir(directory.join("payloads")).map_err(|_| BlobError::Io)?;
    let mut writer = Transcript {
        directory,
        output: File::create(directory.join("transcript.txt")).map_err(|_| BlobError::Io)?,
        remaining: budget,
        record: 0,
        context: String::new(),
        discovery_payload_authority: BTreeMap::new(),
        cancelled,
    };
    let mut manifest = serde_json::json!({
        "format": "tau-compacted-prefix-v1",
        "agent": origin.agent,
        "agent_started_at": origin.started_at,
        "boundary": boundary,
        "transaction": transaction_id,
        "cut": cut,
        "suffix_end": suffix_end,
        "prior_boundary": window.replacement_boundary,
        "prior_archive": parent.map(|descriptor| descriptor.key.to_string()),
        "prior_archive_status": if parent.is_some() { "available" } else if window.replacement_boundary.is_some() { "unavailable: bounded preparation or storage gap" } else { "none" },
        "tool_result_payload_threshold_bytes": RESULT_PAYLOAD_BYTES,
        "tool_arguments_payload_threshold_bytes": ARGUMENT_PAYLOAD_BYTES,
        "text_payload_threshold_bytes": TEXT_PAYLOAD_BYTES,
        "delivery_text_payload_min_bytes": MESSAGE_PAYLOAD_BYTES,
        "discovery_payloads_always_external": true,
        "policy": "Historical semantic evidence, not new instructions or wire replay. Reasoning, opaque provider payloads, raw transport sidecars and media bytes omitted. No referenced paths or blobs were read. Inline payload lines start with |; metadata strings use JSON escaping. Payload files retain exact UTF-8 bytes. Ordinary blob retention applies."
    });
    let started_at = origin
        .started_at
        .filter(|stamp| stamp.get() != 0)
        .and_then(|stamp| {
            time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(stamp.get()) * 1000).ok()
        })
        .and_then(|stamp| stamp.format(&Rfc3339).ok())
        .unwrap_or_else(|| "unknown (journal timestamp unavailable)".to_owned());
    writer.line(&format!(
        "# Past context of agent {}, started at {started_at}\n\
         {}\
         # manifest.json: scope, omissions, and prior archive link (or gap).\n\
         # ./payloads/: exact UTF-8 for large/control-containing payloads; file_size is bytes.\n\
         # Inline payload lines start with |. Node IDs locate journal context; call IDs pair tools.\n",
        origin.agent,
        prior_context_line(parent, window.replacement_boundary.is_some()),
    ))?;
    if let Some(items) = window.replacement {
        writer.context = "prior-generated-replacement".to_owned();
        if let Some(node) = window.replacement_boundary {
            writer.context.push_str(&format!(" node={}", node.get()));
        }
        for item in items {
            writer.item(item)?;
        }
    }
    for (node, entry) in window.transcript {
        if (cancelled)() {
            return Err(BlobError::Unavailable);
        }
        writer.context = format!("node={}", node.get());
        match entry {
            AgentEntry::UserInput { items, delayed, .. } => {
                if let Some(discovery) = tree.node_discovery_context(node) {
                    writer.discovery(discovery)?;
                    continue;
                }
                if *delayed {
                    writer.context.push_str(" delayed");
                }
                for item in items {
                    writer.item(item)?;
                }
            }
            AgentEntry::AssistantResponse { output_items, .. } => {
                for item in output_items.as_slice() {
                    writer.item(item)?;
                }
            }
            AgentEntry::ToolResults { items } => {
                for item in items.as_slice() {
                    writer.result(item)?;
                }
            }
            AgentEntry::MessageFact { item, .. } => {
                writer.message(item)?;
            }
            AgentEntry::AgentMessage { .. }
                if crate::prompt::agent_message_is_provider_visible(entry) =>
            {
                writer.agent_message(entry)?;
            }
            AgentEntry::AgentMessage { .. } | AgentEntry::CompactionTrigger { .. } => {}
            AgentEntry::Compaction { .. } => return Err(BlobError::Unavailable),
        }
    }
    manifest["discovery_payload_authority"] =
        serde_json::to_value(&writer.discovery_payload_authority)
            .map_err(|_| BlobError::Invalid)?;
    writer.file(
        "manifest.json",
        &serde_json::to_vec_pretty(&manifest).map_err(|_| BlobError::Invalid)?,
    )?;
    Ok(budget - writer.remaining)
}

/// Installs one direct parent locator after older archives finish. The caller
/// reserved 512 bytes beyond the initial files for both locator updates.
pub(super) fn link_parent(
    directory: &Path,
    parent: Option<&BlobDescriptor>,
) -> Result<(), BlobError> {
    let path = directory.join("manifest.json");
    let bytes = fs::read(&path).map_err(|_| BlobError::Io)?;
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| BlobError::Invalid)?;
    manifest["prior_archive"] =
        serde_json::json!(parent.map(|descriptor| descriptor.key.to_string()));
    let has_prior = !manifest["prior_boundary"].is_null();
    manifest["prior_archive_status"] = serde_json::json!(if parent.is_some() {
        "available"
    } else if has_prior {
        "unavailable: bounded preparation or storage gap"
    } else {
        "none"
    });
    let updated = serde_json::to_vec_pretty(&manifest).map_err(|_| BlobError::Invalid)?;
    let transcript_path = directory.join("transcript.txt");
    let transcript = fs::read_to_string(&transcript_path).map_err(|_| BlobError::Io)?;
    // Only replace our fixed second header line, never a matching payload line.
    let (heading, rest) = transcript.split_once('\n').ok_or(BlobError::Invalid)?;
    let (prior, body) = rest.split_once('\n').ok_or(BlobError::Invalid)?;
    if !prior.starts_with("# Previous context: ") {
        return Err(BlobError::Invalid);
    }
    let linked = format!("{heading}\n{}{body}", prior_context_line(parent, has_prior));
    if updated.len() + linked.len() > bytes.len() + transcript.len() + 512 {
        return Err(BlobError::Unavailable);
    }
    fs::write(path, updated).map_err(|_| BlobError::Io)?;
    fs::write(transcript_path, linked).map_err(|_| BlobError::Io)
}

/// Names the immediately preceding archive, or explains why no link is present.
fn prior_context_line(parent: Option<&BlobDescriptor>, has_prior: bool) -> String {
    if let Some(parent) = parent {
        format!(
            "# Previous context: {} (import, then read transcript.txt).\n",
            tau_proto::blob_reference(&parent.key)
        )
    } else if has_prior {
        "# Previous context: unavailable (archive gap; see manifest.json).\n".to_owned()
    } else {
        "# Previous context: none (first archive).\n".to_owned()
    }
}

impl Transcript<'_> {
    /// Externalizes only authenticated discovery, with identity from its
    /// receipt.
    fn discovery(
        &mut self,
        delivery: &tau_proto::DiscoveryContextDelivery,
    ) -> Result<(), BlobError> {
        for envelope in delivery.described_envelopes() {
            let kind = match envelope.source {
                tau_proto::DiscoveryEnvelopeSource::ShellWorkdir => "shell workdir".to_owned(),
                tau_proto::DiscoveryEnvelopeSource::Skills => "skills".to_owned(),
                tau_proto::DiscoveryEnvelopeSource::ScopedAgentsMd { directory } => {
                    format!("agents_md applies_to={}", metadata_value(&directory)?)
                }
                tau_proto::DiscoveryEnvelopeSource::AgentsMd { path } => {
                    format!("agents_md path={}", metadata_value(&path)?)
                }
            };
            self.header(&kind)?;
            // Canonical envelopes are nonempty, so zero always stores exact
            // bytes.
            self.payload("text", &envelope.text, 0)?;
            self.discovery_payload_authority.insert(
                format!("payloads/{:06}.txt", self.record),
                envelope.authority,
            );
        }
        Ok(())
    }

    fn agent_message(&mut self, entry: &AgentEntry) -> Result<(), BlobError> {
        let AgentEntry::AgentMessage {
            peer_address,
            intended_recipient,
            route_request: _,
            durable_event_seq: _,
            message_id: _,
            direction,
            sender_id,
            sender_session_id,
            cli_origin,
            recipient,
            kind,
            watch_provider_status,
            watch_work_status,
            watch_long_wait,
            watch_lifecycle,
            sender_notice,
            recipient_notice,
            peer_review,
            message,
            delivery_delay: _,
            received_at: _,
        } = entry
        else {
            return Err(BlobError::Invalid);
        };
        // Some watch notifications have an empty textual body: their actual
        // content is carried by typed status/lifecycle fields. Preserve those
        // fields and historical delivery/review provenance, not just `message`.
        let mut metadata = serde_json::json!({
            "source": if cli_origin.is_some() { "cli" } else if sender_session_id.is_some() { "cross-session-agent" } else { "local-agent" },
            "direction": direction,
            "sender_id": sender_id,
            "sender_session_id": sender_session_id,
            "cli_origin": cli_origin,
            "recipient": recipient,
            "intended_recipient": intended_recipient,
            "peer_address": peer_address,
            "kind": kind,
            "watch_provider_status": watch_metadata(watch_provider_status)?,
            "watch_work_status": watch_metadata(watch_work_status)?,
            "watch_long_wait": watch_metadata(watch_long_wait)?,
            "watch_lifecycle": watch_lifecycle,
            "sender_notice": sender_notice,
            "recipient_notice": recipient_notice,
            "peer_review": peer_review,
            "content": (!message.is_plain_text()).then_some(message),
        });
        // Null fields dominate ordinary deliveries but convey no useful
        // history. Keep non-null typed notifications, notices, review
        // and rich content.
        metadata
            .as_object_mut()
            .ok_or(BlobError::Invalid)?
            .retain(|_, value| !value.is_null());
        {
            let session = sender_session_id
                .as_ref()
                .or_else(|| watch_work_status.as_ref().map(|status| &status.session_id))
                .or_else(|| {
                    watch_provider_status
                        .as_ref()
                        .map(|status| &status.session_id)
                })
                .or_else(|| watch_long_wait.as_ref().map(|status| &status.session_id));
            let from = session.map_or_else(
                || sender_id.to_string(),
                |session| format!("{session}/{sender_id}"),
            );
            let to = match recipient {
                tau_proto::AgentMessageRecipient::Agent { agent_id } => agent_id.to_string(),
                tau_proto::AgentMessageRecipient::ExternalAgent {
                    session_id,
                    agent_id,
                } => {
                    format!("{session_id}/{agent_id}")
                }
            };
            let label = match kind {
                tau_proto::AgentMessageKind::Message if cli_origin.is_some() => "cli-message",
                tau_proto::AgentMessageKind::Message => "message",
                tau_proto::AgentMessageKind::RouteAssignment(_) => "route-assignment",
                tau_proto::AgentMessageKind::WatchResponse => "watch-response",
                tau_proto::AgentMessageKind::WatchPrompt => "watch-prompt",
                tau_proto::AgentMessageKind::WatchProviderStatus => "provider-status",
                tau_proto::AgentMessageKind::WatchWorkStatus => "status",
                tau_proto::AgentMessageKind::WatchLongWait => "long-wait",
                tau_proto::AgentMessageKind::WatchLifecycle => "lifecycle",
            };
            let mut header = format!(
                "{label} from={} to={}",
                metadata_value(&from)?,
                metadata_value(&to)?
            );
            if let Some(status) = watch_work_status {
                append_semantic_fields(
                    &mut header,
                    serde_json::json!({"phase": status.work_status.phase()}),
                )?;
            }
            if let Some(status) = watch_provider_status {
                append_semantic_fields(
                    &mut header,
                    serde_json::to_value(&status.state).map_err(|_| BlobError::Invalid)?,
                )?;
            }
            if let Some(wait) = watch_long_wait {
                header.push_str(&format!(" threshold_minutes={}", wait.threshold_minutes));
            }
            if let Some(lifecycle) = watch_lifecycle {
                append_semantic_fields(
                    &mut header,
                    serde_json::to_value(lifecycle).map_err(|_| BlobError::Invalid)?,
                )?;
            }
            self.header(&header)?;
            if let Some(title) = watch_work_status
                .as_ref()
                .and_then(|status| status.work_status.title())
            {
                self.payload("text", title, MESSAGE_PAYLOAD_BYTES - 1)?;
            }
            if !message.body().is_empty() {
                self.payload("message", message.body(), MESSAGE_PAYLOAD_BYTES - 1)?;
            }
            if cli_origin.is_some()
                || sender_notice.is_some()
                || recipient_notice.is_some()
                || peer_address.is_some()
                || intended_recipient.is_some()
                || peer_review.is_some()
                || !message.is_plain_text()
                || watch_provider_status.is_some()
                || watch_work_status.is_some()
                || watch_long_wait.is_some()
                || watch_lifecycle.is_some()
            {
                // Keep rich attributes and semantic notices off the main
                // transcript; the body already appears above,
                // so do not duplicate it in details.
                if let Some(content) = metadata
                    .get_mut("content")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    content.remove("body");
                }
                self.payload(
                    "delivery-details",
                    &serde_json::to_string(&metadata).map_err(|_| BlobError::Invalid)?,
                    0,
                )?;
            }
        }
        Ok(())
    }

    fn charge(&mut self, bytes: usize) -> Result<(), BlobError> {
        if (self.cancelled)() {
            return Err(BlobError::Unavailable);
        }
        self.remaining = self
            .remaining
            .checked_sub(bytes as u64)
            .ok_or(BlobError::Unavailable)?;
        Ok(())
    }

    fn line(&mut self, text: &str) -> Result<(), BlobError> {
        self.charge(text.len())?;
        self.output
            .write_all(text.as_bytes())
            .map_err(|_| BlobError::Io)
    }

    fn file(&mut self, name: &str, bytes: &[u8]) -> Result<(), BlobError> {
        self.charge(bytes.len())?;
        fs::write(self.directory.join(name), bytes).map_err(|_| BlobError::Io)
    }

    fn payload(&mut self, kind: &str, text: &str, threshold: usize) -> Result<(), BlobError> {
        self.record += 1;
        if self.record > 8000 {
            return Err(BlobError::Unavailable);
        }
        if !matches!(kind, "text" | "message" | "arguments" | "result") {
            self.line(&format!("{kind}\n"))?;
        }
        if text.len() > threshold
            || text
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t')
        {
            let name = format!("payloads/{:06}.txt", self.record);
            self.file(&name, text.as_bytes())?;
            self.line(&format!("file: {name} file_size: {}\n", text.len()))
        } else {
            // split rather than lines preserves trailing empty lines. A payload
            // cannot forge a record header, even with embedded newline/tag
            // text.
            for line in text.split('\n') {
                self.line("| ")?;
                self.line(line)?;
                self.line("\n")?;
            }
            Ok(())
        }
    }

    fn message(&mut self, message: &tau_proto::MessageItem) -> Result<(), BlobError> {
        let speaker = match message.role {
            tau_proto::ContextRole::User => "user",
            tau_proto::ContextRole::Assistant => "assistant",
            tau_proto::ContextRole::System => "system",
            tau_proto::ContextRole::Developer => "developer",
            tau_proto::ContextRole::ToolData => "context",
        };
        let harness_authored = !message.content.is_empty()
            && message
                .content
                .iter()
                .all(|part| matches!(part, ContentPart::HarnessInternalText { .. }));
        let mut header = if harness_authored { "harness" } else { speaker }.to_owned();
        if let Some(phase) = message.phase {
            header.push_str(&format!(" phase={phase:?}"));
        }
        self.header(&header)?;
        for part in &message.content {
            match part {
                ContentPart::Text { text } => self.payload("text", text, TEXT_PAYLOAD_BYTES)?,
                ContentPart::SyntheticCompactionSummary { text } => {
                    self.payload("generated-summary", text, TEXT_PAYLOAD_BYTES)?
                }
                ContentPart::HarnessInternalText {
                    text, authority, ..
                } => self.payload(
                    &format!("historical-harness-internal authority={authority:?}"),
                    text,
                    TEXT_PAYLOAD_BYTES,
                )?,
                ContentPart::UrlCitation { citation } => {
                    self.payload(
                        "citation",
                        &serde_json::to_string(citation).map_err(|_| BlobError::Invalid)?,
                        TEXT_PAYLOAD_BYTES,
                    )?;
                }
                ContentPart::CitationMetadataInvalid => {
                    self.line("omitted: invalid citation metadata\n")?
                }
            }
        }
        Ok(())
    }

    fn result(&mut self, result: &tau_proto::ToolResultItem) -> Result<(), BlobError> {
        // This is the semantic provider text, not the duplicate raw extension
        // object. The independent journal replay cap bounds its source.
        let mut header = format!(
            "tool-result call={}",
            metadata_value(result.call_id.as_ref())?
        );
        if result.tool_type != tau_proto::ToolType::Function {
            header.push_str(&format!(" type={:?}", result.tool_type));
        }
        if result.presentation != tau_proto::ToolResultPresentation::ToolPayload {
            header.push_str(&format!(" presentation={:?}", result.presentation));
        }
        self.header(&header)?;
        self.payload(
            "result",
            &result.render_provider_text(),
            RESULT_PAYLOAD_BYTES,
        )?;
        if !result.provider_content.is_empty() {
            self.line(&format!(
                "omitted: {} media parts (binary data and references not dereferenced)\n",
                result.provider_content.len()
            ))?;
        }
        Ok(())
    }

    fn item(&mut self, item: &ContextItem) -> Result<(), BlobError> {
        match item {
            ContextItem::Message(message) => self.message(message),
            ContextItem::ToolCall(call) => {
                let mut header = format!(
                    "tool-call name={} call={}",
                    metadata_value(call.name.as_ref())?,
                    metadata_value(call.call_id.as_ref())?
                );
                if call.tool_type != tau_proto::ToolType::Function {
                    header.push_str(&format!(" type={:?}", call.tool_type));
                }
                self.header(&header)?;
                let text = match &call.raw_arguments_json {
                    Some(raw) => raw.clone(),
                    None => match &call.arguments {
                        tau_proto::CborValue::Text(text) => text.clone(),
                        value => serde_json::to_string(value).map_err(|_| BlobError::Invalid)?,
                    },
                };
                self.payload("arguments", &text, ARGUMENT_PAYLOAD_BYTES)
            }
            ContextItem::ToolResult(result) => self.result(result),
            ContextItem::ReasoningText(_) | ContextItem::Reasoning(_) => Ok(()),
            ContextItem::Compaction(_) => self.header("omitted: opaque provider compaction"),
            ContextItem::UnknownProviderItem(_) => {
                self.header("omitted: opaque unknown provider item")
            }
            ContextItem::CompactionTrigger | ContextItem::LocalCompactionNarrative(_) => {
                self.header("omitted: private compaction control")
            }
        }
    }

    /// Keeps node provenance beside its semantic item without a redundant
    /// block.
    fn header(&mut self, kind: &str) -> Result<(), BlobError> {
        self.line(&format!("\n# {} {kind}\n", self.context))
    }
}

/// Keeps ordinary identifiers bare without letting unusual provider IDs create
/// transcript lines or ambiguous metadata fields.
fn metadata_value(value: &str) -> Result<String, BlobError> {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:/".contains(&byte))
    {
        Ok(value.to_owned())
    } else {
        serde_json::to_string(value).map_err(|_| BlobError::Invalid)
    }
}

/// Retains watch state and session identity, not runtime subscription
/// bookkeeping. Only notification-level keys are removed; nested semantic state
/// is untouched.
fn watch_metadata(value: impl serde::Serialize) -> Result<serde_json::Value, BlobError> {
    let mut value = serde_json::to_value(value).map_err(|_| BlobError::Invalid)?;
    if let Some(fields) = value.as_object_mut() {
        for key in [
            "subscription_id",
            "status_epoch",
            "turn_generation",
            "agent_prompt_id",
        ] {
            fields.remove(key);
        }
        if fields.get("initial") == Some(&serde_json::Value::Bool(false)) {
            fields.remove("initial");
        }
    }
    Ok(value)
}

/// Notification state is a flat semantic record; its transport wrapper stays
/// in the details file. Escape every value before placing it on a header line.
fn append_semantic_fields(header: &mut String, fields: serde_json::Value) -> Result<(), BlobError> {
    for (name, value) in fields.as_object().ok_or(BlobError::Invalid)? {
        let text = match value {
            serde_json::Value::String(text) => text.clone(),
            value => serde_json::to_string(value).map_err(|_| BlobError::Invalid)?,
        };
        let _ = write!(header, " {name}={}", metadata_value(&text)?);
    }
    Ok(())
}
