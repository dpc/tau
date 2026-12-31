//! Accepted replay records and exact facts needed without scanning those
//! records.

use std::collections::BTreeMap;

use tau_proto::{ContextItem, Event, ToolCallId, ToolCallRef};

use super::managed_agent_encoded_event_bytes;
use crate::{Paged, PersistedAgentEvent};

/// Accepted history cache with immutable live-query facts independent of
/// residency.
#[derive(Clone, Debug, Default)]
pub(super) struct AgentHistory {
    /// Resident accepted suffix, beginning at `first_resident_seq`.
    pub(super) records: Paged<PersistedAgentEvent>,
    /// Encoded sizes parallel to resident records, for bounded pin accounting.
    pub(super) record_bytes: Paged<usize>,
    /// Sequence of the first resident record, or accepted end for an empty
    /// suffix.
    pub(super) first_resident_seq: u64,
    /// Encoded charge of all accepted records, also covering the retained tree.
    pub(super) encoded_event_bytes: usize,
    /// Exact first record, kept separately from mutable tree metadata.
    pub(super) first_record: Option<PersistedAgentEvent>,
    /// First encountered creation role; historical recovery does not require
    /// creation at sequence zero, unlike managed live admission.
    pub(super) first_started_role: Option<String>,
    /// First declaration occurrence for every historical provider-visible call
    /// id.
    pub(super) tool_declarations: BTreeMap<ToolCallId, ToolCallRef>,
    /// Latest sequence per internal-message text across all accepted branches.
    /// Live notice deduplication must survive replay-cache eviction.
    pub(super) internal_prompt_texts: BTreeMap<String, u64>,
    /// Last successful ordinary inference across all accepted branches.
    pub(super) last_success_seq: Option<u64>,
    /// First unused numeric suffix across persisted prompt/transaction ids,
    /// including successors reserved by failure records.
    pub(super) next_prompt_index: u64,
    /// Accepted record count, independent of the resident record vector.
    pub(super) accepted_count: u64,
}

impl AgentHistory {
    /// Bounds only this append's record/fact ownership and backing-store
    /// growth.
    pub(super) fn append_allocation_charge(&self, record: &PersistedAgentEvent) -> usize {
        use crate::semantic_persistence::fold_memory::{btree_growth, owned_value};
        let calls = match &record.event {
            Event::ProviderResponseFinished(response) => response
                .output_items
                .iter()
                .filter(|item| matches!(item, ContextItem::ToolCall(_)))
                .count(),
            _ => 0,
        };
        // The incoming owned record moves into the cache; the first-record fact
        // is the only full record copy. Its typed charge also covers copied
        // call identifiers and the first role string.
        let payload = if self.accepted_count == 0 {
            owned_value(record)
        } else {
            0
        };
        let text = Self::internal_prompt_text(&record.event);
        let call_payload = match &record.event {
            Event::ProviderResponseFinished(response) => response
                .output_items
                .iter()
                .filter_map(|item| match item {
                    ContextItem::ToolCall(call) => Some(call.call_id.as_str().len()),
                    _ => None,
                })
                .fold(0usize, usize::saturating_add),
            _ => 0,
        };
        payload
            .saturating_add(call_payload)
            .saturating_add(text.map_or(0, str::len))
            .saturating_add(self.records.growth(1))
            .saturating_add(self.record_bytes.growth(1))
            .saturating_add(btree_growth::<ToolCallId, ToolCallRef>(
                self.tool_declarations.len(),
                calls,
            ))
            .saturating_add(btree_growth::<String, u64>(
                self.internal_prompt_texts.len(),
                usize::from(text.is_some()),
            ))
    }

    /// Standalone compaction commits AgentCompacted, not an ordinary response.
    /// Incomplete output and restart repair failures do not establish progress.
    pub(super) fn successful_inference(event: &Event) -> bool {
        use tau_proto::ProviderStopReason::{Continue, EndTurn, ToolCalls};

        matches!(event, Event::ProviderResponseFinished(response)
            if matches!(response.stop_reason, EndTurn | ToolCalls | Continue)
                && response.error.is_none()
                && response.failure_kind.is_none()
                && !response.interrupted_retry)
    }

    /// Extracts persisted internal input text without including ordinary user
    /// input or provider output.
    pub(super) fn internal_prompt_text(event: &Event) -> Option<&str> {
        match event {
            Event::AgentPromptSubmitted(prompt) if prompt.message_class.is_internal() => {
                Some(&prompt.text)
            }
            Event::AgentPromptSteered(prompt) if prompt.message_class.is_internal() => {
                Some(&prompt.text)
            }
            Event::AgentUserMessageInjected(prompt) if prompt.message_class.is_internal() => {
                Some(&prompt.text)
            }
            _ => None,
        }
    }

    /// Scans a memory-only history without cloning records or constructing
    /// indexes.
    pub(super) fn next_prompt_index_in(records: &[PersistedAgentEvent]) -> u64 {
        records
            .iter()
            .filter_map(Self::prompt_index)
            .max()
            .unwrap_or(0)
    }

    /// Preserves first-occurrence lookup for memory-only histories.
    pub(super) fn tool_declaration_in(
        records: &[PersistedAgentEvent],
        call_id: &ToolCallId,
    ) -> Option<ToolCallRef> {
        records.iter().find_map(|record| {
            let Event::ProviderResponseFinished(response) = &record.event else {
                return None;
            };
            response
                .output_items
                .iter()
                .position(
                    |item| matches!(item, ContextItem::ToolCall(call) if &call.call_id == call_id),
                )
                .and_then(|index| u32::try_from(index).ok())
                .map(|item_index| ToolCallRef {
                    declaration: record.observation_id,
                    item_index,
                })
        })
    }

    /// Reconstructs live facts from the same validated records used by tree
    /// replay.
    pub(super) fn from_records(records: Vec<PersistedAgentEvent>) -> Self {
        let mut history = Self::default();
        for record in &records {
            history.observe(record);
        }
        history.record_bytes = records
            .iter()
            .map(|record| managed_agent_encoded_event_bytes(std::slice::from_ref(record)))
            .collect::<Vec<_>>()
            .into();
        history.encoded_event_bytes = history
            .record_bytes
            .iter()
            .fold(0_usize, |sum, size| sum.saturating_add(*size));
        history.records = records.into();
        history
    }

    /// Advances records and facts together inside an admitted producer fold.
    pub(super) fn push(&mut self, record: PersistedAgentEvent, measured_bytes: usize) {
        self.observe(&record);
        self.encoded_event_bytes = self.encoded_event_bytes.saturating_add(measured_bytes);
        self.record_bytes.push(measured_bytes);
        self.records.push(record);
    }

    /// Releases a complete resident prefix without retaining its vector
    /// capacity.
    pub(super) fn evict_before(&mut self, next_seq: u64) {
        let next_seq = next_seq
            .min(self.accepted_count)
            .max(self.first_resident_seq);
        let count = (next_seq - self.first_resident_seq) as usize;
        if count == 0 {
            return;
        }
        self.records.discard_before(count);
        self.record_bytes.discard_before(count);
        self.first_resident_seq = next_seq;
    }

    /// Folds exact live facts without depending on any currently resident
    /// prefix.
    fn observe(&mut self, record: &PersistedAgentEvent) {
        if let Some(text) = Self::internal_prompt_text(&record.event) {
            self.internal_prompt_texts
                .insert(text.to_owned(), record.seq.get());
        } else if Self::successful_inference(&record.event) {
            self.last_success_seq = Some(record.seq.get());
        }
        if self.accepted_count == 0 {
            self.first_record = Some(record.clone());
        }
        self.accepted_count = self.accepted_count.saturating_add(1);
        if self.first_started_role.is_none()
            && let Event::AgentStarted(started) = &record.event
        {
            self.first_started_role = Some(started.role.clone());
        }
        if let Event::ProviderResponseFinished(response) = &record.event {
            for (index, item) in response.output_items.iter().enumerate() {
                let ContextItem::ToolCall(call) = item else {
                    continue;
                };
                let Ok(item_index) = u32::try_from(index) else {
                    break;
                };
                self.tool_declarations
                    .entry(call.call_id.clone())
                    .or_insert(ToolCallRef {
                        declaration: record.observation_id,
                        item_index,
                    });
            }
        }
        if let Some(index) = Self::prompt_index(record) {
            self.next_prompt_index = self.next_prompt_index.max(index);
        }
    }

    /// Extracts one checked numeric suffix using the existing saturating cursor
    /// rule.
    fn prompt_index(record: &PersistedAgentEvent) -> Option<u64> {
        // A terminal reserves the eager transaction before any standalone
        // start, including when off-branch recovery closes it without
        // starting.
        let decision = match &record.event {
            Event::ProviderResponseFinished(response) => {
                response.automatic_compaction_decision.as_ref()
            }
            Event::AgentPromptTerminated(terminated) => {
                terminated.automatic_compaction_decision.as_ref()
            }
            _ => None,
        };
        let reserved_index = decision.and_then(|decision| {
            decision
                .transaction_id
                .to_string()
                .rsplit('-')
                .next()?
                .parse::<u64>()
                .ok()
        });
        // Both reservations consume the successor id before its checkpoint.
        let successor_index = match &record.event {
            Event::ProviderAttemptFailed(failed) => Some(&failed.retry.successor_agent_prompt_id),
            Event::ProviderResponseFinished(response) => {
                match &response.output_length_disposition {
                    tau_proto::OutputLengthDisposition::ContinuationPlanned {
                        successor_agent_prompt_id,
                        ..
                    } => Some(successor_agent_prompt_id),
                    _ => None,
                }
            }
            _ => None,
        }
        .and_then(|id| id.as_str().rsplit('-').next()?.parse::<u64>().ok());
        let transaction_id;
        let prompt_id = match &record.event {
            Event::AgentPromptStarted(prompt) => prompt.agent_prompt_id.as_str(),
            Event::ProviderResponseFinished(response) => response.agent_prompt_id.as_str(),
            Event::ProviderAttemptFailed(failed) => failed.agent_prompt_id.as_str(),
            Event::AgentPromptTerminated(terminated) => terminated.agent_prompt_id.as_str(),
            Event::AgentInferenceDispatchStarted(checkpoint) => checkpoint.agent_prompt_id.as_str(),
            Event::AgentStandaloneCompactionStarted(started) => {
                transaction_id = started.transaction_id.to_string();
                &transaction_id
            }
            Event::AgentStandaloneCompactionFailed(failed) => {
                // A committed reservation consumes its identity even when the
                // successor start has not reached the journal yet.
                transaction_id = failed
                    .context_retreat
                    .as_ref()
                    .map(|plan| &plan.transaction_id)
                    .or_else(|| {
                        failed
                            .output_length_continuation
                            .as_ref()
                            .map(|plan| &plan.transaction_id)
                    })?
                    .to_string();
                &transaction_id
            }
            _ => return None,
        };
        prompt_id
            .rsplit('-')
            .next()
            .and_then(|suffix| suffix.parse::<u64>().ok())
            .into_iter()
            .chain(reserved_index)
            .chain(successor_index)
            .max()
            .map(|index| index.saturating_add(1))
    }
}
