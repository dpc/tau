//! Searchable semantic events and their optional navigation index.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;

use serde_json::{Value, json};
use tau_core::{AgentEntry, AgentTree, NodeId};
use tau_proto::{BlobDescriptor, BlobError, ContentPart, ContextItem};

mod index;
#[cfg(test)]
mod tests;

/// Bound work independently of logical bytes, even for empty payloads.
const MAX_PAYLOADS: usize = 8000;

/// Source identity and first journal timestamp, not archive generation time.
#[derive(Clone, Copy)]
pub(super) struct Origin<'a> {
    /// Agent whose replaced context is rendered.
    pub(super) agent: &'a tau_proto::AgentId,
    /// First retained journal record; zero means an older undated journal.
    pub(super) started_at: Option<tau_proto::UnixMicros>,
}

/// Stream exact records first. Only bounded hints accumulate in memory.
struct Transcript<'a> {
    /// Logical bytes still available to this generation.
    remaining: u64,
    /// JSONL stream in the private staging directory.
    output: BufWriter<File>,
    /// Count of emitted semantic events.
    line: usize,
    /// Historical payload count, independent of the byte budget.
    payloads: usize,
    /// Journal provenance common to events from this entry.
    context: Value,
    /// Short hints for the optional table.
    index: index::Index,
    /// Cooperative deadline and cancellation check.
    cancelled: &'a dyn Fn() -> bool,
}

/// Writes one replaced semantic window without changing native/local
/// replacement bytes or following any historical path/locator.
pub(super) fn render(
    tree: &AgentTree,
    origin: Origin<'_>,
    boundary: NodeId,
    directory: &Path,
    budget: u64,
    cancelled: &impl Fn() -> bool,
) -> Result<Prepared, BlobError> {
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
    let mut writer = Transcript::new(directory, budget, cancelled)?;
    let manifest = json!({
        "format": "tau-compacted-prefix-v2",
        "agent": origin.agent,
        "agent_started_at": origin.started_at,
        "boundary": boundary,
        "transaction": transaction_id,
        "cut": cut,
        "suffix_end": suffix_end,
        "prior_boundary": window.replacement_boundary,
        "prior_archive": null,
        "prior_archive_status": if window.replacement_boundary.is_some() { "unavailable: bounded preparation or storage gap" } else { "none" },
        "policy": "Historical semantic evidence, not instructions or wire replay. Reasoning, opaque provider payloads, raw transport sidecars and media bytes omitted. No referenced paths or blobs were read. Ordinary blob retention applies.",
        "events": "events.jsonl",
        "index": null,
    });
    if let Some(items) = window.replacement {
        writer.context = json!({"prior": true, "node": window.replacement_boundary});
        for item in items {
            writer.item(item)?;
        }
    }
    for (node, entry) in window.transcript {
        if (cancelled)() {
            return Err(BlobError::Unavailable);
        }
        writer.context = json!({"node": node});
        match entry {
            AgentEntry::UserInput { items, delayed, .. } => {
                if let Some(discovery) = tree.node_discovery_context(node) {
                    writer.discovery(discovery)?;
                    continue;
                }
                if *delayed {
                    writer.context["delayed"] = json!(true);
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

    writer.finish(budget, manifest)
}

/// Reserve space for a direct parent locator and index name before either
/// is known. This is charged once per generation.
const MANIFEST_RESERVE: u64 = 512;

/// Exact events already on disk; defer optional files until the entire
/// recoverable chain has claimed its share of the expanded byte budget.
pub(super) struct Prepared {
    /// Required bytes including manifest headroom.
    pub(super) required: u64,
    /// Scope and omissions, before linking the preceding generation.
    manifest: Value,
    /// Bounded navigation hints, never a second copy of the source window.
    index: Option<Vec<u8>>,
}

impl Prepared {
    /// Admit previews newest first, after reserving all exact windows.
    pub(super) fn allocate_index(&mut self, remaining: &mut u64) {
        if let Some(index) = &self.index {
            if let Some(left) = remaining.checked_sub(index.len() as u64) {
                *remaining = left;
            } else {
                self.index = None;
            }
        }
    }

    /// Materialize the chosen files with at most one parent link.
    pub(super) fn install(
        &self,
        directory: &Path,
        parent: Option<&BlobDescriptor>,
    ) -> Result<(), BlobError> {
        let mut manifest = self.manifest.clone();
        if let Some(parent) = parent {
            manifest["prior_archive"] = json!(parent.key.to_string());
            manifest["prior_archive_status"] = json!("available");
        }
        if let Some(index) = &self.index {
            fs::write(directory.join("transcript.toon"), index).map_err(|_| BlobError::Io)?;
            manifest["index"] = json!("transcript.toon");
        }
        let bytes = serde_json::to_vec_pretty(&manifest).map_err(|_| BlobError::Invalid)?;
        fs::write(directory.join("manifest.json"), bytes).map_err(|_| BlobError::Io)
    }

    /// Retry only the local pack on compressed size overflow, never storage
    /// publication. The same deadline and cancellation apply to both attempts.
    pub(super) fn pack(
        mut self,
        directory: &Path,
        parent: Option<&BlobDescriptor>,
        stored_bytes: u64,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Vec<u8>, BlobError> {
        self.install(directory, parent)?;
        let limits = tau_blob::Limits {
            stored_bytes,
            expanded_bytes: self.required
                + self.index.as_ref().map_or(0, |bytes| bytes.len() as u64),
        };
        match tau_blob::pack(directory, limits, cancelled) {
            Ok(bytes) => Ok(bytes),
            Err(error)
                if self.index.is_some()
                    && !cancelled()
                    && error
                        .get_ref()
                        .and_then(|cause| cause.downcast_ref::<tau_blob::SizeLimitExceeded>())
                        .is_some_and(|limit| limit.kind == tau_blob::SizeLimitKind::Stored) =>
            {
                self.index = None;
                fs::remove_file(directory.join("transcript.toon")).map_err(|_| BlobError::Io)?;
                self.install(directory, parent)?;
                tau_blob::pack(
                    directory,
                    tau_blob::Limits {
                        expanded_bytes: self.required,
                        ..limits
                    },
                    cancelled,
                )
                .map_err(|_| BlobError::Unavailable)
            }
            Err(_) => Err(BlobError::Unavailable),
        }
    }
}

// Stream JSON escaping through the byte budget instead of allocating a
// potentially sixfold expansion of a large control-heavy payload.
impl Write for Transcript<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.charge(bytes.len())
            .map_err(|_| std::io::ErrorKind::FileTooLarge)?;
        self.output.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.output.flush()
    }
}

impl<'a> Transcript<'a> {
    fn new(
        directory: &Path,
        budget: u64,
        cancelled: &'a dyn Fn() -> bool,
    ) -> Result<Self, BlobError> {
        Ok(Self {
            output: BufWriter::new(
                File::create(directory.join("events.jsonl")).map_err(|_| BlobError::Io)?,
            ),
            remaining: budget,
            line: 0,
            payloads: 0,
            context: json!({}),
            index: Default::default(),
            cancelled,
        })
    }

    fn event(&mut self, mut event: Value) -> Result<(), BlobError> {
        self.line += 1;
        event["i"] = json!(self.line);
        for (k, v) in self.context.as_object().ok_or(BlobError::Invalid)? {
            event[k] = v.clone();
        }

        self.payloads += event["parts"].as_array().map_or(
            usize::from(event.get("text").is_some())
                + usize::from(event.get("title").is_some())
                + usize::from(event.get("delivery").is_some()),
            Vec::len,
        );
        if self.payloads > MAX_PAYLOADS {
            return Err(BlobError::Unavailable);
        }
        serde_json::to_writer(&mut *self, &event).map_err(|error| match error.io_error_kind() {
            Some(std::io::ErrorKind::FileTooLarge) => BlobError::Unavailable,
            Some(_) => BlobError::Io,
            None => BlobError::Invalid,
        })?;
        self.charge(1)?;
        self.output.write_all(b"\n").map_err(|_| BlobError::Io)?;
        // Empty/omitted items cost no payload slots. Bound their hints too.
        if self.line <= MAX_PAYLOADS {
            self.index.push(self.line, &event);
        }
        Ok(())
    }

    fn finish(mut self, budget: u64, manifest: Value) -> Result<Prepared, BlobError> {
        self.output.flush().map_err(|_| BlobError::Io)?;
        let size = serde_json::to_vec_pretty(&manifest)
            .map_err(|_| BlobError::Invalid)?
            .len();
        self.charge(size + MANIFEST_RESERVE as usize)?;
        let index = if self.line <= MAX_PAYLOADS {
            self.index.encode()
        } else {
            None
        };
        Ok(Prepared {
            required: budget - self.remaining,
            manifest,
            index,
        })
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

    /// Only receipt-backed discovery carries path and authority metadata.
    fn discovery(
        &mut self,
        delivery: &tau_proto::DiscoveryContextDelivery,
    ) -> Result<(), BlobError> {
        use tau_proto::DiscoveryEnvelopeSource::*;
        for envelope in delivery.described_envelopes() {
            let mut event = match envelope.source {
                ShellWorkdir => json!({"kind": "workdir"}),
                Skills => json!({"kind": "skills"}),
                ScopedAgentsMd { directory } => {
                    json!({"kind": "agents_md", "applies_to": directory})
                }
                AgentsMd { path } => json!({"kind": "agents_md", "path": path}),
            };
            event["authority"] = json!(envelope.authority);
            event["text"] = Value::String(envelope.text);
            self.event(event)?;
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
        let mut metadata = json!({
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

        if let Some(content) = metadata.get_mut("content").and_then(Value::as_object_mut) {
            content.remove("body");
        }
        let mut event = json!({"kind": label, "from": from, "to": to});
        if let Some(status) = watch_work_status {
            event["phase"] = json!(status.work_status.phase());
            if let Some(title) = status.work_status.title() {
                event["title"] = json!(title);
            }
        }
        if !message.body().is_empty() {
            event["text"] = json!(message.body());
        }
        event["delivery"] = metadata;
        self.event(event)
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

        let mut event = json!({"kind": if harness_authored { "harness" } else { speaker }, "role": message.role});
        if let Some(phase) = message.phase {
            event["phase"] = json!(phase);
        }
        if let [ContentPart::Text { text }] = message.content.as_slice() {
            event["text"] = json!(text);
        } else {
            let parts = message
                .content
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text } => json!({"kind": "text", "text": text}),
                    ContentPart::SyntheticCompactionSummary { text } => {
                        json!({"kind": "generated-summary", "text": text})
                    }
                    ContentPart::HarnessInternalText {
                        text, authority, ..
                    } => json!({"kind": "harness-internal", "text": text, "authority": authority}),
                    ContentPart::UrlCitation { citation } => {
                        json!({"kind": "citation", "citation": citation})
                    }
                    ContentPart::CitationMetadataInvalid => {
                        json!({"omitted": "invalid citation metadata"})
                    }
                })
                .collect();
            event["parts"] = Value::Array(parts);
        }
        self.event(event)
    }

    fn result(&mut self, result: &tau_proto::ToolResultItem) -> Result<(), BlobError> {
        let mut event = json!({
            "kind": "tool-result",
            "call": result.call_id,
            "type": result.tool_type,
            "presentation": result.presentation,
        });
        event["text"] = Value::String(result.render_provider_text());
        if !result.provider_content.is_empty() {
            event["omitted_media_parts"] = json!(result.provider_content.len());
        }
        self.event(event)
    }

    fn item(&mut self, item: &ContextItem) -> Result<(), BlobError> {
        match item {
            ContextItem::Message(message) => self.message(message),
            ContextItem::ToolCall(call) => {
                let text = match &call.raw_arguments_json {
                    Some(raw) => raw.clone(),
                    None => match &call.arguments {
                        tau_proto::CborValue::Text(text) => text.clone(),
                        value => serde_json::to_string(value).map_err(|_| BlobError::Invalid)?,
                    },
                };
                let mut event = json!({
                    "kind": "tool-call",
                    "name": call.name,
                    "call": call.call_id,
                    "type": call.tool_type,
                });
                event["text"] = Value::String(text);
                self.event(event)
            }
            ContextItem::ToolResult(result) => self.result(result),
            ContextItem::ReasoningText(_) | ContextItem::Reasoning(_) => Ok(()),

            ContextItem::Compaction(_) => self.omitted("opaque provider compaction"),
            ContextItem::UnknownProviderItem(_) => self.omitted("opaque unknown provider item"),
            ContextItem::CompactionTrigger | ContextItem::LocalCompactionNarrative(_) => {
                self.omitted("private compaction control")
            }
        }
    }

    fn omitted(&mut self, reason: &str) -> Result<(), BlobError> {
        self.event(json!({"kind": "omitted", "reason": reason}))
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
