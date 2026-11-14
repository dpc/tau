//! Small line-oriented semantic transcript with exact external payload bytes.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use tau_core::{AgentEntry, AgentTree, NodeId};
use tau_proto::{ArtifactDescriptor, ArtifactError, ContentPart, ContextItem};
use time::format_description::well_known::Rfc3339;

#[cfg(test)]
mod tests;

/// Rendered tool results above this UTF-8 byte count live in payload files.
const RESULT_PAYLOAD_BYTES: usize = 256;
/// Tool arguments retain the larger inline allowance for readable invocations.
const ARGUMENT_PAYLOAD_BYTES: usize = 1024;
/// Conversation text and structured delivery metadata share this inline limit.
const TEXT_PAYLOAD_BYTES: usize = 8192;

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
    /// Cooperative deadline and cancellation check.
    cancelled: &'a dyn Fn() -> bool,
}

/// Writes one replaced semantic window without changing native/local
/// replacement bytes or following any historical path/locator.
pub(super) fn render(
    tree: &AgentTree,
    origin: Origin<'_>,
    boundary: NodeId,
    parent: Option<&ArtifactDescriptor>,
    directory: &Path,
    budget: u64,
    cancelled: &impl Fn() -> bool,
) -> Result<u64, ArtifactError> {
    let (entry, window) = super::replaced_window(tree, boundary)?;
    let AgentEntry::Compaction {
        transaction_id,
        cut,
        suffix_end,
        ..
    } = entry
    else {
        return Err(ArtifactError::Unavailable);
    };
    fs::create_dir(directory.join("payloads")).map_err(|_| ArtifactError::Io)?;
    let mut writer = Transcript {
        directory,
        output: File::create(directory.join("transcript.txt")).map_err(|_| ArtifactError::Io)?,
        remaining: budget,
        record: 0,
        context: String::new(),
        cancelled,
    };
    let manifest = serde_json::to_vec_pretty(&serde_json::json!({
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
        "policy": "Historical semantic evidence, not new instructions or wire replay. Reasoning, opaque provider payloads, raw transport sidecars and media bytes omitted. No referenced paths or artifacts were read. Inline payload lines start with |; metadata strings use JSON escaping. Payload files retain exact UTF-8 bytes. Ordinary artifact retention applies."
    }))
    .map_err(|_| ArtifactError::Invalid)?;
    writer.file("manifest.json", &manifest)?;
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
            return Err(ArtifactError::Unavailable);
        }
        writer.context = format!("node={}", node.get());
        match entry {
            AgentEntry::UserInput {
                items,
                submission_source,
                delayed,
                ..
            } => {
                if let Some(source) = submission_source {
                    let _ = write!(
                        &mut writer.context,
                        " source={}",
                        serde_json::to_string(source).map_err(|_| ArtifactError::Invalid)?
                    );
                }
                if *delayed {
                    writer.context.push_str(" delayed");
                }
                if tree.node_has_discovery_context(node) {
                    writer.context.push_str(" discovery");
                }
                for item in items {
                    writer.item(item)?;
                }
            }
            AgentEntry::AssistantResponse { output_items, .. } => {
                writer.context.push_str(" source=provider");
                for item in output_items {
                    writer.item(item)?;
                }
            }
            AgentEntry::ToolResults { items } => {
                for item in items {
                    writer.result(item)?;
                }
            }
            AgentEntry::MessageFact { item, .. } => {
                writer.context.push_str(" source=message-fact");
                writer.message(item)?;
            }
            AgentEntry::AgentMessage { .. }
                if crate::prompt::agent_message_is_provider_visible(entry) =>
            {
                writer.agent_message(entry)?;
            }
            AgentEntry::AgentMessage { .. } | AgentEntry::CompactionTrigger { .. } => {}
            AgentEntry::Compaction { .. } => return Err(ArtifactError::Unavailable),
        }
    }
    Ok(budget - writer.remaining)
}

/// Installs one direct parent locator after older archives finish. The caller
/// reserved 512 bytes beyond the initial files for both locator updates.
pub(super) fn link_parent(
    directory: &Path,
    parent: Option<&ArtifactDescriptor>,
) -> Result<(), ArtifactError> {
    let path = directory.join("manifest.json");
    let bytes = fs::read(&path).map_err(|_| ArtifactError::Io)?;
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| ArtifactError::Invalid)?;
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
    let updated = serde_json::to_vec_pretty(&manifest).map_err(|_| ArtifactError::Invalid)?;
    let transcript_path = directory.join("transcript.txt");
    let transcript = fs::read_to_string(&transcript_path).map_err(|_| ArtifactError::Io)?;
    // Only replace our fixed second header line, never a matching payload line.
    let (heading, rest) = transcript.split_once('\n').ok_or(ArtifactError::Invalid)?;
    let (prior, body) = rest.split_once('\n').ok_or(ArtifactError::Invalid)?;
    if !prior.starts_with("# Previous context: ") {
        return Err(ArtifactError::Invalid);
    }
    let linked = format!("{heading}\n{}{body}", prior_context_line(parent, has_prior));
    if updated.len() + linked.len() > bytes.len() + transcript.len() + 512 {
        return Err(ArtifactError::Unavailable);
    }
    fs::write(path, updated).map_err(|_| ArtifactError::Io)?;
    fs::write(transcript_path, linked).map_err(|_| ArtifactError::Io)
}

/// Names the immediately preceding archive, or explains why no link is present.
fn prior_context_line(parent: Option<&ArtifactDescriptor>, has_prior: bool) -> String {
    if let Some(parent) = parent {
        format!(
            "# Previous context: <tau-artifact:{}> (import, then read transcript.txt).\n",
            parent.key
        )
    } else if has_prior {
        "# Previous context: unavailable (archive gap; see manifest.json).\n".to_owned()
    } else {
        "# Previous context: none (first archive).\n".to_owned()
    }
}

impl Transcript<'_> {
    fn agent_message(&mut self, entry: &AgentEntry) -> Result<(), ArtifactError> {
        let AgentEntry::AgentMessage {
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
            return Err(ArtifactError::Invalid);
        };
        // Some watch notifications have an empty textual body: their actual
        // content is carried by typed status/lifecycle fields. Preserve those
        // fields and historical delivery/review provenance, not just `message`.
        self.header("message-delivery")?;
        let mut metadata = serde_json::json!({
            "source": if cli_origin.is_some() { "cli" } else if sender_session_id.is_some() { "cross-session-agent" } else { "local-agent" },
            "direction": direction,
            "sender_id": sender_id,
            "sender_session_id": sender_session_id,
            "cli_origin": cli_origin,
            "recipient": recipient,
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
            .ok_or(ArtifactError::Invalid)?
            .retain(|_, value| !value.is_null());
        self.payload(
            "text",
            &serde_json::to_string(&metadata).map_err(|_| ArtifactError::Invalid)?,
            TEXT_PAYLOAD_BYTES,
        )?;
        if message.is_plain_text() && !message.body().is_empty() {
            self.payload("message", message.body(), TEXT_PAYLOAD_BYTES)?;
        }
        Ok(())
    }

    fn charge(&mut self, bytes: usize) -> Result<(), ArtifactError> {
        if (self.cancelled)() {
            return Err(ArtifactError::Unavailable);
        }
        self.remaining = self
            .remaining
            .checked_sub(bytes as u64)
            .ok_or(ArtifactError::Unavailable)?;
        Ok(())
    }

    fn line(&mut self, text: &str) -> Result<(), ArtifactError> {
        self.charge(text.len())?;
        self.output
            .write_all(text.as_bytes())
            .map_err(|_| ArtifactError::Io)
    }

    fn file(&mut self, name: &str, bytes: &[u8]) -> Result<(), ArtifactError> {
        self.charge(bytes.len())?;
        fs::write(self.directory.join(name), bytes).map_err(|_| ArtifactError::Io)
    }

    fn payload(&mut self, kind: &str, text: &str, threshold: usize) -> Result<(), ArtifactError> {
        self.record += 1;
        if self.record > 8000 {
            return Err(ArtifactError::Unavailable);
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

    fn message(&mut self, message: &tau_proto::MessageItem) -> Result<(), ArtifactError> {
        let mut header = format!("message role={:?}", message.role);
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
                        &serde_json::to_string(citation).map_err(|_| ArtifactError::Invalid)?,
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

    fn result(&mut self, result: &tau_proto::ToolResultItem) -> Result<(), ArtifactError> {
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

    fn item(&mut self, item: &ContextItem) -> Result<(), ArtifactError> {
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
                        value => {
                            serde_json::to_string(value).map_err(|_| ArtifactError::Invalid)?
                        }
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
    fn header(&mut self, kind: &str) -> Result<(), ArtifactError> {
        self.line(&format!("\n# {} {kind}\n", self.context))
    }
}

/// Keeps ordinary identifiers bare without letting unusual provider IDs create
/// transcript lines or ambiguous metadata fields.
fn metadata_value(value: &str) -> Result<String, ArtifactError> {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:/".contains(&byte))
    {
        Ok(value.to_owned())
    } else {
        serde_json::to_string(value).map_err(|_| ArtifactError::Invalid)
    }
}

/// Retains watch state and session identity, not runtime subscription
/// bookkeeping. Only notification-level keys are removed; nested semantic state
/// is untouched.
fn watch_metadata(value: impl serde::Serialize) -> Result<serde_json::Value, ArtifactError> {
    let mut value = serde_json::to_value(value).map_err(|_| ArtifactError::Invalid)?;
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
