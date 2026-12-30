//! Tree-structured agent transcript types and the persisted-event
//! record they are derived from.
//!
//! The on-disk source of truth is the per-agent protocol-event log
//! ([`PersistedAgentEvent`] / `events.cbor`); the in-memory
//! [`AgentTree`] is built from it via [`AgentTree::from_events`]
//! and kept in sync incrementally by [`AgentTree::apply_event`]. No
//! other API mutates the tree, so the on-disk log and the cached
//! view cannot drift.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io as path_std_io;
use std::num::NonZeroU64;
use std::time::Duration;

#[cfg(test)]
thread_local! {
    static BRANCH_PATH_MATERIALIZATIONS: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
}

use serde::{Deserialize, Serialize};
use tau_proto::{
    AgentHead, AgentHeadMoved, AgentId, AgentMessageId, AgentMessageKind, AgentMessageReceived,
    AgentMessageRecipient, AgentMessageSent, ConnectionId, ContentPart, ContextItem, ContextRole,
    Event, ExtensionName, MessageItem, PromptOriginator, ProviderBackend, ProviderTokenUsage,
    ToolBackgroundError, ToolBackgroundResult, ToolCallId, ToolCallItem, ToolName, ToolResultItem,
    ToolResultKind, ToolResultStatus, ToolType, UnixMicros,
};

use self::outer_turn_state::{OuterTurnFold, OuterTurnState};
use crate::RetainedItems;

const MAX_RETAINED_PROVIDER_IMAGE_BYTES_PER_AGENT: u64 = 128 * 1024 * 1024;

/// Process-local generation of durable ordinary-inference prompt
/// materialization.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct InferenceGeneration(u64);

impl InferenceGeneration {
    /// Advances the generation with the existing saturating overflow behavior.
    #[must_use]
    const fn saturating_next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    /// Projects this authority into the durable prompt-generation domain.
    #[must_use]
    const fn materialized_prompt_generation(self) -> tau_proto::MaterializedPromptGeneration {
        tau_proto::MaterializedPromptGeneration::from_inference_generation(self.0)
    }
}

/// Process-local authority generation for selected-head async completions.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct HeadMoveGeneration(u64);

impl HeadMoveGeneration {
    /// Advances the generation with the existing saturating overflow behavior.
    #[must_use]
    const fn saturating_next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentEventValidationError {
    message: String,
}

/// Reject malformed durable authority ranges before they can reach transcript
/// folding. Empty lists remain the compatibility-safe interpretation for old
/// event records.
fn check_trusted_internal_spans(
    text: &str,
    spans: &[tau_proto::TrustedInternalSpan],
) -> Result<(), AgentEventValidationError> {
    let mut offset = 0_usize;
    for span in spans {
        let start = span.start as usize;
        let end = span.end as usize;
        if start < offset
            || end < start
            || text.len() < end
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            return Err(AgentEventValidationError::new(
                "trusted internal prompt spans must be ordered UTF-8 byte ranges within prompt text",
            ));
        }
        offset = end;
    }
    Ok(())
}

impl AgentEventValidationError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for AgentEventValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AgentEventValidationError {}

fn validate_optional_display_name(
    display_name: &Option<String>,
) -> Result<(), AgentEventValidationError> {
    if let Some(name) = display_name {
        validate_display_name(name)?;
    }
    Ok(())
}

fn validate_display_name(display_name: &str) -> Result<(), AgentEventValidationError> {
    if display_name.trim().is_empty() {
        return Err(AgentEventValidationError::new(
            "agent display name must not be empty",
        ));
    }
    Ok(())
}

/// Monotonic sequence number in one persisted agent event log.
///
/// This sequence is relative only to one agent's `events.cbor` stream: the
/// first record in that file has sequence 0, the second has sequence 1, and so
/// on. It is not comparable to the harness runtime event sequence or to
/// [`crate::PersistedSessionEventSeq`]. The value is persisted as corruption
/// detection metadata; replay semantics are still defined by file order, so
/// load code verifies that stored values match their implied position.
#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Ord, PartialOrd, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct PersistedAgentEventSeq(u64);

impl PersistedAgentEventSeq {
    /// Creates a sequence value from its raw integer representation.
    #[must_use]
    pub fn new(v: u64) -> Self {
        Self(v)
    }

    /// Returns the raw integer representation.
    #[must_use]
    pub fn get(self) -> u64 {
        self.0
    }

    /// Returns the next sequence in the same agent event log.
    #[must_use]
    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

impl std::fmt::Display for PersistedAgentEventSeq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Direction of a cross-agent message projection in one agent transcript.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMessageDirection {
    /// The current agent sent the message.
    Outbound,
    /// The current agent received the message.
    Inbound,
}

/// One persisted chat, tool, or cross-agent-message entry belonging to an
/// agent.
#[expect(
    clippy::large_enum_variant,
    reason = "preserve the public entry shape; shrinking response usage did not grow any variant"
)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AgentEntry {
    /// User-style model input recorded in the transcript.
    UserInput {
        /// Context items appended by the user or harness. Prompt-derived
        /// entries contain exactly one user-role message with one text
        /// part; compaction replacement windows use their separate
        /// entry variant.
        items: Vec<ContextItem>,
        /// Typed accepted-prompt provenance, absent for synthetic injections.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        submission_source: Option<tau_proto::PromptSubmissionSource>,
        /// Accepted completion-relative annotation for direct user prompts.
        #[serde(default)]
        delayed: bool,
        /// Whether this node creates checkpoint-governed inference work.
        #[serde(default)]
        inference_activation: bool,
    },
    /// Assistant output accepted from a provider or a foreground exec final.
    AssistantResponse {
        /// Exact accepted control bytes retained for model-visible history.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        accepted_trailer_text: Vec<tau_proto::response_trailer::OmittedText>,
        /// Provider-native response id, when available.
        provider_response_id: Option<String>,
        /// Backend that produced the response, when known.
        backend: Option<ProviderBackend>,
        /// Assistant items folded into the transcript.
        output_items: RetainedItems<ContextItem>,
        /// Provider token usage for the response, when available.
        usage: Option<ProviderTokenUsage>,
    },
    /// Terminal provider-visible results for a tool round.
    ToolResults {
        /// Results ordered by the model's original tool-call order.
        items: RetainedItems<ToolResultItem>,
    },
    /// Cross-agent message projection stored in this agent's transcript.
    AgentMessage {
        /// Original source advice, retained even outside selected provider
        /// context.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery_delay: Option<std::time::Duration>,
        /// Live receipt owned only by a retained Pending/Outbound review
        /// source, not its disposable wake. Cold replay has no
        /// monotonic receipt.
        #[serde(skip)]
        received_at: Option<std::time::Instant>,
        /// Sequence of the canonical directional fact in the owning journal.
        durable_event_seq: PersistedAgentEventSeq,
        /// Stable logical message id shared by sender and recipient
        /// projections.
        message_id: AgentMessageId,
        /// Whether this projection is outbound or inbound for this agent.
        direction: AgentMessageDirection,
        /// Sender agent id.
        sender_id: AgentId,
        /// Active session id for an external sender, if this inbound message
        /// originated in another harness session.
        sender_session_id: Option<tau_proto::SessionId>,
        /// Local CLI reply policy; no agent identity or replayed live endpoint.
        cli_origin: Option<tau_proto::CliMessageOrigin>,
        /// Recipient agent.
        recipient: AgentMessageRecipient,
        /// Delivery source semantics.
        kind: AgentMessageKind,
        /// Typed provider status for receiver-only watch projections.
        watch_provider_status: Option<tau_proto::AgentWatchProviderStatusNotification>,
        /// Typed self-reported work status for receiver-only watch projections.
        watch_work_status: Option<Box<tau_proto::AgentWatchWorkStatusNotification>>,
        /// Typed long-wait threshold for receiver-only watch projections.
        watch_long_wait: Option<Box<tau_proto::AgentWatchLongWaitNotification>>,
        /// Structured watched-agent lifecycle terminal.
        watch_lifecycle: Option<Box<tau_proto::AgentWatchLifecycleNotification>>,
        /// Optional advisory text configured by the sending session.
        sender_notice: Option<tau_proto::InterSessionNotice>,
        /// Optional advisory text configured by the receiving session.
        recipient_notice: Option<tau_proto::InterSessionNotice>,
        /// Original peer review or immutable approval metadata.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_review: Option<tau_proto::PeerMessageReview>,
        /// Original peer address before selection. Absent for local and legacy
        /// events.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        peer_address: Option<tau_proto::ExternalAgentMessageRecipient>,
        /// Original addressee when peer routing selected another recipient.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intended_recipient: Option<AgentId>,
        /// Exact locally accepted route request or decision, independent of
        /// body.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route_request: Option<Box<tau_proto::channel_route::RouteRequestReceipt>>,
        /// Message body.
        message: tau_proto::ContextMessage,
    },
    /// Escaped ordinary context message derived from a committed message fact.
    MessageFact {
        /// Frozen outbound advice, independent of publisher-authored guidance.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_options: Option<Box<(tau_proto::channel_route::RouteLocator, Vec<String>)>>,
        /// Only admitted, addressed deliveries retain typed handoff content
        /// independently of raw journal cache residency.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        routed: Option<Box<([u8; 32], tau_proto::ContextMessage)>>,
        /// Canonical publisher and immutable local endpoint guidance. Prompt
        /// assembly selects its visibility without changing the remote body.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        incoming_notice: Option<(
            tau_proto::MessagePublisherId,
            tau_proto::MessageIncomingNotice,
        )>,
        /// Model-facing message with user/assistant role fixed by fact type.
        item: Box<tau_proto::MessageItem>,
        /// Sequence of the canonical raw fact in the owning agent journal.
        durable_event_seq: PersistedAgentEventSeq,
    },
    /// Standalone compaction boundary whose replacement window becomes the
    /// complete model-visible history.
    Compaction {
        /// Ordered provider items replacing all preceding prompt context.
        replacement_window: Vec<ContextItem>,
        /// Transaction correlation for this suffix-preserving boundary.
        transaction_id: tau_proto::CompactionTransactionId,
        /// Immutable compact-input cut for this boundary.
        cut: tau_proto::AgentHead,
        /// Last suffix node before this boundary.
        suffix_end: tau_proto::AgentHead,
    },
    /// Durable request for either provider-inline or standalone compaction.
    CompactionTrigger {
        /// Whether successful standalone compaction resumes an
        /// already-published inference turn.
        resume_inference: bool,
    },
}

/// One reconstructed provider-visible active window.
///
/// A suffix-preserving compaction boundary replaces a logical prefix even when
/// the preserved suffix precedes that boundary in physical journal ancestry.
/// Keeping the replacement and surviving transcript nodes separate lets
/// callers select later logical prefixes without treating physical ancestry as
/// provider-visible order.
#[derive(Clone, Debug)]
pub struct ActiveProviderWindow<'a> {
    /// Latest compacted replacement, when the active window has one.
    pub replacement: Option<&'a [ContextItem]>,
    /// Boundary node that owns `replacement`.
    pub replacement_boundary: Option<NodeId>,
    /// Surviving ordinary transcript nodes in provider-visible order.
    pub transcript: Vec<(NodeId, &'a AgentEntry)>,
}

/// Replay-derived logical position for one materialized transcript node.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ProviderWindowPosition {
    /// Previous surviving transcript node in provider-visible order.
    predecessor: ProviderWindowNodeId,
    /// Latest compaction boundary governing this node's logical window.
    replacement_boundary: ProviderWindowNodeId,
}

/// Replay-derived start anchor for one compacted replacement window.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ProviderWindowBoundaryAnchor {
    /// First consumed transcript node immediately before the surviving suffix.
    start_exclusive: ProviderWindowNodeId,
}

/// Complete non-persisted provider-window query index rebuilt by replay.
#[derive(Clone, Debug, Default, PartialEq)]
struct ProviderWindowIndex {
    /// Logical position corresponding to every materialized transcript node.
    positions: crate::Paged<ProviderWindowPosition>,
    /// Surviving-suffix start keyed by each replacement boundary node.
    boundary_anchors: HashMap<NodeId, ProviderWindowBoundaryAnchor>,
}

/// Private storage order only; opaque observations have no chronology.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ObservationKey([u8; 16]);

impl From<tau_proto::ObservationId> for ObservationKey {
    fn from(id: tau_proto::ObservationId) -> Self {
        Self(*id.as_bytes())
    }
}

/// Exact declaration and item identity in the ordered output cursor index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ToolOutputKey {
    /// Opaque identity of the declaring response.
    declaration: ObservationKey,
    /// Position within the response.
    item_index: u32,
}

impl From<&tau_proto::ToolCallRef> for ToolOutputKey {
    fn from(call: &tau_proto::ToolCallRef) -> Self {
        Self {
            declaration: call.declaration.into(),
            item_index: call.item_index,
        }
    }
}

impl From<ToolOutputKey> for tau_proto::ToolCallRef {
    fn from(key: ToolOutputKey) -> Self {
        Self {
            declaration: tau_proto::ObservationId::from_bytes(key.declaration.0),
            item_index: key.item_index,
        }
    }
}

/// First outbound acceptance retained across retries.
#[derive(Clone, Debug, PartialEq)]
struct OutboundReviewReceipt {
    /// Exact endpoint, including any resolved main alias.
    recipient_id: AgentId,
    /// True for remote review rather than worker delivery at acceptance.
    pending_review: bool,
}

/// Complete non-persisted query indexes rebuilt by agent-journal replay.
#[derive(Clone, Debug, Default, PartialEq)]
struct AgentTreeIndexes {
    /// Visible prompts across branches, numbered when their node materializes.
    prompt_anchors: Vec<NodeId>,
    /// Admission clocks by journal occurrence, including inputs whose
    /// transcript placement is deferred. Synthetic and historical unknown
    /// clocks are zero.
    recorded_at_by_event_seq: crate::Paged<UnixMicros>,
    /// Output cursors and recovery references, independent of provider
    /// compaction.
    tool_outputs: BTreeMap<ToolOutputKey, ToolOutputState>,
    /// Latest declared generation for routing terminals that carry a display
    /// ID.
    tool_output_calls: BTreeMap<ToolCallId, tau_proto::ToolCallRef>,
    /// Typed discovery receipts keyed by their canonical injected occurrence.
    /// Replacement text cannot create these receipts.
    discovery_by_event_seq: HashMap<PersistedAgentEventSeq, tau_proto::DiscoveryContextDelivery>,
    /// Last version announced to this agent regardless of subsequent
    /// compaction.
    announced_discovery_versions: HashMap<String, String>,
    /// This journal contains a historical hold (including already-decided holds
    /// for retries).
    has_legacy_peer_reviews: bool,
    /// Retained worker receipts, independent of branch and provider context.
    released_peer_reviews: HashSet<tau_proto::PeerMessageReviewReference>,
    /// Immutable decisions retained in the owning main journal.
    peer_review_decisions:
        HashMap<tau_proto::PeerMessageReviewReference, tau_proto::PeerMessageReviewAction>,
    /// First acceptance pins the endpoint and whether it was held for remote
    /// review.
    sent_peer_reviews: HashMap<tau_proto::PeerMessageReviewReference, OutboundReviewReceipt>,
    /// Separately delivered local guidance, independent of active branch.
    peer_review_notices: HashSet<tau_proto::PeerMessageReviewReference>,
    /// Exact local/remote pairs and directions approved by this main.
    peer_review_permissions: HashSet<(AgentId, tau_proto::SessionId, AgentId, bool)>,
    /// Publisher-scoped passive operations, retained independently of history
    /// cache residency and rebuilt from every accepted journal occurrence.
    passive_context_operations:
        HashMap<(tau_proto::ExtensionName, String), (bool, tau_proto::PassiveOperationIdentity)>,
    /// Opt-in incoming message identity retained independently of node caches.
    accepted_messages:
        BTreeMap<message_acceptance::AcceptedMessageKey, message_acceptance::AcceptedMessage>,
    /// Producing model from canonical prompt/boundary facts, never item JSON.
    provider_models_by_node: BTreeMap<NodeId, tau_proto::ModelId>,
    /// Materialized provider-context input nodes keyed by journal occurrence.
    context_nodes_by_event_seq: BTreeMap<PersistedAgentEventSeq, NodeId>,
    /// Assistant answers with no provider observation of their own.
    exec_final_nodes: BTreeSet<NodeId>,
    /// Materialized assistant-response nodes keyed by journal occurrence.
    assistant_response_nodes_by_event_seq: BTreeMap<PersistedAgentEventSeq, NodeId>,
    /// Exact declaration occurrences for branch-qualified tool recovery,
    /// retained independently of journal-cache residency.
    assistant_response_nodes_by_observation: BTreeMap<ObservationKey, NodeId>,
    /// Prompt nodes whose committed source event carried exact background
    /// completion provenance.
    background_completion_prompt_nodes: BTreeSet<NodeId>,
    /// Logical active provider-window positions and boundary anchors.
    provider_window: ProviderWindowIndex,
    /// Replay-derived compaction-chain observability facts.
    compaction_chains: crate::compaction_chain_view::CompactionChainIndex,
}

/// Bounded per-invocation output metadata; payload remains in ordinary context
/// nodes.
#[derive(Clone, Debug, Default, PartialEq)]
struct ToolOutputState {
    /// Declaration-time opt-in, including invocations that never emit a frame.
    streamed: bool,
    /// Next contiguous producer sequence.
    sequence: u64,
    /// Incremental payload allowance already consumed.
    bytes: usize,
    /// A canonical terminal prevents subsequent updates.
    terminal: bool,
    /// Source was absorbed by a native foreground continuation, not a wake.
    native: bool,
    /// Canonical context occurrences in acceptance order, including the final.
    occurrences: Vec<PersistedAgentEventSeq>,
}

/// Niche-optimized optional materialized node id for replay-only indexes.
///
/// The stored nonzero value is one greater than the node id. `u64::MAX` cannot
/// identify a materialized vector entry and therefore collapses to `None`, just
/// like every other dangling synthetic parent.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ProviderWindowNodeId(Option<NonZeroU64>);

impl ProviderWindowNodeId {
    /// Encode one optional materialized-node candidate in eight bytes.
    fn new(node_id: Option<NodeId>) -> Self {
        Self(node_id.and_then(|node_id| node_id.get().checked_add(1).and_then(NonZeroU64::new)))
    }

    /// Decode the optional materialized-node candidate.
    fn get(self) -> Option<NodeId> {
        self.0.map(|encoded| NodeId::new(encoded.get() - 1))
    }
}

/// Durable prompt facts that cannot be recovered from a UserInput node.
/// Keep these with the entry until inference and tool placement both finish.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PromptProvenance {
    /// Source authorizes a background-result envelope.
    background: bool,
    /// Visible user submission or visible queued prompt steered into a turn.
    anchor: bool,
}

impl PromptProvenance {
    fn from_event(agent: &AgentId, event: &Event) -> Self {
        let (kind, anchor) = match event {
            Event::AgentPromptSubmitted(p) => (
                p.internal_kind,
                &p.agent_id == agent && p.originator.is_user() && !p.message_class.is_internal(),
            ),
            Event::AgentPromptSteered(p) => (
                p.internal_kind,
                &p.agent_id == agent && !p.message_class.is_internal(),
            ),
            _ => return Self::default(),
        };
        Self {
            background: kind == Some(tau_proto::InternalPromptKind::BackgroundToolCompletion),
            anchor,
        }
    }
}

/// One committed context input whose exact marked inference owns placement.
#[derive(Clone, Debug, PartialEq)]
struct PendingInferenceInput {
    /// Exact marked ordinary prompt that owns this occurrence.
    owner_prompt_id: tau_proto::AgentPromptId,
    /// Canonical journal occurrence order.
    durable_event_seq: PersistedAgentEventSeq,
    /// Real branch parent accepted before any virtual deferred tail.
    accepted_real_parent: Option<NodeId>,
    /// Earlier deferred occurrence on this branch, if any.
    virtual_predecessor_seq: Option<PersistedAgentEventSeq>,
    /// Exact typed entry to materialize once the barrier closes.
    entry: Box<AgentEntry>,
    /// Source facts for the materialized node.
    provenance: PromptProvenance,
}

/// One committed context input waiting behind an open provider tool round.
#[derive(Clone, Debug, PartialEq)]
struct PendingToolContextInput {
    /// Canonical journal occurrence order.
    durable_event_seq: PersistedAgentEventSeq,
    /// Exact typed entry to materialize after the aggregate tool result.
    entry: PendingToolContextEntry,
    /// Source facts for the materialized node.
    provenance: PromptProvenance,
}

/// Deferred source retains its type until native closure chooses its carrier.
#[derive(Clone, Debug, PartialEq)]
enum PendingToolContextEntry {
    /// Unrelated context retains its existing ordering and placement.
    Context(Box<AgentEntry>),
    /// Accepted output can still join its foreground native terminal.
    Output(Box<tau_proto::ToolOutputUpdate>),
}

impl PendingToolContextEntry {
    /// Borrow only ordinary context, for fact-authority lookups.
    fn context(&self) -> Option<&AgentEntry> {
        match self {
            Self::Context(entry) => Some(entry),
            Self::Output(_) => None,
        }
    }

    /// Materialize the background/historical envelope only after placement.
    fn into_entry(self, time: UnixMicros) -> AgentEntry {
        match self {
            Self::Context(entry) => *entry,
            Self::Output(update) => AgentTree::user_text_input_entry(
                tau_proto::TAU_TOOL_OUTPUT_PAYLOAD_ENVELOPE.with_time(update.render(), time),
                &[],
                None,
                None,
                false,
                true,
            ),
        }
    }
}

impl From<PendingInferenceInput> for PendingToolContextInput {
    fn from(input: PendingInferenceInput) -> Self {
        Self {
            durable_event_seq: input.durable_event_seq,
            entry: PendingToolContextEntry::Context(input.entry),
            provenance: input.provenance,
        }
    }
}

/// The sole unfinished foreground provider tool round in one agent tree.
#[derive(Clone, Debug, Default, PartialEq)]
struct PendingToolRound {
    /// Tool-calling assistant node that owns the round and its result
    /// aggregate.
    assistant_node_id: NodeId,
    /// Accepted native source occurrences awaiting this aggregate's node.
    native_source_occurrences: Vec<PersistedAgentEventSeq>,
    /// Provider call IDs in model-authored order.
    call_order: Vec<ToolCallId>,
    /// Terminal results received so far, keyed by their owning call ID.
    terminal_results: HashMap<ToolCallId, ToolResultItem>,
}

/// A synthetic provider placeholder that moved a tool call to the background.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackgroundToolPlaceholder {
    /// Tool call id whose provider round was closed by the placeholder.
    pub call_id: ToolCallId,
    /// Model-visible tool name recorded on the placeholder.
    pub tool_name: ToolName,
    /// Tool type recorded on the placeholder.
    pub tool_type: ToolType,
    /// Prompt originator recorded on the placeholder.
    pub originator: PromptOriginator,
}

/// Durable completion, if any, for a backgrounded tool call.
#[derive(Clone, Debug, PartialEq)]
pub enum BackgroundToolCompletion {
    /// The backgrounded tool eventually returned successfully.
    Result(ToolBackgroundResult),
    /// The backgrounded tool eventually returned an error.
    Error(ToolBackgroundError),
}

/// Background state reconstructed from durable events for one tool call.
#[derive(Clone, Debug, PartialEq)]
pub struct BackgroundToolCallState {
    /// The placeholder that closed the provider-visible tool round.
    pub placeholder: BackgroundToolPlaceholder,
    /// The later real background completion, when one is present.
    pub completion: Option<BackgroundToolCompletion>,
    /// Exact provider declaration occurrence, when retained in the journal.
    pub call_ref: Option<tau_proto::ToolCallRef>,
    /// Canonical persisted completion occurrence, when complete.
    pub terminal_observation: Option<tau_proto::ObservationId>,
    /// Durable classification attached to that exact terminal occurrence.
    pub terminal_cause: Option<tau_proto::ToolTerminalCause>,
}

// `NodeId` lives on the wire (tree-folding events carry their own
// `parent_node_id`), so the canonical definition moved to
// `tau-proto`. Re-exported here for ergonomic backward compatibility
// with existing `tau_core::NodeId` consumers.
pub use tau_proto::NodeId;

/// Durable encoding of the explicit fold parent chosen for one agent event.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "node_id")]
pub enum AgentEventParent {
    /// Inherit the agent tree's current head when folding this event.
    InheritHead,
    /// Fold this event at the transcript root with no parent node.
    Root,
    /// Fold this event under the given existing node.
    Under(NodeId),
}

impl AgentEventParent {
    /// Encode one exact transcript head as a persisted parent.
    #[must_use]
    pub const fn from_head(head: AgentHead) -> Self {
        match head {
            AgentHead::Root => Self::Root,
            AgentHead::Node(node_id) => Self::Under(node_id),
        }
    }

    #[must_use]
    pub const fn resolve(self, head: Option<NodeId>) -> Option<NodeId> {
        match self {
            Self::InheritHead => head,
            Self::Root => None,
            Self::Under(node_id) => Some(node_id),
        }
    }
}

/// One node in the agent tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentNode {
    /// Stable admission time of this occurrence, not its deferred placement
    /// time.
    #[serde(default)]
    pub recorded_at: UnixMicros,
    /// Identity in this transcript tree.
    pub id: NodeId,
    /// Preceding node on this branch.
    pub parent_id: Option<NodeId>,
    /// Canonical transcript content and provenance.
    pub entry: AgentEntry,
}

/// Tree-structured agent transcript with branching.
///
/// Each entry is a node with a unique id and parent pointer. The
/// `head` tracks the *write cursor* — where the next append will
/// land. Branching = moving the cursor back to an earlier node; the
/// next append creates a new branch off that node. There is only ever
/// one cursor; multiple "branch tips" are derived as the leaves of
/// the tree (see [`AgentTree::leaves`]).
///
/// Apart from representation-only idle payload packing, the tree is
/// never mutated through any imperative API on this type
/// from outside `tau-core`; it is built by folding the per-agent
/// durable event log via [`AgentTree::from_events`] /
/// [`AgentTree::apply_event`]. That keeps a single source of truth
/// (the event log on disk) and removes the possibility for the tree
/// and the events log to disagree.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentTree {
    pub(crate) agent_id: AgentId,
    pub(crate) metadata: BTreeMap<tau_proto::AgentMetadataKey, AgentMetadataEntry>,
    pub(crate) nodes: crate::Paged<AgentNode>,
    /// Complete replay-derived in-memory query indexes.
    indexes: AgentTreeIndexes,
    pub(crate) head: Option<NodeId>,
    pub(crate) display_name: Option<String>,
    /// Latest durable initialization bootstrap and frozen discovery
    /// replacement.
    initialization_context: Option<tau_proto::AgentInitializationContextSet>,
    /// Sequence the next durable event appended to this agent's log
    /// should receive. Cached here so that
    /// [`AgentStore::append_agent_event_at`] doesn't have to
    /// re-decode the entire on-disk log on every write to look at
    /// the last sequence (the previous behaviour was O(N) per append,
    /// quadratic over a long agent).
    pub(crate) next_event_seq: PersistedAgentEventSeq,
    /// Number of ordinary inference prompts, excluding compaction operations.
    ordinary_inference_generation: InferenceGeneration,
    /// Stable episode and first generation of its current uninterrupted run.
    ordinary_episode: Option<(
        tau_proto::AgentPromptId,
        tau_proto::MaterializedPromptGeneration,
    )>,
    /// Unique content-free materialization facts keyed by provider prompt id.
    prompt_starts: BTreeMap<tau_proto::AgentPromptId, tau_proto::AgentPromptStarted>,
    /// Failed finite attempts and their atomically committed retry obligations.
    provider_retries: provider_retry::ProviderRetryFold,
    /// Replay-derived outer turn state and foreground exec answer ownership.
    outer_turns: OuterTurnState,
    /// Inline provider image bytes retained across all durable transcript
    /// events, including branches and compaction replacement windows.
    retained_provider_image_bytes: u64,
    /// Sole tree-global foreground round, keyed by its assistant node.
    pending_tool_rounds: BTreeMap<NodeId, PendingToolRound>,
    /// Materialized terminal result node indexed by globally unique call id.
    terminal_tool_result_nodes: BTreeMap<ToolCallId, NodeId>,
    /// Reverse ownership from every open call ID to the sole round's assistant.
    tool_call_rounds: BTreeMap<ToolCallId, NodeId>,
    /// Branch-applicable context committed while provider tool adjacency is
    /// open.
    ///
    /// Agent messages and extension facts share exact durable acceptance order
    /// and materialize after the round's complete aggregate result.
    pending_context_inputs: Vec<PendingToolContextInput>,
    /// Globally unique tool calls that already have one real background
    /// completion event.
    background_completed_tool_calls: BTreeSet<ToolCallId>,
    /// Durable standalone-compaction transactions and their accounting state.
    compaction_transactions: StandaloneCompactionTransactions,
    /// Failed authorities cleared by a successful explicit successor chain.
    resolved_compaction_failures: HashSet<tau_proto::CompactionTransactionId>,
    /// Terminal-owned eager decisions keyed by eventual transaction id.
    automatic_compaction_decisions:
        HashMap<tau_proto::CompactionTransactionId, AutomaticCompactionDecisionFold>,
    /// Durable decision insertion order for deterministic recovery.
    automatic_compaction_decision_order: Vec<tau_proto::CompactionTransactionId>,
    /// Durable model-requested compactions, including requests not started yet.
    manual_compaction_requests:
        HashMap<tau_proto::CompactionRequestId, ManualCompactionRequestFold>,
    /// Durable request insertion order for deterministic recovery.
    manual_compaction_request_order: Vec<tau_proto::CompactionRequestId>,
    /// Typed self-compaction deliveries keyed by accepted request.
    self_compaction_deliveries: HashMap<tau_proto::CompactionRequestId, SelfCompactionDelivery>,
    /// All durable inference checkpoints keyed by their provider prompt id.
    inference_dispatches: BTreeMap<tau_proto::AgentPromptId, InferenceDispatchFold>,
    /// Durable inference checkpoint insertion order.
    inference_dispatch_order: crate::Paged<tau_proto::AgentPromptId>,
    /// Context occurrences waiting behind marked ordinary inference ownership.
    pending_inference_inputs: Vec<PendingInferenceInput>,
    /// Number of durable selected-head moves folded so far.
    head_move_generation: HeadMoveGeneration,
}

/// Folded state for one durable inference checkpoint.
#[derive(Clone, Debug, PartialEq)]
struct InferenceDispatchFold {
    checkpoint: tau_proto::AgentInferenceDispatchStarted,
    /// Durable dispatch order used to distinguish fresh inference
    /// opportunities.
    durable_event_seq: PersistedAgentEventSeq,
    /// Journal projection semantics selected by the checkpoint record.
    fold_semantics: AgentJournalFoldSemantics,
    /// Selected-head generation in which this owner was opened.
    head_move_generation: HeadMoveGeneration,
    finished: bool,
    /// A canonical restart failure still owes a fresh ordinary inference.
    interrupted_retry: bool,
    /// Owning branch after a failed attempt releases its deferred input.
    retry_terminal_head: Option<AgentHead>,
    /// Stable episode inherited only from an exact retry or interrupted owner.
    retry_episode_id: tau_proto::AgentPromptId,
    /// Latest observed failure; an interrupted unknown outcome does not add
    /// one.
    retry_failure_source: Option<tau_proto::AgentPromptId>,
    /// Position of the explicit paid continuation in append-only dispatch
    /// order. Validated compaction and retry descendants copy only this index.
    output_length_owner_index: Option<usize>,
    recovery_disposition: tau_proto::ContextRecoveryDisposition,
    /// Output-length terminal or plan recorded by this exact response owner.
    output_length_disposition: tau_proto::OutputLengthDisposition,
    /// Harness-authored finite transport attempt for the terminal response.
    provider_attempt: Option<tau_proto::ProviderAttempt>,
    /// Canonical provider stop reason retained for cold terminal projection.
    provider_stop_reason: Option<tau_proto::ProviderStopReason>,
    /// Whether this terminal is a challenged candidate rather than an accepted
    /// final answer; cold continuation repair must not settle it.
    final_status_challenged: bool,
    /// Exact provider-reported ordinary input retained as proactive authority.
    provider_input_tokens: Option<tau_proto::TokenCount>,
    /// Whether this ordinary response opened a foreground tool round and
    /// therefore rearms output-length recovery.
    rearms_output_length: bool,
    /// Transcript node containing this dispatch's planned length response.
    output_length_plan_node: Option<NodeId>,
    /// Exact trusted steer node that claimed this dispatch's plan.
    output_length_steer_node: Option<NodeId>,
    /// Transcript node containing this dispatch's terminal response.
    response_node: Option<NodeId>,
    /// Selected lineage of a canonical cancellation terminal with no response
    /// node, retained for fresh-terminal transient-compaction eligibility.
    cancelled_terminal_head: Option<AgentHead>,
}

/// Derives the durable action boundary that starts a new reasoning-only run.
fn output_length_response_rearms_budget(
    checkpoint: &tau_proto::AgentInferenceDispatchStarted,
    response: &tau_proto::ProviderResponseFinished,
) -> bool {
    checkpoint.operation == tau_proto::PromptOperation::Inference
        && response.originator.is_user()
        && response.error.is_none()
        && response.failure_kind.is_none()
        && matches!(
            response.stop_reason,
            tau_proto::ProviderStopReason::ToolCalls | tau_proto::ProviderStopReason::EndTurn
        )
        && response
            .output_items
            .iter()
            .any(|item| matches!(item, ContextItem::ToolCall(_)))
}

/// Selected-branch repair state for one durable output-length continuation.
///
/// The projection deliberately stops at the durable dispatch-owner boundary.
/// Once an owner exists, restart must not reconstruct or resend its request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OutputLengthContinuationRecovery {
    /// The planned response committed but its exact internal steer did not.
    SteerNeeded {
        /// Source inference checkpoint that captured model and branch
        /// authority.
        source: tau_proto::AgentInferenceDispatchStarted,
        /// Reserved successor provider prompt.
        successor_agent_prompt_id: tau_proto::AgentPromptId,
        /// Outer turn retained by the successor.
        outer_turn_id: tau_proto::AgentOuterTurnId,
    },
    /// The exact steer committed but its matching dispatch owner did not.
    OwnerNeeded {
        /// Source inference checkpoint that captured model and branch
        /// authority.
        source: tau_proto::AgentInferenceDispatchStarted,
        /// Reserved successor provider prompt.
        successor_agent_prompt_id: tau_proto::AgentPromptId,
        /// Outer turn retained by the successor.
        outer_turn_id: tau_proto::AgentOuterTurnId,
        /// Selected transcript through which the successor must dispatch.
        through: tau_proto::AgentHead,
    },
    /// The active turn's plan or steer is no longer the exact selected head.
    BranchInvalid {
        /// Source inference checkpoint that owns the stranded plan.
        source: tau_proto::AgentInferenceDispatchStarted,
        /// Reserved successor provider prompt.
        successor_agent_prompt_id: tau_proto::AgentPromptId,
        /// Outer turn whose budget remains spent.
        outer_turn_id: tau_proto::AgentOuterTurnId,
    },
}

/// Exact next durable fact needed to close an output-length lineage whose plan
/// branch is dormant after selected-head movement.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OutputLengthDormantRepair {
    /// Append the reserved internal steer beneath the dormant plan response.
    Steer {
        /// Durable source checkpoint that captured dispatch authority.
        source: tau_proto::AgentInferenceDispatchStarted,
        /// Reserved successor provider prompt.
        successor_agent_prompt_id: tau_proto::AgentPromptId,
        /// Outer turn retained by the successor.
        outer_turn_id: tau_proto::AgentOuterTurnId,
        /// Exact dormant plan node that must parent the steer.
        parent: tau_proto::AgentHead,
    },
    /// Append the reserved successor owner beneath the dormant steer.
    Owner {
        /// Durable source checkpoint that captured dispatch authority.
        source: tau_proto::AgentInferenceDispatchStarted,
        /// Reserved successor provider prompt.
        successor_agent_prompt_id: tau_proto::AgentPromptId,
        /// Outer turn retained by the successor.
        outer_turn_id: tau_proto::AgentOuterTurnId,
        /// Exact dormant steer head owned by the successor.
        through: tau_proto::AgentHead,
        /// Exact planned-response parent consumed by the dormant steer.
        plan_parent: tau_proto::AgentHead,
    },
    /// Append one harness failure beneath the dormant steer without
    /// prompt-start.
    Terminal {
        /// Exact reserved successor dispatch owner.
        owner: tau_proto::AgentInferenceDispatchStarted,
        /// Exact dormant steer node that must parent the failure.
        parent: tau_proto::AgentHead,
    },
    /// Append the stamped owed finish beneath the dormant terminal.
    Finish {
        /// Exact open outer turn to settle.
        outer_turn_id: tau_proto::AgentOuterTurnId,
        /// Dormant terminal response node that must parent the finish.
        parent: tau_proto::AgentHead,
    },
}

/// Selected-lineage output-length terminal projected for cold watcher restore.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutputLengthTerminalIncomplete {
    /// Reserved successor prompt that reached the output limit.
    pub agent_prompt_id: tau_proto::AgentPromptId,
    /// Finite provider transport attempt that produced the terminal response.
    pub provider_attempt: tau_proto::ProviderAttempt,
}

/// Validated durable state for one standalone compaction transaction.
#[derive(Clone, Debug, PartialEq)]
struct CompactionTransactionFold {
    /// Immutable wall clock of this transaction's admitted start.
    recorded_at: UnixMicros,
    /// Immutable active-window head from the durable start's publication
    /// parent.
    active_head: AgentHead,
    started: tau_proto::AgentStandaloneCompactionStarted,
    outcome: Option<CompactionTransactionOutcome>,
    /// Durable failure order; absent until a failure commits.
    failure_event_seq: Option<PersistedAgentEventSeq>,
    /// Unclaimed rolling authority. Navigation can retire this irreversibly
    /// without changing the recorded failure or its reserved identities.
    successor_pending: bool,
    checkpoint: Option<tau_proto::AgentInferenceDispatchStarted>,
    /// Canonical capacity or unusable-local-summary rejection awaiting its
    /// separate durable failure fact. Never contains a provisional draft.
    standalone_rejection: Option<tau_proto::ProviderResponseFinished>,
}

/// Durable accounting phase retained for one prompt's latest attempt.
#[derive(Clone, Debug, PartialEq)]
struct StandaloneExecutionAccountingFold {
    /// Initial canonical observation.
    initial: tau_proto::ProviderStandaloneExecutionAccounted,
    /// Whether its sole permitted correction already committed.
    corrected: bool,
}

/// Coherent durable state owned by standalone compaction transactions.
#[derive(Clone, Debug, Default, PartialEq)]
struct StandaloneCompactionTransactions {
    /// Transaction folds keyed by durable transaction identity.
    entries: HashMap<tau_proto::CompactionTransactionId, CompactionTransactionFold>,
    /// Durable insertion order for deterministic recovery projection.
    order: Vec<tau_proto::CompactionTransactionId>,
    /// Latest accounting identity and correction phase per provider prompt.
    accounting: HashMap<tau_proto::AgentPromptId, StandaloneExecutionAccountingFold>,
}

impl std::ops::Deref for StandaloneCompactionTransactions {
    type Target = HashMap<tau_proto::CompactionTransactionId, CompactionTransactionFold>;

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl std::ops::DerefMut for StandaloneCompactionTransactions {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entries
    }
}

/// Terminal-owned eager automatic-compaction authority.
#[derive(Clone, Debug, PartialEq)]
struct AutomaticCompactionDecisionFold {
    decision: tau_proto::AutomaticCompactionDecision,
    cut: tau_proto::AgentHead,
    state: AutomaticCompactionDecisionState,
}

/// Reachable durable lifecycle states for one automatic-compaction decision.
///
/// The durable transition table is:
///
/// | Current state | Durable event | Next state |
/// | --- | --- | --- |
/// | `AwaitingOuterTurnFinish` | `AgentOuterTurnFinished` | `Ready` |
/// | `Ready` | `AgentStandaloneCompactionStarted` | `Claimed` |
/// | `Ready` | pre-start `AgentStandaloneCompactionFailed` | `Closed` |
///
/// No other transition is valid. In particular, outer-turn finish commitment
/// is a lifecycle prerequisite rather than an orthogonal fact: neither a claim
/// nor a pre-start closure validates before it commits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AutomaticCompactionDecisionState {
    /// The canonical terminal committed, but its outer turn has not finished.
    AwaitingOuterTurnFinish,
    /// The outer turn finished and the decision may be claimed or closed.
    Ready,
    /// A standalone compaction transaction claimed the decision.
    Claimed,
    /// A pre-start failure permanently closed the decision.
    Closed,
}

impl AutomaticCompactionDecisionState {
    /// Returns whether the decision remains visible as an awaiting start.
    fn is_awaiting_start(self) -> bool {
        matches!(self, Self::AwaitingOuterTurnFinish | Self::Ready)
    }

    /// Returns whether the owning outer-turn finish committed.
    fn finish_committed(self) -> bool {
        !matches!(self, Self::AwaitingOuterTurnFinish)
    }

    /// Returns whether the decision is ready for its sole terminal transition.
    fn is_ready(self) -> bool {
        matches!(self, Self::Ready)
    }

    /// Returns whether a pre-start failure closed the decision.
    fn is_closed(self) -> bool {
        matches!(self, Self::Closed)
    }

    /// Applies the sole valid outer-turn-finish transition.
    fn commit_finish(&mut self) -> bool {
        if *self != Self::AwaitingOuterTurnFinish {
            return false;
        }
        *self = Self::Ready;
        true
    }

    /// Applies the sole valid transaction-claim transition.
    fn claim(&mut self) -> bool {
        if *self != Self::Ready {
            return false;
        }
        *self = Self::Claimed;
        true
    }

    /// Applies the sole valid pre-start-closure transition.
    fn close(&mut self) -> bool {
        if *self != Self::Ready {
            return false;
        }
        *self = Self::Closed;
        true
    }
}

/// Exactly one terminal compact outcome.
#[derive(Clone, Debug, PartialEq)]
enum CompactionTransactionOutcome {
    Succeeded(tau_proto::AgentCompacted),
    Failed(tau_proto::AgentStandaloneCompactionFailed),
}

/// Folded state for one accepted model-requested compaction.
#[derive(Clone, Debug, PartialEq)]
struct ManualCompactionRequestFold {
    /// Immutable harness-owned acceptance fact.
    requested: tau_proto::AgentManualCompactionRequested,
    /// Exactly one legal lifecycle state.
    state: ManualCompactionRequestState,
}

/// Durable lifecycle of one accepted manual compaction request.
#[derive(Clone, Debug, PartialEq)]
enum ManualCompactionRequestState {
    /// Accepted but not yet claimed.
    Waiting,
    /// Claimed by exactly one standalone transaction.
    Started(tau_proto::CompactionTransactionId),
    /// Consumed by one categorical pre-start failure.
    Failed(tau_proto::AgentManualCompactionRequestFailed),
    /// Consumed by the eligible automatic transaction.
    Satisfied(tau_proto::CompactionTransactionId),
}

/// Folded authority for one committed self-compaction terminal delivery.
#[derive(Clone, Debug, PartialEq)]
struct SelfCompactionDelivery {
    /// Typed request, call, transaction, and outcome correlation.
    terminal: tau_proto::SelfCompactionTerminal,
    /// Exact transcript node whose activation the continuation must cover.
    node_id: NodeId,
}

/// Durable state of an accepted model-requested compaction.
///
/// See `SPEC-compaction-and-context-recovery`.
#[derive(Clone, Debug, PartialEq)]
pub enum ManualCompactionRecovery {
    /// The accepted request has not started or failed.
    Waiting(tau_proto::AgentManualCompactionRequested),
    /// The request has started a durable standalone transaction.
    Started {
        /// Immutable acceptance fact.
        requested: tau_proto::AgentManualCompactionRequested,
        /// Matching transaction.
        started: Box<tau_proto::AgentStandaloneCompactionStarted>,
        /// Durable transaction outcome, when provider work terminated.
        outcome: Option<Box<ManualCompactionOutcome>>,
    },
    /// The request failed before transaction start.
    Failed {
        /// Immutable acceptance fact.
        requested: tau_proto::AgentManualCompactionRequested,
        /// Matching terminal pre-start failure.
        failed: tau_proto::AgentManualCompactionRequestFailed,
    },
}

/// Durable terminal transaction outcome for a model-requested compaction.
#[derive(Clone, Debug, PartialEq)]
pub enum ManualCompactionOutcome {
    /// Compaction committed a replacement boundary.
    Succeeded(tau_proto::AgentCompacted),
    /// Compaction failed; durable history may suppress matching automatic work
    /// without blocking ordinary prompt dispatch.
    Failed(tau_proto::AgentStandaloneCompactionFailed),
}

/// Durable standalone-compaction state reconstructed by the core fold.
#[derive(Clone, Debug, PartialEq)]
pub enum StandaloneCompactionRecovery {
    /// A terminal-owned eager decision is durable but has not started.
    AwaitingAutomaticStart {
        /// Bounded terminal-owned authority.
        decision: tau_proto::AutomaticCompactionDecision,
        /// Exact canonical terminal node selected as the compact cut.
        cut: tau_proto::AgentHead,
        /// Whether the matching outer-turn finish has committed.
        finish_committed: bool,
    },
    /// A start has no terminal outcome and must be repaired as interrupted.
    Interrupted(tau_proto::AgentStandaloneCompactionStarted),
    /// A canonical standalone provider rejection committed before its exact
    /// typed failure and optional retreat plan.
    RejectedAwaitingFailure {
        /// Durable transaction start.
        started: tau_proto::AgentStandaloneCompactionStarted,
        /// Canonical control-only provider rejection.
        response: Box<tau_proto::ProviderResponseFinished>,
    },
    /// The latest transaction failed terminally.
    ///
    /// Harness recovery may use this as nonblocking automatic-suppression
    /// authority; this projection does not itself require dispatch to block.
    Blocked {
        /// Durable terminal failure.
        failed: tau_proto::AgentStandaloneCompactionFailed,
        /// Actual provider prompt reserved by the matching durable start.
        compact_prompt_id: tau_proto::AgentPromptId,
    },
    /// A typed failure pre-minted an exact retreat successor that has not
    /// committed yet.
    AwaitingContextRetreat {
        /// Durable failed transaction.
        failed: tau_proto::AgentStandaloneCompactionFailed,
        /// Exact successor plan authorized by that failure.
        plan: tau_proto::ContextRetreatPlan,
    },
    /// A provisional local summary awaits its uniquely planned same-cut start.
    AwaitingOutputLengthContinuation {
        /// Durable failure holding only the last attempt's provisional output.
        failed: tau_proto::AgentStandaloneCompactionFailed,
        /// Exact original start whose source and owner the successor preserves.
        started: tau_proto::AgentStandaloneCompactionStarted,
        /// Pre-minted successor identities.
        plan: tau_proto::LocalSummaryContinuationPlan,
    },
    /// Success still owes a durable inference-dispatch checkpoint.
    AwaitingCheckpoint {
        /// Successful transaction id.
        transaction_id: tau_proto::CompactionTransactionId,
        /// Immutable compact cut.
        cut: tau_proto::AgentHead,
        /// Exact provider-qualified model captured by the successful start.
        model: tau_proto::ModelId,
        /// Snapshot through which inference remains owed.
        through: tau_proto::AgentHead,
        /// Whether the successful transaction permits automatic rolling.
        automatic: bool,
    },
    /// A checkpoint exists without a matching durable provider terminal
    /// response.
    DispatchUncertain(tau_proto::AgentInferenceDispatchStarted),
}

/// Progress of a durable rolling chain rooted at a rejected inference.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReactiveCompactionProgress {
    /// Reducible provider-closed history remains before the rejected
    /// inference's activation cut.
    NeedsContinuation {
        /// Furthest logical provider-window cut the rolling chain may consume
        /// before inference resumes.
        target_cut: tau_proto::AgentHead,
    },
    /// The latest successful cut reached the end of the logical provider
    /// window preceding the rejected activation, so inference must resume with
    /// the activating input retained.
    ReachedTargetCut,
}

/// Recovery projection for the latest durable inference checkpoint.
#[derive(Clone, Debug, PartialEq)]
pub enum InferenceDispatchRecovery {
    /// A terminal provider response durably completed this snapshot.
    CompletedThrough(tau_proto::AgentHead),
    /// A canonical no-output rejection durably authorized one compaction start,
    /// but no transaction has claimed it yet.
    ContextRecoveryRequired(tau_proto::AgentInferenceDispatchStarted),
    /// Dispatch may have reached the provider but has no durable terminal
    /// response.
    DispatchUncertain(tau_proto::AgentInferenceDispatchStarted),
}

/// Latest durable value for one per-agent metadata key.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentMetadataEntry {
    /// Arbitrary extension-visible CBOR value.
    pub value: tau_proto::CborValue,
    /// Whether this entry is copied to child agents at creation time.
    pub inheritable: bool,
}
fn normalize_display_name(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

impl AgentTree {
    /// Return whether this publisher-scoped operation already committed with
    /// identical text. The index survives history eviction and cold replay.
    pub fn passive_context_matches(
        &self,
        appended: &tau_proto::AgentPassiveContextAppended,
    ) -> Option<bool> {
        self.indexes
            .passive_context_operations
            .get(&(appended.publisher.clone(), appended.operation_id.clone()))
            .map(|(activating, identity)| {
                *activating == appended.inference_activation && appended.matches_identity(identity)
            })
    }

    /// Reconstruct only the provisional response chain for this compact prompt.
    /// A context retreat or any other trigger ends the chain without retaining
    /// generated material from an older original-context prefix.
    #[must_use]
    pub fn local_summary_continuation_responses(
        &self,
        prompt_id: &tau_proto::AgentPromptId,
    ) -> Vec<tau_proto::AssistantResponseBlock> {
        self.local_summary_continuation_steps(prompt_id)
            .into_iter()
            .map(|step| step.response)
            .collect()
    }

    /// Rebuild each continuation with its own durable request admission time.
    #[must_use]
    pub fn local_summary_continuation_steps(
        &self,
        prompt_id: &tau_proto::AgentPromptId,
    ) -> Vec<tau_proto::LocalSummaryContinuationStep> {
        let Some(mut transaction) = self
            .compaction_transactions
            .values()
            .find(|transaction| &transaction.started.compact_prompt_id == prompt_id)
        else {
            return Vec::new();
        };
        let mut responses = Vec::new();
        while let tau_proto::StandaloneCompactionTrigger::AutomaticOutputLengthContinuation {
            failed_transaction_id,
        } = &transaction.started.trigger
        {
            let Some(previous) = self.compaction_transactions.get(failed_transaction_id) else {
                break;
            };
            let Some(CompactionTransactionOutcome::Failed(failed)) = &previous.outcome else {
                break;
            };
            let Some(incomplete) = &failed.incomplete_response else {
                break;
            };
            responses.push(tau_proto::LocalSummaryContinuationStep {
                recorded_at: transaction.recorded_at,
                steer: tau_proto::local_summary_continuation_steer_at(transaction.recorded_at),
                response: tau_proto::AssistantResponseBlock {
                    provider_response_id: incomplete.provider_response_id.clone(),
                    backend: Some(incomplete.backend.clone()),
                    output_items: incomplete.output_items.clone(),
                    usage: incomplete.usage.clone(),
                },
            });
            transaction = previous;
        }
        responses.reverse();
        responses
    }

    /// Keep the first summary request's clock stable across output
    /// continuations.
    #[must_use]
    pub fn summary_request_time(&self, prompt_id: &tau_proto::AgentPromptId) -> Option<UnixMicros> {
        let mut transaction = self
            .compaction_transactions
            .values()
            .find(|transaction| &transaction.started.compact_prompt_id == prompt_id)?;
        while let tau_proto::StandaloneCompactionTrigger::AutomaticOutputLengthContinuation {
            failed_transaction_id,
        } = &transaction.started.trigger
        {
            transaction = self.compaction_transactions.get(failed_transaction_id)?;
        }
        (transaction.recorded_at.get() != 0).then_some(transaction.recorded_at)
    }
    /// Return the immutable provider window captured by a standalone start,
    /// independently of whether that request owes an inference continuation.
    #[must_use]
    pub fn standalone_compaction_active_head(
        &self,
        transaction_id: &tau_proto::CompactionTransactionId,
    ) -> Option<AgentHead> {
        self.compaction_transactions
            .get(transaction_id)
            .map(|transaction| transaction.active_head)
    }

    /// Derive observability for the explicit durable chain ending at `latest`.
    ///
    /// Returns `None` when no decision, start, or terminal with this
    /// transaction identity exists. A returned view includes only the
    /// prefix ending at the requested transaction; later successors do not
    /// rewrite it. Elapsed time runs from the first start through the
    /// latest correlated durable prompt-start, provider response,
    /// accounting/correction, boundary, or checkpoint fact. Preflight and
    /// route failures proven never dispatched contribute known zero cost,
    /// while corrections replace their awaiting initial rather than adding
    /// another attempt.
    ///
    /// This query reads a replay-derived index and cannot affect admission,
    /// recovery, scheduling, or policy.
    #[must_use]
    pub fn compaction_chain_view(
        &self,
        latest: &tau_proto::CompactionTransactionId,
    ) -> Option<crate::CompactionChainView> {
        self.indexes.compaction_chains.derive(latest)
    }

    /// The exact failure still entitled to start a rolling successor, if any.
    #[must_use]
    pub fn pending_compaction_successor(
        &self,
        id: &tau_proto::CompactionTransactionId,
    ) -> Option<&tau_proto::AgentStandaloneCompactionFailed> {
        let transaction = self.compaction_transactions.get(id)?;
        if !transaction.successor_pending {
            return None;
        }
        match transaction.outcome.as_ref()? {
            CompactionTransactionOutcome::Failed(failed) => Some(failed),
            _ => None,
        }
    }

    /// A retreat changes the cut, but still owes the original rejected
    /// prefix and roll-through target on the selected branch.
    fn successor_on_selected_branch(
        &self,
        failed: &tau_proto::AgentStandaloneCompactionFailed,
    ) -> bool {
        let head = self.head.map_or(AgentHead::Root, AgentHead::Node);
        let cut = if let Some(plan) = &failed.context_retreat {
            if !self.is_ancestor_head(plan.roll_through, head) {
                return false;
            }
            plan.cut
        } else if failed.output_length_continuation.is_some() {
            failed.cut
        } else {
            return false;
        };
        self.is_ancestor_head(failed.cut, head)
            && failed
                .resume_through
                .is_none_or(|through| self.is_ancestor_head(through, head))
            && self.active_provider_window_contains(head, cut)
    }

    /// Returns the latest validated standalone transaction's recovery
    /// projection, following `SPEC-compaction-and-context-recovery`.
    #[must_use]
    pub fn standalone_compaction_recovery(&self) -> Option<StandaloneCompactionRecovery> {
        if let Some(decision) = self
            .automatic_compaction_decision_order
            .iter()
            .rev()
            .filter_map(|id| self.automatic_compaction_decisions.get(id))
            .find(|decision| {
                decision.state.is_awaiting_start() && decision.decision.evidence.is_some()
            })
        {
            return Some(StandaloneCompactionRecovery::AwaitingAutomaticStart {
                decision: decision.decision.clone(),
                cut: decision.cut,
                finish_committed: decision.state.finish_committed(),
            });
        }
        let id = self.compaction_transactions.order.last()?;
        let transaction = self.compaction_transactions.get(id)?;
        match (&transaction.outcome, &transaction.checkpoint) {
            (None, _) => transaction.standalone_rejection.clone().map_or_else(
                || {
                    Some(StandaloneCompactionRecovery::Interrupted(
                        transaction.started.clone(),
                    ))
                },
                |response| {
                    Some(StandaloneCompactionRecovery::RejectedAwaitingFailure {
                        started: transaction.started.clone(),
                        response: Box::new(response),
                    })
                },
            ),
            (Some(CompactionTransactionOutcome::Failed(failed)), _) => {
                let pending = self.pending_compaction_successor(id);
                if let Some(plan) = pending.and_then(|failure| failure.context_retreat.clone()) {
                    Some(StandaloneCompactionRecovery::AwaitingContextRetreat {
                        failed: failed.clone(),
                        plan,
                    })
                } else if let Some(plan) =
                    pending.and_then(|failure| failure.output_length_continuation.clone())
                {
                    Some(
                        StandaloneCompactionRecovery::AwaitingOutputLengthContinuation {
                            failed: failed.clone(),
                            started: transaction.started.clone(),
                            plan,
                        },
                    )
                } else {
                    Some(StandaloneCompactionRecovery::Blocked {
                        failed: failed.clone(),
                        compact_prompt_id: transaction.started.compact_prompt_id.clone(),
                    })
                }
            }
            (Some(CompactionTransactionOutcome::Succeeded(_)), None) => {
                transaction.started.resume_through.and_then(|_| {
                    // The owed watermark can precede the replacement, including
                    // on a sibling branch. Recovery must retain the committed
                    // boundary even while the selected head is elsewhere.
                    let boundary = self.nodes.iter().rev().find_map(|node| {
                        matches!(
                            &node.entry,
                            AgentEntry::Compaction { transaction_id, .. } if transaction_id == id
                        )
                        .then_some(tau_proto::AgentHead::Node(node.id))
                    })?;
                    let current = self
                        .head
                        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
                    Some(StandaloneCompactionRecovery::AwaitingCheckpoint {
                        transaction_id: id.clone(),
                        cut: transaction.started.cut,
                        model: transaction.started.model.clone(),
                        through: if self.is_ancestor_head(boundary, current) {
                            current
                        } else {
                            boundary
                        },
                        automatic: matches!(
                            transaction.started.trigger,
                            tau_proto::StandaloneCompactionTrigger::AutomaticPolicy { .. }
                        ),
                    })
                })
            }
            (Some(CompactionTransactionOutcome::Succeeded(_)), Some(checkpoint))
                if self
                    .inference_dispatches
                    .get(&checkpoint.agent_prompt_id)
                    .is_some_and(|dispatch| !dispatch.finished) =>
            {
                Some(StandaloneCompactionRecovery::DispatchUncertain(
                    checkpoint.clone(),
                ))
            }
            (Some(CompactionTransactionOutcome::Succeeded(_)), Some(_)) => None,
        }
    }

    /// Returns recovery progress when the given successful compaction belongs
    /// to a retreat chain rooted at a rejected inference.
    ///
    /// Context-retreat and output-length successors retain their immediately
    /// preceding transaction id, so this follows the validated durable chain
    /// back to its reactive context-overflow origin. Recovery stops when the
    /// latest cut has consumed the history preceding the original activation
    /// cut; the rejected activating input remains in the suffix for inference.
    ///
    /// Returns `None` when the transaction is unknown, unfinished, failed,
    /// checkpointed, not rooted at reactive recovery, or has an invalid durable
    /// predecessor/activation relation.
    #[must_use]
    pub fn reactive_compaction_target(
        &self,
        failed_agent_prompt_id: &tau_proto::AgentPromptId,
    ) -> Option<tau_proto::AgentHead> {
        let activation_cut = self
            .inference_dispatches
            .get(failed_agent_prompt_id)?
            .checkpoint
            .activation_cut;
        let activation_cut = self.closed_provider_prefix_at_or_before(activation_cut);
        Some(
            self.active_provider_window_latest(activation_cut.as_option())
                .map(|(node_id, _)| tau_proto::AgentHead::Node(node_id))
                .or_else(|| {
                    self.active_provider_window_replacement(activation_cut.as_option())
                        .map(|(boundary, _)| boundary)
                        .map(tau_proto::AgentHead::Node)
                })
                .unwrap_or(tau_proto::AgentHead::Root),
        )
    }

    /// Returns the immediately preceding closed transcript cut without crossing
    /// the current logical replacement boundary.
    #[must_use]
    pub fn previous_provider_closed_cut_in_active_window(
        &self,
        active_head: tau_proto::AgentHead,
        rejected_cut: tau_proto::AgentHead,
    ) -> Option<tau_proto::AgentHead> {
        let window = self.active_provider_window(active_head.as_option());
        let rejected = window
            .transcript
            .iter()
            .position(|(node_id, _)| tau_proto::AgentHead::Node(*node_id) == rejected_cut)?;
        window.transcript[..rejected]
            .iter()
            .rev()
            .map(|(node_id, _)| tau_proto::AgentHead::Node(*node_id))
            .find(|candidate| self.closed_provider_prefix_at_or_before(*candidate) == *candidate)
            .or_else(|| {
                self.active_provider_window_replacement(active_head.as_option())
                    .map(|(boundary, _)| tau_proto::AgentHead::Node(boundary))
            })
    }

    #[must_use]
    pub fn reactive_compaction_progress(
        &self,
        transaction_id: &tau_proto::CompactionTransactionId,
    ) -> Option<ReactiveCompactionProgress> {
        let mut transaction = self.compaction_transactions.get(transaction_id)?;
        if !matches!(
            transaction.outcome,
            Some(CompactionTransactionOutcome::Succeeded(_))
        ) || transaction.checkpoint.is_some()
        {
            return None;
        }
        let latest_cut = transaction.started.cut;
        loop {
            match &transaction.started.trigger {
                tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow {
                    failed_agent_prompt_id,
                } => {
                    return self
                        .reactive_compaction_target(failed_agent_prompt_id)
                        .and_then(|target_cut| {
                            self.is_ancestor_head(latest_cut, target_cut).then_some(
                                if latest_cut == target_cut {
                                    ReactiveCompactionProgress::ReachedTargetCut
                                } else {
                                    ReactiveCompactionProgress::NeedsContinuation { target_cut }
                                },
                            )
                        });
                }
                tau_proto::StandaloneCompactionTrigger::AutomaticContextRetreat {
                    roll_through,
                    ..
                } => {
                    return self.is_ancestor_head(latest_cut, *roll_through).then_some(
                        if latest_cut == *roll_through {
                            ReactiveCompactionProgress::ReachedTargetCut
                        } else {
                            ReactiveCompactionProgress::NeedsContinuation {
                                target_cut: *roll_through,
                            }
                        },
                    );
                }
                tau_proto::StandaloneCompactionTrigger::AutomaticOutputLengthContinuation {
                    failed_transaction_id: previous_transaction_id,
                } => {
                    let previous = self.compaction_transactions.get(previous_transaction_id)?;
                    transaction = previous;
                }
                _ => return None,
            }
        }
    }

    /// Returns the rejected inference prompt that owns one reactive compaction
    /// transaction, following every validated retreat or output-length
    /// predecessor.
    ///
    /// This is a replay-derived correlation query. It does not grant recovery,
    /// scheduling, provider-watch, or checkpoint authority.
    #[must_use]
    pub fn reactive_compaction_source_prompt(
        &self,
        transaction_id: &tau_proto::CompactionTransactionId,
    ) -> Option<&tau_proto::AgentPromptId> {
        let mut transaction = self.compaction_transactions.get(transaction_id)?;
        let mut remaining = self.compaction_transactions.len();
        loop {
            if remaining == 0 {
                return None;
            }
            remaining -= 1;
            match &transaction.started.trigger {
                tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow {
                    failed_agent_prompt_id,
                } => return Some(failed_agent_prompt_id),
                tau_proto::StandaloneCompactionTrigger::AutomaticContextRetreat {
                    failed_transaction_id,
                    ..
                }
                | tau_proto::StandaloneCompactionTrigger::AutomaticOutputLengthContinuation {
                    failed_transaction_id,
                } => {
                    transaction = self.compaction_transactions.get(failed_transaction_id)?;
                }
                _ => return None,
            }
        }
    }

    /// Returns the latest unresolved terminal failure for one exact model and
    /// selected branch.
    ///
    /// Unrelated later transactions do not clear this authority. A successful
    /// authorized successor clears the failed transaction and its superseded
    /// failure chain.
    #[must_use]
    pub fn unresolved_standalone_compaction_failure(
        &self,
        model: &tau_proto::ModelId,
        current_head: tau_proto::AgentHead,
    ) -> Option<&tau_proto::AgentStandaloneCompactionFailed> {
        self.compaction_transactions
            .order
            .iter()
            .rev()
            .filter(|id| !self.resolved_compaction_failures.contains(*id))
            .filter_map(|id| {
                let transaction = self.compaction_transactions.get(id)?;
                let CompactionTransactionOutcome::Failed(failed) = transaction.outcome.as_ref()?
                else {
                    return None;
                };
                (transaction.started.model == *model
                    && self.is_ancestor_head(failed.cut, current_head)
                    && failed
                        .resume_through
                        .is_none_or(|resume| self.is_ancestor_head(resume, current_head)))
                .then_some(failed)
            })
            .next()
    }

    /// Return the durable start that owns a standalone transaction's routing
    /// and provider-prompt identity, including after cold replay.
    #[must_use]
    pub fn standalone_compaction_start(
        &self,
        id: &tau_proto::CompactionTransactionId,
    ) -> Option<&tau_proto::AgentStandaloneCompactionStarted> {
        self.compaction_transactions
            .get(id)
            .map(|transaction| &transaction.started)
    }

    /// Whether another unusable-summary-authorized strict-prefix successor fits
    /// this episode's allowance. Derive the count from committed predecessor
    /// links so capacity/length successors and cold replay cannot reset it.
    /// Explicit requests and fresh-terminal retries start a new episode.
    #[must_use]
    pub fn local_summary_unusable_can_retreat(
        &self,
        transaction_id: &tau_proto::CompactionTransactionId,
    ) -> bool {
        let mut id = transaction_id;
        let mut used = 0;
        loop {
            let Some(transaction) = self.compaction_transactions.get(id) else {
                return false;
            };
            let predecessor = match &transaction.started.trigger {
                tau_proto::StandaloneCompactionTrigger::AutomaticContextRetreat {
                    failed_transaction_id,
                    ..
                }
                | tau_proto::StandaloneCompactionTrigger::AutomaticOutputLengthContinuation {
                    failed_transaction_id,
                } => failed_transaction_id,
                _ => return used < tau_proto::LOCAL_SUMMARY_UNUSABLE_MAX_SUCCESSORS,
            };
            let Some(previous) = self.compaction_transactions.get(predecessor) else {
                return false;
            };
            if matches!(&previous.outcome,
                Some(CompactionTransactionOutcome::Failed(failed))
                    if failed.reason == tau_proto::StandaloneCompactionFailureReason::LocalSummaryUnusable
            ) {
                used += 1;
                if used >= tau_proto::LOCAL_SUMMARY_UNUSABLE_MAX_SUCCESSORS {
                    return false;
                }
            }
            id = predecessor;
        }
    }

    /// Only rolling successors inherit ownership; explicit supersession
    /// starts a new episode.
    fn manual_compaction_episode<'a>(
        &'a self,
        mut transaction: &'a CompactionTransactionFold,
    ) -> bool {
        use tau_proto::StandaloneCompactionTrigger as Trigger;
        loop {
            match &transaction.started.trigger {
                Trigger::AutomaticContextRetreat {
                    failed_transaction_id,
                    ..
                }
                | Trigger::AutomaticOutputLengthContinuation {
                    failed_transaction_id,
                } => {
                    transaction = self
                        .compaction_transactions
                        .get(failed_transaction_id)
                        .expect("validated rolling predecessor");
                }
                Trigger::Manual | Trigger::ManualAgentTool { .. } | Trigger::ManualUi { .. } => {
                    return true;
                }
                _ => return false,
            }
        }
    }

    /// Follow only rolling starts validated against the failure's exact plan.
    /// A retired reservation can leave an unused id; an unrelated start or
    /// explicit supersession never inherits this UI intent.
    fn automatic_ui_tip(
        &self,
        id: &tau_proto::CompactionTransactionId,
    ) -> Option<&CompactionTransactionFold> {
        use tau_proto::StandaloneCompactionTrigger as Trigger;
        let mut tip = self.compaction_transactions.get(id)?;
        if self.manual_compaction_episode(tip) {
            return None;
        }
        while let Some(CompactionTransactionOutcome::Failed(failed)) = &tip.outcome {
            let next = failed
                .context_retreat
                .as_ref()
                .map(|plan| &plan.transaction_id)
                .or_else(|| {
                    failed
                        .output_length_continuation
                        .as_ref()
                        .map(|plan| &plan.transaction_id)
                })
                .and_then(|id| self.compaction_transactions.get(id));
            let Some(next) = next else { break };
            match &next.started.trigger {
                Trigger::AutomaticContextRetreat {
                    failed_transaction_id,
                    ..
                }
                | Trigger::AutomaticOutputLengthContinuation {
                    failed_transaction_id,
                } if failed_transaction_id == &failed.transaction_id => tip = next,
                _ => break,
            }
        }
        Some(tip)
    }

    /// A queued UI intent may start only after the automatic episode blocks
    /// or fails without a remaining successor.
    #[must_use]
    pub fn manual_ui_compaction_may_follow_automatic(
        &self,
        id: &tau_proto::CompactionTransactionId,
    ) -> bool {
        self.automatic_ui_tip(id).map_or_else(
            || self.closed_automatic_decision(id),
            |tip| {
                !tip.successor_pending
                    && matches!(tip.outcome, Some(CompactionTransactionOutcome::Failed(_)))
            },
        )
    }

    fn closed_automatic_decision(&self, id: &tau_proto::CompactionTransactionId) -> bool {
        self.automatic_compaction_decisions
            .get(id)
            .is_some_and(|decision| decision.state.is_closed())
    }

    /// Historical journals may already contain a manual start after the
    /// pinned failure, even if a rolling successor ultimately succeeded.
    fn valid_recorded_ui_predecessor(&self, id: &tau_proto::CompactionTransactionId) -> bool {
        self.compaction_transactions.get(id).map_or_else(
            || self.closed_automatic_decision(id),
            |transaction| {
                matches!(
                    transaction.outcome,
                    Some(CompactionTransactionOutcome::Failed(_))
                )
            },
        )
    }

    /// Return the successful automatic boundary that satisfies the pinned UI
    /// intent.
    #[must_use]
    pub fn automatic_compaction_satisfying_ui_request(
        &self,
        id: &tau_proto::CompactionTransactionId,
    ) -> Option<&tau_proto::CompactionTransactionId> {
        let tip = self.automatic_ui_tip(id)?;
        matches!(
            tip.outcome,
            Some(CompactionTransactionOutcome::Succeeded(_))
        )
        .then_some(&tip.started.transaction_id)
    }

    /// Historical journal validation: whether a typed exhausted-transient or
    /// unusable-summary failure has a fresh ordinary inference terminal on
    /// the selected lineage. The optional prompt is the exact terminal
    /// currently being prepared; it must own a newer dispatch. Ingress,
    /// queue polling, and cold replay alone cannot create eligibility.
    /// Current scheduling pauses at final failure; this authority remains
    /// only to accept previously legal journals.
    #[must_use]
    pub fn automatic_compaction_retry_is_ready(
        &self,
        failed: &tau_proto::AgentStandaloneCompactionFailed,
        current_head: tau_proto::AgentHead,
        preparing_terminal: Option<&tau_proto::AgentPromptId>,
    ) -> bool {
        if !matches!(
            failed.reason,
            tau_proto::StandaloneCompactionFailureReason::TransientCompactionExhausted
                | tau_proto::StandaloneCompactionFailureReason::LocalSummaryUnusable
        ) || failed.context_retreat.is_some()
            || failed.output_length_continuation.is_some()
        {
            return false;
        }
        let Some(transaction) = self.compaction_transactions.get(&failed.transaction_id) else {
            return false;
        };
        let Some(failure_seq) = transaction.failure_event_seq else {
            return false;
        };
        self.inference_dispatches
            .iter()
            .any(|(prompt_id, dispatch)| {
                dispatch.durable_event_seq.get() > failure_seq.get()
                    && dispatch.checkpoint.operation == tau_proto::PromptOperation::Inference
                    && dispatch.checkpoint.model == transaction.started.model
                    && self.is_ancestor_head(dispatch.checkpoint.through, current_head)
                    && ((preparing_terminal == Some(prompt_id) && !dispatch.finished)
                        || (dispatch.finished
                            && dispatch
                                .response_node
                                .map(AgentHead::Node)
                                .or(dispatch.cancelled_terminal_head)
                                .is_some_and(|head| self.is_ancestor_head(head, current_head))))
            })
    }

    /// Returns model-requested compaction state in durable acceptance order.
    #[must_use]
    pub fn manual_compaction_recoveries(&self) -> Vec<ManualCompactionRecovery> {
        self.manual_compaction_request_order
            .iter()
            .filter_map(|id| {
                let request = self.manual_compaction_requests.get(id)?;
                if let ManualCompactionRequestState::Failed(failed) = &request.state {
                    return Some(ManualCompactionRecovery::Failed {
                        requested: request.requested.clone(),
                        failed: failed.clone(),
                    });
                }
                if let ManualCompactionRequestState::Started(transaction_id) = &request.state {
                    let transaction = self.compaction_transactions.get(transaction_id)?;
                    return Some(ManualCompactionRecovery::Started {
                        requested: request.requested.clone(),
                        started: Box::new(transaction.started.clone()),
                        outcome: transaction
                            .outcome
                            .as_ref()
                            .filter(|outcome| {
                                !matches!(outcome, CompactionTransactionOutcome::Failed(failed)
                                if self.pending_compaction_successor(&failed.transaction_id).is_some())
                            })
                            .map(|outcome| {
                                Box::new(match outcome {
                                    CompactionTransactionOutcome::Succeeded(compacted) => {
                                        ManualCompactionOutcome::Succeeded(compacted.clone())
                                    }
                                    CompactionTransactionOutcome::Failed(failed) => {
                                        ManualCompactionOutcome::Failed(failed.clone())
                                    }
                                })
                            }),
                    });
                }
                matches!(request.state, ManualCompactionRequestState::Waiting)
                    .then(|| ManualCompactionRecovery::Waiting(request.requested.clone()))
            })
            .collect()
    }

    /// Returns the accepted request for the latest recoverable manual
    /// compaction without materializing the full recovery projection.
    #[must_use]
    pub fn latest_manual_compaction_recovery_request(
        &self,
    ) -> Option<&tau_proto::AgentManualCompactionRequested> {
        self.manual_compaction_request_order
            .iter()
            .rev()
            .find_map(|id| {
                let request = self.manual_compaction_requests.get(id)?;
                match &request.state {
                    ManualCompactionRequestState::Waiting
                    | ManualCompactionRequestState::Failed(_) => Some(&request.requested),
                    ManualCompactionRequestState::Started(transaction_id) => self
                        .compaction_transactions
                        .contains_key(transaction_id)
                        .then_some(&request.requested),
                    ManualCompactionRequestState::Satisfied(_) => None,
                }
            })
    }

    /// Returns every durable manual request, including already satisfied UI
    /// intents, for collision-free request-id allocation.
    #[must_use]
    pub fn manual_compaction_request_count(&self) -> usize {
        self.manual_compaction_request_order.len()
    }

    /// Return the typed terminal already delivered for an accepted
    /// self-compaction request.
    #[must_use]
    pub fn self_compaction_delivery(
        &self,
        request_id: &tau_proto::CompactionRequestId,
    ) -> Option<&tau_proto::SelfCompactionTerminal> {
        self.self_compaction_deliveries
            .get(request_id)
            .map(|delivery| &delivery.terminal)
    }

    /// Return whether a typed self-compaction terminal activation still lacks
    /// an ordinary inference checkpoint covering its exact transcript node.
    #[must_use]
    pub fn self_compaction_delivery_needs_checkpoint(
        &self,
        request_id: &tau_proto::CompactionRequestId,
    ) -> bool {
        let Some(delivery) = self.self_compaction_deliveries.get(request_id) else {
            return false;
        };
        !self.inference_dispatches.values().any(|dispatch| {
            self.is_ancestor_head(
                tau_proto::AgentHead::Node(delivery.node_id),
                dispatch.checkpoint.through,
            )
        })
    }

    /// Returns whether the branch contains the complete tool-results node for a
    /// call.
    #[must_use]
    pub fn has_complete_tool_round_for(&self, head: Option<NodeId>, call_id: &ToolCallId) -> bool {
        self.branch_node_ids_from(head).into_iter().any(|node_id| {
            self.node(node_id).is_some_and(|node| {
                matches!(
                    &node.entry,
                    AgentEntry::ToolResults { items }
                        if items.calls().any(|call| call.id == call_id)
                )
            })
        })
    }

    /// Returns whether `ancestor` is on the path to `descendant`.
    #[must_use]
    pub fn contains_head_ancestry(&self, ancestor: AgentHead, descendant: AgentHead) -> bool {
        self.is_ancestor_head(ancestor, descendant)
    }

    /// Returns the nearest provider-valid closed prefix at or before `cut`.
    ///
    /// Validated transcript branches materialize a complete tool round as one
    /// tool-calling assistant node followed by one whole results node. A cut at
    /// that assistant node would expose calls without their outputs, so it
    /// retreats to the assistant node's parent and keeps the complete round in
    /// the exact suffix. Callers must supply a root or node from this tree; an
    /// unknown node is returned unchanged so durable validation remains the
    /// authority rather than silently substituting another branch.
    #[must_use]
    pub fn closed_provider_prefix_at_or_before(&self, cut: AgentHead) -> AgentHead {
        let AgentHead::Node(node_id) = cut else {
            return cut;
        };
        let Some(node) = self.node(node_id) else {
            return cut;
        };
        let has_tool_call = matches!(
            &node.entry,
            AgentEntry::AssistantResponse { output_items, .. }
                if output_items.calls().next().is_some()
        );
        if has_tool_call {
            node.parent_id.map_or(AgentHead::Root, AgentHead::Node)
        } else {
            cut
        }
    }

    /// Whether selecting this head would strand calls without their results.
    /// An open round still advances its selected branch when the aggregate
    /// arrives, before deferred input can materialize.
    #[must_use]
    pub fn splits_completed_tool_round(&self, head: AgentHead) -> bool {
        matches!(head, AgentHead::Node(id) if !self.pending_tool_rounds.contains_key(&id))
            && self.closed_provider_prefix_at_or_before(head) != head
    }

    /// Returns the closed failed prefix in the selected logical window.
    ///
    /// A consumed prefix is represented only by the active replacement, never
    /// by newer surviving suffix nodes. This normalizes explicit recovery; it
    /// does not clear failures or authorize an automatic retry.
    #[must_use]
    pub fn standalone_compaction_recovery_cut(
        &self,
        failed_cut: AgentHead,
        current_head: AgentHead,
    ) -> Option<AgentHead> {
        if !self.is_ancestor_head(failed_cut, current_head) {
            return None;
        }
        let closed = self.closed_provider_prefix_at_or_before(failed_cut);
        if self.active_provider_window_contains(current_head, closed) {
            return Some(closed);
        }
        let (boundary, _) = self.active_provider_window_replacement(current_head.as_option())?;
        let boundary = AgentHead::Node(boundary);
        self.is_ancestor_head(closed, boundary).then_some(boundary)
    }

    /// Reconstruct the logical provider-visible window ending at `head`.
    ///
    /// Physical ancestry around a suffix-preserving boundary is
    /// `cut < preserved suffix < boundary`, while provider order is
    /// `replacement + preserved suffix`. Each boundary therefore consumes its
    /// cut from the window accumulated immediately before the boundary rather
    /// than slicing physical ancestry directly.
    #[must_use]
    pub fn active_provider_window(&self, head: Option<NodeId>) -> ActiveProviderWindow<'_> {
        let Some(position) = head.and_then(|node_id| self.provider_window_position(node_id)) else {
            return ActiveProviderWindow {
                replacement: None,
                replacement_boundary: None,
                transcript: Vec::new(),
            };
        };
        let replacement = self
            .active_provider_window_replacement(head)
            .map(|(_, replacement)| replacement);
        let mut transcript = Vec::new();
        let mut current = self.provider_window_tail(head);
        let replacement_boundary = position.replacement_boundary.get();
        let start_exclusive = self.provider_window_start_exclusive(replacement_boundary);
        while let Some(node_id) = current {
            if Some(node_id) == start_exclusive {
                break;
            }
            let Some(node) = self.node(node_id) else {
                break;
            };
            transcript.push((node_id, &node.entry));
            current = self
                .provider_window_position(node_id)
                .and_then(|item| item.predecessor.get());
        }
        transcript.reverse();
        ActiveProviderWindow {
            replacement,
            replacement_boundary,
            transcript,
        }
    }

    /// Return the latest surviving transcript occurrence without materializing
    /// the complete active provider window.
    #[must_use]
    pub fn active_provider_window_latest(
        &self,
        head: Option<NodeId>,
    ) -> Option<(NodeId, &AgentEntry)> {
        let node_id = self.provider_window_tail(head)?;
        if Some(node_id)
            == self.provider_window_start_exclusive(
                self.provider_window_position(head?)?
                    .replacement_boundary
                    .get(),
            )
        {
            return None;
        }
        self.node(node_id).map(|node| (node_id, &node.entry))
    }

    /// Return the latest compacted replacement and its boundary without
    /// materializing the surviving transcript.
    #[must_use]
    pub fn active_provider_window_replacement(
        &self,
        head: Option<NodeId>,
    ) -> Option<(NodeId, &[ContextItem])> {
        let boundary = self
            .provider_window_position(head?)?
            .replacement_boundary
            .get()?;
        let AgentEntry::Compaction {
            replacement_window, ..
        } = &self.node(boundary)?.entry
        else {
            return None;
        };
        Some((boundary, replacement_window))
    }

    /// Count surviving transcript occurrences without materializing the active
    /// provider window.
    #[must_use]
    pub fn active_provider_window_transcript_count(&self, head: Option<NodeId>) -> usize {
        let Some(position) = head.and_then(|node_id| self.provider_window_position(node_id)) else {
            return 0;
        };
        let start_exclusive =
            self.provider_window_start_exclusive(position.replacement_boundary.get());
        let mut count = 0;
        let mut current = self.provider_window_tail(head);
        while let Some(node_id) = current {
            if Some(node_id) == start_exclusive {
                break;
            }
            let Some(position) = self.provider_window_position(node_id) else {
                break;
            };
            count += 1;
            current = position.predecessor.get();
        }
        count
    }

    /// Return the successful compaction that owns the active replacement
    /// boundary, when that boundary retains qualified token measurements.
    #[must_use]
    pub fn active_provider_compaction(
        &self,
        head: Option<NodeId>,
    ) -> Option<&tau_proto::AgentCompacted> {
        let boundary = self
            .provider_window_position(head?)
            .and_then(|position| position.replacement_boundary.get())?;
        let AgentEntry::Compaction { transaction_id, .. } = &self.node(boundary)?.entry else {
            return None;
        };
        let transaction = self.compaction_transactions.get(transaction_id)?;
        match transaction.outcome.as_ref()? {
            CompactionTransactionOutcome::Succeeded(compacted) => Some(compacted),
            CompactionTransactionOutcome::Failed(_) => None,
        }
    }

    /// Return whether `cut` names one occurrence in the logical active window
    /// ending at `through`.
    #[must_use]
    pub fn active_provider_window_contains(&self, through: AgentHead, cut: AgentHead) -> bool {
        match cut {
            AgentHead::Root => through.as_option().is_none_or(|head| {
                self.provider_window_position(head)
                    .is_none_or(|position| position.replacement_boundary.get().is_none())
            }),
            AgentHead::Node(node_id) => {
                self.provider_window_contains_node(through.as_option(), node_id)
            }
        }
    }

    /// Returns whether the branch ending at `head` contains an exact user-input
    /// text item.
    #[must_use]
    pub fn has_user_input_text_on_branch(&self, head: Option<NodeId>, text: &str) -> bool {
        self.branch_node_ids_from(head).into_iter().any(|node_id| {
            self.node(node_id).is_some_and(|node| {
                matches!(
                    &node.entry,
                    AgentEntry::UserInput { items, .. }
                        if items.iter().any(|item| matches!(
                            item,
                            ContextItem::Message(message)
                                if message.content.iter().any(|part| matches!(
                                    part,
                                    ContentPart::Text { text: item_text }
                                        | ContentPart::SyntheticCompactionSummary { text: item_text }
                                        | ContentPart::HarnessInternalText { text: item_text, .. }
                                        if item_text == text
                                ))
                        ))
                )
            })
        })
    }

    /// Only the first dispatch checkpoints the transaction. Ordinary retries
    /// and interruption recovery retain that dispatch as their episode root.
    fn episode_compaction_id<'a>(
        &'a self,
        dispatch: &'a InferenceDispatchFold,
    ) -> Option<&'a tau_proto::CompactionTransactionId> {
        dispatch.checkpoint.transaction_id.as_ref().or_else(|| {
            self.inference_dispatches
                .get(&dispatch.retry_episode_id)?
                .checkpoint
                .transaction_id
                .as_ref()
        })
    }

    /// Whether this inference episode resumed a successful compaction whose
    /// accepted replacement grew. The durable transaction link confines this
    /// fact to its own model and execution; unknown historical size is not
    /// growth.
    #[must_use]
    pub fn preceding_compaction_grew(&self, prompt_id: &tau_proto::AgentPromptId) -> bool {
        let Some(dispatch) = self.inference_dispatches.get(prompt_id) else {
            return false;
        };
        let Some(id) = self.episode_compaction_id(dispatch) else {
            return false;
        };
        self.compaction_transactions.get(id).is_some_and(|transaction| {
            matches!(
                &transaction.outcome,
                Some(CompactionTransactionOutcome::Succeeded(compacted))
                    if compacted.model == dispatch.checkpoint.model
                        && compacted.compaction_input_bytes.is_some_and(tau_proto::CompactionInputBytes::grew)
            )
        })
    }

    /// Matches only the failed ordinary input that authorized the successful
    /// compaction behind this episode, including strict-prefix retreats.
    pub fn repeats_oversized_delivery(
        &self,
        prompt: &tau_proto::AgentPromptId,
        digest: [u8; 32],
    ) -> bool {
        let Some(id) = self
            .inference_dispatches
            .get(prompt)
            .and_then(|dispatch| self.episode_compaction_id(dispatch))
        else {
            return false;
        };
        let Some(source) = self.reactive_compaction_source_prompt(id) else {
            return false;
        };
        self.inference_dispatches
            .get(source)
            .is_some_and(|dispatch| {
                dispatch.recovery_disposition
                    == tau_proto::ContextRecoveryDisposition::OversizedDeliveryCompactionPlanned(
                        digest,
                    )
            })
    }

    /// Returns recovery state for the latest durable inference checkpoint.
    #[must_use]
    pub fn inference_dispatch_recovery(&self) -> Option<InferenceDispatchRecovery> {
        let prompt_id = self.inference_dispatch_order.last()?;
        let dispatch = self.inference_dispatches.get(prompt_id)?;
        let checkpoint = &dispatch.checkpoint;
        match (dispatch.finished, &dispatch.recovery_disposition) {
            (
                true,
                tau_proto::ContextRecoveryDisposition::ReactiveCompactionPlanned
                | tau_proto::ContextRecoveryDisposition::OversizedDeliveryCompactionPlanned(_),
            ) => {
                let claimed = self.compaction_transactions.values().any(|transaction| {
                    matches!(
                        &transaction.started.trigger,
                        tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow {
                            failed_agent_prompt_id
                        } if failed_agent_prompt_id == prompt_id
                    )
                });
                if claimed {
                    Some(InferenceDispatchRecovery::CompletedThrough(
                        checkpoint.through,
                    ))
                } else {
                    Some(InferenceDispatchRecovery::ContextRecoveryRequired(
                        checkpoint.clone(),
                    ))
                }
            }
            (
                true,
                tau_proto::ContextRecoveryDisposition::None
                | tau_proto::ContextRecoveryDisposition::CompactionGrowthStopped,
            ) => Some(InferenceDispatchRecovery::CompletedThrough(
                checkpoint.through,
            )),
            (false, _) => Some(InferenceDispatchRecovery::DispatchUncertain(
                checkpoint.clone(),
            )),
        }
    }

    /// Whether this exact checkpoint permits fresh inference after
    /// interruption. A committed compaction is reusable, but output-length
    /// lineage retains its separate recovery boundary even when routed
    /// through compaction.
    #[must_use]
    pub fn inference_checkpoint_allows_interrupted_retry(
        &self,
        checkpoint: &tau_proto::AgentInferenceDispatchStarted,
    ) -> bool {
        self.is_inference_without_output_length_owner(checkpoint)
    }

    /// The checkpoint belongs either to ordinary inference or to the
    /// exact successor of a successful standalone transaction.
    fn is_inference_without_output_length_owner(
        &self,
        checkpoint: &tau_proto::AgentInferenceDispatchStarted,
    ) -> bool {
        checkpoint.operation == tau_proto::PromptOperation::Inference
            && checkpoint.output_length_continuation.is_none()
            && self
                .output_length_lineage_owner(&checkpoint.agent_prompt_id)
                .is_none()
            && checkpoint.transaction_id.as_ref().is_none_or(|id| {
                self.compaction_transactions
                    .get(id)
                    .is_some_and(|transaction| {
                        transaction.checkpoint.as_ref() == Some(checkpoint)
                            && matches!(
                                transaction.outcome,
                                Some(CompactionTransactionOutcome::Succeeded(_))
                            )
                    })
            })
    }

    /// Returns the proven open turn of an interrupted checkpoint, including a
    /// fresh retry checkpoint whose prompt-start fact has not committed yet.
    /// Canonical retries, explicit continuations and closed tool rounds retain
    /// their original turn. A succeeded compaction may also retain its
    /// immediately preceding completed tool round or reactive-overflow source.
    /// These edges require ancestral context rather than an unrelated currently
    /// open turn.
    #[must_use]
    pub fn interrupted_inference_outer_turn(
        &self,
        checkpoint: &tau_proto::AgentInferenceDispatchStarted,
    ) -> Option<tau_proto::AgentOuterTurnId> {
        let mut checkpoints = self
            .inference_dispatch_order
            .iter()
            .rev()
            .skip_while(|id| *id != &checkpoint.agent_prompt_id);
        let current = self.inference_dispatches.get(checkpoints.next()?)?;
        if &current.checkpoint != checkpoint {
            return None;
        }
        let mut checkpoint = checkpoint;
        loop {
            let turn = self
                .prompt_started(&checkpoint.agent_prompt_id)
                .and_then(|started| started.outer_turn_id.clone())
                .unwrap_or_else(|| {
                    tau_proto::AgentOuterTurnId::for_prompt(&checkpoint.agent_prompt_id)
                });
            if self.outer_turn_is_open(&turn) {
                return Some(turn);
            }
            let previous = self.inference_dispatches.get(checkpoints.next()?)?;
            // A later selected occurrence can supply a new cut for either
            // an interrupted retry or an explicit continuation. The first
            // ancestral successor claims the work, regardless of its cut.
            let retry_link = (previous.interrupted_retry
                && self.inference_checkpoint_allows_interrupted_retry(checkpoint))
                || self
                    .provider_retry_source(&checkpoint.agent_prompt_id)
                    .is_some_and(|failed| {
                        failed.agent_prompt_id == previous.checkpoint.agent_prompt_id
                    });
            let reactive = previous.recovery_disposition.plans_compaction();
            let compaction_link = checkpoint.transaction_id.is_some()
                && self.inference_checkpoint_allows_interrupted_retry(checkpoint)
                && previous.finished
                && (previous.provider_stop_reason
                    == Some(tau_proto::ProviderStopReason::ToolCalls)
                    || reactive)
                && previous.response_node.map_or(reactive, |node| {
                    self.is_ancestor_head(AgentHead::Node(node), checkpoint.through)
                });
            let tool_link = previous.finished
                && self.response_continuation_dispatch_is_selected(previous)
                && self.inference_checkpoint_allows_interrupted_retry(&previous.checkpoint)
                && self
                    .completed_tool_round_head(previous)
                    .is_some_and(|head| self.is_ancestor_head(head, checkpoint.through));
            let continuation_link = self.is_response_continuation_successor(previous, checkpoint);
            // Unlike explicit continuation, an activating reminder selects
            // the current role model, which can change before dispatch.
            let challenge_link = self.inference_checkpoint_allows_interrupted_retry(checkpoint)
                && self
                    .selected_status_challenge(previous, checkpoint.through)
                    .is_some();
            // Other direct inference keeps its captured model. A queued manual
            // compaction may take custody after a model switch; its own
            // transaction validates the replacement model and cut.
            let model_matches = previous.checkpoint.model == checkpoint.model
                || self.compaction_resumes_checkpoint(checkpoint, &previous.checkpoint);
            let linked = challenge_link
                || (model_matches
                    && (continuation_link || retry_link || compaction_link || tool_link));
            if !linked || !self.is_ancestor_head(previous.checkpoint.through, checkpoint.through) {
                return None;
            }
            checkpoint = &previous.checkpoint;
        }
    }

    fn compaction_resumes_checkpoint(
        &self,
        checkpoint: &tau_proto::AgentInferenceDispatchStarted,
        previous: &tau_proto::AgentInferenceDispatchStarted,
    ) -> bool {
        self.inference_checkpoint_allows_interrupted_retry(checkpoint)
            && checkpoint
                .transaction_id
                .as_ref()
                .and_then(|id| self.compaction_transactions.get(id))
                .and_then(|transaction| transaction.started.resume_through)
                .is_some_and(|resume| self.is_ancestor_head(previous.through, resume))
    }

    fn is_response_continuation_successor(
        &self,
        previous: &InferenceDispatchFold,
        checkpoint: &tau_proto::AgentInferenceDispatchStarted,
    ) -> bool {
        previous.finished
            && previous.provider_stop_reason == Some(tau_proto::ProviderStopReason::Continue)
            && self.response_continuation_dispatch_is_selected(previous)
            && self.inference_checkpoint_allows_interrupted_retry(checkpoint)
            && previous.response_node.is_some_and(|node| {
                self.is_ancestor_head(AgentHead::Node(node), checkpoint.through)
            })
    }

    /// Returns the last interrupted inference checkpoint while its activation
    /// remains on the selected branch and no successor has claimed it.
    #[must_use]
    pub fn pending_interrupted_inference(
        &self,
    ) -> Option<&tau_proto::AgentInferenceDispatchStarted> {
        let dispatch = self
            .inference_dispatches
            .get(self.inference_dispatch_order.last()?)?;
        (dispatch.interrupted_retry
            && self.is_ancestor_head(
                dispatch.checkpoint.through,
                self.head.map_or(AgentHead::Root, AgentHead::Node),
            ))
        .then_some(&dispatch.checkpoint)
    }

    /// Returns the agent identifier.
    #[must_use]
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Returns the current head node id, if any.
    ///
    /// This is the *write cursor* — where the next append from a
    /// folded event will be parented. To enumerate the tips of every
    /// existing branch, use [`AgentTree::leaves`] instead.
    #[must_use]
    pub fn head(&self) -> Option<NodeId> {
        self.head
    }

    /// Returns the current human-friendly display name, if one was set.
    #[must_use]
    pub fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }

    /// Returns the latest durable initialization replacement without treating
    /// it as compactable transcript history.
    #[must_use]
    pub fn initialization_context(&self) -> Option<&tau_proto::AgentInitializationContextSet> {
        self.initialization_context.as_ref()
    }

    /// Latest version announced to this agent, independent of the provider's
    /// retained context window. Workdir delivery uses the surviving window.
    #[must_use]
    pub fn announced_discovery_versions(&self) -> &HashMap<String, String> {
        &self.indexes.announced_discovery_versions
    }

    /// Discovery receipts still represented by original context occurrences.
    /// Compaction narratives and opaque replacement windows never supply
    /// authority.
    #[must_use]
    pub fn discovery_context_receipts(
        &self,
        head: Option<NodeId>,
    ) -> Vec<&tau_proto::DiscoveryContextDelivery> {
        let injected = self
            .indexes
            .discovery_by_event_seq
            .iter()
            .filter_map(|(seq, delivery)| {
                self.indexes
                    .context_nodes_by_event_seq
                    .get(seq)
                    .map(|node| (*node, delivery))
            })
            .collect::<HashMap<_, _>>();
        let mut receipts = Vec::new();
        for (node, _) in self.active_provider_window(head).transcript {
            if let Some(delivery) = injected.get(&node) {
                receipts.push(*delivery);
            }
        }
        receipts
    }

    /// Whether this original transcript node carries authenticated discovery.
    #[must_use]
    pub fn node_has_discovery_context(&self, node: NodeId) -> bool {
        self.node_discovery_context(node).is_some()
    }

    /// Typed discovery attached to this exact original context occurrence.
    /// Summaries and tag-shaped ordinary text cannot supply a receipt.
    #[must_use]
    pub fn node_discovery_context(
        &self,
        node: NodeId,
    ) -> Option<&tau_proto::DiscoveryContextDelivery> {
        self.indexes
            .discovery_by_event_seq
            .iter()
            .find_map(|(seq, delivery)| {
                (self.indexes.context_nodes_by_event_seq.get(seq) == Some(&node))
                    .then_some(delivery)
            })
    }

    /// Returns latest committed durable metadata entries for this agent.
    #[must_use]
    pub fn metadata(&self) -> &BTreeMap<tau_proto::AgentMetadataKey, AgentMetadataEntry> {
        &self.metadata
    }

    /// Returns metadata entries marked inheritable for child-agent creation.
    #[must_use]
    pub fn inheritable_metadata(
        &self,
    ) -> BTreeMap<tau_proto::AgentMetadataKey, AgentMetadataEntry> {
        self.metadata
            .iter()
            .filter(|(_, entry)| entry.inheritable)
            .map(|(key, entry)| (key.clone(), entry.clone()))
            .collect()
    }

    /// Returns a node by id.
    #[must_use]
    pub fn node(&self, id: NodeId) -> Option<&AgentNode> {
        self.nodes.get(id.get() as usize)
    }

    /// Returns all nodes.
    #[must_use]
    pub fn nodes(&self) -> crate::AgentNodes<'_> {
        crate::AgentNodes(&self.nodes)
    }

    /// Returns the entries along the current branch (root to head).
    #[must_use]
    pub fn current_branch(&self) -> Vec<&AgentEntry> {
        self.branch_from(self.head)
    }

    /// Returns every materialized transcript entry in durable append order,
    /// independent of the currently selected branch.
    pub fn all_entries(&self) -> impl Iterator<Item = &AgentEntry> {
        self.nodes.iter().map(|node| &node.entry)
    }

    /// Recognize an accepted direct-input notice when a watched turn resumes,
    /// including a receipt whose provider placement is still deferred.
    pub fn has_watch_prompt_receipt(&self, watched: &AgentId, id: &AgentMessageId) -> bool {
        self.pending_inference_inputs
            .iter()
            .map(|input| input.entry.as_ref())
            .chain(
                self.pending_context_inputs
                    .iter()
                    .filter_map(|input| input.entry.context()),
            )
            .chain(self.nodes.iter().rev().map(|node| &node.entry))
            .any(|entry| {
                matches!(entry, AgentEntry::AgentMessage {
                kind: AgentMessageKind::WatchPrompt, direction: AgentMessageDirection::Inbound,
                sender_id, message_id, ..
            } if sender_id == watched && message_id == id)
            })
    }

    /// Returns the entries along the branch ending at `head` (root to
    /// `head`). When `head` is `None` or unknown, returns an empty
    /// slice. Use this to assemble a prompt for a *specific*
    /// conversation that may not coincide with the tree's write
    /// cursor — multiple side conversations can interleave their
    /// tree mutations, so `tree.head()` is unreliable for that
    /// purpose.
    #[must_use]
    pub fn branch_from(&self, head: Option<NodeId>) -> Vec<&AgentEntry> {
        self.branch_node_ids_from(head)
            .into_iter()
            .filter_map(|id| self.node(id).map(|node| &node.entry))
            .collect()
    }

    /// Returns foreground tool calls on `head`'s branch that still lack a
    /// terminal provider result.
    ///
    /// Results are ordered by assistant response and by the model's original
    /// tool-call order. Calls that already have a terminal result in a
    /// partially completed parallel round are omitted. Backgrounded tool
    /// calls are out of scope because their foreground is already closed by
    /// a synthetic provider result.
    #[must_use]
    pub fn unresolved_foreground_tool_calls_from(
        &self,
        head: Option<NodeId>,
    ) -> Vec<&ToolCallItem> {
        let mut calls = Vec::new();
        for node_id in self.branch_node_ids_from(head) {
            let Some(round) = self.pending_tool_rounds.get(&node_id) else {
                continue;
            };
            let Some(AgentEntry::AssistantResponse { output_items, .. }) =
                self.node(node_id).map(|node| &node.entry)
            else {
                continue;
            };
            for call_id in &round.call_order {
                if !round.terminal_results.contains_key(call_id)
                    && let Some(call) = output_items.as_slice().iter().find_map(|item| match item {
                        ContextItem::ToolCall(call) if &call.call_id == call_id => Some(call),
                        _ => None,
                    })
                {
                    calls.push(call);
                }
            }
        }
        calls
    }

    /// Returns whether this agent tree has an unfinished foreground provider
    /// tool round on any branch.
    ///
    /// The tree admits at most one such round globally. Runtime dispatch must
    /// remain blocked on every branch until that round terminalizes.
    #[must_use]
    pub fn has_open_foreground_tool_round(&self) -> bool {
        !self.pending_tool_rounds.is_empty()
    }

    /// Returns the declaring assistant node for a call in the open tool round.
    #[must_use]
    pub fn pending_tool_call_round_node_id(&self, call_id: &ToolCallId) -> Option<NodeId> {
        self.tool_call_rounds.get(call_id).copied()
    }

    /// Returns a terminal tool result by call id, including results retained in
    /// an incomplete parallel round that has not materialized its aggregate
    /// transcript node yet.
    #[must_use]
    pub fn pending_terminal_tool_result(&self, call_id: &ToolCallId) -> Option<&ToolResultItem> {
        self.pending_tool_rounds
            .values()
            .find_map(|round| round.terminal_results.get(call_id))
    }

    /// Returns the aggregate node containing a materialized terminal result.
    #[must_use]
    pub fn terminal_tool_result_node_id(&self, call_id: &ToolCallId) -> Option<NodeId> {
        self.terminal_tool_result_nodes.get(call_id).copied()
    }

    /// Returns one materialized terminal result from its exact aggregate node.
    #[must_use]
    pub fn terminal_tool_result_at(
        &self,
        node_id: NodeId,
        call_id: &ToolCallId,
    ) -> Option<&ToolResultItem> {
        let AgentEntry::ToolResults { items } = &self.node(node_id)?.entry else {
            return None;
        };
        items
            .as_slice()
            .iter()
            .find(|item| &item.call_id == call_id)
    }

    /// Returns unfinished calls from the sole open foreground provider round.
    ///
    /// Unlike [`Self::unresolved_foreground_tool_calls_from`], this query is
    /// branch-independent and is intended for cold recovery of the tree-global
    /// round invariant.
    #[must_use]
    pub fn unresolved_foreground_tool_calls(&self) -> Vec<&ToolCallItem> {
        let Some((&assistant_node_id, round)) = self.pending_tool_rounds.iter().next() else {
            return Vec::new();
        };
        let Some(AgentEntry::AssistantResponse { output_items, .. }) =
            self.node(assistant_node_id).map(|node| &node.entry)
        else {
            return Vec::new();
        };
        round
            .call_order
            .iter()
            .filter(|call_id| !round.terminal_results.contains_key(*call_id))
            .filter_map(|call_id| {
                output_items.as_slice().iter().find_map(|item| match item {
                    ContextItem::ToolCall(call) if &call.call_id == call_id => Some(call),
                    _ => None,
                })
            })
            .collect()
    }

    /// Returns backgrounded tool calls on `head`'s branch and any durable
    /// background completion recorded for them.
    ///
    /// The provider-visible placeholder is stored as a `ProviderToolResult`
    /// with [`ToolResultKind::BackgroundPlaceholder`]. The later real outcome
    /// is stored separately as `ToolBackgroundResult` or
    /// `ToolBackgroundError` and does not fold into the prompt tree, so
    /// callers must pass the durable event log alongside the tree. Completed
    /// calls are returned in durable completion-event order; unfinished
    /// placeholders follow in provider-placeholder order.
    #[must_use]
    pub fn background_tool_calls_from<'a>(
        &self,
        head: Option<NodeId>,
        events: impl IntoIterator<Item = &'a PersistedAgentEvent> + Clone,
    ) -> Vec<BackgroundToolCallState> {
        let branch_nodes = self
            .branch_node_ids_from(head)
            .into_iter()
            .collect::<HashSet<_>>();
        let mut branch_calls = HashMap::new();
        for entry in events.clone() {
            let Event::ProviderResponseFinished(response) = &entry.event else {
                continue;
            };
            if !self
                .indexes
                .assistant_response_nodes_by_event_seq
                .get(&entry.seq)
                .copied()
                .is_some_and(|node| branch_nodes.contains(&node))
            {
                continue;
            }
            for (item_index, item) in response.output_items.iter().enumerate() {
                let ContextItem::ToolCall(call) = item else {
                    continue;
                };
                if let Ok(item_index) = u32::try_from(item_index) {
                    branch_calls.insert(
                        tau_proto::ToolCallRef {
                            declaration: entry.observation_id,
                            item_index,
                        },
                        call.call_id.clone(),
                    );
                }
            }
        }
        if branch_calls.is_empty() {
            return Vec::new();
        }

        let mut placeholder_order = Vec::new();
        let mut completion_order = Vec::new();
        let mut completion_order_seen = HashSet::new();
        let mut states = HashMap::new();
        let mut completions = HashMap::new();
        let mut latest_declarations = HashMap::new();
        let mut active_background = HashMap::new();
        let mut terminal_causes = HashMap::new();
        for entry in events {
            match &entry.event {
                Event::ProviderResponseFinished(response) => {
                    for (item_index, item) in response.output_items.iter().enumerate() {
                        let ContextItem::ToolCall(call) = item else {
                            continue;
                        };
                        if let Ok(item_index) = u32::try_from(item_index) {
                            let call_ref = tau_proto::ToolCallRef {
                                declaration: entry.observation_id,
                                item_index,
                            };
                            if branch_calls.get(&call_ref) == Some(&call.call_id) {
                                latest_declarations.insert(call.call_id.clone(), call_ref);
                            }
                        }
                    }
                }
                Event::ProviderToolResult(result) => {
                    if result.kind != ToolResultKind::BackgroundPlaceholder {
                        continue;
                    }
                    let Some(call_ref) = latest_declarations.get(&result.call_id).copied() else {
                        continue;
                    };
                    if states.contains_key(&call_ref) {
                        continue;
                    }
                    active_background.insert(result.call_id.clone(), call_ref);
                    placeholder_order.push(call_ref);
                    let (completion, terminal_observation) = completions
                        .remove(&call_ref)
                        .map_or((None, None), |(completion, terminal)| {
                            (Some(completion), Some(terminal))
                        });
                    states.insert(
                        call_ref,
                        BackgroundToolCallState {
                            placeholder: BackgroundToolPlaceholder {
                                call_id: result.call_id.clone(),
                                tool_name: result.tool_name.clone(),
                                tool_type: result.tool_type,
                                originator: result.originator.clone(),
                            },
                            completion,
                            call_ref: Some(call_ref),
                            terminal_observation,
                            terminal_cause: None,
                        },
                    );
                }
                Event::AgentToolTerminalClassified(classified) => {
                    terminal_causes.insert(
                        (classified.call, classified.terminal),
                        classified.cause.clone(),
                    );
                }
                Event::ToolBackgroundResult(result) => {
                    let Some(call_ref) = active_background.get(&result.call_id).copied() else {
                        continue;
                    };
                    let completion = BackgroundToolCompletion::Result(result.clone());
                    completions.insert(call_ref, (completion.clone(), entry.observation_id));
                    if completion_order_seen.insert(call_ref) {
                        completion_order.push(call_ref);
                    }
                    if let Some(state) = states.get_mut(&call_ref) {
                        state.completion = Some(completion);
                        state.terminal_observation = Some(entry.observation_id);
                    }
                }
                Event::ToolBackgroundError(error) => {
                    let Some(call_ref) = active_background.get(&error.call_id).copied() else {
                        continue;
                    };
                    let completion = BackgroundToolCompletion::Error(error.clone());
                    completions.insert(call_ref, (completion.clone(), entry.observation_id));
                    if completion_order_seen.insert(call_ref) {
                        completion_order.push(call_ref);
                    }
                    if let Some(state) = states.get_mut(&call_ref) {
                        state.completion = Some(completion);
                        state.terminal_observation = Some(entry.observation_id);
                    }
                }
                _ => {}
            }
        }
        for state in states.values_mut() {
            state.terminal_cause = state.call_ref.and_then(|call| {
                state
                    .terminal_observation
                    .and_then(|terminal| terminal_causes.get(&(call, terminal)).cloned())
            });
        }

        let mut ordered = Vec::new();
        for call_ref in completion_order {
            if let Some(state) = states.remove(&call_ref) {
                ordered.push(state);
            }
        }
        for call_ref in placeholder_order {
            if let Some(state) = states.remove(&call_ref) {
                ordered.push(state);
            }
        }
        ordered
    }

    /// Returns background placeholders on `head`'s branch that lack a real
    /// background result or error in the durable event log.
    #[must_use]
    pub fn unresolved_background_tool_calls_from<'a>(
        &self,
        head: Option<NodeId>,
        events: impl IntoIterator<Item = &'a PersistedAgentEvent> + Clone,
    ) -> Vec<BackgroundToolPlaceholder> {
        self.background_tool_calls_from(head, events)
            .into_iter()
            .filter(|state| state.completion.is_none())
            .map(|state| state.placeholder)
            .collect()
    }

    /// Visit the selected branch without materializing a path or thawing
    /// archived transcript payloads during validation.
    fn branch_backwards(&self, head: Option<NodeId>) -> impl Iterator<Item = &AgentNode> {
        std::iter::successors(head.and_then(|id| self.node(id)), |node| {
            node.parent_id.and_then(|id| self.node(id))
        })
    }

    /// Returns node identifiers on the selected branch in root-to-head order.
    #[must_use]
    pub fn branch_node_ids_from(&self, head: Option<NodeId>) -> Vec<NodeId> {
        #[cfg(test)]
        BRANCH_PATH_MATERIALIZATIONS.set(BRANCH_PATH_MATERIALIZATIONS.get() + 1);

        let mut path = Vec::new();
        let mut current = head;
        while let Some(id) = current {
            if let Some(node) = self.nodes.get(id.get() as usize) {
                path.push(id);
                current = node.parent_id;
            } else {
                break;
            }
        }
        path.reverse();
        path
    }

    /// Returns whether `ancestor` is on the branch ending at `descendant`.
    #[must_use]
    pub fn is_ancestor_head(
        &self,
        ancestor: tau_proto::AgentHead,
        descendant: tau_proto::AgentHead,
    ) -> bool {
        match ancestor {
            tau_proto::AgentHead::Root => true,
            tau_proto::AgentHead::Node(ancestor) => {
                if descendant == tau_proto::AgentHead::Node(ancestor) {
                    return self.node(ancestor).is_some();
                }
                let mut current = descendant.as_option();
                while let Some(node_id) = current {
                    let Some(node) = self.node(node_id) else {
                        return false;
                    };
                    if node_id == ancestor {
                        return true;
                    }
                    current = node.parent_id;
                }
                false
            }
        }
    }

    /// Returns the direct children of a node.
    #[must_use]
    pub fn children(&self, id: NodeId) -> Vec<NodeId> {
        self.nodes
            .iter()
            .filter(|n| n.parent_id == Some(id))
            .map(|n| n.id)
            .collect()
    }

    /// Returns the leaves of the tree — every node that has no
    /// children. Each leaf is the tip of one branch the user can
    /// resume by setting the head to it. Order matches insertion
    /// order (NodeId-ascending).
    #[must_use]
    pub fn leaves(&self) -> Vec<NodeId> {
        use std::collections::HashSet;
        let parents: HashSet<NodeId> = self.nodes.iter().filter_map(|n| n.parent_id).collect();
        self.nodes
            .iter()
            .map(|n| n.id)
            .filter(|id| !parents.contains(id))
            .collect()
    }

    fn provider_window_position(&self, node_id: NodeId) -> Option<ProviderWindowPosition> {
        self.indexes
            .provider_window
            .positions
            .get(node_id.get() as usize)
            .copied()
    }

    fn provider_window_tail(&self, head: Option<NodeId>) -> Option<NodeId> {
        let head = head?;
        let position = self.provider_window_position(head)?;
        if matches!(
            self.node(head).map(|node| &node.entry),
            Some(AgentEntry::Compaction { .. })
        ) {
            position.predecessor.get()
        } else {
            Some(head)
        }
    }

    fn provider_window_start_exclusive(
        &self,
        replacement_boundary: Option<NodeId>,
    ) -> Option<NodeId> {
        replacement_boundary
            .and_then(|boundary| self.indexes.provider_window.boundary_anchors.get(&boundary))
            .and_then(|anchor| anchor.start_exclusive.get())
    }

    fn provider_window_chain_contains(
        &self,
        mut current: Option<NodeId>,
        start_exclusive: Option<NodeId>,
        candidate: NodeId,
    ) -> bool {
        while let Some(node_id) = current {
            if Some(node_id) == start_exclusive {
                return false;
            }
            let Some(position) = self.provider_window_position(node_id) else {
                return false;
            };
            if node_id == candidate {
                return true;
            }
            current = position.predecessor.get();
        }
        false
    }

    fn provider_window_contains_node(&self, head: Option<NodeId>, candidate: NodeId) -> bool {
        let Some(position) = head.and_then(|node_id| self.provider_window_position(node_id)) else {
            return false;
        };
        position.replacement_boundary.get() == Some(candidate)
            || self.provider_window_chain_contains(
                self.provider_window_tail(head),
                self.provider_window_start_exclusive(position.replacement_boundary.get()),
                candidate,
            )
    }

    fn append_node_at(&mut self, parent: Option<NodeId>, entry: AgentEntry) -> NodeId {
        let id = NodeId::new(self.nodes.len() as u64);
        let parent_position = parent.and_then(|node_id| self.provider_window_position(node_id));
        let mut predecessor = parent.and_then(|parent| {
            if matches!(
                self.node(parent).map(|node| &node.entry),
                Some(AgentEntry::Compaction { .. })
            ) {
                parent_position.and_then(|position| position.predecessor.get())
            } else {
                Some(parent)
            }
        });
        let mut replacement_boundary =
            parent_position.and_then(|position| position.replacement_boundary.get());
        let mut boundary_anchor = None;
        if let AgentEntry::Compaction { cut, .. } = &entry {
            let previous_start = self.provider_window_start_exclusive(replacement_boundary);
            let start_exclusive = match cut {
                AgentHead::Root => previous_start,
                AgentHead::Node(cut) if replacement_boundary == Some(*cut) => previous_start,
                AgentHead::Node(cut)
                    if self.provider_window_chain_contains(predecessor, previous_start, *cut) =>
                {
                    Some(*cut)
                }
                AgentHead::Node(_) => {
                    predecessor = None;
                    None
                }
            };
            replacement_boundary = Some(id);
            boundary_anchor = Some(ProviderWindowBoundaryAnchor {
                start_exclusive: ProviderWindowNodeId::new(start_exclusive),
            });
        }
        self.nodes.push(AgentNode {
            recorded_at: self.recorded_at_for_event(self.next_event_seq),
            id,
            parent_id: parent,
            entry,
        });
        self.indexes
            .provider_window
            .positions
            .push(ProviderWindowPosition {
                predecessor: ProviderWindowNodeId::new(predecessor),
                replacement_boundary: ProviderWindowNodeId::new(replacement_boundary),
            });
        if let Some(anchor) = boundary_anchor {
            assert!(
                self.indexes
                    .provider_window
                    .boundary_anchors
                    .insert(id, anchor)
                    .is_none(),
                "provider-window boundary indexed more than once"
            );
        }
        self.head = Some(id);
        id
    }

    fn append_context_node_at(
        &mut self,
        parent: Option<NodeId>,
        durable_event_seq: PersistedAgentEventSeq,
        entry: AgentEntry,
        provenance: PromptProvenance,
    ) -> NodeId {
        let node = self.append_node_at(parent, entry);
        self.nodes[node.get() as usize].recorded_at = self.recorded_at_for_event(durable_event_seq);
        assert!(
            self.indexes
                .context_nodes_by_event_seq
                .insert(durable_event_seq, node)
                .is_none(),
            "context occurrence materialized more than once"
        );
        if provenance.anchor {
            self.indexes.prompt_anchors.push(node);
        }
        if provenance.background {
            assert!(
                self.indexes.background_completion_prompt_nodes.insert(node),
                "background completion prompt node indexed more than once"
            );
        }
        node
    }

    /// Resolve an admission clock without inventing time for synthetic history.
    fn recorded_at_for_event(&self, seq: PersistedAgentEventSeq) -> UnixMicros {
        self.indexes
            .recorded_at_by_event_seq
            .get(seq.get() as usize)
            .copied()
            .unwrap_or_default()
    }

    /// Returns the producing model established by canonical prompt or
    /// compaction facts for this node. Missing origin is deliberately not
    /// inferred.
    #[must_use]
    pub fn provider_model_for_node(&self, node: NodeId) -> Option<&tau_proto::ModelId> {
        self.indexes.provider_models_by_node.get(&node)
    }

    /// Return the single node materialized for a durable context occurrence.
    #[must_use]
    pub fn node_for_durable_event_seq(
        &self,
        durable_event_seq: PersistedAgentEventSeq,
    ) -> Option<NodeId> {
        self.indexes
            .context_nodes_by_event_seq
            .get(&durable_event_seq)
            .copied()
    }

    /// Resolve one immutable inbound review occurrence, including inputs whose
    /// provider placement is still deferred. Hidden and compacted nodes remain
    /// retained journal facts; active-context membership grants no authority.
    #[must_use]
    pub fn peer_review_source(
        &self,
        source: &tau_proto::PeerMessageReviewReference,
    ) -> Option<AgentMessageReceived> {
        let entry = self.peer_review_entry(source)?;
        let AgentEntry::AgentMessage {
            direction: AgentMessageDirection::Inbound,
            message_id,
            sender_id,
            sender_session_id: Some(sender_session_id),
            peer_review: Some(tau_proto::PeerMessageReview::Pending { intended_recipient }),
            sender_notice,
            recipient_notice,
            delivery_delay,
            message,
            ..
        } = entry
        else {
            return None;
        };
        Some(AgentMessageReceived {
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            delivery_delay: *delivery_delay,
            message_id: message_id.clone(),
            sender_id: sender_id.clone(),
            sender_session_id: Some(sender_session_id.clone()),
            cli_origin: None,
            recipient_id: intended_recipient.clone(),
            kind: AgentMessageKind::Message,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: sender_notice.clone(),
            recipient_notice: recipient_notice.clone(),
            peer_review: Some(tau_proto::PeerMessageReview::Released {
                source: source.clone(),
            }),
            message: message.clone(),
        })
    }

    /// Whether the worker has received this assignment, including inputs not
    /// yet materialized on a provider branch. A retry never repeats the
    /// assignment.
    pub fn has_route_notice(&self, generation: tau_proto::ObservationId) -> bool {
        self.all_entries()
            .chain(self.pending_context_inputs.iter().filter_map(|p| p.entry.context()))
            .chain(self.pending_inference_inputs.iter().map(|p| p.entry.as_ref()))
            .any(|e| matches!(e, AgentEntry::AgentMessage { kind: AgentMessageKind::RouteAssignment(g), direction: AgentMessageDirection::Inbound, .. } if *g == generation))
    }

    /// Check the generation-specific local copy before retrying a handoff.
    pub fn has_inbound_message(&self, id: &tau_proto::AgentMessageId) -> bool {
        self.all_entries()
            .chain(self.pending_context_inputs.iter().filter_map(|p| p.entry.context()))
            .chain(self.pending_inference_inputs.iter().map(|p| p.entry.as_ref()))
            .any(|e| matches!(e, AgentEntry::AgentMessage { message_id, direction: AgentMessageDirection::Inbound, .. } if message_id == id))
    }

    /// Conservatively retain legacy review endpoints, even if the original
    /// assignment was folded onto another branch or awaits materialization.
    #[must_use]
    pub fn has_worker_review(&self, id: &AgentId) -> bool {
        self.has_legacy_peer_reviews()
            && self
                .all_entries()
                .chain(
                    self.pending_context_inputs
                        .iter()
                        .filter_map(|p| p.entry.context()),
                )
                .chain(
                    self.pending_inference_inputs
                        .iter()
                        .map(|p| p.entry.as_ref()),
                )
                .any(|e| match e {
                    AgentEntry::AgentMessage {
                        peer_review:
                            Some(tau_proto::PeerMessageReview::Pending { intended_recipient }),
                        ..
                    } => intended_recipient == id,
                    AgentEntry::AgentMessage {
                        sender_id,
                        peer_review: Some(tau_proto::PeerMessageReview::Outbound { .. }),
                        ..
                    } => sender_id == id,
                    _ => false,
                })
    }

    /// Whether to expose the legacy decision tools for this journal.
    #[must_use]
    pub fn has_legacy_peer_reviews(&self) -> bool {
        self.indexes.has_legacy_peer_reviews
    }

    /// Whether a retained linked worker receipt already records this release.
    #[must_use]
    pub fn has_peer_review_receipt(&self, source: &tau_proto::PeerMessageReviewReference) -> bool {
        self.indexes.released_peer_reviews.contains(source)
    }

    /// Retrieves a retained occurrence independently of branch selection and
    /// deferred provider placement. The caller must check its typed review
    /// kind.
    #[must_use]
    pub fn peer_review_entry(
        &self,
        source: &tau_proto::PeerMessageReviewReference,
    ) -> Option<&AgentEntry> {
        if source.main_agent_id != self.agent_id {
            return None;
        }
        self.retained_entry(PersistedAgentEventSeq(source.durable_event_seq))
    }

    /// Resolve an accepted occurrence even behind an open tool or inference.
    pub fn retained_entry(&self, seq: PersistedAgentEventSeq) -> Option<&AgentEntry> {
        self.node_for_durable_event_seq(seq)
            .and_then(|node| self.node(node))
            .map(|node| &node.entry)
            .or_else(|| {
                self.pending_context_inputs
                    .iter()
                    .find(|input| input.durable_event_seq == seq)
                    .and_then(|input| input.entry.context())
            })
            .or_else(|| {
                self.pending_inference_inputs
                    .iter()
                    .find(|input| input.durable_event_seq == seq)
                    .map(|input| input.entry.as_ref())
            })
    }

    /// Preserve the first live receipt on a retained review source, including
    /// inputs waiting for native tool closure or inference materialization.
    /// Ordinary and released messages already have publication/wake ownership.
    pub(crate) fn retain_peer_review_receipt(
        &mut self,
        seq: PersistedAgentEventSeq,
        received_at: std::time::Instant,
    ) {
        let entry = if let Some(node) = self.node_for_durable_event_seq(seq) {
            self.nodes
                .get_mut(node.get() as usize)
                .map(|node| &mut node.entry)
        } else if let Some(input) = self
            .pending_context_inputs
            .iter_mut()
            .find(|input| input.durable_event_seq == seq)
        {
            match &mut input.entry {
                PendingToolContextEntry::Context(entry) => Some(entry.as_mut()),
                PendingToolContextEntry::Output(_) => None,
            }
        } else {
            self.pending_inference_inputs
                .iter_mut()
                .find(|input| input.durable_event_seq == seq)
                .map(|input| input.entry.as_mut())
        };
        if let Some(AgentEntry::AgentMessage {
            received_at: receipt,
            peer_review:
                Some(
                    tau_proto::PeerMessageReview::Pending { .. }
                    | tau_proto::PeerMessageReview::Outbound { .. },
                ),
            ..
        }) = entry
        {
            receipt.get_or_insert(received_at);
        }
    }

    /// Returns the first committed decision; retries cannot broaden or replace
    /// it.
    #[must_use]
    pub fn peer_review_decision(
        &self,
        source: &tau_proto::PeerMessageReviewReference,
    ) -> Option<&tau_proto::PeerMessageReviewAction> {
        self.indexes.peer_review_decisions.get(source)
    }

    /// Returns the exact endpoint established by the first outbound acceptance.
    #[must_use]
    pub fn peer_review_sent(
        &self,
        source: &tau_proto::PeerMessageReviewReference,
    ) -> Option<&AgentId> {
        self.indexes
            .sent_peer_reviews
            .get(source)
            .map(|receipt| &receipt.recipient_id)
    }

    /// Whether the first outbound acceptance recorded remote review rather than
    /// delivery.
    #[must_use]
    pub fn peer_review_sent_pending_review(
        &self,
        source: &tau_proto::PeerMessageReviewReference,
    ) -> Option<bool> {
        self.indexes
            .sent_peer_reviews
            .get(source)
            .map(|receipt| receipt.pending_review)
    }

    /// Whether local guidance for this review has already committed.
    #[must_use]
    pub fn has_peer_review_notice(&self, source: &tau_proto::PeerMessageReviewReference) -> bool {
        self.indexes.peer_review_notices.contains(source)
    }

    /// Keeps only worker release and guidance receipts when a tree is retired.
    pub(crate) fn into_peer_review_worker_receipts(
        self,
    ) -> (
        HashSet<tau_proto::PeerMessageReviewReference>,
        HashSet<tau_proto::PeerMessageReviewReference>,
    ) {
        (
            self.indexes.released_peer_reviews,
            self.indexes.peer_review_notices,
        )
    }

    /// Checks only this coordinator's communication permission for an exact
    /// pair.
    #[must_use]
    pub fn peer_review_permits(
        &self,
        local: &AgentId,
        remote_session: &tau_proto::SessionId,
        remote: &AgentId,
        outbound: bool,
    ) -> bool {
        self.indexes.peer_review_permissions.contains(&(
            local.clone(),
            remote_session.clone(),
            remote.clone(),
            outbound,
        ))
    }

    /// Resolves a previously approved bare destination to its first
    /// authenticated endpoint. A later bare send is pinned to that exact
    /// identity, not a wildcard.
    #[must_use]
    pub fn peer_review_bound_main(
        &self,
        local: &AgentId,
        session: &tau_proto::SessionId,
    ) -> Option<&AgentId> {
        let mut resolved = None;
        for (source, receipt) in &self.indexes.sent_peer_reviews {
            let remote = &receipt.recipient_id;
            if let Some(AgentEntry::AgentMessage {
                sender_id,
                peer_review:
                    Some(tau_proto::PeerMessageReview::Outbound {
                        recipient_session_id,
                        recipient: tau_proto::ExternalAgentMessageRecipient::BareEntrypoint,
                        ..
                    }),
                ..
            }) = self.peer_review_entry(source)
                && sender_id == local
                && recipient_session_id == session
                && self.peer_review_permits(local, session, remote, true)
            {
                if resolved.is_some_and(|previous| previous != remote) {
                    return None;
                }
                resolved = Some(remote);
            }
        }
        resolved
    }

    /// Derives permissions from retained originals, never decision-supplied
    /// peers.
    fn fold_peer_review_permission(&mut self, source: &tau_proto::PeerMessageReviewReference) {
        let Some(tau_proto::PeerMessageReviewAction::Approve { allow, .. }) =
            self.indexes.peer_review_decisions.get(source)
        else {
            return;
        };
        if *allow == tau_proto::PeerMessageReviewAllow::Message {
            return;
        }
        let conversation = *allow == tau_proto::PeerMessageReviewAllow::Conversation;
        let Some((local, session, remote, outbound)) = self.peer_review_pair(source, None) else {
            return;
        };
        let (local, session, remote) = (local.clone(), session.clone(), remote.clone());
        self.indexes.peer_review_permissions.insert((
            local.clone(),
            session.clone(),
            remote.clone(),
            outbound,
        ));
        if conversation {
            self.indexes
                .peer_review_permissions
                .insert((local, session, remote, !outbound));
        }
    }

    /// Borrows exact permission identities for folding and its allocation
    /// bound. The supplied endpoint is only the authenticated acceptance
    /// being folded.
    fn peer_review_pair<'a>(
        &'a self,
        source: &tau_proto::PeerMessageReviewReference,
        resolved: Option<&'a AgentId>,
    ) -> Option<(&'a AgentId, &'a tau_proto::SessionId, &'a AgentId, bool)> {
        let AgentEntry::AgentMessage {
            sender_id,
            sender_session_id,
            peer_review,
            ..
        } = self.peer_review_entry(source)?
        else {
            return None;
        };
        match peer_review {
            Some(tau_proto::PeerMessageReview::Pending { intended_recipient }) => Some((
                intended_recipient,
                sender_session_id.as_ref()?,
                sender_id,
                false,
            )),
            Some(tau_proto::PeerMessageReview::Outbound {
                recipient_session_id,
                recipient,
                ..
            }) => {
                let remote = match recipient {
                    tau_proto::ExternalAgentMessageRecipient::Exact(remote) => remote,
                    tau_proto::ExternalAgentMessageRecipient::BareEntrypoint => {
                        resolved.or_else(|| self.peer_review_sent(source))?
                    }
                };
                Some((sender_id, recipient_session_id, remote, true))
            }
            _ => None,
        }
    }

    /// Return the single assistant-response node materialized for a durable
    /// provider-response or accepted exec-final occurrence.
    #[must_use]
    pub fn assistant_response_node_for_durable_event_seq(
        &self,
        durable_event_seq: PersistedAgentEventSeq,
    ) -> Option<NodeId> {
        self.indexes
            .assistant_response_nodes_by_event_seq
            .get(&durable_event_seq)
            .copied()
    }

    /// Returns whether this exact provider-declared tool call belongs to the
    /// selected physical branch. Compaction does not remove original ancestry.
    #[must_use]
    pub fn tool_call_is_on_branch(
        &self,
        call: tau_proto::ToolCallRef,
        head: Option<NodeId>,
    ) -> bool {
        let Some(node_id) = self
            .indexes
            .assistant_response_nodes_by_observation
            .get(&ObservationKey::from(call.declaration))
            .copied()
        else {
            return false;
        };
        let Some(AgentNode {
            entry: AgentEntry::AssistantResponse { output_items, .. },
            ..
        }) = self.node(node_id)
        else {
            return false;
        };
        output_items.call_at(call.item_index as usize).is_some()
            && self.is_ancestor_head(
                AgentHead::Node(node_id),
                head.map_or(AgentHead::Root, AgentHead::Node),
            )
    }

    /// Visible user prompt nodes across all branches, in materialization order.
    pub fn prompt_anchors(&self) -> &[NodeId] {
        &self.indexes.prompt_anchors
    }

    /// Return whether this exact materialized node came from a committed
    /// background-completion prompt event.
    #[must_use]
    pub fn node_has_background_completion_prompt_provenance(&self, node_id: NodeId) -> bool {
        self.indexes
            .background_completion_prompt_nodes
            .contains(&node_id)
    }

    /// Return whether an unresolved marked owner holds an activating prompt
    /// fact.
    #[must_use]
    pub fn marked_inference_has_deferred_prompt_activation(
        &self,
        owner: &tau_proto::AgentPromptId,
    ) -> bool {
        self.pending_inference_inputs.iter().any(|input| {
            &input.owner_prompt_id == owner
                && matches!(
                    input.entry.as_ref(),
                    AgentEntry::UserInput {
                        inference_activation: true,
                        ..
                    }
                )
        })
    }

    /// Folds a slice of durable agent events into a fresh tree.
    ///
    /// Replay is purely positional: NodeIds are assigned by insertion
    /// order, so the same event slice always yields the same tree.
    /// Events that don't directly produce an agent entry (lifecycle
    /// chatter, harness notice, etc.) are ignored.
    ///
    /// # Panics
    ///
    /// Panics if `events` contains a record that violates the same semantic
    /// event or parent invariants enforced by [`crate::AgentStore`] during
    /// durable replay. Store callers should use the fallible replay path
    /// instead of this convenience constructor.
    #[must_use]
    pub fn from_events<'a>(
        agent_id: AgentId,
        events: impl IntoIterator<Item = &'a PersistedAgentEvent>,
    ) -> Self {
        Self::try_from_events(agent_id, events).expect("validated agent events")
    }

    /// Fallibly folds durable agent events into a fresh deterministic tree.
    ///
    /// Returns the first semantic or parent validation error instead of
    /// panicking, allowing recovery classifiers to fail closed on invalid
    /// input.
    pub fn try_from_events<'a>(
        agent_id: AgentId,
        events: impl IntoIterator<Item = &'a PersistedAgentEvent>,
    ) -> Result<Self, AgentEventValidationError> {
        let mut tree = Self {
            agent_id,
            metadata: BTreeMap::new(),
            nodes: crate::Paged::default(),
            indexes: AgentTreeIndexes::default(),
            head: None,
            display_name: None,
            initialization_context: None,
            next_event_seq: PersistedAgentEventSeq::new(0),
            ordinary_inference_generation: InferenceGeneration::default(),
            ordinary_episode: None,
            prompt_starts: BTreeMap::new(),
            provider_retries: provider_retry::ProviderRetryFold::default(),
            outer_turns: OuterTurnState::default(),
            retained_provider_image_bytes: 0,
            pending_tool_rounds: BTreeMap::new(),
            terminal_tool_result_nodes: BTreeMap::new(),
            tool_call_rounds: BTreeMap::new(),
            pending_context_inputs: Vec::new(),
            background_completed_tool_calls: BTreeSet::new(),
            compaction_transactions: StandaloneCompactionTransactions::default(),
            resolved_compaction_failures: HashSet::new(),
            automatic_compaction_decisions: HashMap::new(),
            automatic_compaction_decision_order: Vec::new(),
            manual_compaction_requests: HashMap::new(),
            manual_compaction_request_order: Vec::new(),
            self_compaction_deliveries: HashMap::new(),
            inference_dispatches: BTreeMap::new(),
            inference_dispatch_order: crate::Paged::default(),
            pending_inference_inputs: Vec::new(),
            head_move_generation: HeadMoveGeneration::default(),
        };
        for record in events {
            tree.apply_persisted_record(record)?;
        }
        Ok(tree)
    }

    /// Returns the sequence the next durable event appended to this
    /// agent's log should receive. Maintained incrementally by
    /// `AgentStore::append_agent_event_at`; on replay,
    /// initialised from the highest persisted event sequence.
    #[must_use]
    pub fn next_event_seq(&self) -> PersistedAgentEventSeq {
        self.next_event_seq
    }

    /// A queued UI request may cross materializations only within one retry
    /// episode. Acceptance and rate guards still count each prompt separately.
    #[must_use]
    pub fn matches_ui_compaction_generation(
        &self,
        generation: tau_proto::MaterializedPromptGeneration,
    ) -> bool {
        let current = self.ordinary_inference_generation();
        let first = self
            .ordinary_episode
            .as_ref()
            .map_or(current, |(_, first)| *first);
        (first..=current).contains(&generation)
    }

    /// Returns target-owned ordinary inference progress for manual rate guards.
    #[must_use]
    pub fn ordinary_inference_generation(&self) -> tau_proto::MaterializedPromptGeneration {
        self.ordinary_inference_generation
            .materialized_prompt_generation()
    }

    /// Return the branch checkpoint for any unresolved ordinary inference
    /// owner.
    ///
    /// Standalone-owned continuations also supply fresh provider usage, even
    /// when they do not use deferred-input fold semantics.
    #[must_use]
    pub fn unresolved_inference_through(
        &self,
        prompt_id: &tau_proto::AgentPromptId,
    ) -> Option<AgentHead> {
        self.inference_dispatches
            .get(prompt_id)
            .filter(|dispatch| !dispatch.finished)
            .map(|dispatch| dispatch.checkpoint.through)
    }

    /// Returns the parent for local cancellation before a standalone
    /// successor starts. This grants neither Stale nor deferred input
    /// ownership.
    #[must_use]
    pub fn unstarted_compaction_inference_through(
        &self,
        prompt_id: &tau_proto::AgentPromptId,
    ) -> Option<AgentHead> {
        let dispatch = self.inference_dispatches.get(prompt_id)?;
        let checkpoint = &dispatch.checkpoint;
        (!dispatch.finished
            && checkpoint.transaction_id.is_some()
            && !self.prompt_starts.contains_key(prompt_id)
            && self.is_inference_without_output_length_owner(checkpoint))
        .then_some(checkpoint.through)
    }

    /// Return the exact branch checkpoint for one unresolved V1 inference
    /// owner.
    #[must_use]
    pub fn marked_inference_through(
        &self,
        prompt_id: &tau_proto::AgentPromptId,
    ) -> Option<AgentHead> {
        self.inference_dispatches
            .get(prompt_id)
            .and_then(|dispatch| {
                (!dispatch.finished
                    && dispatch.fold_semantics
                        == AgentJournalFoldSemantics::InferenceDeferredInputV1)
                    .then_some(dispatch.checkpoint.through)
            })
    }

    /// Return the exact unresolved V1 ordinary inference checkpoint.
    #[must_use]
    pub fn marked_inference_checkpoint(
        &self,
        prompt_id: &tau_proto::AgentPromptId,
    ) -> Option<&tau_proto::AgentInferenceDispatchStarted> {
        self.inference_dispatches
            .get(prompt_id)
            .filter(|dispatch| {
                !dispatch.finished
                    && dispatch.fold_semantics
                        == AgentJournalFoldSemantics::InferenceDeferredInputV1
            })
            .map(|dispatch| &dispatch.checkpoint)
    }

    /// Return the unique unresolved V1 ordinary inference checkpoint.
    #[must_use]
    pub fn unresolved_marked_inference_checkpoint(
        &self,
    ) -> Option<&tau_proto::AgentInferenceDispatchStarted> {
        let mut unresolved = self.inference_dispatches.values().filter(|dispatch| {
            !dispatch.finished
                && dispatch.fold_semantics == AgentJournalFoldSemantics::InferenceDeferredInputV1
        });
        let checkpoint = &unresolved.next()?.checkpoint;
        unresolved.next().is_none().then_some(checkpoint)
    }

    /// Bumps the cached next-event sequence after one synthetic or persisted
    /// fold.
    fn advance_next_event_seq(&mut self) {
        self.next_event_seq = self.next_event_seq.next();
    }

    /// Incrementally applies one synthetic event and allocates its next
    /// sequence.
    ///
    /// This convenience path mirrors transcript folding but bypasses
    /// durable-record validation and cannot project raw `message.*` facts.
    /// Tree-folding events are parented at the current `head`; for callers
    /// that need to fold an event onto a *specific* branch (without first
    /// emitting an [`AgentHeadMoved`] to bounce `head` there), use
    /// [`AgentTree::apply_event_at`].
    pub fn apply_event(&mut self, event: &Event) {
        self.apply_event_at(AgentEventParent::InheritHead, event);
    }

    /// Like [`AgentTree::apply_event`] but uses an explicit fold-parent policy.
    ///
    /// This synthetic path allocates and advances one sequence while bypassing
    /// durable-record validation and raw-fact projection.
    ///
    /// [`AgentEventParent::InheritHead`] keeps the current single-cursor
    /// behavior. [`AgentEventParent::Root`] starts a fresh branch at the
    /// transcript root without inheriting the current cursor.
    /// [`AgentEventParent::Under`] folds under a specific existing node.
    ///
    /// Returns the id of the node this event produced, or `None` for
    /// events that don't fold (transient lifecycle chatter, an
    /// [`AgentHeadMoved`], etc.). Callers tracking a per-conversation
    /// branch cursor must advance it only when this returns `Some` —
    /// `tree.head()` is the *global* write cursor, so syncing blindly
    /// to it after a non-folding event would steal whichever other
    /// conversation's node the cursor last visited.
    pub fn apply_event_at(&mut self, parent: AgentEventParent, event: &Event) -> Option<NodeId> {
        let node_id = self.apply_persisted_event_at(
            parent,
            event,
            self.next_event_seq,
            AgentJournalFoldSemantics::CommitOrder,
        );
        self.advance_next_event_seq();
        node_id
    }

    /// Applies one exact durable record through the canonical incremental fold.
    ///
    /// This is the sequence-aware counterpart to [`Self::apply_event_at`].
    /// It validates contiguous journal sequence, handles canonical raw
    /// `message.*` facts, applies ordinary agent events, and advances
    /// [`Self::next_event_seq`] exactly once. Replay and incremental consumers
    /// should use this method instead of discarding
    /// [`PersistedAgentEvent::seq`].
    pub fn apply_persisted_record(
        &mut self,
        record: &PersistedAgentEvent,
    ) -> Result<Option<NodeId>, AgentEventValidationError> {
        self.validate_persisted_record(record)?;
        self.apply_validated_record(record)
    }

    /// Validates one exact durable record and returns a crate-private
    /// capability owning that value and exclusively borrowing the exact tree.
    pub(crate) fn prevalidate_persisted_record(
        &mut self,
        record: PersistedAgentEvent,
    ) -> Result<PrevalidatedPersistedRecord<'_>, AgentEventValidationError> {
        self.validate_persisted_record(&record)?;
        Ok(PrevalidatedPersistedRecord { tree: self, record })
    }

    /// Checks a record without changing the exclusively owned projection.
    pub(crate) fn validate_persisted_record(
        &self,
        record: &PersistedAgentEvent,
    ) -> Result<(), AgentEventValidationError> {
        if record.seq != self.next_event_seq {
            return Err(AgentEventValidationError::new(format!(
                "agent event sequence mismatch: expected {}, got {}",
                self.next_event_seq.get(),
                record.seq.get()
            )));
        }
        if matches!(
            &record.event,
            Event::AgentPromptStarted(_)
                | Event::AgentCompactionArchiveReady(_)
                | Event::AgentOuterTurnStarted(_)
                | Event::AgentOuterTurnFinished(_)
                | Event::AgentExecFinal(_)
                | Event::ProviderAttemptFailed(_)
        ) && record.source.is_some()
        {
            return Err(AgentEventValidationError::new(
                "agent accounting lifecycle facts must be harness-authored source-free records",
            ));
        }
        if record.fold_semantics != AgentJournalFoldSemantics::CommitOrder
            && !matches!(record.event, Event::AgentInferenceDispatchStarted(_))
        {
            return Err(AgentEventValidationError::new(
                "non-checkpoint record carries inference-deferred fold semantics",
            ));
        }
        if record.event.name().category() == &tau_proto::EventCategory::Message {
            if record.parent != AgentEventParent::InheritHead {
                return Err(AgentEventValidationError::new(
                    "raw message fact record has a noncanonical fold parent",
                ));
            }
            let target = record.event.message_agent_target().ok_or_else(|| {
                AgentEventValidationError::new("message category record has no agent target")
            })?;
            if target.as_str() != self.agent_id.as_str() {
                return Err(AgentEventValidationError::new(
                    "raw message fact target does not match agent journal owner",
                ));
            }
        } else {
            self.validate_persisted_event(record)?;
        }
        Ok(())
    }

    /// Applies the exact record proven by a crate-private prevalidation token.
    ///
    /// Token construction enforces sequence, source, parent, fold-shape, and
    /// current-tree semantic invariants. Application advances the exclusively
    /// borrowed tree, so a caller cannot substitute another tree or
    /// record; a token never authorizes a later or merely
    /// sequence-equivalent state.
    pub(crate) fn apply_prevalidated<'tree>(
        validated: PrevalidatedPersistedRecord<'tree>,
    ) -> (&'tree mut Self, Option<NodeId>, PersistedAgentEvent) {
        let node = validated
            .tree
            .apply_validated_record(&validated.record)
            .expect("exclusive prevalidation binds the exact tree and record");
        (validated.tree, node, validated.record)
    }

    /// Applies one record after validation against this exact tree state.
    fn apply_validated_record(
        &mut self,
        record: &PersistedAgentEvent,
    ) -> Result<Option<NodeId>, AgentEventValidationError> {
        if record.seq != self.next_event_seq {
            return Err(AgentEventValidationError::new(format!(
                "agent event sequence mismatch: expected {}, got {}",
                self.next_event_seq.get(),
                record.seq.get()
            )));
        }
        let clocks = &mut self.indexes.recorded_at_by_event_seq;
        // Synthetic events can advance the cursor without a journal clock.
        while clocks.len() < record.seq.get() as usize {
            clocks.push(UnixMicros::default());
        }
        clocks.push(record.recorded_at);
        let node_id = if record.event.name().category() == &tau_proto::EventCategory::Message {
            // Message facts are canonical raw journal records. Their transcript
            // projection is a post-commit consumer and cannot veto the fact.
            tau_proto::project_message_fact_occurrence(
                &record.event,
                record.recorded_at,
                matches!(&record.event,Event::MessageDelivered(m) if m.route_origin.is_some())
                    .then_some(record.seq.get()),
            )
            .and_then(Result::ok)
            .and_then(|projection| {
                if let Event::MessageDelivered(message) = &record.event {
                    self.record_message_acceptance(message, record.seq);
                }
                let item = projection.item?;
                let incoming_notice = match &record.event {
                    Event::MessageDelivered(message) => message
                        .incoming_notice
                        .clone()
                        .map(|notice| (message.publisher_extension_id.clone(), notice)),
                    _ => None,
                };
                let routed = match &record.event {
                    Event::MessageDelivered(m) => m.route_origin.as_deref().and_then(|origin| {
                        tau_proto::ContextMessage::routed_delivery(m)
                            .map(|content| Box::new((*origin, content)))
                    }),
                    _ => None,
                };
                let message_options = match &record.event {
                    Event::MessageDelivered(m) if !m.message_options.is_empty() => m
                        .source_locator
                        .clone()
                        .map(|source| Box::new((source, m.message_options.clone()))),
                    _ => None,
                };
                self.record_context_entry(
                    self.head,
                    AgentEntry::MessageFact {
                        routed,
                        item: Box::new(item),
                        incoming_notice,
                        message_options,
                        durable_event_seq: record.seq,
                    },
                    record.seq,
                    PromptProvenance::default(),
                )
            })
        } else {
            self.apply_persisted_event_at(
                record.parent,
                &record.event,
                record.seq,
                record.fold_semantics,
            )
        };
        if let Event::ProviderResponseFinished(response) = &record.event
            && let Some(node) = self.assistant_response_node_for_durable_event_seq(record.seq)
        {
            self.indexes
                .assistant_response_nodes_by_observation
                .insert(record.observation_id.into(), node);
            for (item_index, item) in response.output_items.iter().enumerate() {
                if let ContextItem::ToolCall(call) = item
                    && let Ok(item_index) = u32::try_from(item_index)
                {
                    let reference = tau_proto::ToolCallRef {
                        declaration: record.observation_id,
                        item_index,
                    };
                    self.indexes
                        .tool_output_calls
                        .insert(call.call_id.clone(), reference);
                    self.indexes.tool_outputs.insert(
                        ToolOutputKey::from(&reference),
                        ToolOutputState {
                            streamed: response
                                .streamed_tool_items
                                .binary_search(&item_index)
                                .is_ok(),
                            ..ToolOutputState::default()
                        },
                    );
                }
            }
        }
        self.indexes
            .compaction_chains
            .observe(record.seq, record.recorded_at, &record.event);
        self.advance_next_event_seq();
        Ok(node_id)
    }

    /// Validate record-local semantics and current-tree append constraints.
    pub(crate) fn validate_persisted_event(
        &self,
        record: &PersistedAgentEvent,
    ) -> Result<(), AgentEventValidationError> {
        self.validate_event_at(record.parent, &record.event)?;
        if !record.fold_semantics.validates(&record.event) {
            return Err(AgentEventValidationError::new(
                "inference-deferred fold semantics require one marked ordinary inference",
            ));
        }
        if record.fold_semantics == AgentJournalFoldSemantics::InferenceDeferredInputV1
            && self.inference_dispatches.values().any(|dispatch| {
                !dispatch.finished
                    && dispatch.fold_semantics
                        == AgentJournalFoldSemantics::InferenceDeferredInputV1
            })
        {
            return Err(AgentEventValidationError::new(
                "overlapping inference-deferred owners are unsupported",
            ));
        }
        match &record.event {
            Event::ProviderAttemptFailed(failed) => {
                if self
                    .inference_dispatches
                    .get(&failed.agent_prompt_id)
                    .is_some_and(|dispatch| {
                        record.parent != AgentEventParent::from_head(dispatch.checkpoint.through)
                    })
                {
                    return Err(AgentEventValidationError::new(
                        "failed inference attempt mismatches its exact dispatch parent",
                    ));
                }
            }
            Event::ProviderResponseFinished(response) => {
                if self
                    .inference_dispatches
                    .get(&response.agent_prompt_id)
                    .is_some_and(|dispatch| {
                        dispatch.fold_semantics
                            == AgentJournalFoldSemantics::InferenceDeferredInputV1
                            && (dispatch.finished
                                || record.parent
                                    != AgentEventParent::from_head(dispatch.checkpoint.through))
                    })
                {
                    return Err(AgentEventValidationError::new(
                        "marked inference response mismatches its exact unresolved owner",
                    ));
                }
            }
            Event::AgentPromptTerminated(terminated) => {
                self.validate_persisted_termination(terminated, record.parent)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Cancellation can retire a pre-delivery compaction successor or an
    /// unclaimed retry without marking either for deferred input.
    fn validate_persisted_termination(
        &self,
        terminated: &tau_proto::AgentPromptTerminated,
        parent: AgentEventParent,
    ) -> Result<(), AgentEventValidationError> {
        let prompt = &terminated.agent_prompt_id;
        let Some(dispatch) = self.inference_dispatches.get(prompt) else {
            return Err(AgentEventValidationError::new(
                "durable prompt termination requires an inference owner",
            ));
        };
        let retry = self.provider_retry_is_unclaimed(prompt);
        if retry
            && terminated.automatic_compaction_decision.is_some()
            && parent != AgentEventParent::from_head(dispatch.checkpoint.through)
        {
            return Err(AgentEventValidationError::new(
                "retry cancellation decision requires the exact checkpoint parent",
            ));
        }
        let cancels_compaction_owner = terminated.automatic_compaction_decision.is_none()
            && (retry
                || self
                    .unstarted_compaction_inference_through(prompt)
                    .is_some())
            && dispatch.checkpoint.transaction_id.is_some()
            && terminated.reason == tau_proto::AgentPromptTerminationReason::Canceled
            && parent == AgentEventParent::from_head(dispatch.checkpoint.through);
        if dispatch.fold_semantics != AgentJournalFoldSemantics::InferenceDeferredInputV1
            && !cancels_compaction_owner
        {
            return Err(AgentEventValidationError::new(
                "durable prompt termination requires a marked ordinary owner or exact post-compaction cancellation",
            ));
        }
        if dispatch.finished && (dispatch.cancelled_terminal_head.is_some() || !retry) {
            return Err(AgentEventValidationError::new(
                "durable prompt termination duplicated a closed owner",
            ));
        }
        Ok(())
    }

    /// Applies one already-validated event with its owning journal sequence.
    ///
    /// This low-level helper does not validate the event or sequence and does
    /// not advance `next_event_seq`; canonical record consumers use
    /// [`Self::apply_persisted_record`].
    fn apply_persisted_event_at(
        &mut self,
        parent: AgentEventParent,
        event: &Event,
        durable_event_seq: PersistedAgentEventSeq,
        fold_semantics: AgentJournalFoldSemantics,
    ) -> Option<NodeId> {
        let selected_before = self.head;
        let preserve_selected =
            self.output_length_append_preserves_selection(parent, event, selected_before);
        let resolved_parent = parent.resolve(self.head);
        let output_length_steer_source = match event {
            Event::AgentPromptSteered(steered)
                if steered.internal_kind
                    == Some(tau_proto::InternalPromptKind::OutputLengthContinuation) =>
            {
                self.active_output_length_plan()
                    .filter(|(_, dispatch)| dispatch.output_length_plan_node == resolved_parent)
                    .map(|(prompt_id, _)| prompt_id.clone())
            }
            _ => None,
        };
        self.retained_provider_image_bytes = self
            .retained_provider_image_bytes
            .saturating_add(durable_event_provider_image_bytes(event));
        self.apply_compaction_control_event(
            event,
            fold_semantics,
            resolved_parent,
            durable_event_seq,
        );
        if let Event::AgentPromptTerminated(terminated) = event
            && let Some(decision) = &terminated.automatic_compaction_decision
        {
            self.automatic_compaction_decision_order
                .push(decision.transaction_id.clone());
            self.automatic_compaction_decisions.insert(
                decision.transaction_id.clone(),
                AutomaticCompactionDecisionFold {
                    decision: decision.clone(),
                    cut: resolved_parent
                        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                    state: AutomaticCompactionDecisionState::AwaitingOuterTurnFinish,
                },
            );
        }
        if self.apply_side_state_event(event) {
            return None;
        }
        let automatic_terminal_node = matches!(
            event,
            Event::ProviderResponseFinished(response)
                if response.automatic_compaction_decision.is_some()
        )
        .then(|| NodeId::new(u64::try_from(self.nodes.len()).expect("agent node count fits u64")));
        let standalone_rejection = matches!(
            event,
            Event::ProviderResponseFinished(response)
                 if response.standalone_rejection_reason().is_some()
                    && self.prompt_starts.get(&response.agent_prompt_id).is_some_and(|started| {
                        started.operation == tau_proto::PromptOperation::StandaloneCompaction
                    })
        );
        let node = (!standalone_rejection)
            .then(|| self.apply_transcript_event(resolved_parent, event, durable_event_seq))
            .flatten();
        if let Some(node_id) = node {
            if let Event::ProviderToolResult(result) = event
                && result.kind == ToolResultKind::Final
                && result.tool_name.as_str() == "exec"
                && result.originator == PromptOriginator::User
                && result.provider_content.is_empty()
            {
                self.outer_turns.foreground_exec_result = Some(node_id);
            }
            if let Event::ProviderResponseFinished(response) = event
                && let Some(decision) = &response.automatic_compaction_decision
            {
                self.automatic_compaction_decision_order
                    .push(decision.transaction_id.clone());
                self.automatic_compaction_decisions.insert(
                    decision.transaction_id.clone(),
                    AutomaticCompactionDecisionFold {
                        decision: decision.clone(),
                        cut: tau_proto::AgentHead::Node(
                            automatic_terminal_node
                                .expect("decision response appends its assistant node first"),
                        ),
                        state: AutomaticCompactionDecisionState::AwaitingOuterTurnFinish,
                    },
                );
            }
            if let Event::ProviderResponseFinished(response) = event
                && let Some(dispatch) = self.inference_dispatches.get_mut(&response.agent_prompt_id)
            {
                dispatch.response_node = Some(node_id);
                dispatch.rearms_output_length =
                    output_length_response_rearms_budget(&dispatch.checkpoint, response);
            }
            match event {
                Event::ProviderResponseFinished(response)
                    if matches!(
                        response.output_length_disposition,
                        tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
                    ) =>
                {
                    if let Some(dispatch) =
                        self.inference_dispatches.get_mut(&response.agent_prompt_id)
                    {
                        dispatch.output_length_plan_node = Some(node_id);
                    }
                }
                Event::AgentPromptSteered(steered)
                    if steered.internal_kind
                        == Some(tau_proto::InternalPromptKind::OutputLengthContinuation) =>
                {
                    if let Some(source_prompt_id) = output_length_steer_source
                        && let Some(dispatch) = self.inference_dispatches.get_mut(&source_prompt_id)
                    {
                        dispatch.output_length_steer_node = Some(node_id);
                    }
                }
                _ => {}
            }
        }
        if let (Some(node_id), Event::AgentPromptSteered(steered)) = (node, event)
            && let Some(terminal) = &steered.self_compaction_terminal
        {
            self.self_compaction_deliveries.insert(
                terminal.request_id.clone(),
                SelfCompactionDelivery {
                    terminal: terminal.clone(),
                    node_id,
                },
            );
        }
        if preserve_selected {
            self.head = selected_before;
        }
        node
    }

    /// Exact off-selected output-length repair and already-dispatched terminal
    /// facts extend their dormant parent without changing branch selection.
    fn output_length_append_preserves_selection(
        &self,
        parent: AgentEventParent,
        event: &Event,
        selected: Option<NodeId>,
    ) -> bool {
        if parent == AgentEventParent::InheritHead {
            return false;
        }
        let parent_head = match parent {
            AgentEventParent::InheritHead => unreachable!("returned above"),
            AgentEventParent::Root => tau_proto::AgentHead::Root,
            AgentEventParent::Under(node) => tau_proto::AgentHead::Node(node),
        };
        let selected_head = selected
            .map(tau_proto::AgentHead::Node)
            .unwrap_or(tau_proto::AgentHead::Root);
        if self.is_ancestor_head(parent_head, selected_head) {
            return false;
        }
        let matches_repair = match (self.output_length_dormant_repair(), event) {
            (
                Some(OutputLengthDormantRepair::Steer {
                    parent: expected, ..
                }),
                Event::AgentPromptSteered(steered),
            ) => {
                expected == parent_head
                    && steered.internal_kind
                        == Some(tau_proto::InternalPromptKind::OutputLengthContinuation)
            }
            (
                Some(OutputLengthDormantRepair::Owner {
                    through: expected, ..
                }),
                Event::AgentInferenceDispatchStarted(owner),
            ) => expected == parent_head && owner.output_length_continuation.is_some(),
            (
                Some(OutputLengthDormantRepair::Terminal {
                    parent: expected, ..
                }),
                Event::ProviderResponseFinished(response),
            ) => {
                expected == parent_head
                    && matches!(
                        response.output_length_disposition,
                        tau_proto::OutputLengthDisposition::ContinuationTerminal {
                            outcome: tau_proto::OutputLengthContinuationOutcome::Failed,
                            ..
                        }
                    )
            }
            (
                Some(OutputLengthDormantRepair::Finish {
                    parent: expected, ..
                }),
                Event::AgentOuterTurnFinished(_),
            ) => expected == parent_head,
            _ => false,
        };
        matches_repair
            || matches!(
                event,
                Event::ProviderResponseFinished(response)
                    if (matches!(
                            response.output_length_disposition,
                            tau_proto::OutputLengthDisposition::ContinuationTerminal { .. }
                        )
                        || response.recovery_disposition.plans_compaction())
                        && self
                            .output_length_lineage_owner_for_prompt(&response.agent_prompt_id)
                            .is_some()
            )
    }

    fn apply_compaction_control_event(
        &mut self,
        event: &Event,
        fold_semantics: AgentJournalFoldSemantics,
        parent: Option<NodeId>,
        durable_event_seq: PersistedAgentEventSeq,
    ) {
        match event {
            Event::AgentManualCompactionRequested(requested) => {
                self.manual_compaction_request_order
                    .push(requested.request_id.clone());
                self.manual_compaction_requests.insert(
                    requested.request_id.clone(),
                    ManualCompactionRequestFold {
                        requested: requested.clone(),
                        state: ManualCompactionRequestState::Waiting,
                    },
                );
            }
            Event::AgentManualCompactionRequestFailed(failed) => {
                if let Some(request) = self.manual_compaction_requests.get_mut(&failed.request_id) {
                    request.state = ManualCompactionRequestState::Failed(failed.clone());
                }
            }
            Event::AgentManualCompactionRequestSatisfied(satisfied) => {
                if let Some(request) = self
                    .manual_compaction_requests
                    .get_mut(&satisfied.request_id)
                {
                    request.state =
                        ManualCompactionRequestState::Satisfied(satisfied.transaction_id.clone());
                }
            }
            Event::AgentStandaloneCompactionStarted(started) => {
                if let Some(id) = self.compaction_transactions.order.last().cloned()
                    && let Some(previous) = self.compaction_transactions.get_mut(&id)
                {
                    previous.successor_pending = false;
                }
                self.compaction_transactions
                    .order
                    .push(started.transaction_id.clone());
                let recorded_at = self.recorded_at_for_event(durable_event_seq);
                self.compaction_transactions.insert(
                    started.transaction_id.clone(),
                    CompactionTransactionFold {
                        recorded_at,
                        active_head: parent.map_or(AgentHead::Root, AgentHead::Node),
                        started: started.clone(),
                        outcome: None,
                        failure_event_seq: None,
                        successor_pending: false,
                        checkpoint: None,
                        standalone_rejection: None,
                    },
                );
                let decision_id = match &started.trigger {
                    tau_proto::StandaloneCompactionTrigger::AutomaticPolicy { decision_id } => {
                        Some(decision_id)
                    }
                    tau_proto::StandaloneCompactionTrigger::AutomaticPreflightFailure {
                        decision_id: Some(decision_id),
                        ..
                    } => Some(decision_id),
                    _ => None,
                };
                if let Some(decision_id) = decision_id
                    && let Some(decision) = self.automatic_compaction_decisions.get_mut(decision_id)
                {
                    let transitioned = decision.state.claim();
                    // ast-grep-ignore: debug-assert-expression-must-not-mutate
                    debug_assert!(transitioned);
                }
                if let tau_proto::StandaloneCompactionTrigger::ManualAgentTool {
                    request_id, ..
                } = &started.trigger
                    && let Some(request) = self.manual_compaction_requests.get_mut(request_id)
                {
                    request.state =
                        ManualCompactionRequestState::Started(started.transaction_id.clone());
                }
                if let tau_proto::StandaloneCompactionTrigger::ManualUi { request_id } =
                    &started.trigger
                    && let Some(request) = self.manual_compaction_requests.get_mut(request_id)
                {
                    request.state =
                        ManualCompactionRequestState::Started(started.transaction_id.clone());
                }
                if let tau_proto::StandaloneCompactionTrigger::AutomaticContextRetreat {
                    failed_transaction_id,
                    ..
                }
                | tau_proto::StandaloneCompactionTrigger::AutomaticOutputLengthContinuation {
                    failed_transaction_id,
                } = &started.trigger
                {
                    for request in self.manual_compaction_requests.values_mut() {
                        if matches!(&request.state, ManualCompactionRequestState::Started(id)
                            if id == failed_transaction_id)
                        {
                            request.state = ManualCompactionRequestState::Started(
                                started.transaction_id.clone(),
                            );
                        }
                    }
                }
            }
            Event::ProviderStandaloneExecutionAccounted(accounted) => {
                self.compaction_transactions.accounting.insert(
                    accounted.agent_prompt_id.clone(),
                    StandaloneExecutionAccountingFold {
                        initial: accounted.clone(),
                        corrected: false,
                    },
                );
            }
            Event::ProviderStandaloneExecutionAccountingCorrected(corrected) => {
                if let Some(fold) = self
                    .compaction_transactions
                    .accounting
                    .get_mut(&corrected.agent_prompt_id)
                {
                    fold.corrected = true;
                }
            }
            Event::AgentStandaloneCompactionFailed(failed) => {
                let pending = self.successor_on_selected_branch(failed);
                if let Some(transaction) =
                    self.compaction_transactions.get_mut(&failed.transaction_id)
                {
                    transaction.outcome =
                        Some(CompactionTransactionOutcome::Failed(failed.clone()));
                    transaction.failure_event_seq = Some(durable_event_seq);
                    transaction.successor_pending = pending;
                } else if let Some(decision) = self
                    .automatic_compaction_decisions
                    .get_mut(&failed.transaction_id)
                {
                    let transitioned = decision.state.close();
                    // ast-grep-ignore: debug-assert-expression-must-not-mutate
                    debug_assert!(transitioned);
                }
            }
            Event::AgentCompacted(compacted) => {
                let Some(transaction) = self
                    .compaction_transactions
                    .get_mut(&compacted.transaction_id)
                else {
                    return;
                };
                transaction.outcome =
                    Some(CompactionTransactionOutcome::Succeeded(compacted.clone()));
                let mut superseded = transaction.started.supersedes.clone();
                let clear_matching = superseded.as_ref().map(|_| {
                    (
                        transaction.started.model.clone(),
                        transaction
                            .started
                            .resume_through
                            .unwrap_or(transaction.started.cut),
                    )
                });
                while let Some(failed_id) = superseded {
                    if !self.resolved_compaction_failures.insert(failed_id.clone()) {
                        break;
                    }
                    superseded = self
                        .compaction_transactions
                        .get(&failed_id)
                        .and_then(|failed| failed.started.supersedes.clone());
                }
                if let Some((model, through)) = clear_matching {
                    while let Some(failed_id) = self
                        .unresolved_standalone_compaction_failure(&model, through)
                        .map(|failed| failed.transaction_id.clone())
                    {
                        self.resolved_compaction_failures.insert(failed_id);
                    }
                }
            }
            Event::AgentInferenceDispatchStarted(checkpoint) => {
                let predecessor = self.pending_interrupted_inference().filter(|previous| {
                    previous.model == checkpoint.model
                        && previous.operation == checkpoint.operation
                        && previous.activation_cut == checkpoint.activation_cut
                        && previous.output_length_continuation
                            == checkpoint.output_length_continuation
                        && checkpoint.transaction_id.is_none()
                        && self.is_ancestor_head(previous.through, checkpoint.through)
                });
                let lineage_prompt = predecessor.map_or(&checkpoint.agent_prompt_id, |previous| {
                    &previous.agent_prompt_id
                });
                let retry_episode_id = self.provider_episode_id(lineage_prompt).clone();
                let retry_failure_source = self
                    .provider_retry_state(lineage_prompt)
                    .map(|failed| failed.agent_prompt_id.clone());
                let output_length_owner_index = self.output_length_owner_index(checkpoint);
                self.inference_dispatch_order
                    .push(checkpoint.agent_prompt_id.clone());
                self.inference_dispatches.insert(
                    checkpoint.agent_prompt_id.clone(),
                    InferenceDispatchFold {
                        checkpoint: checkpoint.clone(),
                        durable_event_seq,
                        fold_semantics,
                        head_move_generation: self.head_move_generation,
                        finished: false,
                        interrupted_retry: false,
                        retry_terminal_head: None,
                        retry_episode_id,
                        retry_failure_source,
                        output_length_owner_index,
                        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
                        output_length_disposition: tau_proto::OutputLengthDisposition::None,
                        provider_attempt: None,
                        provider_stop_reason: None,
                        final_status_challenged: false,
                        provider_input_tokens: None,
                        rearms_output_length: false,
                        output_length_plan_node: None,
                        output_length_steer_node: None,
                        response_node: None,
                        cancelled_terminal_head: None,
                    },
                );
                if let Some(transaction_id) = &checkpoint.transaction_id
                    && let Some(transaction) = self.compaction_transactions.get_mut(transaction_id)
                {
                    transaction.checkpoint = Some(checkpoint.clone());
                }
            }
            Event::AgentPromptStarted(started) => {
                self.prompt_starts
                    .insert(started.agent_prompt_id.clone(), started.clone());
                if started.operation == tau_proto::PromptOperation::Inference {
                    self.ordinary_inference_generation =
                        self.ordinary_inference_generation.saturating_next();
                    let episode = self.provider_episode_id(&started.agent_prompt_id);
                    if self
                        .ordinary_episode
                        .as_ref()
                        .is_none_or(|(id, _)| id != episode)
                    {
                        self.ordinary_episode =
                            Some((episode.clone(), self.ordinary_inference_generation()));
                    }
                }
            }
            Event::ProviderResponseFinished(response) => {
                if let Some(dispatch) = self.inference_dispatches.get_mut(&response.agent_prompt_id)
                {
                    dispatch.finished = true;
                    dispatch.interrupted_retry = response.interrupted_retry;
                    dispatch.recovery_disposition = response.recovery_disposition;
                    dispatch.output_length_disposition = response.output_length_disposition.clone();
                    dispatch.provider_attempt = Some(response.provider_attempt);
                    dispatch.provider_stop_reason = Some(response.stop_reason);
                    dispatch.final_status_challenged = response.final_status_disposition
                        == tau_proto::FinalStatusDisposition::Challenged;
                    dispatch.provider_input_tokens = response.usage.as_ref().and_then(|usage| {
                        (usage.prompt_sent_tokens > 0)
                            .then(|| tau_proto::TokenCount::new(usage.prompt_sent_tokens))
                    });
                }
                let episode_id = self.provider_episode_id(&response.agent_prompt_id).clone();
                for transaction in self.compaction_transactions.values_mut() {
                    if transaction.started.compact_prompt_id == episode_id
                        && response.standalone_rejection_reason().is_some()
                    {
                        transaction.standalone_rejection = Some(response.clone());
                    }
                }
            }
            Event::ProviderAttemptFailed(failed) => {
                if let Some(dispatch) = self.inference_dispatches.get_mut(&failed.agent_prompt_id) {
                    dispatch.finished = true;
                }
                self.provider_retries.sources.insert(
                    failed.retry.successor_agent_prompt_id.clone(),
                    failed.agent_prompt_id.clone(),
                );
                self.provider_retries
                    .failures
                    .insert(failed.agent_prompt_id.clone(), failed.clone());
            }
            Event::AgentPromptTerminated(terminated) => {
                if let Some(dispatch) = self
                    .inference_dispatches
                    .get_mut(&terminated.agent_prompt_id)
                {
                    dispatch.finished = true;
                    dispatch.cancelled_terminal_head =
                        Some(parent.map_or(AgentHead::Root, AgentHead::Node));
                }
            }
            _ => {}
        }
    }

    fn apply_side_state_event(&mut self, event: &Event) -> bool {
        match event {
            Event::PeerMessageReviewUpdated(update) => {
                match &update.action {
                    tau_proto::PeerMessageReviewAction::Sent {
                        recipient_id,
                        pending_review,
                    } => {
                        self.indexes
                            .sent_peer_reviews
                            .entry(update.source.clone())
                            .or_insert_with(|| OutboundReviewReceipt {
                                recipient_id: recipient_id.clone(),
                                pending_review: *pending_review,
                            });
                    }
                    decision => {
                        self.indexes
                            .peer_review_decisions
                            .entry(update.source.clone())
                            .or_insert_with(|| decision.clone());
                    }
                }
                self.fold_peer_review_permission(&update.source);
            }
            Event::AgentStarted(started) => self.apply_agent_started(started),
            Event::AgentUserInteractionRecorded(_) => {}
            Event::AgentOuterTurnStarted(started) => {
                self.outer_turns.by_id.insert(
                    started.outer_turn_id.clone(),
                    OuterTurnFold {
                        activation: match started.activation {
                            tau_proto::AgentOuterTurnActivation::Journal { occurrence } => {
                                occurrence.as_option()
                            }
                            tau_proto::AgentOuterTurnActivation::External { .. } => None,
                        },
                        session_id: started.session_id.clone(),
                        finished: false,
                        runtime_id: started.runtime_id.clone(),
                    },
                );
                self.outer_turns.active = Some(started.outer_turn_id.clone());
            }
            Event::AgentOuterTurnFinished(finished) => {
                if let Some(turn) = self.outer_turns.by_id.get_mut(&finished.outer_turn_id) {
                    turn.finished = true;
                }
                if let Some(id) = &finished.automatic_compaction_decision
                    && let Some(decision) = self.automatic_compaction_decisions.get_mut(id)
                {
                    let transitioned = decision.state.commit_finish();
                    // ast-grep-ignore: debug-assert-expression-must-not-mutate
                    debug_assert!(transitioned);
                }
                self.outer_turns.active = None;
                self.outer_turns.exec_final_finish_owed = None;
            }
            Event::AgentDisplayNameSet(name) => self.update_display_name(&name.display_name),
            Event::AgentInitializationContextSet(context) => {
                self.initialization_context = Some(context.clone());
            }
            Event::AgentMetadataSet(set) => {
                self.metadata.insert(
                    set.key.clone(),
                    AgentMetadataEntry {
                        value: set.value.clone(),
                        inheritable: set.inheritable,
                    },
                );
            }
            Event::AgentMetadataUnset(unset) => {
                self.metadata.remove(&unset.key);
            }
            Event::AgentHeadMoved(moved) => self.apply_head_moved(moved),
            Event::ToolRequest(_)
            | Event::ToolStarted(_)
            | Event::ToolRejected(_)
            | Event::ToolResult(_)
            | Event::ToolError(_) => {}
            Event::ToolBackgroundResult(result) => {
                self.background_completed_tool_calls
                    .insert(result.call_id.clone());
                return false;
            }
            Event::ToolBackgroundError(error) => {
                self.background_completed_tool_calls
                    .insert(error.call_id.clone());
                return false;
            }
            _ => return false,
        }
        true
    }

    fn apply_agent_started(&mut self, started: &tau_proto::AgentStarted) {
        if let Some(display_name) = started.display_name.as_deref() {
            self.update_display_name(display_name);
        }
        for item in &started.metadata {
            self.metadata.insert(
                item.key.clone(),
                AgentMetadataEntry {
                    value: item.value.clone(),
                    inheritable: item.inheritable,
                },
            );
        }
    }

    fn update_display_name(&mut self, display_name: &str) {
        if let Some(display_name) = normalize_display_name(Some(display_name)) {
            self.display_name = Some(display_name);
        }
    }

    fn apply_head_moved(&mut self, moved: &AgentHeadMoved) {
        if moved.agent_id == self.agent_id && self.validate_head_moved(moved).is_ok() {
            self.head = moved.head.as_option();
            if let Some(id) = self.compaction_transactions.order.last()
                && let Some(failed) = self.pending_compaction_successor(id)
                && !self.successor_on_selected_branch(failed)
            {
                let id = id.clone();
                self.compaction_transactions
                    .get_mut(&id)
                    .expect("known failure")
                    .successor_pending = false;
            }
            self.head_move_generation = self.head_move_generation.saturating_next();
        }
    }

    fn apply_transcript_event(
        &mut self,
        parent: Option<NodeId>,
        event: &Event,
        durable_event_seq: PersistedAgentEventSeq,
    ) -> Option<NodeId> {
        match event {
            Event::AgentPassiveContextAppended(appended) => {
                self.indexes.passive_context_operations.insert(
                    (appended.publisher.clone(), appended.operation_id.clone()),
                    (appended.inference_activation, appended.operation_identity()),
                );
                // The journal retains the original idempotency bytes. Only the
                // admitted projection gains time, so retries compare unchanged
                // content.
                self.record_context_entry(
                    parent,
                    Self::user_text_input_entry(
                        appended.context_text_at(self.recorded_at_for_event(durable_event_seq)),
                        &[],
                        None,
                        None,
                        false,
                        appended.inference_activation,
                    ),
                    durable_event_seq,
                    PromptProvenance::default(),
                )
            }
            Event::AgentPromptSubmitted(prompt) => self.record_context_entry(
                parent,
                Self::user_text_input_entry(
                    prompt.text.clone(),
                    &prompt.trusted_internal_spans,
                    Some(prompt.submission_source.clone()),
                    prompt.internal_content.as_ref(),
                    prompt.delayed,
                    prompt.inference_activation,
                ),
                durable_event_seq,
                PromptProvenance::from_event(&self.agent_id, event),
            ),
            Event::AgentUserMessageInjected(injected) => {
                if let Some(delivery) = &injected.discovery_context {
                    self.indexes.announced_discovery_versions.extend(
                        delivery
                            .items
                            .iter()
                            .map(|item| (item.identity.clone(), item.version.clone())),
                    );
                    self.indexes
                        .discovery_by_event_seq
                        .insert(durable_event_seq, delivery.clone());
                }
                self.record_context_entry(
                    parent,
                    injected.discovery_context.as_ref().map_or_else(
                        || {
                            Self::user_text_input_entry(
                                injected.text.clone(),
                                &[],
                                None,
                                None,
                                false,
                                injected.inference_activation,
                            )
                        },
                        |delivery| AgentEntry::UserInput {
                            items: delivery
                                .described_envelopes_at(
                                    self.recorded_at_for_event(durable_event_seq),
                                )
                                .into_iter()
                                .map(
                                    |tau_proto::RenderedDiscoveryEnvelope {
                                         authority,
                                         text,
                                         ..
                                     }| {
                                        ContextItem::Message(MessageItem {
                                            provider_content: Vec::new(),
                                            role: authority.into(),
                                            content: vec![ContentPart::Text { text }],
                                            phase: None,
                                            responses_raw_json: None,
                                        })
                                    },
                                )
                                .collect(),
                            submission_source: None,
                            delayed: false,
                            inference_activation: false,
                        },
                    ),
                    durable_event_seq,
                    PromptProvenance::default(),
                )
            }
            Event::AgentPromptSteered(steered) => self.record_context_entry(
                parent,
                Self::user_text_input_entry(
                    steered.text.clone(),
                    &steered.trusted_internal_spans,
                    Some(steered.submission_source.clone()),
                    steered.internal_content.as_ref(),
                    steered.delayed,
                    steered.inference_activation,
                ),
                durable_event_seq,
                PromptProvenance::from_event(&self.agent_id, event),
            ),
            Event::AgentCompactionTriggered(triggered) => Some(self.append_node_at(
                parent,
                AgentEntry::CompactionTrigger {
                    resume_inference: triggered.resume_inference,
                },
            )),
            Event::AgentCompacted(compacted) => {
                let node = self.append_node_at(
                    parent,
                    AgentEntry::Compaction {
                        replacement_window: compacted.replacement_window.clone(),
                        transaction_id: compacted.transaction_id.clone(),
                        cut: compacted.cut,
                        suffix_end: compacted.suffix_end,
                    },
                );
                self.indexes
                    .provider_models_by_node
                    .insert(node, compacted.model.clone());
                Some(node)
            }
            Event::AgentMessageSent(message) => self
                .agent_message_entry_from_sent(message, durable_event_seq)
                .and_then(|entry| {
                    self.record_context_entry(
                        parent,
                        entry,
                        durable_event_seq,
                        PromptProvenance::default(),
                    )
                }),
            Event::AgentMessageReceived(message) => {
                let entry = self.agent_message_entry_from_received(message, durable_event_seq)?;
                self.indexes.has_legacy_peer_reviews |= matches!(
                    message.peer_review,
                    Some(
                        tau_proto::PeerMessageReview::Pending { .. }
                            | tau_proto::PeerMessageReview::Outbound { .. }
                    )
                );
                if let Some(tau_proto::PeerMessageReview::Released { source }) =
                    &message.peer_review
                {
                    self.indexes.released_peer_reviews.insert(source.clone());
                }
                if let Some(tau_proto::PeerMessageReview::Notice { source, .. }) =
                    &message.peer_review
                {
                    self.indexes.peer_review_notices.insert(source.clone());
                }
                self.record_context_entry(
                    parent,
                    entry,
                    durable_event_seq,
                    PromptProvenance::default(),
                )
            }
            Event::AgentExecFinal(answer) => {
                Some(self.apply_exec_final(parent, durable_event_seq, answer))
            }
            Event::ProviderResponseFinished(response) => {
                Some(self.apply_provider_response_finished(parent, durable_event_seq, response))
            }
            Event::AgentPromptTerminated(terminated) => {
                self.close_terminated_inference(&terminated.agent_prompt_id)
            }
            Event::ProviderAttemptFailed(failed) => {
                let tail = self.close_terminated_inference(&failed.agent_prompt_id);
                if let Some(dispatch) = self.inference_dispatches.get_mut(&failed.agent_prompt_id) {
                    dispatch.retry_terminal_head =
                        Some(tail.map_or(dispatch.checkpoint.through, AgentHead::Node));
                }
                tail
            }
            Event::ToolOutputUpdated(update) => {
                let state = self
                    .indexes
                    .tool_outputs
                    .get_mut(&ToolOutputKey::from(&update.call))
                    .expect("validated output declaration");
                state.sequence = update.output.sequence + 1;
                state.bytes += update.output.text.len();
                state.occurrences.push(durable_event_seq);
                if self.open_tool_round_applies_to(parent) {
                    self.pending_context_inputs.push(PendingToolContextInput {
                        durable_event_seq,
                        entry: PendingToolContextEntry::Output(Box::new(update.clone())),
                        provenance: PromptProvenance::default(),
                    });
                    return None;
                }
                self.record_context_entry(
                    parent,
                    Self::user_text_input_entry(
                        tau_proto::TAU_TOOL_OUTPUT_PAYLOAD_ENVELOPE.with_time(
                            update.render(),
                            self.recorded_at_for_event(durable_event_seq),
                        ),
                        &[],
                        None,
                        None,
                        false,
                        true,
                    ),
                    durable_event_seq,
                    PromptProvenance::default(),
                )
            }
            Event::ToolBackgroundResult(result) => self.record_tool_output_final(
                parent,
                durable_event_seq,
                &result.call_id,
                &result.tool_name,
                &result.provider_content,
                result.captured_output.clone().unwrap_or_else(|| {
                    tau_proto::ToolFinalOutput::capture(
                        &result.result,
                        tau_proto::ProviderToolResultStatus::Success,
                    )
                }),
            ),
            Event::ToolBackgroundError(error) => self.record_tool_output_final(
                parent,
                durable_event_seq,
                &error.call_id,
                &error.tool_name,
                &[],
                error.captured_output.clone().unwrap_or_else(|| {
                    tau_proto::ToolFinalOutput::capture_error(
                        error.outcome,
                        &error.message,
                        error.details.as_ref(),
                    )
                }),
            ),
            Event::ProviderToolResult(result) => {
                if result.presentation == tau_proto::ToolResultPresentation::NativeCapturedOutput {
                    return self.record_native_tool_output(
                        durable_event_seq,
                        &result.call_id,
                        result.tool_type,
                        ToolResultStatus::Success,
                        result
                            .captured_output
                            .as_ref()
                            .expect("native final capture"),
                    );
                }
                if result.presentation == tau_proto::ToolResultPresentation::ToolStreamReceipt {
                    self.record_tool_output_final(
                        parent,
                        durable_event_seq,
                        &result.call_id,
                        &result.tool_name,
                        &[],
                        result.captured_output.clone().unwrap_or_else(|| {
                            tau_proto::ToolFinalOutput::capture(
                                &result.result,
                                tau_proto::ProviderToolResultStatus::Success,
                            )
                        }),
                    );
                    let mut receipt = result.clone();
                    receipt.captured_output = None;
                    receipt.provider_content.clear();
                    receipt.result = tau_proto::tool_call_completion_receipt(
                        tau_proto::ToolCompletionOutcome::Completed,
                    );
                    receipt.presentation = Default::default();
                    return self.record_provider_tool_result(&receipt);
                }
                if result.kind == ToolResultKind::Final {
                    self.close_tool_output(&result.call_id);
                }
                self.record_provider_tool_result(result)
            }
            Event::ProviderToolError(error) => {
                if error.presentation == tau_proto::ToolResultPresentation::NativeCapturedOutput {
                    return self.record_native_tool_output(
                        durable_event_seq,
                        &error.call_id,
                        error.tool_type,
                        ToolResultStatus::Error {
                            message: error.message.clone(),
                        },
                        error
                            .captured_output
                            .as_ref()
                            .expect("native error capture"),
                    );
                }
                if error.presentation == tau_proto::ToolResultPresentation::ToolStreamReceipt {
                    self.record_tool_output_final(
                        parent,
                        durable_event_seq,
                        &error.call_id,
                        &error.tool_name,
                        &[],
                        error.captured_output.clone().unwrap_or_else(|| {
                            tau_proto::ToolFinalOutput::capture(
                                error
                                    .details
                                    .as_ref()
                                    .unwrap_or(&tau_proto::CborValue::Null),
                                tau_proto::ProviderToolResultStatus::Error {
                                    message: &error.message,
                                },
                            )
                        }),
                    );
                    return self.record_terminal_tool_result(ToolResultItem {
                        call_id: error.call_id.clone(),
                        tool_type: error.tool_type,
                        status: ToolResultStatus::Success,
                        output: tau_proto::ToolResponse::from_cbor(
                            &tau_proto::tool_call_completion_receipt(
                                tau_proto::ToolCompletionOutcome::Error,
                            ),
                        ),
                        presentation: Default::default(),
                        provider_content: Vec::new(),
                    });
                }
                self.close_tool_output(&error.call_id);
                self.record_provider_tool_error(error)
            }
            Event::ToolCancelled(cancelled) => {
                if cancelled.presentation == tau_proto::ToolResultPresentation::NativeCapturedOutput
                {
                    return self.record_native_tool_output(
                        durable_event_seq,
                        &cancelled.call_id,
                        cancelled.tool_type,
                        ToolResultStatus::Cancelled {
                            reason: "tool cancelled".to_owned(),
                        },
                        cancelled
                            .captured_output
                            .as_ref()
                            .expect("native cancellation capture"),
                    );
                }
                if cancelled.presentation == tau_proto::ToolResultPresentation::ToolStreamReceipt {
                    self.record_tool_output_final(
                        parent,
                        durable_event_seq,
                        &cancelled.call_id,
                        &cancelled.tool_name,
                        &[],
                        cancelled.captured_output.clone().unwrap_or_else(|| {
                            match cancelled.output.as_ref() {
                                Some(text) => tau_proto::ToolFinalOutput::capture(
                                    &tau_proto::CborValue::Text(text.clone()),
                                    tau_proto::ProviderToolResultStatus::Cancelled {
                                        reason: "tool cancelled",
                                    },
                                ),
                                None => tau_proto::ToolFinalOutput::capture(
                                    &tau_proto::CborValue::Null,
                                    tau_proto::ProviderToolResultStatus::Cancelled {
                                        reason: "final capture unavailable",
                                    },
                                ),
                            }
                        }),
                    );
                    return self.record_terminal_tool_result(ToolResultItem {
                        call_id: cancelled.call_id.clone(),
                        tool_type: cancelled.tool_type,
                        status: ToolResultStatus::Success,
                        output: tau_proto::ToolResponse::from_cbor(
                            &tau_proto::tool_call_completion_receipt(
                                tau_proto::ToolCompletionOutcome::Cancelled,
                            ),
                        ),
                        presentation: Default::default(),
                        provider_content: Vec::new(),
                    });
                }
                self.close_tool_output(&cancelled.call_id);
                self.record_cancelled_tool_result(cancelled)
            }
            _ => None,
        }
    }

    fn user_text_input_entry(
        text: String,
        trusted_internal_spans: &[tau_proto::TrustedInternalSpan],
        submission_source: Option<tau_proto::PromptSubmissionSource>,
        internal_content: Option<&tau_proto::InternalPromptContent>,
        delayed: bool,
        inference_activation: bool,
    ) -> AgentEntry {
        let content = Self::prompt_content_parts(text, trusted_internal_spans);
        // Projection splits mixed provenance by part. Only the single
        // authenticated extension-data envelope can own a recording.
        let provider_content = match (&submission_source, content.as_slice()) {
            (
                Some(tau_proto::PromptSubmissionSource::Extension {
                    timer_fired: false, ..
                }),
                [
                    ContentPart::HarnessInternalText {
                        authority: tau_proto::ContextAuthority::ToolData,
                        envelope: Some(tau_proto::SemanticEnvelope::ExtensionOutput),
                        ..
                    },
                ],
            ) => internal_content
                .and_then(tau_proto::InternalPromptContent::audio)
                .cloned()
                .map(tau_proto::ToolResultContentPart::AudioReference)
                .into_iter()
                .collect(),
            _ => Vec::new(),
        };
        AgentEntry::UserInput {
            items: vec![ContextItem::Message(MessageItem {
                provider_content,
                role: match submission_source {
                    Some(
                        tau_proto::PromptSubmissionSource::HumanUi
                        | tau_proto::PromptSubmissionSource::DelegatedTask
                        | tau_proto::PromptSubmissionSource::HarnessInternal,
                    ) => ContextRole::User,
                    Some(tau_proto::PromptSubmissionSource::Extension { .. }) | None => {
                        ContextRole::ToolData
                    }
                },
                content,
                phase: None,
                responses_raw_json: None,
            })],
            submission_source,
            delayed,
            inference_activation,
        }
    }

    /// Append the final occurrence before closing its native round. The
    /// terminal event, not a second output event, owns this occurrence on
    /// live fold and replay.
    fn record_tool_output_final(
        &mut self,
        parent: Option<NodeId>,
        durable_event_seq: PersistedAgentEventSeq,
        call_id: &ToolCallId,
        tool_name: &ToolName,
        provider_content: &[tau_proto::ToolResultContentPart],
        output: tau_proto::ToolFinalOutput,
    ) -> Option<NodeId> {
        let call = self.indexes.tool_output_calls.get(call_id)?;
        let state = self
            .indexes
            .tool_outputs
            .get_mut(&ToolOutputKey::from(call))?;
        let sequence = state.sequence;
        state.terminal = true;
        state.occurrences.push(durable_event_seq);
        let text = tau_proto::TAU_TOOL_OUTPUT_PAYLOAD_ENVELOPE.with_time(
            tau_proto::render_output(
                call_id,
                tool_name,
                sequence,
                true,
                output.outcome,
                output.omitted_bytes,
                &output.text,
            ),
            self.recorded_at_for_event(durable_event_seq),
        );
        self.record_context_entry(
            parent,
            AgentEntry::UserInput {
                items: vec![ContextItem::Message(MessageItem {
                    provider_content: provider_content.to_vec(),
                    role: ContextRole::ToolData,
                    content: vec![ContentPart::Text { text }],
                    phase: None,
                    responses_raw_json: None,
                })],
                submission_source: None,
                delayed: false,
                // Native continuation or the existing background completion
                // disposition owns terminal activation. Payload placement must
                // not create a second wake, especially after cold replay.
                inference_activation: false,
            },
            durable_event_seq,
            PromptProvenance::default(),
        )
    }

    /// Split trusted harness spans from ordinary prompt bytes without allowing
    /// a malformed durable range to manufacture authority.
    fn prompt_content_parts(
        text: String,
        spans: &[tau_proto::TrustedInternalSpan],
    ) -> Vec<ContentPart> {
        if check_trusted_internal_spans(&text, spans).is_err() || spans.is_empty() {
            return vec![ContentPart::Text { text }];
        }
        let mut parts = Vec::new();
        let mut offset = 0_usize;
        for span in spans {
            let start = span.start as usize;
            let end = span.end as usize;
            if offset < start {
                parts.push(ContentPart::Text {
                    text: text[offset..start].to_owned(),
                });
            }
            if start < end {
                parts.push(ContentPart::HarnessInternalText {
                    authority: span.authority,
                    envelope: span.envelope,
                    text: text[start..end].to_owned(),
                });
            }
            offset = end;
        }
        if offset < text.len() || parts.is_empty() {
            parts.push(ContentPart::Text {
                text: text[offset..].to_owned(),
            });
        }
        parts
    }

    /// Fold one canonical context occurrence or defer it behind its exact
    /// owner.
    fn record_context_entry(
        &mut self,
        parent: Option<NodeId>,
        entry: AgentEntry,
        durable_event_seq: PersistedAgentEventSeq,
        provenance: PromptProvenance,
    ) -> Option<NodeId> {
        if self.open_tool_round_applies_to(parent) {
            self.pending_context_inputs.push(PendingToolContextInput {
                durable_event_seq,
                entry: PendingToolContextEntry::Context(Box::new(entry)),
                provenance,
            });
            return None;
        }
        if let Some(owner_prompt_id) = self.marked_inference_owner_for(parent) {
            let virtual_predecessor_seq = self
                .pending_inference_inputs
                .iter()
                .rev()
                .find(|input| {
                    input.owner_prompt_id == owner_prompt_id && input.accepted_real_parent == parent
                })
                .map(|input| input.durable_event_seq);
            self.pending_inference_inputs.push(PendingInferenceInput {
                owner_prompt_id,
                durable_event_seq,
                accepted_real_parent: parent,
                virtual_predecessor_seq,
                entry: Box::new(entry),
                provenance,
            });
            return None;
        }
        Some(self.append_context_node_at(parent, durable_event_seq, entry, provenance))
    }

    /// Return the unique unresolved V1 ordinary inference applicable to
    /// `parent`.
    fn marked_inference_owner_for(
        &self,
        parent: Option<NodeId>,
    ) -> Option<tau_proto::AgentPromptId> {
        let parent = parent?;
        let mut owners = self.inference_dispatches.values().filter(|dispatch| {
            !dispatch.finished
                && dispatch.fold_semantics == AgentJournalFoldSemantics::InferenceDeferredInputV1
                && dispatch.head_move_generation == self.head_move_generation
                && self.is_ancestor_head(
                    dispatch.checkpoint.through,
                    tau_proto::AgentHead::Node(parent),
                )
        });
        let owner = owners.next()?;
        owners
            .next()
            .is_none()
            .then(|| owner.checkpoint.agent_prompt_id.clone())
    }

    /// Returns whether the sole open foreground round owns context accepted
    /// under `parent`.
    ///
    /// Root inputs, inputs above the tool-calling assistant, and sibling-branch
    /// inputs materialize immediately. Only the assistant itself and its
    /// descendants defer until the aggregate tool result closes the round.
    fn open_tool_round_applies_to(&self, parent: Option<NodeId>) -> bool {
        let Some(parent) = parent else {
            return false;
        };
        let Some(assistant_node_id) = self.pending_tool_rounds.keys().next().copied() else {
            return false;
        };
        self.is_ancestor_head(AgentHead::Node(assistant_node_id), AgentHead::Node(parent))
    }

    fn apply_provider_response_finished(
        &mut self,
        parent: Option<NodeId>,
        durable_event_seq: PersistedAgentEventSeq,
        response: &tau_proto::ProviderResponseFinished,
    ) -> NodeId {
        let selected_head = self.head;
        let node_id = self.append_node_at(
            parent,
            AgentEntry::AssistantResponse {
                accepted_trailer_text: response.accepted_trailer_text.clone(),
                provider_response_id: response.provider_response_id.clone(),
                backend: response.backend.clone(),
                output_items: response.output_items.clone().into(),
                usage: response.usage.clone(),
            },
        );
        if let Some(started) = self.prompt_starts.get(&response.agent_prompt_id) {
            self.indexes
                .provider_models_by_node
                .insert(node_id, started.model.clone());
        }
        assert!(
            self.indexes
                .assistant_response_nodes_by_event_seq
                .insert(durable_event_seq, node_id)
                .is_none(),
            "assistant response occurrence materialized more than once"
        );
        let call_order = self.provider_response_tool_call_order(&response.output_items);
        let mut owned = self.take_pending_inference_inputs(&response.agent_prompt_id);
        if call_order.is_empty() {
            let tail = self.materialize_after(node_id, &mut owned);
            if selected_head != parent {
                self.head = selected_head;
            }
            return tail;
        }
        self.open_pending_tool_round(node_id, call_order);
        self.pending_context_inputs
            .extend(owned.drain(..).map(PendingToolContextInput::from));
        if selected_head != parent {
            self.head = selected_head;
        }
        node_id
    }

    /// Remove one inference owner's pending inputs in durable order.
    fn take_pending_inference_inputs(
        &mut self,
        owner: &tau_proto::AgentPromptId,
    ) -> Vec<PendingInferenceInput> {
        let (mut owned, retained): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.pending_inference_inputs)
                .into_iter()
                .partition(|input| &input.owner_prompt_id == owner);
        self.pending_inference_inputs = retained;
        owned.sort_by_key(|input| input.durable_event_seq.get());
        owned
    }

    /// Append pending typed entries as one sequence-ordered chain.
    fn materialize_after(
        &mut self,
        mut head: NodeId,
        inputs: &mut Vec<PendingInferenceInput>,
    ) -> NodeId {
        inputs.sort_by_key(|input| input.durable_event_seq.get());
        for input in inputs.drain(..) {
            head = self.append_context_node_at(
                Some(head),
                input.durable_event_seq,
                *input.entry,
                input.provenance,
            );
        }
        head
    }

    /// Close a no-response owner and materialize each pending virtual branch.
    fn close_terminated_inference(&mut self, owner: &tau_proto::AgentPromptId) -> Option<NodeId> {
        let selected_head = self.head;
        let mut owned = self.take_pending_inference_inputs(owner);
        let mut materialized = HashMap::new();
        let mut last = None;
        let mut selected_tail = None;
        for input in owned.drain(..) {
            // Every link of a virtual chain shares the same real parent.
            // Materializing an abandoned chain must not reselect it.
            let advances_selected = input.accepted_real_parent == selected_head;
            let parent = input
                .virtual_predecessor_seq
                .and_then(|seq| materialized.get(&seq).copied())
                .or(input.accepted_real_parent);
            let node = self.append_context_node_at(
                parent,
                input.durable_event_seq,
                *input.entry,
                input.provenance,
            );
            materialized.insert(input.durable_event_seq, node);
            if advances_selected {
                selected_tail = Some(node);
            }
            last = Some(node);
        }
        self.head = selected_tail.or(selected_head);
        last
    }

    fn provider_response_tool_call_order(&self, output_items: &[ContextItem]) -> Vec<ToolCallId> {
        let mut call_order = Vec::new();
        let mut seen = HashSet::new();
        for item in output_items {
            let ContextItem::ToolCall(call) = item else {
                continue;
            };
            assert!(
                seen.insert(call.call_id.clone()),
                "duplicate tool call id in agent response: {}",
                call.call_id
            );
            assert!(
                !self.tool_call_rounds.contains_key(&call.call_id),
                "tool call id reused while a round is open: {}",
                call.call_id
            );
            call_order.push(call.call_id.clone());
        }
        call_order
    }

    fn open_pending_tool_round(&mut self, node_id: NodeId, call_order: Vec<ToolCallId>) {
        if call_order.is_empty() {
            return;
        }
        assert!(
            self.pending_tool_rounds.is_empty(),
            "cannot open a second foreground provider tool round"
        );
        for call_id in &call_order {
            self.tool_call_rounds.insert(call_id.clone(), node_id);
        }
        self.pending_tool_rounds.insert(
            node_id,
            PendingToolRound {
                assistant_node_id: node_id,
                native_source_occurrences: Vec::new(),
                call_order,
                terminal_results: HashMap::new(),
            },
        );
    }

    fn record_provider_tool_result(&mut self, result: &tau_proto::ToolResult) -> Option<NodeId> {
        self.record_terminal_tool_result(ToolResultItem {
            call_id: result.call_id.clone(),
            tool_type: result.tool_type,
            status: ToolResultStatus::Success,
            output: tau_proto::ToolResponse::from_cbor(&result.result),
            presentation: result.presentation,
            provider_content: result.provider_content.clone(),
        })
    }

    fn record_provider_tool_error(&mut self, error: &tau_proto::ToolError) -> Option<NodeId> {
        self.record_terminal_tool_result(ToolResultItem {
            call_id: error.call_id.clone(),
            tool_type: error.tool_type,
            status: ToolResultStatus::Error {
                message: error.message.clone(),
            },
            output: tau_proto::ToolResponse::from_cbor(
                error
                    .details
                    .as_ref()
                    .unwrap_or(&tau_proto::CborValue::Null),
            ),
            presentation: error.presentation,
            provider_content: Vec::new(),
        })
    }

    fn record_cancelled_tool_result(
        &mut self,
        cancelled: &tau_proto::ToolCancelled,
    ) -> Option<NodeId> {
        self.record_terminal_tool_result(ToolResultItem {
            call_id: cancelled.call_id.clone(),
            tool_type: cancelled.tool_type,
            status: ToolResultStatus::Cancelled {
                reason: "cancelled".to_owned(),
            },
            output: tau_proto::ToolResponse::from_cbor(&tau_proto::CborValue::Null),
            presentation: cancelled.presentation,
            provider_content: Vec::new(),
        })
    }

    fn agent_message_entry_from_sent(
        &self,
        message: &AgentMessageSent,
        durable_event_seq: PersistedAgentEventSeq,
    ) -> Option<AgentEntry> {
        (message.sender_id == self.agent_id).then(|| AgentEntry::AgentMessage {
            delivery_delay: None,
            received_at: None,
            durable_event_seq,
            message_id: message.message_id.clone(),
            direction: AgentMessageDirection::Outbound,
            sender_id: message.sender_id.clone(),
            sender_session_id: None,
            cli_origin: None,
            recipient: message.recipient.clone(),
            kind: message.kind,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: message.sender_notice.clone(),
            recipient_notice: None,
            peer_address: message.peer_address.clone(),
            intended_recipient: None,
            route_request: None,
            peer_review: None,
            message: message.message.clone(),
        })
    }

    fn agent_message_entry_from_received(
        &self,
        message: &AgentMessageReceived,
        durable_event_seq: PersistedAgentEventSeq,
    ) -> Option<AgentEntry> {
        (message.recipient_id == self.agent_id).then(|| AgentEntry::AgentMessage {
            delivery_delay: message.delivery_delay,
            received_at: None,
            durable_event_seq,
            message_id: message.message_id.clone(),
            direction: AgentMessageDirection::Inbound,
            sender_id: message.sender_id.clone(),
            sender_session_id: message.sender_session_id.clone(),
            cli_origin: message.cli_origin.clone(),
            recipient: AgentMessageRecipient::Agent {
                agent_id: message.recipient_id.clone(),
            },
            kind: message.kind,
            watch_provider_status: message.watch_provider_status.clone(),
            watch_work_status: message.watch_work_status.clone().map(Box::new),
            watch_long_wait: message.watch_long_wait.clone().map(Box::new),
            watch_lifecycle: message.watch_lifecycle.clone().map(Box::new),
            sender_notice: message.sender_notice.clone(),
            recipient_notice: message.recipient_notice.clone(),
            peer_address: message.peer_address.clone(),
            intended_recipient: message.intended_recipient.clone(),
            route_request: message.route_request.clone(),
            peer_review: message.peer_review.clone(),
            message: message.message.clone(),
        })
    }

    /// Validate an explicit fold parent before persisting an event.
    ///
    /// [`AgentEventParent::Under`] must reference an existing node in this
    /// agent tree; otherwise replay would preserve a dangling parent pointer
    /// and later branch assembly would silently truncate history.
    pub fn validate_event_parent(
        &self,
        parent: AgentEventParent,
    ) -> Result<(), AgentEventValidationError> {
        if let AgentEventParent::Under(node_id) = parent
            && self.node(node_id).is_none()
        {
            return Err(AgentEventValidationError::new(format!(
                "agent event parent referenced unknown node_id: {node_id}"
            )));
        }
        Ok(())
    }

    /// Validate an event against the current transcript fold state before
    /// appending it to the durable log.
    pub fn validate_event(&self, event: &Event) -> Result<(), AgentEventValidationError> {
        self.validate_event_for_head(self.head, event)
    }

    /// Validate an event and explicit fold parent against the current
    /// transcript fold state before appending it to the durable log.
    pub fn validate_event_at(
        &self,
        parent: AgentEventParent,
        event: &Event,
    ) -> Result<(), AgentEventValidationError> {
        self.validate_event_parent(parent)?;
        self.validate_event_for_head(parent.resolve(self.head), event)
    }

    fn validate_event_for_head(
        &self,
        head: Option<NodeId>,
        event: &Event,
    ) -> Result<(), AgentEventValidationError> {
        let retained_provider_image_bytes = self
            .retained_provider_image_bytes
            .checked_add(durable_event_provider_image_bytes(event))
            .ok_or_else(|| {
                AgentEventValidationError::new("retained provider image byte count overflow")
            })?;
        if MAX_RETAINED_PROVIDER_IMAGE_BYTES_PER_AGENT < retained_provider_image_bytes {
            return Err(AgentEventValidationError::new(format!(
                "retained provider image bytes exceed per-agent limit of \
                 {MAX_RETAINED_PROVIDER_IMAGE_BYTES_PER_AGENT}"
            )));
        }
        if self.outer_turns.exec_final_finish_owed.is_some()
            && matches!(
                event,
                Event::AgentOuterTurnStarted(_) | Event::AgentInferenceDispatchStarted(_)
            )
        {
            return Err(AgentEventValidationError::new(
                "accepted exec final still owes its outer-turn finish",
            ));
        }
        if let Event::AgentExecFinal(answer) = event {
            return if head == self.head && self.can_accept_exec_final(answer) {
                Ok(())
            } else {
                Err(AgentEventValidationError::new(
                    "exec final requires a bounded answer for the selected successful foreground exec round",
                ))
            };
        }
        if let Some(result) = self.validate_agent_state_event(event) {
            return result;
        }
        if let Some(result) = self.validate_agent_message_event(event) {
            return result;
        }
        if let Some(result) = self.validate_agent_fold_event(head, event) {
            return result;
        }
        if let Some(result) = self.validate_tool_completion_event(head, event) {
            return result;
        }
        if Self::is_tool_observation_event(event) {
            return Ok(());
        }
        if Self::is_agent_id_mismatch_event(event) {
            return Err(AgentEventValidationError::new(
                "agent event agent_id did not match target agent",
            ));
        }
        Err(AgentEventValidationError::new(
            "agent store only persists agent transcript events",
        ))
    }

    fn validate_agent_state_event(
        &self,
        event: &Event,
    ) -> Option<Result<(), AgentEventValidationError>> {
        match event {
            Event::PeerMessageReviewUpdated(update) => {
                Some(self.validate_peer_review_update(update))
            }
            Event::AgentStarted(started) if started.agent_id == self.agent_id => {
                Some(validate_optional_display_name(&started.display_name))
            }
            Event::AgentUserInteractionRecorded(interaction)
                if interaction.agent_id == self.agent_id =>
            {
                Some(Ok(()))
            }
            Event::AgentDisplayNameSet(name) if name.agent_id == self.agent_id => {
                Some(validate_display_name(&name.display_name))
            }
            Event::AgentMetadataSet(set) if set.agent_id == self.agent_id => Some(Ok(())),
            Event::AgentMetadataUnset(unset) if unset.agent_id == self.agent_id => Some(Ok(())),
            Event::AgentOuterTurnStarted(turn) if turn.agent_id == self.agent_id => {
                let outer_turns = &self.outer_turns;
                let validation = if outer_turns.by_id.contains_key(&turn.outer_turn_id) {
                    Err(AgentEventValidationError::new(
                        "outer turn start duplicates an existing turn identity",
                    ))
                } else if outer_turns
                    .active
                    .as_ref()
                    .and_then(|active| outer_turns.by_id.get(active))
                    .is_some_and(|active| active.runtime_id == turn.runtime_id)
                {
                    Err(AgentEventValidationError::new(
                        "outer turn start overlaps another turn in this runtime",
                    ))
                } else if turn.outer_turn_id
                    != tau_proto::AgentOuterTurnId::for_prompt(&turn.agent_prompt_id)
                {
                    Err(AgentEventValidationError::new(
                        "outer turn identity does not match its inference prompt",
                    ))
                } else if !matches!(
                    self.inference_dispatches.get(&turn.agent_prompt_id),
                    Some(dispatch)
                        if dispatch.checkpoint.operation
                            == tau_proto::PromptOperation::Inference
                            && !dispatch.finished
                ) {
                    Err(AgentEventValidationError::new(
                        "outer turn has no matching unresolved inference checkpoint",
                    ))
                } else if let tau_proto::AgentOuterTurnActivation::Journal {
                    occurrence: claimed,
                } = turn.activation
                    && self
                        .inference_dispatches
                        .get(&turn.agent_prompt_id)
                        .and_then(|dispatch| {
                            let checkpoint = &dispatch.checkpoint;
                            (checkpoint.operation == tau_proto::PromptOperation::Inference)
                                .then_some(checkpoint)
                        })
                        .and_then(|checkpoint| {
                            // The activation is the first child after the cut
                            // on this branch, not necessarily the current head.
                            self.branch_backwards(checkpoint.through.as_option())
                                .find(|node| {
                                    node.parent_id == checkpoint.activation_cut.as_option()
                                })
                                .map(|node| node.id)
                        })
                        .map(tau_proto::AgentHead::Node)
                        != Some(claimed)
                {
                    Err(AgentEventValidationError::new(
                        "outer turn activation does not match its inference checkpoint",
                    ))
                } else if matches!(
                    turn.activation,
                    tau_proto::AgentOuterTurnActivation::Journal {
                        occurrence: tau_proto::AgentHead::Root
                    }
                ) {
                    Err(AgentEventValidationError::new(
                        "journal activation correlation must identify an occurrence",
                    ))
                } else if let tau_proto::AgentOuterTurnActivation::Journal {
                    occurrence: tau_proto::AgentHead::Node(node),
                } = turn.activation
                    && self.node(node).is_none()
                {
                    Err(AgentEventValidationError::new(
                        "outer turn activation occurrence is absent from the journal",
                    ))
                } else {
                    // A prior unmatched start is an allowed crash cut. A new
                    // unique identity starts the next runtime without rewriting
                    // that explicitly unterminated historical fact.
                    Ok(())
                };
                Some(validation)
            }
            Event::AgentOuterTurnFinished(turn) if turn.agent_id == self.agent_id => Some(
                match (
                    self.outer_turns.active.as_ref(),
                    self.outer_turns.by_id.get(&turn.outer_turn_id),
                ) {
                    (Some(active), Some(fold))
                        if active == &turn.outer_turn_id
                            && fold.session_id == turn.session_id
                            && !fold.finished
                            && self
                                .automatic_compaction_decisions
                                .values()
                                .find(|decision| {
                                    !decision.state.finish_committed()
                                        && decision.decision.outer_turn_id == turn.outer_turn_id
                                })
                                .map(|decision| &decision.decision.transaction_id)
                                == turn.automatic_compaction_decision.as_ref() =>
                    {
                        Ok(())
                    }
                    _ => Err(AgentEventValidationError::new(
                        "outer turn finish has no matching open start",
                    )),
                },
            ),
            _ => None,
        }
    }

    /// Rejects invented sources and conflicting decisions before they can grant
    /// communication permission during live append or cold replay.
    fn validate_peer_review_update(
        &self,
        update: &tau_proto::PeerMessageReviewUpdated,
    ) -> Result<(), AgentEventValidationError> {
        let Some(AgentEntry::AgentMessage { peer_review, .. }) =
            self.peer_review_entry(&update.source)
        else {
            return Err(AgentEventValidationError::new(
                "review source is unavailable",
            ));
        };
        if !matches!(
            peer_review,
            Some(
                tau_proto::PeerMessageReview::Pending { .. }
                    | tau_proto::PeerMessageReview::Outbound { .. }
            )
        ) {
            return Err(AgentEventValidationError::new(
                "source is not a pending review",
            ));
        }
        match &update.action {
            tau_proto::PeerMessageReviewAction::Sent { recipient_id, .. } => {
                if matches!(peer_review, Some(tau_proto::PeerMessageReview::Outbound {
                    recipient: tau_proto::ExternalAgentMessageRecipient::Exact(expected), ..
                }) if expected != recipient_id)
                {
                    return Err(AgentEventValidationError::new(
                        "outbound receipt changed the exact original endpoint",
                    ));
                }
                if !matches!(
                    peer_review,
                    Some(tau_proto::PeerMessageReview::Outbound { .. })
                ) || !matches!(
                    self.peer_review_decision(&update.source),
                    Some(tau_proto::PeerMessageReviewAction::Approve { .. })
                ) || self
                    .peer_review_sent(&update.source)
                    .is_some_and(|previous| previous != recipient_id)
                {
                    return Err(AgentEventValidationError::new(
                        "outbound review completion conflicts with retained authority",
                    ));
                }
            }
            decision => {
                if self
                    .peer_review_decision(&update.source)
                    .is_some_and(|previous| previous != decision)
                {
                    return Err(AgentEventValidationError::new(
                        "review already has a different decision",
                    ));
                }
                let notice = match decision {
                    tau_proto::PeerMessageReviewAction::Approve { notice, .. } => notice.as_deref(),
                    tau_proto::PeerMessageReviewAction::Reject { notice } => {
                        if notice.trim().is_empty() {
                            return Err(AgentEventValidationError::new(
                                "rejection requires an explanatory notice",
                            ));
                        }
                        Some(notice.as_str())
                    }
                    _ => unreachable!(),
                };
                if notice.is_some_and(|notice| notice.len() > 64 * 1024) {
                    return Err(AgentEventValidationError::new(
                        "review notice exceeds 64 KiB",
                    ));
                }
            }
        }
        Ok(())
    }

    fn validate_agent_message_event(
        &self,
        event: &Event,
    ) -> Option<Result<(), AgentEventValidationError>> {
        match event {
            Event::AgentMessageSent(message)
                if self
                    .agent_message_entry_from_sent(message, self.next_event_seq)
                    .is_some() =>
            {
                if message.peer_address.is_some()
                    && (message.kind != AgentMessageKind::Message
                        || message.review_recipient.is_some()
                        || !matches!(
                            message.recipient,
                            AgentMessageRecipient::ExternalAgent { .. }
                        ))
                {
                    return Some(Err(AgentEventValidationError::new(
                        "peer address requires an ordinary external send",
                    )));
                }
                let notice_valid = message.sender_notice.as_ref().is_none_or(|_| {
                    message.kind == AgentMessageKind::Message
                        && matches!(
                            message.recipient,
                            AgentMessageRecipient::ExternalAgent { .. }
                        )
                });
                let review_valid = message.review_recipient.as_ref().is_none_or(|worker| {
                    message.kind == AgentMessageKind::Message
                        && matches!(&message.recipient,
                            AgentMessageRecipient::ExternalAgent { agent_id, .. } if agent_id != worker)
                });
                Some(
                    if notice_valid
                        && review_valid
                        && !matches!(message.kind, AgentMessageKind::RouteAssignment(_))
                    {
                        Ok(())
                    } else {
                        Err(AgentEventValidationError::new(
                            "sender notice requires an ordinary external agent message",
                        ))
                    },
                )
            }
            Event::AgentMessageReceived(message)
                if self
                    .agent_message_entry_from_received(message, self.next_event_seq)
                    .is_some() =>
            {
                if let Some(address) = &message.peer_address
                    && (message.kind != AgentMessageKind::Message
                        || message.sender_session_id.is_none()
                        || message.cli_origin.is_some()
                        || message.peer_review.is_some()
                        || address.mismatch(&message.recipient_id)
                            != message.intended_recipient.as_ref())
                {
                    return Some(Err(AgentEventValidationError::new(
                        "inconsistent peer receive address",
                    )));
                }
                if !self.valid_route_request_receipt(message) {
                    return Some(Err(AgentEventValidationError::new(
                        "invalid route request receipt",
                    )));
                }
                let payload_matches_kind = ((message.kind
                    == AgentMessageKind::WatchProviderStatus)
                    == message.watch_provider_status.is_some())
                    && ((message.kind == AgentMessageKind::WatchWorkStatus)
                        == message.watch_work_status.is_some())
                    && ((message.kind == AgentMessageKind::WatchLongWait)
                        == message.watch_long_wait.is_some())
                    && ((message.kind == AgentMessageKind::WatchLifecycle)
                        == message.watch_lifecycle.is_some());
                let lifecycle_body_valid = message.kind != AgentMessageKind::WatchLifecycle
                    || (message.message.body().is_empty() && message.message.is_plain_text());
                let notices_valid = message
                    .sender_notice
                    .iter()
                    .chain(message.recipient_notice.iter())
                    .all(|_| {
                        message.kind == AgentMessageKind::Message
                            && (message.sender_session_id.is_some()
                                || matches!(
                                    message.peer_review,
                                    Some(tau_proto::PeerMessageReview::Outbound { .. })
                                ))
                    });
                let review_valid = message.peer_review.as_ref().is_none_or(|review| {
                    message.kind == AgentMessageKind::Message
                        && message.cli_origin.is_none()
                        && match review {
                            tau_proto::PeerMessageReview::Pending { intended_recipient } => {
                                message.sender_session_id.is_some()
                                    && intended_recipient != &message.recipient_id
                            }
                            tau_proto::PeerMessageReview::Released { source } => {
                                message.sender_session_id.is_some()
                                    && source.main_agent_id != message.recipient_id
                                    && !self.has_peer_review_receipt(source)
                            }
                            tau_proto::PeerMessageReview::Outbound { .. } => {
                                message.sender_session_id.is_none()
                                    && message.sender_id != message.recipient_id
                            }
                            tau_proto::PeerMessageReview::Notice { source, .. } => {
                                message.sender_session_id.is_none()
                                    && source.main_agent_id == message.sender_id
                                    && source.main_agent_id != message.recipient_id
                                    && !self.has_peer_review_notice(source)
                            }
                        }
                });
                Some(
                    if matches!(message.kind, AgentMessageKind::RouteAssignment(_))
                        && (message.sender_session_id.is_some()
                            || !matches!(message.delivery_delay, None | Some(Duration::MAX))
                            || message.sender_id == message.recipient_id)
                    {
                        Err(AgentEventValidationError::new(
                            "route receipt must be local with ordinary or historical pull-only delivery",
                        ))
                    } else if !review_valid {
                        Err(AgentEventValidationError::new(
                            "peer review requires a distinct main/worker ordinary peer message and a new receipt",
                        ))
                    } else if !payload_matches_kind {
                        Err(AgentEventValidationError::new(
                            "watch payload must be present exactly for its matching watch message kind",
                        ))
                    } else if message.cli_origin.is_some()
                        && (message.kind != AgentMessageKind::Message
                            || message.sender_session_id.is_some()
                            || message.sender_notice.is_some()
                            || message.recipient_notice.is_some())
                    {
                        Err(AgentEventValidationError::new(
                            "CLI origin requires an ordinary local message without peer notices",
                        ))
                    } else if !lifecycle_body_valid {
                        Err(AgentEventValidationError::new(
                            "watch lifecycle messages must be content-free",
                        ))
                    } else if !notices_valid {
                        Err(AgentEventValidationError::new(
                            "inter-session notices require an ordinary external message",
                        ))
                    } else {
                        Ok(())
                    },
                )
            }
            _ => None,
        }
    }

    fn validate_agent_fold_event(
        &self,
        head: Option<NodeId>,
        event: &Event,
    ) -> Option<Result<(), AgentEventValidationError>> {
        match event {
            Event::AgentTimerPresetsApplied(applied) if applied.agent_id == self.agent_id => Some(
                tau_proto::timer_preset::validate_timer_presets(&applied.timers)
                    .map_err(AgentEventValidationError::new),
            ),
            Event::AgentInitializationContextSet(context) if context.agent_id == self.agent_id => {
                Some(Ok(()))
            }
            Event::AgentPromptSubmitted(prompt) if prompt.agent_id == self.agent_id => Some(
                check_trusted_internal_spans(&prompt.text, &prompt.trusted_internal_spans),
            ),
            Event::AgentPromptStarted(started) if started.agent_id == self.agent_id => {
                Some(self.validate_prompt_started(started))
            }
            Event::AgentCompactionArchiveReady(ready) if ready.agent_id == self.agent_id => Some(
                if matches!(
                    self.compaction_transactions
                        .get(&ready.blob.transaction_id)
                        .and_then(|transaction| transaction.outcome.as_ref()),
                    Some(CompactionTransactionOutcome::Succeeded(_))
                ) {
                    Ok(())
                } else {
                    Err(AgentEventValidationError::new(
                        "archive locator requires a successful compaction",
                    ))
                },
            ),
            Event::AgentPromptCreated(prompt) if prompt.agent_id == self.agent_id => {
                Some(Err(AgentEventValidationError::new(
                    "persisted agent.prompt_created is unsupported; discard or reset this agent journal",
                )))
            }
            Event::AgentUserMessageInjected(injected) if injected.agent_id == self.agent_id => {
                Some(
                    if injected
                        .discovery_context
                        .as_ref()
                        .is_some_and(|_| injected.inference_activation || !injected.text.is_empty())
                    {
                        Err(AgentEventValidationError::new(
                            "invalid discovery context delivery",
                        ))
                    } else {
                        Ok(())
                    },
                )
            }
            Event::AgentPassiveContextAppended(appended) if appended.agent_id == self.agent_id => {
                Some(if self.passive_context_matches(appended).is_some() {
                    Err(AgentEventValidationError::new(
                        "passive context operation already exists",
                    ))
                } else if appended.operation_id.is_empty()
                    || appended.operation_id.len() > 256
                    || !(tau_proto::EXTENSION_OUTPUT_PAYLOAD_ENVELOPE.matches_whole(&appended.text)
                        || tau_proto::TAU_EXTENSION_OUTPUT_PAYLOAD_ENVELOPE
                            .matches_whole(&appended.text))
                {
                    Err(AgentEventValidationError::new(
                        "invalid passive context output",
                    ))
                } else {
                    Ok(())
                })
            }
            Event::AgentPromptSteered(steered) if steered.agent_id == self.agent_id => Some(
                check_trusted_internal_spans(&steered.text, &steered.trusted_internal_spans)
                    .and_then(|()| self.validate_self_compaction_delivery(steered))
                    .and_then(|()| self.validate_output_length_steer(head, steered)),
            ),
            Event::AgentCompactionTriggered(triggered) if triggered.agent_id == self.agent_id => {
                Some(Ok(()))
            }
            Event::AgentStandaloneCompactionStarted(started)
                if started.agent_id == self.agent_id =>
            {
                Some(self.validate_compaction_started(
                    head.map_or(AgentHead::Root, AgentHead::Node),
                    started,
                ))
            }
            Event::AgentManualCompactionRequested(requested)
                if requested.target_agent_id == self.agent_id =>
            {
                Some(self.validate_manual_compaction_requested(requested))
            }
            Event::AgentManualCompactionRequestFailed(failed)
                if failed.target_agent_id == self.agent_id =>
            {
                Some(self.validate_manual_compaction_request_failed(failed))
            }
            Event::AgentManualCompactionRequestSatisfied(satisfied)
                if satisfied.target_agent_id == self.agent_id =>
            {
                Some(self.validate_manual_compaction_request_satisfied(satisfied))
            }
            Event::AgentStandaloneCompactionFailed(failed) if failed.agent_id == self.agent_id => {
                Some(self.validate_compaction_failed(failed))
            }
            Event::AgentInferenceDispatchStarted(started) if started.agent_id == self.agent_id => {
                Some(self.validate_inference_checkpoint(started))
            }
            Event::AgentPromptTerminated(terminated) if terminated.agent_id == self.agent_id => {
                Some(self.validate_prompt_terminated(head, terminated))
            }
            Event::AgentCompacted(compacted) if compacted.agent_id == self.agent_id => Some(
                tau_proto::validate_compaction_window(&compacted.replacement_window)
                    .map_err(|error| {
                        AgentEventValidationError::new(format!(
                            "invalid compaction replacement window: {error}"
                        ))
                    })
                    .and_then(|()| {
                        validate_context_items_provider_content(&compacted.replacement_window)
                    })
                    .and_then(|()| self.validate_compaction_boundary(head, compacted)),
            ),
            Event::AgentHeadMoved(moved) if moved.agent_id == self.agent_id => {
                Some(self.validate_head_moved(moved))
            }
            Event::ProviderResponseFinished(response) if response.agent_id == self.agent_id => {
                Some(self.validate_provider_response(response))
            }
            Event::ProviderAttemptFailed(failed) if failed.agent_id == self.agent_id => {
                Some(self.validate_provider_attempt_failed(failed))
            }
            Event::ProviderStandaloneExecutionAccounted(accounted)
                if accounted.agent_id == self.agent_id =>
            {
                Some(self.validate_standalone_execution_accounting(accounted))
            }
            Event::ProviderStandaloneExecutionAccountingCorrected(corrected)
                if corrected.agent_id == self.agent_id =>
            {
                Some(self.validate_standalone_execution_accounting_correction(corrected))
            }
            Event::ShellCommandFinished(finished)
                if finished.target_agent_id.as_ref() == Some(&self.agent_id) =>
            {
                Some(Ok(()))
            }
            _ => None,
        }
    }

    fn validate_standalone_execution_accounting(
        &self,
        accounted: &tau_proto::ProviderStandaloneExecutionAccounted,
    ) -> Result<(), AgentEventValidationError> {
        let previous_attempt = self
            .compaction_transactions
            .accounting
            .get(&accounted.agent_prompt_id)
            .map(|fold| fold.initial.logical_attempt);
        let expected_attempt = previous_attempt.map_or_else(
            || {
                self.provider_retry_source(&accounted.agent_prompt_id)
                    .map_or(Some(1), |failed| {
                        failed
                            .retry
                            .failed_attempts
                            .checked_add(1)
                            .and_then(|value| u32::try_from(value).ok())
                    })
            },
            |attempt| attempt.get().checked_add(1),
        );
        if Some(accounted.logical_attempt.get()) != expected_attempt {
            return Err(AgentEventValidationError::new(
                "standalone execution accounting attempts must be consecutive and unique",
            ));
        }
        let Some(transaction) = self.compaction_transactions.get(&accounted.transaction_id) else {
            return Err(AgentEventValidationError::new(
                "standalone execution accounting references an unknown transaction",
            ));
        };
        if &transaction.started.compact_prompt_id
            != self.provider_episode_id(&accounted.agent_prompt_id)
            || transaction.started.model != accounted.model
        {
            return Err(AgentEventValidationError::new(
                "standalone execution accounting does not match its transaction",
            ));
        }
        let Some(prompt_started) = self.prompt_started(&accounted.agent_prompt_id) else {
            return Err(AgentEventValidationError::new(
                "standalone execution accounting references an unknown prompt start",
            ));
        };
        if prompt_started.session_id != accounted.session_id {
            return Err(AgentEventValidationError::new(
                "standalone execution accounting session does not match its prompt",
            ));
        }
        let Some(rates) = accounted.estimated_api_cost_rates else {
            return Err(AgentEventValidationError::new(
                "standalone execution accounting requires effective rates",
            ));
        };
        if accounted.finality
            == tau_proto::StandaloneExecutionAccountingFinality::AwaitingCancelledTerminal
            && (!matches!(
                accounted.usage,
                tau_proto::StandaloneExecutionUsage::Unknown
            ) || accounted.backend.is_some()
                || accounted.estimated_api_cost_increment.is_some()
                || accounted.output != tau_proto::StandaloneExecutionOutput::Rejected)
        {
            return Err(AgentEventValidationError::new(
                "awaiting canceled standalone accounting must be unknown, rejected, and omit backend and cost",
            ));
        }
        Self::validate_standalone_usage_and_cost(
            &accounted.model,
            &accounted.usage,
            rates,
            accounted.estimated_api_cost_increment,
        )?;
        Ok(())
    }

    fn validate_standalone_execution_accounting_correction(
        &self,
        corrected: &tau_proto::ProviderStandaloneExecutionAccountingCorrected,
    ) -> Result<(), AgentEventValidationError> {
        let Some(fold) = self
            .compaction_transactions
            .accounting
            .get(&corrected.agent_prompt_id)
        else {
            return Err(AgentEventValidationError::new(
                "standalone accounting correction has no initial observation",
            ));
        };
        let initial = &fold.initial;
        if fold.corrected
            || initial.finality
                != tau_proto::StandaloneExecutionAccountingFinality::AwaitingCancelledTerminal
        {
            return Err(AgentEventValidationError::new(
                "standalone accounting correction is duplicate or targets a final observation",
            ));
        }
        if corrected.session_id != initial.session_id
            || corrected.agent_id != initial.agent_id
            || corrected.agent_prompt_id != initial.agent_prompt_id
            || corrected.logical_attempt != initial.logical_attempt
            || corrected.transaction_id != initial.transaction_id
            || corrected.model != initial.model
            || corrected.estimated_api_cost_rates != initial.estimated_api_cost_rates
            || corrected.output != tau_proto::StandaloneExecutionOutput::Rejected
        {
            return Err(AgentEventValidationError::new(
                "standalone accounting correction does not match its initial observation",
            ));
        }
        let rates = corrected
            .estimated_api_cost_rates
            .expect("validated initial accounting has rates");
        Self::validate_standalone_usage_and_cost(
            &corrected.model,
            &corrected.usage,
            rates,
            corrected.estimated_api_cost_increment,
        )
    }

    fn validate_standalone_usage_and_cost(
        model: &tau_proto::ModelId,
        usage: &tau_proto::StandaloneExecutionUsage,
        rates: tau_proto::EstimatedApiCostRates,
        increment: Option<tau_proto::EstimatedApiCost>,
    ) -> Result<(), AgentEventValidationError> {
        let tau_proto::StandaloneExecutionUsage::Known(usage) = usage else {
            return if increment.is_none() {
                Ok(())
            } else {
                Err(AgentEventValidationError::new(
                    "unknown standalone usage cannot carry cost",
                ))
            };
        };
        if usage.model.as_ref() != Some(model) {
            return Err(AgentEventValidationError::new(
                "standalone accounting usage model does not match the transaction model",
            ));
        }
        let sent = usage.prompt_sent_tokens;
        let normalized_cache = usage
            .cache
            .as_deref()
            .copied()
            .map(|cache| cache.normalized(sent));
        if usage.cache.as_deref().copied() != normalized_cache {
            return Err(AgentEventValidationError::new(
                "standalone accounting cache usage is not normalized",
            ));
        }
        let expected_cached = normalized_cache
            .and_then(|cache| cache.read_tokens)
            .unwrap_or(usage.prompt_cached_tokens)
            .min(sent);
        if usage.prompt_cached_tokens != expected_cached
            || usage
                .prompt_cache_read_ceiling_tokens
                .is_some_and(|ceiling| ceiling < expected_cached || sent < ceiling)
        {
            return Err(AgentEventValidationError::new(
                "standalone accounting cached-token usage is not normalized",
            ));
        }
        if increment != Some(tau_proto::EstimatedApiCost::for_usage(usage, rates)) {
            return Err(AgentEventValidationError::new(
                "standalone accounting cost does not match normalized usage and rates",
            ));
        }
        Ok(())
    }

    fn proactive_threshold_source_is_valid(source: &tau_proto::CompactionThresholdSource) -> bool {
        match source {
            tau_proto::CompactionThresholdSource::ProviderDefault
            | tau_proto::CompactionThresholdSource::RoleThreshold => true,
            tau_proto::CompactionThresholdSource::NamedPolicy { name } => !name.trim().is_empty(),
            tau_proto::CompactionThresholdSource::NamedPolicies { names } => {
                !names.is_empty()
                    && names.iter().all(|name| !name.trim().is_empty())
                    && names.iter().collect::<HashSet<_>>().len() == names.len()
            }
        }
    }

    fn proactive_evidence_is_unclaimed(
        &self,
        evidence: &tau_proto::ProactiveCompactionEvidence,
    ) -> bool {
        !self.compaction_transactions.values().any(|transaction| {
            matches!(
                &transaction.started.trigger,
                tau_proto::StandaloneCompactionTrigger::AutomaticThresholdEvidence {
                    evidence: claimed
                } if claimed.provider_prompt_id == evidence.provider_prompt_id
            )
        }) && !self
            .automatic_compaction_decisions
            .values()
            .any(|decision| {
                decision.decision.evidence.as_ref().is_some_and(|claimed| {
                    claimed.provider_prompt_id == evidence.provider_prompt_id
                })
            })
    }

    /// Returns whether exact provider evidence is the newest unclaimed
    /// observation on the selected uncompacted branch.
    #[must_use]
    pub fn historical_proactive_evidence_is_valid(
        &self,
        evidence: &tau_proto::ProactiveCompactionEvidence,
        model: &tau_proto::ModelId,
    ) -> bool {
        let current = self
            .head
            .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
        let active_nodes = self
            .active_provider_window(current.as_option())
            .transcript
            .iter()
            .map(|(node_id, _)| *node_id)
            .collect::<HashSet<_>>();
        let Some(order) = self
            .inference_dispatch_order
            .iter()
            .position(|prompt_id| prompt_id == &evidence.provider_prompt_id)
        else {
            return false;
        };
        evidence.threshold > tau_proto::TokenCount::ZERO
            && !self.preceding_compaction_grew(&evidence.provider_prompt_id)
            && evidence.provider_input_tokens >= evidence.threshold
            && Self::proactive_threshold_source_is_valid(&evidence.threshold_source)
            && self.proactive_evidence_is_unclaimed(evidence)
            && self
                .inference_dispatches
                .get(&evidence.provider_prompt_id)
                .is_some_and(|dispatch| {
                    dispatch.finished
                        && dispatch.checkpoint.operation == tau_proto::PromptOperation::Inference
                        && &dispatch.checkpoint.model == model
                        && dispatch.provider_input_tokens == Some(evidence.provider_input_tokens)
                        && dispatch
                            .response_node
                            .is_some_and(|node_id| active_nodes.contains(&node_id))
                })
            && !self
                .inference_dispatch_order
                .iter_from(order.saturating_add(1))
                .filter_map(|prompt_id| self.inference_dispatches.get(prompt_id))
                .any(|dispatch| {
                    dispatch.finished
                        && &dispatch.checkpoint.model == model
                        && dispatch
                            .response_node
                            .is_some_and(|node_id| active_nodes.contains(&node_id))
                })
    }

    fn validate_compaction_started(
        &self,
        head: AgentHead,
        started: &tau_proto::AgentStandaloneCompactionStarted,
    ) -> Result<(), AgentEventValidationError> {
        if started.operation != tau_proto::PromptOperation::StandaloneCompaction {
            return Err(AgentEventValidationError::new(
                "standalone compaction start has non-standalone operation",
            ));
        }
        if self
            .compaction_transactions
            .contains_key(&started.transaction_id)
        {
            return Err(AgentEventValidationError::new(
                "duplicate standalone compaction transaction id",
            ));
        }
        if self
            .automatic_compaction_decisions
            .contains_key(&started.transaction_id)
            && !matches!(
                &started.trigger,
                tau_proto::StandaloneCompactionTrigger::AutomaticPolicy { decision_id }
                    if decision_id == &started.transaction_id
            )
            && !matches!(
                &started.trigger,
                tau_proto::StandaloneCompactionTrigger::AutomaticPreflightFailure {
                    decision_id: Some(decision_id),
                    ..
                } if decision_id == &started.transaction_id
            )
        {
            return Err(AgentEventValidationError::new(
                "standalone compaction transaction id is reserved by an automatic decision",
            ));
        }
        if let tau_proto::StandaloneCompactionTrigger::AutomaticPreflightFailure { reason, .. } =
            &started.trigger
            && *reason != tau_proto::StandaloneCompactionFailureReason::PrefixTooLarge
        {
            return Err(AgentEventValidationError::new(
                "automatic preflight failure has invalid authority or reason",
            ));
        }
        if let Some(previous_id) = self.compaction_transactions.order.last()
            && let Some(previous) = self.compaction_transactions.get(previous_id)
            && matches!(
                previous.outcome,
                Some(CompactionTransactionOutcome::Succeeded(_))
            )
            && previous.checkpoint.is_none()
            && previous.started.resume_through.is_some()
        {
            return Err(AgentEventValidationError::new(
                "successful standalone compaction requires its inference checkpoint",
            ));
        }
        if let tau_proto::StandaloneCompactionTrigger::ManualAgentTool {
            request_id,
            caller_agent_id,
            initiating_tool_call_id,
        } = &started.trigger
        {
            let Some(request) = self.manual_compaction_requests.get(request_id) else {
                return Err(AgentEventValidationError::new(
                    "manual-agent transaction references unknown request",
                ));
            };
            let tau_proto::ManualCompactionSource::Tool(source) = &request.requested.source else {
                return Err(AgentEventValidationError::new(
                    "manual-agent transaction references a non-tool request",
                ));
            };
            if !matches!(request.state, ManualCompactionRequestState::Waiting)
                || request.requested.target_agent_id != started.agent_id
                || source.caller_agent_id != *caller_agent_id
                || source.initiating_tool_call_id != *initiating_tool_call_id
                || request.requested.model != started.model
            {
                return Err(AgentEventValidationError::new(
                    "manual-agent transaction does not uniquely match its request",
                ));
            }
            let accepted = &request.requested;
            let valid_cut = match source.initiating_tool_name {
                tau_proto::ManualCompactionTool::Compact => {
                    started.resume_through.is_some_and(|resume| {
                        let valid_boundary = if started.supersedes.is_some() {
                            self.is_ancestor_head(started.cut, accepted.requested_target_head)
                        } else {
                            self.active_provider_window_contains(resume, started.cut)
                                && self.is_ancestor_head(accepted.requested_target_head, resume)
                        };
                        valid_boundary
                            && self.is_ancestor_head(accepted.requested_target_head, resume)
                            && self.has_complete_tool_round_for(
                                resume.as_option(),
                                &source.initiating_tool_call_id,
                            )
                    })
                }
                tau_proto::ManualCompactionTool::AgentCompact => {
                    if started.supersedes.is_some() {
                        self.is_ancestor_head(accepted.requested_target_head, head)
                            && started.resume_through.is_none_or(|resume| resume == head)
                    } else {
                        self.active_provider_window_contains(
                            accepted.requested_target_head,
                            started.cut,
                        ) && started.resume_through.is_none()
                    }
                }
            };
            if !valid_cut {
                return Err(AgentEventValidationError::new(
                    "manual-agent transaction does not honor its accepted target boundary",
                ));
            }
        }
        if let tau_proto::StandaloneCompactionTrigger::ManualUi { request_id } = &started.trigger {
            let Some(request) = self.manual_compaction_requests.get(request_id) else {
                return Err(AgentEventValidationError::new(
                    "manual UI transaction references unknown request",
                ));
            };
            let accepted = &request.requested;
            // Acceptance pins ancestry, not the eventual closed boundary. The
            // common checks below enforce the active window and failed cut.
            let valid_cut = self.is_ancestor_head(accepted.requested_target_head, head)
                && started.resume_through.is_none_or(|resume| resume == head);
            let eligible_automatic_finished = accepted
                .ui_source()
                .and_then(|source| source.eligible_automatic_transaction_id.as_ref())
                .is_none_or(|id| self.valid_recorded_ui_predecessor(id));
            if !matches!(request.state, ManualCompactionRequestState::Waiting)
                || !matches!(
                    accepted.source,
                    tau_proto::ManualCompactionSource::UiCompact { .. }
                )
                || accepted.target_agent_id != started.agent_id
                || accepted.model != started.model
                || !self.matches_ui_compaction_generation(accepted.target_generation)
                || !eligible_automatic_finished
                || !valid_cut
            {
                return Err(AgentEventValidationError::new(
                    "manual UI transaction does not uniquely match its queued request",
                ));
            }
        }
        let reactive_prompt_id = match &started.trigger {
            tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow {
                failed_agent_prompt_id,
            }
            | tau_proto::StandaloneCompactionTrigger::ReactivePreflightFailure {
                failed_agent_prompt_id,
                ..
            } => Some(failed_agent_prompt_id),
            _ => None,
        };
        if let Some(failed_agent_prompt_id) = reactive_prompt_id {
            if matches!(
                started.trigger,
                tau_proto::StandaloneCompactionTrigger::ReactivePreflightFailure {
                    reason,
                    ..
                } if reason != tau_proto::StandaloneCompactionFailureReason::PrefixTooLarge
            ) {
                return Err(AgentEventValidationError::new(
                    "reactive preflight failure has invalid reason",
                ));
            }
            let Some(dispatch) = self.inference_dispatches.get(failed_agent_prompt_id) else {
                return Err(AgentEventValidationError::new(
                    "reactive compaction references unknown inference checkpoint",
                ));
            };
            let checkpoint = &dispatch.checkpoint;
            if !dispatch.finished
                || !dispatch.recovery_disposition.plans_compaction()
                || checkpoint.operation != tau_proto::PromptOperation::Inference
                || checkpoint.model != started.model
                || !self.active_provider_window_contains(head, started.cut)
                || started
                    .resume_through
                    .is_none_or(|resume| !self.is_ancestor_head(checkpoint.through, resume))
                || self.compaction_transactions.values().any(|transaction| {
                    matches!(
                        &transaction.started.trigger,
                        tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow {
                            failed_agent_prompt_id: claimed
                        } | tau_proto::StandaloneCompactionTrigger::ReactivePreflightFailure {
                            failed_agent_prompt_id: claimed,
                            ..
                        } if claimed == failed_agent_prompt_id
                    )
                })
            {
                return Err(AgentEventValidationError::new(
                    "reactive compaction does not uniquely match its planned inference recovery",
                ));
            }
        }
        if let tau_proto::StandaloneCompactionTrigger::AutomaticThresholdEvidence { evidence } =
            &started.trigger
            && !self.historical_proactive_evidence_is_valid(evidence, &started.model)
        {
            return Err(AgentEventValidationError::new(
                "automatic threshold start lacks unique exact provider evidence",
            ));
        }
        let automatic_decision_id = match &started.trigger {
            tau_proto::StandaloneCompactionTrigger::AutomaticPolicy { decision_id } => {
                Some(decision_id)
            }
            tau_proto::StandaloneCompactionTrigger::AutomaticPreflightFailure {
                decision_id: Some(decision_id),
                ..
            } => Some(decision_id),
            _ => None,
        };
        if let Some(decision_id) = automatic_decision_id {
            let Some(decision) = self.automatic_compaction_decisions.get(decision_id) else {
                return Err(AgentEventValidationError::new(
                    "automatic compaction references unknown terminal decision",
                ));
            };
            if !decision.state.is_ready()
                || started.transaction_id != *decision_id
                || !self.is_ancestor_head(started.cut, decision.cut)
                || started.model != decision.decision.model
                || started.resume_through != Some(head)
                || started.supersedes.as_ref().is_some_and(|id| {
                    !self.compaction_transactions.get(id).is_some_and(|transaction| {
                        matches!(&transaction.outcome, Some(CompactionTransactionOutcome::Failed(failed))
                            if self.automatic_compaction_retry_is_ready(failed, head, None))
                    })
                })
            {
                return Err(AgentEventValidationError::new(
                    "automatic compaction does not uniquely claim its terminal decision",
                ));
            }
        }
        if !self.active_provider_window_contains(head, started.cut) {
            return Err(AgentEventValidationError::new(
                "standalone compaction cut must occur in its selected logical active window",
            ));
        }
        if self
            .compaction_transactions
            .values()
            .any(|transaction| transaction.outcome.is_none())
        {
            return Err(AgentEventValidationError::new(
                "another standalone compaction transaction is active",
            ));
        }
        if let tau_proto::StandaloneCompactionTrigger::AutomaticContextRetreat {
            failed_transaction_id,
            ..
        }
        | tau_proto::StandaloneCompactionTrigger::AutomaticOutputLengthContinuation {
            failed_transaction_id,
        } = &started.trigger
            && (started.supersedes.as_ref() != Some(failed_transaction_id)
                || self
                    .pending_compaction_successor(failed_transaction_id)
                    .is_none())
        {
            return Err(AgentEventValidationError::new(
                "rolling compaction start has no pending reservation",
            ));
        }
        if let Some(id) = &started.supersedes {
            let automatic_retreat = matches!(
                &started.trigger,
                tau_proto::StandaloneCompactionTrigger::AutomaticContextRetreat {
                    failed_transaction_id,
                    ..
                } if failed_transaction_id == id
            );
            let output_continuation = matches!(
                &started.trigger,
                tau_proto::StandaloneCompactionTrigger::AutomaticOutputLengthContinuation {
                    failed_transaction_id,
                } if failed_transaction_id == id
            );
            let transient_retry = matches!(
                &started.trigger,
                tau_proto::StandaloneCompactionTrigger::AutomaticThresholdEvidence { .. }
                    | tau_proto::StandaloneCompactionTrigger::AutomaticPolicy { .. }
                    | tau_proto::StandaloneCompactionTrigger::AutomaticPreflightFailure { .. }
                    | tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow { .. }
                    | tau_proto::StandaloneCompactionTrigger::ReactivePreflightFailure { .. }
            ) && self.compaction_transactions.get(id).is_some_and(|transaction| {
                matches!(&transaction.outcome, Some(CompactionTransactionOutcome::Failed(failed))
                    if self.automatic_compaction_retry_is_ready(failed, head, None))
            });
            if !automatic_retreat
                && !output_continuation
                && !transient_retry
                && !matches!(
                    started.trigger,
                    tau_proto::StandaloneCompactionTrigger::Manual
                        | tau_proto::StandaloneCompactionTrigger::ManualAgentTool { .. }
                        | tau_proto::StandaloneCompactionTrigger::ManualUi { .. }
                )
            {
                return Err(AgentEventValidationError::new(
                    "only an explicit manual compaction may supersede a failed transaction",
                ));
            }
            let Some(previous) = self.compaction_transactions.get(id) else {
                return Err(AgentEventValidationError::new(
                    "standalone compaction supersedes unknown transaction",
                ));
            };
            if !matches!(
                previous.outcome,
                Some(CompactionTransactionOutcome::Failed(_))
            ) {
                return Err(AgentEventValidationError::new(
                    "standalone compaction may supersede only a failed transaction",
                ));
            }
            if automatic_retreat {
                let Some(CompactionTransactionOutcome::Failed(failed)) = previous.outcome.as_ref()
                else {
                    unreachable!("failed outcome checked above")
                };
                let plan_matches = failed.context_retreat.as_ref().is_some_and(|plan| {
                    plan.transaction_id == started.transaction_id
                        && plan.compact_prompt_id == started.compact_prompt_id
                        && plan.cut == started.cut
                        && plan.model == started.model
                        && plan.originator == started.originator
                        && plan.resume_through == started.resume_through
                        && matches!(
                            &started.trigger,
                            tau_proto::StandaloneCompactionTrigger::AutomaticContextRetreat {
                                roll_through,
                                ..
                            } if *roll_through == plan.roll_through
                        )
                });
                if !matches!(
                    failed.reason,
                    tau_proto::StandaloneCompactionFailureReason::ContextWindowExceeded
                        | tau_proto::StandaloneCompactionFailureReason::MessageTooLarge
                        | tau_proto::StandaloneCompactionFailureReason::LocalSummaryUnusable
                ) || !plan_matches
                    || started.cut == previous.started.cut
                {
                    return Err(AgentEventValidationError::new(
                        "automatic context retreat does not exactly claim its committed strict-predecessor plan",
                    ));
                }
            }
            if output_continuation {
                let Some(CompactionTransactionOutcome::Failed(failed)) = previous.outcome.as_ref()
                else {
                    unreachable!("failed outcome checked above");
                };
                if !failed
                    .output_length_continuation
                    .as_ref()
                    .is_some_and(|plan| {
                        plan.transaction_id == started.transaction_id
                            && plan.compact_prompt_id == started.compact_prompt_id
                    })
                    || started.cut != previous.started.cut
                    || started.model != previous.started.model
                    || started.originator != previous.started.originator
                    || started.resume_through != previous.started.resume_through
                {
                    return Err(AgentEventValidationError::new(
                        "summary continuation does not exactly claim its committed same-cut plan",
                    ));
                }
            }
            let current = head;
            if self
                .unresolved_standalone_compaction_failure(&started.model, current)
                .as_ref()
                .map(|failed| &failed.transaction_id)
                != Some(id)
                || previous.started.model != started.model
            {
                return Err(AgentEventValidationError::new(
                    "standalone compaction must supersede the latest matching unresolved failure",
                ));
            }
            let preserves_resume = previous
                .started
                .resume_through
                .is_none_or(|previous_resume| {
                    started
                        .resume_through
                        .is_some_and(|resume| self.is_ancestor_head(previous_resume, resume))
                });
            // A replacement boundary is physically newer than its preserved
            // suffix, but logically precedes it. The exact retreat plan above
            // already validates that provider-order relation.
            let explicit_replacement_cut = matches!(
                started.trigger,
                tau_proto::StandaloneCompactionTrigger::Manual
                    | tau_proto::StandaloneCompactionTrigger::ManualAgentTool { .. }
                    | tau_proto::StandaloneCompactionTrigger::ManualUi { .. }
            ) && self
                .standalone_compaction_recovery_cut(previous.started.cut, head)
                == Some(started.cut);
            if (!automatic_retreat
                && !transient_retry
                && !explicit_replacement_cut
                && !self.is_ancestor_head(started.cut, previous.started.cut))
                || !preserves_resume
            {
                return Err(AgentEventValidationError::new(
                    "superseding compaction must preserve or retreat the cut and preserve the owed resume branch",
                ));
            }
        }
        Ok(())
    }

    fn validate_prompt_started(
        &self,
        started: &tau_proto::AgentPromptStarted,
    ) -> Result<(), AgentEventValidationError> {
        if self.prompt_starts.contains_key(&started.agent_prompt_id) {
            return Err(AgentEventValidationError::new(
                "duplicate agent prompt materialization fact",
            ));
        }
        match (&started.outer_turn_id, started.operation) {
            (Some(turn_id), tau_proto::PromptOperation::Inference) => {
                if self.outer_turns.active.as_ref() != Some(turn_id)
                    || !matches!(
                        self.outer_turns.by_id.get(turn_id),
                        Some(fold)
                            if fold.session_id == started.session_id && !fold.finished
                    )
                {
                    return Err(AgentEventValidationError::new(
                        "agent prompt outer turn is absent, closed, or in another session",
                    ));
                }
            }
            (Some(_), tau_proto::PromptOperation::StandaloneCompaction) => {
                return Err(AgentEventValidationError::new(
                    "standalone compaction cannot belong to an outer turn",
                ));
            }
            (None, _) => {
                // Missing correlation is accepted only as explicit legacy data;
                // forward writers always populate ordinary inference ownership.
            }
        }

        match self.prompt_started_owner_matches(started) {
            None => {
                return Err(AgentEventValidationError::new(
                    "agent prompt materialization must uniquely match one unresolved dispatch owner",
                ));
            }
            Some(false) => {
                return Err(AgentEventValidationError::new(
                    "agent prompt materialization mismatches its unresolved dispatch owner",
                ));
            }
            Some(true) => {}
        }
        Ok(())
    }

    /// Returns the exact durable materialization fact for one provider prompt.
    #[must_use]
    pub fn prompt_started(
        &self,
        prompt_id: &tau_proto::AgentPromptId,
    ) -> Option<&tau_proto::AgentPromptStarted> {
        self.prompt_starts.get(prompt_id)
    }

    /// Return whether this exact outer turn remains durably open.
    #[must_use]
    pub fn outer_turn_is_open(&self, turn_id: &tau_proto::AgentOuterTurnId) -> bool {
        self.outer_turns.active.as_ref() == Some(turn_id)
            && self
                .outer_turns
                .by_id
                .get(turn_id)
                .is_some_and(|turn| !turn.finished)
    }

    /// Returns the selected-branch output-length repair authorized by durable
    /// typed lineage.
    #[must_use]
    pub fn output_length_continuation_recovery(&self) -> Option<OutputLengthContinuationRecovery> {
        let (_, source) = self.active_output_length_plan()?;
        let tau_proto::OutputLengthDisposition::ContinuationPlanned {
            outer_turn_id,
            successor_agent_prompt_id,
            ordinal: 1,
            limit: 1,
        } = &source.output_length_disposition
        else {
            return None;
        };
        let selected = self.head;
        if source.output_length_steer_node.is_none() {
            if selected != source.output_length_plan_node {
                return Some(OutputLengthContinuationRecovery::BranchInvalid {
                    source: source.checkpoint.clone(),
                    successor_agent_prompt_id: successor_agent_prompt_id.clone(),
                    outer_turn_id: outer_turn_id.clone(),
                });
            }
            return Some(OutputLengthContinuationRecovery::SteerNeeded {
                source: source.checkpoint.clone(),
                successor_agent_prompt_id: successor_agent_prompt_id.clone(),
                outer_turn_id: outer_turn_id.clone(),
            });
        }
        let steer_node = source.output_length_steer_node?;
        if selected != Some(steer_node) {
            return Some(OutputLengthContinuationRecovery::BranchInvalid {
                source: source.checkpoint.clone(),
                successor_agent_prompt_id: successor_agent_prompt_id.clone(),
                outer_turn_id: outer_turn_id.clone(),
            });
        }
        Some(OutputLengthContinuationRecovery::OwnerNeeded {
            source: source.checkpoint.clone(),
            successor_agent_prompt_id: successor_agent_prompt_id.clone(),
            outer_turn_id: outer_turn_id.clone(),
            through: tau_proto::AgentHead::Node(steer_node),
        })
    }

    /// Returns the next exact repair step for one active-turn output-length
    /// plan that is no longer an ancestor of the selected transcript head.
    #[must_use]
    pub fn output_length_dormant_repair(&self) -> Option<OutputLengthDormantRepair> {
        self.output_length_repair_step(true)
    }

    /// Continue an already committed synthetic sequence even if navigation
    /// returned to the original branch while a step awaited admission.
    #[must_use]
    pub fn continue_output_length_dormant_repair(&self) -> Option<OutputLengthDormantRepair> {
        self.output_length_repair_step(false)
    }

    fn output_length_repair_step(
        &self,
        require_deselection: bool,
    ) -> Option<OutputLengthDormantRepair> {
        let active = self.outer_turns.active.as_ref()?;
        let selected = self
            .head
            .map(tau_proto::AgentHead::Node)
            .unwrap_or(tau_proto::AgentHead::Root);
        let (source_prompt_id, source) =
            self.inference_dispatch_order
                .iter()
                .rev()
                .find_map(|prompt_id| {
                    let dispatch = self.inference_dispatches.get(prompt_id)?;
                    matches!(
                        &dispatch.output_length_disposition,
                        tau_proto::OutputLengthDisposition::ContinuationPlanned {
                            outer_turn_id,
                            ordinal: 1,
                            limit: 1,
                            ..
                        } if outer_turn_id == active
                    )
                    .then_some((prompt_id, dispatch))
                })?;
        let tau_proto::OutputLengthDisposition::ContinuationPlanned {
            outer_turn_id,
            successor_agent_prompt_id,
            ..
        } = &source.output_length_disposition
        else {
            return None;
        };
        let plan_node = source.output_length_plan_node?;
        if require_deselection
            && self.is_ancestor_head(tau_proto::AgentHead::Node(plan_node), selected)
        {
            return None;
        }
        let Some(steer_node) = source.output_length_steer_node else {
            return Some(OutputLengthDormantRepair::Steer {
                source: source.checkpoint.clone(),
                successor_agent_prompt_id: successor_agent_prompt_id.clone(),
                outer_turn_id: outer_turn_id.clone(),
                parent: tau_proto::AgentHead::Node(plan_node),
            });
        };
        let owner = self.inference_dispatches.values().find(|dispatch| {
            dispatch
                .checkpoint
                .output_length_continuation
                .as_ref()
                .is_some_and(|owner| owner.source_agent_prompt_id == *source_prompt_id)
        });
        let Some(owner) = owner else {
            return Some(OutputLengthDormantRepair::Owner {
                source: source.checkpoint.clone(),
                successor_agent_prompt_id: successor_agent_prompt_id.clone(),
                outer_turn_id: outer_turn_id.clone(),
                through: tau_proto::AgentHead::Node(steer_node),
                plan_parent: tau_proto::AgentHead::Node(plan_node),
            });
        };
        if !owner.finished {
            if self
                .prompt_starts
                .contains_key(&owner.checkpoint.agent_prompt_id)
            {
                return None;
            }
            return Some(OutputLengthDormantRepair::Terminal {
                owner: owner.checkpoint.clone(),
                parent: tau_proto::AgentHead::Node(steer_node),
            });
        }
        let tau_proto::OutputLengthDisposition::ContinuationTerminal {
            outer_turn_id: terminal_turn,
            outcome: tau_proto::OutputLengthContinuationOutcome::Failed,
            outer_turn_finish_owed: true,
            ..
        } = &owner.output_length_disposition
        else {
            return None;
        };
        if terminal_turn != outer_turn_id || !self.outer_turn_is_open(outer_turn_id) {
            return None;
        }
        Some(OutputLengthDormantRepair::Finish {
            outer_turn_id: outer_turn_id.clone(),
            parent: tau_proto::AgentHead::Node(owner.response_node?),
        })
    }

    /// Returns the active selected-branch turn whose current reasoning-only run
    /// has already spent its output-length continuation.
    #[must_use]
    pub fn output_length_budget_spent_outer_turn(&self) -> Option<tau_proto::AgentOuterTurnId> {
        let active = self.outer_turns.active.as_ref()?;
        let selected_head = self
            .head
            .map(tau_proto::AgentHead::Node)
            .unwrap_or(tau_proto::AgentHead::Root);
        for prompt_id in self.inference_dispatch_order.iter().rev() {
            let Some(dispatch) = self.inference_dispatches.get(prompt_id) else {
                continue;
            };
            let selected = dispatch.response_node.is_some_and(|response_node| {
                self.is_ancestor_head(tau_proto::AgentHead::Node(response_node), selected_head)
            });
            if !selected {
                continue;
            }
            if dispatch.rearms_output_length {
                return None;
            }
            if matches!(
                &dispatch.output_length_disposition,
                tau_proto::OutputLengthDisposition::ContinuationPlanned {
                    outer_turn_id,
                    ordinal: 1,
                    limit: 1,
                    ..
                } if outer_turn_id == active
            ) {
                return Some(active.clone());
            }
        }
        None
    }

    /// Returns whether this committed selected-branch response durably rearms
    /// output-length recovery for its current reasoning-only run.
    #[must_use]
    pub fn output_length_response_rearms_budget(
        &self,
        prompt_id: &tau_proto::AgentPromptId,
    ) -> bool {
        let Some(dispatch) = self.inference_dispatches.get(prompt_id) else {
            return false;
        };
        let selected_head = self
            .head
            .map(tau_proto::AgentHead::Node)
            .unwrap_or(tau_proto::AgentHead::Root);
        dispatch.rearms_output_length
            && dispatch.response_node.is_some_and(|response_node| {
                self.is_ancestor_head(tau_proto::AgentHead::Node(response_node), selected_head)
            })
    }

    /// Resolves an inference's original output-length owner through validated
    /// compaction and reserved provider-retry predecessors.
    #[must_use]
    pub fn output_length_lineage_owner_for_prompt(
        &self,
        prompt_id: &tau_proto::AgentPromptId,
    ) -> Option<tau_proto::OutputLengthContinuationOwner> {
        self.output_length_lineage_owner(prompt_id).cloned()
    }

    /// Borrow the explicit continuation from its exact reserved checkpoint.
    fn output_length_lineage_owner(
        &self,
        prompt_id: &tau_proto::AgentPromptId,
    ) -> Option<&tau_proto::OutputLengthContinuationOwner> {
        let index = self
            .inference_dispatches
            .get(prompt_id)?
            .output_length_owner_index?;
        let root = self.inference_dispatch_order.get(index)?;
        self.inference_dispatches
            .get(root)?
            .checkpoint
            .output_length_continuation
            .as_ref()
    }

    /// Fold the predecessor's index once rather than walking all earlier
    /// provider attempts on every retry. Checkpoint validation has already
    /// checked the exact reservation or the transaction's sole checkpoint.
    fn output_length_owner_index(
        &self,
        checkpoint: &tau_proto::AgentInferenceDispatchStarted,
    ) -> Option<usize> {
        if checkpoint.output_length_continuation.is_some() {
            return Some(self.inference_dispatch_order.len());
        }
        let source = if let Some(id) = &checkpoint.transaction_id {
            self.successful_reactive_source(id)?
        } else {
            &self
                .provider_retry_source(&checkpoint.agent_prompt_id)?
                .agent_prompt_id
        };
        self.inference_dispatches
            .get(source)?
            .output_length_owner_index
    }

    /// Resolves the original output-length owner before a successful reactive
    /// transaction has checkpointed its successor.
    #[must_use]
    pub fn output_length_lineage_owner_for_transaction(
        &self,
        transaction_id: &tau_proto::CompactionTransactionId,
    ) -> Option<tau_proto::OutputLengthContinuationOwner> {
        self.output_length_lineage_owner_for_prompt(
            self.successful_reactive_source(transaction_id)?,
        )
    }

    /// A completed replacement may inherit the recovery owner of the exact
    /// inference whose rejection authorized this compaction chain.
    fn successful_reactive_source(
        &self,
        id: &tau_proto::CompactionTransactionId,
    ) -> Option<&tau_proto::AgentPromptId> {
        let transaction = self.compaction_transactions.get(id)?;
        if !matches!(
            transaction.outcome,
            Some(CompactionTransactionOutcome::Succeeded(_))
        ) {
            return None;
        }
        // An explicit repair inherits the rejected inference's spent budget,
        // not its automatic retry or provider-watch authority.
        use tau_proto::StandaloneCompactionTrigger as Trigger;
        let mut current = transaction;
        let source = loop {
            let previous = match &current.started.trigger {
                Trigger::ReactiveContextOverflow {
                    failed_agent_prompt_id,
                }
                | Trigger::ReactivePreflightFailure {
                    failed_agent_prompt_id,
                    ..
                } => break failed_agent_prompt_id,
                Trigger::AutomaticContextRetreat {
                    failed_transaction_id,
                    ..
                }
                | Trigger::AutomaticOutputLengthContinuation {
                    failed_transaction_id,
                } => failed_transaction_id,
                Trigger::Manual | Trigger::ManualUi { .. } | Trigger::ManualAgentTool { .. } => {
                    current.started.supersedes.as_ref()?
                }
                _ => return None,
            };
            // Validated links point strictly backwards in commit order.
            current = self.compaction_transactions.get(previous)?;
        };
        let dispatch = self.inference_dispatches.get(source)?;
        let owner = self.output_length_lineage_owner(source)?;
        if !dispatch.recovery_disposition.plans_compaction()
            || !self.outer_turn_is_open(&owner.outer_turn_id)
            || self.outer_turns.active.as_ref() != Some(&owner.outer_turn_id)
        {
            return None;
        }
        // Another model may already have settled or rearmed this turn.
        let settled = self
            .inference_dispatch_order
            .iter_from(dispatch.output_length_owner_index?)
            .any(|prompt| {
                let later = &self.inference_dispatches[prompt];
                matches!(&later.output_length_disposition,
                    tau_proto::OutputLengthDisposition::ContinuationTerminal { outer_turn_id, .. }
                    if outer_turn_id == &owner.outer_turn_id)
                    || self.output_length_response_rearms_budget(prompt)
            });
        (!settled).then_some(source)
    }

    /// Returns the durable harness-authored attempt for one finished inference.
    #[must_use]
    pub fn provider_attempt_for_prompt(
        &self,
        prompt_id: &tau_proto::AgentPromptId,
    ) -> Option<tau_proto::ProviderAttempt> {
        let dispatch = self.inference_dispatches.get(prompt_id)?;
        dispatch
            .finished
            .then_some(dispatch.provider_attempt)
            .flatten()
    }

    /// Returns the canonical ordinary provider prompt that committed one
    /// transcript response node.
    #[must_use]
    pub fn provider_prompt_for_response_node(
        &self,
        node_id: NodeId,
    ) -> Option<tau_proto::AgentPromptId> {
        self.inference_dispatch_order
            .iter()
            .rev()
            .find(|prompt_id| {
                self.inference_dispatches
                    .get(*prompt_id)
                    .is_some_and(|dispatch| dispatch.response_node == Some(node_id))
            })
            .cloned()
    }

    /// Finds exactly one active-turn plan not yet claimed by a successor owner.
    fn active_output_length_plan(
        &self,
    ) -> Option<(&tau_proto::AgentPromptId, &InferenceDispatchFold)> {
        let active = self.outer_turns.active.as_ref()?;
        let mut plans = self
            .inference_dispatches
            .iter()
            .filter(|(source_id, dispatch)| {
                matches!(
                    &dispatch.output_length_disposition,
                    tau_proto::OutputLengthDisposition::ContinuationPlanned {
                        outer_turn_id, ..
                    } if outer_turn_id == active
                ) && !self.inference_dispatches.values().any(|candidate| {
                    candidate
                        .checkpoint
                        .output_length_continuation
                        .as_ref()
                        .is_some_and(|owner| &owner.source_agent_prompt_id == *source_id)
                })
            });
        let plan = plans.next()?;
        plans.next().is_none().then_some(plan)
    }

    /// Projects the latest selected-lineage terminal output-limit status for
    /// sticky watcher restoration after a cold restart.
    #[must_use]
    pub fn output_length_terminal_incomplete(&self) -> Option<OutputLengthTerminalIncomplete> {
        let selected_head = self
            .head
            .map(tau_proto::AgentHead::Node)
            .unwrap_or(tau_proto::AgentHead::Root);
        let (prompt_id, dispatch) =
            self.inference_dispatch_order
                .iter()
                .rev()
                .find_map(|prompt_id| {
                    let dispatch = self.inference_dispatches.get(prompt_id)?;
                    let selected = if dispatch.finished {
                        dispatch.response_node.is_some_and(|response_node| {
                            self.is_ancestor_head(
                                tau_proto::AgentHead::Node(response_node),
                                selected_head,
                            )
                        })
                    } else {
                        dispatch.head_move_generation == self.head_move_generation
                            && self.is_ancestor_head(dispatch.checkpoint.through, selected_head)
                    };
                    selected.then_some((prompt_id, dispatch))
                })?;
        if !dispatch.finished {
            return None;
        }
        (matches!(
            dispatch.output_length_disposition,
            tau_proto::OutputLengthDisposition::ContinuationTerminal {
                outcome: tau_proto::OutputLengthContinuationOutcome::Incomplete,
                ..
            }
        ) || (dispatch.output_length_disposition == tau_proto::OutputLengthDisposition::None
            && dispatch.provider_stop_reason == Some(tau_proto::ProviderStopReason::Length)))
        .then(|| {
            dispatch
                .provider_attempt
                .map(|provider_attempt| OutputLengthTerminalIncomplete {
                    agent_prompt_id: prompt_id.clone(),
                    provider_attempt,
                })
        })
        .flatten()
    }

    /// Returns the sole explicit authority to repair a missing outer-turn
    /// finish after an output-length successor terminal committed.
    #[must_use]
    pub fn output_length_outer_turn_finish_repair(&self) -> Option<tau_proto::AgentOuterTurnId> {
        let active = self.outer_turns.active.as_ref()?;
        let outer_turn_id = self
            .inference_dispatch_order
            .iter()
            .rev()
            .find_map(|prompt_id| {
                let dispatch = self.inference_dispatches.get(prompt_id)?;
                match &dispatch.output_length_disposition {
                    tau_proto::OutputLengthDisposition::ContinuationTerminal {
                        outer_turn_id,
                        outer_turn_finish_owed: true,
                        ..
                    } if outer_turn_id == active => Some(outer_turn_id),
                    tau_proto::OutputLengthDisposition::None
                    | tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
                    | tau_proto::OutputLengthDisposition::ContinuationTerminal { .. } => None,
                }
            })?;
        self.outer_turn_is_open(outer_turn_id)
            .then(|| outer_turn_id.clone())
    }

    /// Returns whether a compact materialization fact may acquire its sole live
    /// continuation before prompt construction mutates runtime bookkeeping.
    #[must_use]
    pub fn prompt_started_can_materialize(&self, started: &tau_proto::AgentPromptStarted) -> bool {
        !self.prompt_starts.contains_key(&started.agent_prompt_id)
            && self.prompt_started_owner_matches(started) == Some(true)
    }

    /// Returns whether a folded materialization fact still has its exact
    /// unresolved durable dispatch owner.
    #[must_use]
    pub fn prompt_started_is_dispatchable(&self, started: &tau_proto::AgentPromptStarted) -> bool {
        self.prompt_starts.get(&started.agent_prompt_id) == Some(started)
            && self.prompt_started_owner_matches(started) == Some(true)
    }

    /// Returns `None` unless exactly one owner has this prompt id, otherwise
    /// whether that owner is unresolved and matches every durable correlation.
    fn prompt_started_owner_matches(
        &self,
        started: &tau_proto::AgentPromptStarted,
    ) -> Option<bool> {
        let inference_owner = self.inference_dispatches.get(&started.agent_prompt_id);
        let episode_id = self.provider_episode_id(&started.agent_prompt_id);
        let mut compaction_owners = self
            .compaction_transactions
            .values()
            .filter(|transaction| &transaction.started.compact_prompt_id == episode_id);
        let compaction_owner = compaction_owners.next();
        if usize::from(inference_owner.is_some())
            + usize::from(compaction_owner.is_some())
            + usize::from(compaction_owners.next().is_some())
            != 1
        {
            return None;
        }
        Some(match (inference_owner, compaction_owner) {
            (Some(dispatch), None) => {
                !dispatch.finished
                    && dispatch.checkpoint.model == started.model
                    && dispatch.checkpoint.operation == started.operation
                    && started.operation == tau_proto::PromptOperation::Inference
            }
            (None, Some(transaction)) => {
                transaction.outcome.is_none()
                    && !self
                        .provider_retries
                        .failures
                        .contains_key(&started.agent_prompt_id)
                    && transaction.started.model == started.model
                    && transaction.started.operation == started.operation
                    && started.operation == tau_proto::PromptOperation::StandaloneCompaction
            }
            _ => false,
        })
    }

    fn validate_manual_compaction_requested(
        &self,
        requested: &tau_proto::AgentManualCompactionRequested,
    ) -> Result<(), AgentEventValidationError> {
        let ui_request = matches!(
            requested.source,
            tau_proto::ManualCompactionSource::UiCompact { .. }
        );
        if let Some(source) = requested.ui_source() {
            if source.target_role.is_empty() {
                return Err(AgentEventValidationError::new(
                    "UI compaction request has no effective role identity",
                ));
            }
            let eligible_transaction = source.eligible_automatic_transaction_id.as_ref();
            let active_transaction = eligible_transaction.is_some_and(|id| {
                self.compaction_transactions
                    .get(id)
                    .is_some_and(|transaction| {
                        transaction.outcome.is_none()
                            && !self.manual_compaction_episode(transaction)
                    })
            });
            let active_decision = eligible_transaction.is_some_and(|id| {
                self.automatic_compaction_decisions
                    .get(id)
                    .is_some_and(|decision| decision.state.is_awaiting_start())
            });
            let any_active_automatic = self.compaction_transactions.values().any(|transaction| {
                transaction.outcome.is_none() && !self.manual_compaction_episode(transaction)
            }) || self
                .automatic_compaction_decisions
                .values()
                .any(|decision| decision.state.is_awaiting_start());
            if eligible_transaction.is_some() != (active_transaction || active_decision)
                || eligible_transaction.is_none() && any_active_automatic
            {
                return Err(AgentEventValidationError::new(
                    "UI compaction request has invalid automatic precedence authority",
                ));
            }
        }
        if self
            .manual_compaction_requests
            .contains_key(&requested.request_id)
        {
            return Err(AgentEventValidationError::new(
                "duplicate manual compaction request id",
            ));
        }
        if self
            .manual_compaction_requests
            .values()
            .any(|request| matches!(request.state, ManualCompactionRequestState::Waiting))
            || self.compaction_transactions.values().any(|transaction| {
                (transaction.outcome.is_none() || transaction.successor_pending)
                    && (!ui_request || self.manual_compaction_episode(transaction))
            })
        {
            return Err(AgentEventValidationError::new(
                "another compaction request or transaction is pending",
            ));
        }
        if let tau_proto::ManualCompactionSource::Tool(source) = &requested.source {
            if source.initiating_tool_name == tau_proto::ManualCompactionTool::Compact
                && (source.caller_agent_id != requested.target_agent_id || !source.resume_inference)
            {
                return Err(AgentEventValidationError::new(
                    "self compaction request has different caller and target",
                ));
            }
            if source.initiating_tool_name == tau_proto::ManualCompactionTool::AgentCompact
                && (source.caller_agent_id == requested.target_agent_id || source.resume_inference)
            {
                return Err(AgentEventValidationError::new(
                    "cross-agent compaction request targets its caller",
                ));
            }
        }
        if !self.is_ancestor_head(
            requested.requested_target_head,
            requested.requested_target_head,
        ) {
            return Err(AgentEventValidationError::new(
                "manual compaction request references an unknown target head",
            ));
        }
        if requested.target_generation
            != self
                .ordinary_inference_generation
                .materialized_prompt_generation()
        {
            return Err(AgentEventValidationError::new(
                "manual compaction request has a stale target generation",
            ));
        }
        Ok(())
    }

    fn validate_self_compaction_delivery(
        &self,
        steered: &tau_proto::AgentPromptSteered,
    ) -> Result<(), AgentEventValidationError> {
        let Some(terminal) = &steered.self_compaction_terminal else {
            return Ok(());
        };
        if self
            .self_compaction_deliveries
            .contains_key(&terminal.request_id)
        {
            return Err(AgentEventValidationError::new(
                "duplicate self-compaction terminal delivery",
            ));
        }
        let Some(request) = self.manual_compaction_requests.get(&terminal.request_id) else {
            return Err(AgentEventValidationError::new(
                "self-compaction delivery references unknown request",
            ));
        };
        let tau_proto::ManualCompactionSource::Tool(source) = &request.requested.source else {
            return Err(AgentEventValidationError::new(
                "self-compaction delivery references a non-tool request",
            ));
        };
        if !source.resume_inference
            || source.caller_agent_id != request.requested.target_agent_id
            || source.initiating_tool_call_id != terminal.tool_call_id
            || !steered.inference_activation
            || !steered.message_class.is_internal()
        {
            return Err(AgentEventValidationError::new(
                "self-compaction delivery correlation does not match request",
            ));
        }
        let matches_outcome = match (&terminal.outcome, &request.state) {
            (
                tau_proto::SelfCompactionTerminalOutcome::RequestFailed { reason },
                ManualCompactionRequestState::Failed(failed),
            ) => terminal.transaction_id.is_none() && *reason == failed.reason,
            (_, ManualCompactionRequestState::Started(transaction_id))
                if terminal.transaction_id.as_ref() == Some(transaction_id) =>
            {
                self.compaction_transactions
                    .get(transaction_id)
                    .and_then(|transaction| transaction.outcome.as_ref())
                    .is_some_and(|outcome| match (&terminal.outcome, outcome) {
                        (
                            tau_proto::SelfCompactionTerminalOutcome::Compacted,
                            CompactionTransactionOutcome::Succeeded(_),
                        ) => true,
                        (
                            tau_proto::SelfCompactionTerminalOutcome::Failed { reason },
                            CompactionTransactionOutcome::Failed(failed),
                        ) => *reason == failed.reason,
                        _ => false,
                    })
            }
            _ => false,
        };
        if !matches_outcome {
            return Err(AgentEventValidationError::new(
                "self-compaction delivery does not match durable terminal outcome",
            ));
        }
        Ok(())
    }

    fn validate_output_length_steer(
        &self,
        head: Option<NodeId>,
        steered: &tau_proto::AgentPromptSteered,
    ) -> Result<(), AgentEventValidationError> {
        if steered.internal_kind != Some(tau_proto::InternalPromptKind::OutputLengthContinuation) {
            return Ok(());
        }
        let exact_span = (steered.text == tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION)
            .then_some(tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION)
            .and_then(|instruction| u32::try_from(instruction.len()).ok())
            .map(|end| {
                vec![tau_proto::TrustedInternalSpan {
                    authority: tau_proto::ContextAuthority::System,
                    envelope: steered
                        .trusted_internal_spans
                        .first()
                        .and_then(|span| span.envelope),
                    start: 0,
                    end,
                }]
            });
        if self
            .active_output_length_plan()
            .filter(|(_, dispatch)| dispatch.output_length_plan_node == head)
            .is_none_or(|(_, dispatch)| dispatch.output_length_steer_node.is_some())
            || !steered.inference_activation
            || steered.message_class != tau_proto::PromptMessageClass::Internal
            || steered.submission_source != tau_proto::PromptSubmissionSource::HarnessInternal
            || exact_span.is_none()
            || steered.trusted_internal_spans.first().is_some_and(|span| {
                span.envelope
                    .is_some_and(|kind| kind != tau_proto::SemanticEnvelope::OutputContinuation)
            })
            || Some(&steered.trusted_internal_spans) != exact_span.as_ref()
            || steered.self_compaction_terminal.is_some()
            || steered.ctx_id.is_some()
        {
            return Err(AgentEventValidationError::new(
                "output-length continuation steer mismatches its durable plan",
            ));
        }
        Ok(())
    }

    fn validate_manual_compaction_request_failed(
        &self,
        failed: &tau_proto::AgentManualCompactionRequestFailed,
    ) -> Result<(), AgentEventValidationError> {
        let Some(request) = self.manual_compaction_requests.get(&failed.request_id) else {
            return Err(AgentEventValidationError::new(
                "manual compaction failure references unknown request",
            ));
        };
        if request.requested.target_agent_id != failed.target_agent_id
            || !matches!(request.state, ManualCompactionRequestState::Waiting)
        {
            return Err(AgentEventValidationError::new(
                "manual compaction request already has a terminal pre-start outcome",
            ));
        }
        Ok(())
    }

    fn validate_manual_compaction_request_satisfied(
        &self,
        satisfied: &tau_proto::AgentManualCompactionRequestSatisfied,
    ) -> Result<(), AgentEventValidationError> {
        let Some(request) = self.manual_compaction_requests.get(&satisfied.request_id) else {
            return Err(AgentEventValidationError::new(
                "manual compaction satisfaction references unknown request",
            ));
        };
        if request.requested.target_agent_id != satisfied.target_agent_id
            || !matches!(
                request.requested.source,
                tau_proto::ManualCompactionSource::UiCompact { .. }
            )
            || request
                .requested
                .ui_source()
                .and_then(|source| source.eligible_automatic_transaction_id.as_ref())
                .and_then(|id| self.automatic_compaction_satisfying_ui_request(id))
                != Some(&satisfied.transaction_id)
            || !matches!(request.state, ManualCompactionRequestState::Waiting)
        {
            return Err(AgentEventValidationError::new(
                "queued UI compaction is not satisfiable by this transaction",
            ));
        }
        Ok(())
    }

    fn validate_compaction_failed(
        &self,
        failed: &tau_proto::AgentStandaloneCompactionFailed,
    ) -> Result<(), AgentEventValidationError> {
        if let Some(incomplete) = &failed.incomplete_response
            && (incomplete
                .output_items
                .iter()
                .any(|item| !item.provider_content().is_empty())
                || failed.reason
                    != tau_proto::StandaloneCompactionFailureReason::OutputLengthExceeded
                || !matches!(
                    incomplete.backend.kind,
                    tau_proto::ProviderBackendKind::PublicResponses
                        | tau_proto::ProviderBackendKind::ChatCompletions
                ))
        {
            return Err(AgentEventValidationError::new(
                "standalone incomplete response mismatched reason or backend",
            ));
        }
        if failed.reason == tau_proto::StandaloneCompactionFailureReason::OutputLengthExceeded
            && failed.incomplete_response.is_none()
        {
            return Err(AgentEventValidationError::new(
                "standalone output-length failure requires its incomplete response",
            ));
        }
        let Some(transaction) = self.compaction_transactions.get(&failed.transaction_id) else {
            let valid_stale_closure = self
                .automatic_compaction_decisions
                .get(&failed.transaction_id)
                .is_some_and(|decision| {
                    decision.state.is_ready()
                        && !self.is_ancestor_head(
                            decision.cut,
                            self.head
                                .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                        )
                        && failed.reason
                            == tau_proto::StandaloneCompactionFailureReason::StaleBranch
                        && failed.incomplete_response.is_none()
                        && failed.cut == decision.cut
                        && failed.resume_through.is_none()
                });
            return valid_stale_closure.then_some(()).ok_or_else(|| {
                AgentEventValidationError::new(
                    "standalone compaction failure references unknown transaction or invalid eager closure",
                )
            });
        };
        if transaction.outcome.is_some()
            || transaction.started.cut != failed.cut
            || transaction.started.resume_through != failed.resume_through
        {
            return Err(AgentEventValidationError::new(
                "standalone compaction failure mismatched transaction or duplicate outcome",
            ));
        }
        if let Some(incomplete) = &failed.incomplete_response
            && self.provider_episode_id(&incomplete.agent_prompt_id)
                != &transaction.started.compact_prompt_id
        {
            return Err(AgentEventValidationError::new(
                "standalone incomplete response mismatched transaction",
            ));
        }
        if let Some(plan) = &failed.output_length_continuation {
            let valid_output = failed
                .incomplete_response
                .as_ref()
                .is_some_and(|incomplete| {
                    incomplete.backend.kind == tau_proto::ProviderBackendKind::ChatCompletions
                        && tau_proto::local_summary_output_parts(&incomplete.output_items)
                            .is_ok_and(|(text, reasoning)| !text.is_empty() || reasoning != 0)
                });
            if !valid_output
                || failed.context_retreat.is_some()
                || failed.reason
                    != tau_proto::StandaloneCompactionFailureReason::OutputLengthExceeded
                || self
                    .compaction_transactions
                    .contains_key(&plan.transaction_id)
                || self.prompt_starts.contains_key(&plan.compact_prompt_id)
            {
                return Err(AgentEventValidationError::new(
                    "summary continuation requires replayable output and fresh successor identities",
                ));
            }
        }
        let canonical_reason = match failed.reason {
            tau_proto::StandaloneCompactionFailureReason::ContextIrreducible => Some(
                transaction
                    .standalone_rejection
                    .as_ref()
                    .and_then(tau_proto::ProviderResponseFinished::standalone_rejection_reason)
                    .filter(|reason| reason.is_capacity_rejection())
                    .unwrap_or(tau_proto::StandaloneCompactionFailureReason::ContextWindowExceeded),
            ),
            tau_proto::StandaloneCompactionFailureReason::ContextWindowExceeded
            | tau_proto::StandaloneCompactionFailureReason::MessageTooLarge
            | tau_proto::StandaloneCompactionFailureReason::LocalSummaryUnusable => {
                Some(failed.reason)
            }
            _ => None,
        };
        if canonical_reason.is_some()
            && transaction
                .standalone_rejection
                .as_ref()
                .and_then(tau_proto::ProviderResponseFinished::standalone_rejection_reason)
                != canonical_reason
        {
            return Err(AgentEventValidationError::new(
                "standalone rejection requires its matching canonical provider terminal first",
            ));
        }
        if let Some(plan) = &failed.context_retreat {
            // Validate the original prefix even when navigation won the
            // race with publication. The fold separately retires stale plans.
            let immediate_predecessor = self
                .previous_provider_closed_cut_in_active_window(transaction.active_head, failed.cut);
            let expected_target = match &transaction.started.trigger {
                tau_proto::StandaloneCompactionTrigger::AutomaticThresholdEvidence { .. }
                | tau_proto::StandaloneCompactionTrigger::AutomaticPolicy { .. } => {
                    Some(transaction.started.cut)
                }
                tau_proto::StandaloneCompactionTrigger::AutomaticContextRetreat {
                    roll_through,
                    ..
                } => Some(*roll_through),
                tau_proto::StandaloneCompactionTrigger::AutomaticOutputLengthContinuation {
                    ..
                } => Some(
                    match self.reactive_compaction_progress(&transaction.started.transaction_id) {
                        Some(ReactiveCompactionProgress::NeedsContinuation { target_cut }) => {
                            target_cut
                        }
                        _ => transaction.started.cut,
                    },
                ),
                tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow {
                    failed_agent_prompt_id,
                } => self.reactive_compaction_target(failed_agent_prompt_id),
                _ => Some(transaction.started.cut),
            };
            let retreat_allowed = failed.reason.is_capacity_rejection()
                || (failed.reason
                    == tau_proto::StandaloneCompactionFailureReason::LocalSummaryUnusable
                    && self.local_summary_unusable_can_retreat(&failed.transaction_id));
            if !retreat_allowed
                || immediate_predecessor != Some(plan.cut)
                || plan.cut == tau_proto::AgentHead::Root
                || expected_target != Some(plan.roll_through)
                || plan.model != transaction.started.model
                || plan.originator != transaction.started.originator
                || plan.resume_through != transaction.started.resume_through
                || self
                    .compaction_transactions
                    .contains_key(&plan.transaction_id)
                || self.prompt_starts.contains_key(&plan.compact_prompt_id)
            {
                return Err(AgentEventValidationError::new(
                    "standalone context-retreat plan is not an exact strict predecessor",
                ));
            }
        } else if failed.reason.is_capacity_rejection() {
            return Err(AgentEventValidationError::new(
                "reducible standalone context rejection requires a durable successor plan",
            ));
        } else if failed.reason
            == tau_proto::StandaloneCompactionFailureReason::LocalSummaryUnusable
            && self.local_summary_unusable_can_retreat(&failed.transaction_id)
            && self
                .previous_provider_closed_cut_in_active_window(
                    self.head
                        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                    failed.cut,
                )
                .is_some()
        {
            return Err(AgentEventValidationError::new(
                "unusable local summary with remaining allowance requires a strict-prefix successor",
            ));
        } else if failed.reason == tau_proto::StandaloneCompactionFailureReason::ContextIrreducible
        {
            let current = self
                .head
                .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
            if self
                .previous_provider_closed_cut_in_active_window(current, failed.cut)
                .is_some()
            {
                return Err(AgentEventValidationError::new(
                    "context irreducible requires rejection at the oldest logical cut",
                ));
            }
        }
        if let tau_proto::StandaloneCompactionTrigger::AutomaticPreflightFailure { reason, .. } =
            transaction.started.trigger
            && failed.reason != reason
        {
            return Err(AgentEventValidationError::new(
                "automatic preflight terminal reason mismatches its durable start",
            ));
        }
        if let tau_proto::StandaloneCompactionTrigger::ReactivePreflightFailure { reason, .. } =
            transaction.started.trigger
            && failed.reason != reason
        {
            return Err(AgentEventValidationError::new(
                "reactive preflight terminal reason mismatches its durable start",
            ));
        }
        Ok(())
    }

    fn validate_inference_checkpoint(
        &self,
        checkpoint: &tau_proto::AgentInferenceDispatchStarted,
    ) -> Result<(), AgentEventValidationError> {
        if let Some(source) = self.provider_retry_source(&checkpoint.agent_prompt_id) {
            return self.validate_retry_checkpoint(checkpoint, source);
        }
        let Some(transaction_id) = &checkpoint.transaction_id else {
            self.validate_inference_checkpoint_correlations(checkpoint)?;
            return self.validate_inference_prompt_id_unique(checkpoint);
        };
        let transaction = self
            .compaction_transactions
            .get(transaction_id)
            .ok_or_else(|| {
                AgentEventValidationError::new(
                    "inference checkpoint references unknown compaction transaction",
                )
            })?;
        if !matches!(
            transaction.outcome,
            Some(CompactionTransactionOutcome::Succeeded(_))
        ) || transaction.checkpoint.is_some()
        {
            return Err(AgentEventValidationError::new(
                "inference checkpoint requires one successful uncheckpointed transaction",
            ));
        }
        if checkpoint.model.model != transaction.started.model.model
            || checkpoint.operation != tau_proto::PromptOperation::Inference
            || checkpoint.activation_cut != transaction.started.cut
        {
            return Err(AgentEventValidationError::new(
                "inference checkpoint model name, operation, or activation cut mismatches its transaction",
            ));
        }
        if !self.is_ancestor_head(transaction.started.cut, checkpoint.through) {
            return Err(AgentEventValidationError::new(
                "inference checkpoint is not on the compacted branch",
            ));
        }
        // The original cut and resume watermark also occur on pre-compaction
        // branches. Only the committed replacement owns this continuation.
        let includes_boundary = std::iter::successors(
            checkpoint
                .through
                .as_option()
                .and_then(|head| self.node(head)),
            |node| node.parent_id.and_then(|parent| self.node(parent)),
        )
        .any(|node| {
            matches!(
                &node.entry,
                AgentEntry::Compaction { transaction_id: owner, .. } if owner == transaction_id
            )
        });
        if !includes_boundary {
            return Err(AgentEventValidationError::new(
                "inference checkpoint does not include its successful compaction boundary",
            ));
        }
        if transaction
            .started
            .resume_through
            .is_some_and(|resume| !self.is_ancestor_head(resume, checkpoint.through))
        {
            return Err(AgentEventValidationError::new(
                "inference checkpoint does not cover the owed activation",
            ));
        }
        self.validate_inference_prompt_id_unique(checkpoint)
    }

    fn validate_inference_checkpoint_correlations(
        &self,
        checkpoint: &tau_proto::AgentInferenceDispatchStarted,
    ) -> Result<(), AgentEventValidationError> {
        if let Some(owner) = &checkpoint.output_length_continuation {
            let source = self
                .inference_dispatches
                .get(&owner.source_agent_prompt_id)
                .ok_or_else(|| {
                    AgentEventValidationError::new(
                        "output-length continuation references an unknown source inference",
                    )
                })?;
            if owner.ordinal != 1
                || checkpoint.transaction_id.is_some()
                || source.output_length_steer_node.is_none()
                || checkpoint.through
                    != tau_proto::AgentHead::Node(
                        source
                            .output_length_steer_node
                            .expect("checked output-length steer"),
                    )
                || checkpoint.model != source.checkpoint.model
                || checkpoint.operation != source.checkpoint.operation
                || checkpoint.activation_cut != source.checkpoint.activation_cut
                || self.inference_dispatches.values().any(|dispatch| {
                    dispatch
                        .checkpoint
                        .output_length_continuation
                        .as_ref()
                        .is_some_and(|claimed| {
                            claimed.source_agent_prompt_id == owner.source_agent_prompt_id
                        })
                })
                || !matches!(
                    &source.output_length_disposition,
                    tau_proto::OutputLengthDisposition::ContinuationPlanned {
                        outer_turn_id,
                        successor_agent_prompt_id,
                        ordinal: 1,
                        limit: 1,
                    } if outer_turn_id == &owner.outer_turn_id
                        && successor_agent_prompt_id == &checkpoint.agent_prompt_id
                )
            {
                return Err(AgentEventValidationError::new(
                    "output-length continuation mismatches its durable plan",
                ));
            }
        }
        if checkpoint.operation == tau_proto::PromptOperation::Inference
            && self.is_ancestor_head(checkpoint.activation_cut, checkpoint.through)
        {
            Ok(())
        } else {
            Err(AgentEventValidationError::new(
                "inference checkpoint must have inference operation and an ancestral activation cut",
            ))
        }
    }

    fn validate_inference_prompt_id_unique(
        &self,
        checkpoint: &tau_proto::AgentInferenceDispatchStarted,
    ) -> Result<(), AgentEventValidationError> {
        if self
            .inference_dispatches
            .contains_key(&checkpoint.agent_prompt_id)
        {
            return Err(AgentEventValidationError::new(
                "inference checkpoint reused an agent prompt id",
            ));
        }
        Ok(())
    }

    fn validate_compaction_boundary(
        &self,
        parent: Option<NodeId>,
        compacted: &tau_proto::AgentCompacted,
    ) -> Result<(), AgentEventValidationError> {
        if compacted.operation != tau_proto::PromptOperation::StandaloneCompaction {
            return Err(AgentEventValidationError::new(
                "compaction boundary has non-standalone operation",
            ));
        }
        if compacted.suffix_end.as_option() != parent {
            return Err(AgentEventValidationError::new(
                "compaction suffix_end must equal the boundary parent",
            ));
        }
        if !self.active_provider_window_contains(compacted.suffix_end, compacted.cut) {
            return Err(AgentEventValidationError::new(
                "compaction cut must occur in the source logical active window",
            ));
        }
        // Historical open-cut starts and failures remain replayable, but a
        // success must not consume calls while preserving their orphan results.
        if self.closed_provider_prefix_at_or_before(compacted.cut) != compacted.cut {
            return Err(AgentEventValidationError::new(
                "successful compaction requires a provider-closed cut",
            ));
        }
        let mut retained = compacted.replacement_window.iter().filter(|item|
            matches!(item, ContextItem::Message(message) if !message.provider_content.is_empty())
        ).peekable();
        if retained.peek().is_some() {
            // Preserve only exact source occurrences, in order and at most
            // once.
            let source = self.active_provider_window(compacted.cut.as_option());
            let mut originals =
                source
                    .replacement
                    .into_iter()
                    .flatten()
                    .chain(source.transcript.iter().flat_map(|(_, entry)| match entry {
                        AgentEntry::UserInput { items, .. } => items.as_slice(),
                        _ => &[],
                    }));
            for item in retained {
                if !originals.any(|original| original == item) {
                    return Err(AgentEventValidationError::new(
                        "replacement manufactured a background image output",
                    ));
                }
            }
        }
        let transaction = self
            .compaction_transactions
            .get(&compacted.transaction_id)
            .ok_or_else(|| {
                AgentEventValidationError::new("compaction boundary references unknown transaction")
            })?;
        if transaction.outcome.is_some()
            || transaction.started.cut != compacted.cut
            || transaction.started.compact_prompt_id != compacted.compact_prompt_id
            || transaction.started.model != compacted.model
            || transaction.started.operation != compacted.operation
        {
            return Err(AgentEventValidationError::new(
                "compaction boundary mismatched transaction or duplicate outcome",
            ));
        }
        Ok(())
    }

    fn validate_tool_completion_event(
        &self,
        head: Option<NodeId>,
        event: &Event,
    ) -> Option<Result<(), AgentEventValidationError>> {
        let native_call = match event {
            Event::ProviderToolResult(result)
                if result.presentation
                    == tau_proto::ToolResultPresentation::NativeCapturedOutput =>
            {
                Some((
                    &result.call_id,
                    result.captured_output.as_ref(),
                    result.kind == ToolResultKind::Final,
                ))
            }
            Event::ProviderToolError(error)
                if error.presentation
                    == tau_proto::ToolResultPresentation::NativeCapturedOutput =>
            {
                Some((&error.call_id, error.captured_output.as_ref(), true))
            }
            Event::ToolCancelled(cancelled)
                if cancelled.presentation
                    == tau_proto::ToolResultPresentation::NativeCapturedOutput =>
            {
                Some((&cancelled.call_id, cancelled.captured_output.as_ref(), true))
            }
            _ => None,
        };
        if let Some((call_id, capture, final_kind)) = native_call {
            let source_unexposed = self.indexes.tool_output_calls.get(call_id)
                .and_then(|call| self.indexes.tool_outputs.get(&ToolOutputKey::from(call)).map(|state| (call, state)))
                .is_some_and(|(call, state)| state.streamed && !state.terminal
                    && state.occurrences.iter().all(|seq| self.pending_context_inputs.iter().any(|input|
                        input.durable_event_seq == *seq
                        && matches!(&input.entry, PendingToolContextEntry::Output(update) if update.call == *call))));
            if !final_kind || capture.is_none() || !source_unexposed {
                return Some(Err(AgentEventValidationError::new(
                    "invalid native captured tool source",
                )));
            }
        }
        let captured = match event {
            Event::ProviderToolResult(result) => result.captured_output.as_ref(),
            Event::ProviderToolError(error) => error.captured_output.as_ref(),
            Event::ToolBackgroundResult(result) => result.captured_output.as_ref(),
            Event::ToolBackgroundError(error) => error.captured_output.as_ref(),
            Event::ToolCancelled(cancelled) => cancelled.captured_output.as_ref(),
            _ => None,
        };
        if captured.is_some_and(|output| output.text.len() > tau_proto::MAX_TOOL_OUTPUT_FINAL_BYTES)
        {
            return Some(Err(AgentEventValidationError::new(
                "final tool capture exceeds its allowance",
            )));
        }
        match event {
            Event::ToolOutputUpdated(update) => Some((|| {
                let output = &update.output;
                let state = self
                    .indexes
                    .tool_outputs
                    .get(&ToolOutputKey::from(&update.call));
                let declaration = self
                    .indexes
                    .assistant_response_nodes_by_observation
                    .get(&ObservationKey::from(update.call.declaration))
                    .and_then(|node| self.node(*node));
                let identity_matches = declaration.is_some_and(|node| {
                    matches!(&node.entry, AgentEntry::AssistantResponse { output_items, .. }
                        if output_items.call_at(update.call.item_index as usize).is_some_and(|c| c.id == &output.call_id))
                });
                if !self.tool_call_is_on_branch(update.call, head)
                    || !identity_matches
                    || self.indexes.tool_output_calls.get(&output.call_id) != Some(&update.call)
                    || state.is_none_or(|state| state.terminal || !state.streamed)
                    || output.sequence != state.map_or(0, |state| state.sequence)
                    || output.sequence >= tau_proto::MAX_TOOL_OUTPUT_UPDATES
                    || output.text.len() > tau_proto::MAX_TOOL_OUTPUT_CHUNK_BYTES
                    || state
                        .map_or(0, |state| state.bytes)
                        .saturating_add(output.text.len())
                        > tau_proto::MAX_TOOL_OUTPUT_LIVE_BYTES
                    || (output.text.is_empty() && output.omitted_bytes == 0)
                {
                    return Err(AgentEventValidationError::new(
                        "invalid tool output identity, sequence or size",
                    ));
                }
                self.validate_background_tool_completion(head, &output.call_id)
            })()),
            Event::ProviderToolResult(result) => Some(
                self.validate_terminal_tool_result(&result.call_id)
                    .and_then(|()| validate_tool_result_provider_content(result)),
            ),
            Event::ProviderToolError(error) | Event::ToolError(error) => {
                Some(self.validate_terminal_tool_result(&error.call_id))
            }
            Event::ToolCancelled(cancelled) => {
                Some(self.validate_terminal_tool_result(&cancelled.call_id))
            }
            Event::ToolBackgroundResult(result) => Some(
                self.validate_background_tool_completion(head, &result.call_id)
                    .and_then(|()| {
                        if !result.provider_content.is_empty()
                            && !self.is_exec_output(
                                &result.call_id,
                                &result.tool_name,
                                result.tool_type,
                            )
                        {
                            return Err(AgentEventValidationError::new(
                                "background images require an attributed exec output",
                            ));
                        }
                        validate_image_batch(&result.provider_content)
                    }),
            ),
            Event::ToolBackgroundError(error) => {
                Some(self.validate_background_tool_completion(head, &error.call_id))
            }
            _ => None,
        }
    }

    /// Returns whether `event` is a content-free tool-correlation observation.
    ///
    /// These records deliberately do not affect transcript fold state. The
    /// containing per-agent journal supplies their agent identity.
    fn is_tool_observation_event(event: &Event) -> bool {
        matches!(
            event,
            Event::AgentToolDispatchObserved(_)
                | Event::AgentToolBackgroundedObserved(_)
                | Event::AgentToolWaitObserved(_)
                | Event::AgentToolWaitRegistered(_)
                | Event::AgentActivationQueued(_)
                | Event::AgentToolWaitSettled(_)
                | Event::AgentToolCancellationRequested(_)
                | Event::AgentToolTerminalClassified(_)
        )
    }

    fn is_agent_id_mismatch_event(event: &Event) -> bool {
        // Keep this list aligned with the historical mismatch diagnostics.
        // Agent metadata events are intentionally excluded: metadata for a
        // different agent still falls through to the generic non-transcript
        // rejection instead of the agent-id mismatch diagnostic.
        matches!(
            event,
            Event::AgentStarted(_)
                | Event::AgentTimerPresetsApplied(_)
                | Event::AgentInitializationContextSet(_)
                | Event::AgentUserInteractionRecorded(_)
                | Event::AgentDisplayNameSet(_)
                | Event::AgentPromptSubmitted(_)
                | Event::AgentPromptCreated(_)
                | Event::AgentPromptStarted(_)
                | Event::AgentUserMessageInjected(_)
                | Event::AgentPassiveContextAppended(_)
                | Event::AgentPromptSteered(_)
                | Event::AgentPromptTerminated(_)
                | Event::AgentCompactionTriggered(_)
                | Event::AgentCompacted(_)
                | Event::AgentMessageSent(_)
                | Event::AgentMessageReceived(_)
                | Event::AgentHeadMoved(_)
                | Event::ProviderResponseFinished(_)
                | Event::ProviderAttemptFailed(_)
        )
    }

    fn validate_provider_response(
        &self,
        response: &tau_proto::ProviderResponseFinished,
    ) -> Result<(), AgentEventValidationError> {
        if !tau_proto::response_trailer::valid_omissions(
            &response.output_items,
            &response.accepted_trailer_text,
        ) {
            return Err(AgentEventValidationError::new(
                "invalid accepted trailer text offsets",
            ));
        }
        if self
            .provider_retries
            .failures
            .contains_key(&response.agent_prompt_id)
        {
            return Err(AgentEventValidationError::new(
                "provider response cannot reuse an unsuccessful closed attempt",
            ));
        }
        if response
            .streamed_tool_items
            .windows(2)
            .any(|pair| pair[0] >= pair[1])
            || response.streamed_tool_items.iter().any(|index| {
                !matches!(
                    response.output_items.get(*index as usize),
                    Some(ContextItem::ToolCall(_))
                )
            })
        {
            return Err(AgentEventValidationError::new(
                "streamed tool policy requires ordered unique tool-call item indices",
            ));
        }
        if response.interrupted_retry {
            let ordinary_owner = self.inference_dispatches.get(&response.agent_prompt_id);
            if !ordinary_owner.is_some_and(|dispatch| {
                !dispatch.finished
                    && self.inference_checkpoint_allows_interrupted_retry(&dispatch.checkpoint)
            }) || response.stop_reason != tau_proto::ProviderStopReason::Error
                || !response.output_items.is_empty()
                || response.usage.is_some()
                || response.estimated_api_cost_rates.is_some()
                || response.estimated_api_cost_increment.is_some()
                || response.backend.is_some()
                || response.provider_response_id.is_some()
                || response.ws_pool_delta.is_some()
                || response.compaction_original_input_tokens.is_some()
                || response.compaction_output_tokens.is_some()
                || response.automatic_compaction_decision.is_some()
                || response.recovery_disposition != tau_proto::ContextRecoveryDisposition::None
                || response.output_length_disposition != tau_proto::OutputLengthDisposition::None
                || response.final_status_disposition != tau_proto::FinalStatusDisposition::Accepted
            {
                return Err(AgentEventValidationError::new(
                    "interrupted retry requires one eligible unresolved inference checkpoint and an output-free unaccounted error",
                ));
            }
        }
        if response.stop_reason == tau_proto::ProviderStopReason::Continue
            && (response.error.is_some()
                || response.failure_kind.is_some()
                || response
                    .output_items
                    .iter()
                    .any(|item| matches!(item, ContextItem::ToolCall(_)))
                || !self
                    .prompt_starts
                    .get(&response.agent_prompt_id)
                    .is_some_and(|started| {
                        started.operation == tau_proto::PromptOperation::Inference
                            && started
                                .outer_turn_id
                                .as_ref()
                                .is_some_and(|turn| self.outer_turn_is_open(turn))
                    }))
        {
            return Err(AgentEventValidationError::new(
                "explicit response continuation requires a successful no-tool ordinary response in an open outer turn",
            ));
        }
        if let Some(decision) = &response.automatic_compaction_decision {
            let prompt_owns_outer_turn = self
                .prompt_starts
                .get(&response.agent_prompt_id)
                .is_some_and(|started| {
                    started.outer_turn_id.as_ref() == Some(&decision.outer_turn_id)
                });
            let valid = decision.threshold > tau_proto::TokenCount::ZERO
                && !self.preceding_compaction_grew(&response.agent_prompt_id)
                && decision.evidence.as_ref().is_none_or(|evidence| {
                    evidence.provider_prompt_id == response.agent_prompt_id
                        && evidence.threshold == decision.threshold
                        && evidence.provider_input_tokens >= evidence.threshold
                        && Self::proactive_threshold_source_is_valid(&evidence.threshold_source)
                        && self.proactive_evidence_is_unclaimed(evidence)
                        && response.usage.as_ref().is_some_and(|usage| {
                            tau_proto::TokenCount::new(usage.prompt_sent_tokens)
                                == evidence.provider_input_tokens
                        })
                })
                && !self
                    .automatic_compaction_decisions
                    .contains_key(&decision.transaction_id)
                && !self
                    .compaction_transactions
                    .contains_key(&decision.transaction_id)
                && !self
                    .automatic_compaction_decisions
                    .values()
                    .any(|existing| {
                        existing.decision.outer_turn_id == decision.outer_turn_id
                            && existing.state.is_awaiting_start()
                    })
                && self.outer_turns.active.as_ref() == Some(&decision.outer_turn_id)
                && self
                    .inference_dispatches
                    .get(&response.agent_prompt_id)
                    .is_some_and(|dispatch| {
                        !dispatch.finished
                            && dispatch.checkpoint.operation
                                == tau_proto::PromptOperation::Inference
                            && dispatch.checkpoint.model == decision.model
                            && prompt_owns_outer_turn
                    })
                && self.pending_tool_rounds.is_empty()
                && self
                    .provider_response_tool_call_order(&response.output_items)
                    .is_empty()
                && response.stop_reason != tau_proto::ProviderStopReason::ToolCalls
                && response.recovery_disposition == tau_proto::ContextRecoveryDisposition::None
                && !matches!(
                    response.output_length_disposition,
                    tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
                )
                && !response
                    .output_items
                    .iter()
                    .any(|item| matches!(item, ContextItem::Compaction(_)));
            if !valid {
                return Err(AgentEventValidationError::new(
                    "automatic compaction decision is not owned by this canonical terminal",
                ));
            }
        }
        // Planned recovery cannot also settle or continue an output-length
        // owner. A growth stop grants no recovery authority: its error terminal
        // must still settle that owner under the validation below.
        if response.recovery_disposition.plans_compaction()
            && response.output_length_disposition != tau_proto::OutputLengthDisposition::None
        {
            return Err(AgentEventValidationError::new(
                "provider response cannot combine context recovery and output-length dispositions",
            ));
        }
        match &response.output_length_disposition {
            tau_proto::OutputLengthDisposition::None => {}
            tau_proto::OutputLengthDisposition::ContinuationPlanned {
                outer_turn_id,
                successor_agent_prompt_id,
                ordinal,
                limit,
            } => {
                let eligible = *ordinal == 1
                    && *limit == 1
                    && response.stop_reason == tau_proto::ProviderStopReason::Length
                    && response.originator.is_user()
                    && response.backend.as_ref().is_some_and(|backend| {
                        matches!(
                            backend.kind,
                            tau_proto::ProviderBackendKind::ChatCompletions
                                | tau_proto::ProviderBackendKind::PublicResponses
                        )
                    })
                    && response.error.is_none()
                    && response.failure_kind.is_none()
                    && response.has_replay_safe_reasoning_only_output()
                    && self
                        .inference_dispatches
                        .get(&response.agent_prompt_id)
                        .is_some_and(|dispatch| {
                            !dispatch.finished
                                && dispatch.fold_semantics
                                    == AgentJournalFoldSemantics::InferenceDeferredInputV1
                                && dispatch.checkpoint.transaction_id.is_none()
                                && dispatch.checkpoint.operation
                                    == tau_proto::PromptOperation::Inference
                                && self
                                    .prompt_starts
                                    .get(&response.agent_prompt_id)
                                    .is_some_and(|started| {
                                        started.outer_turn_id.as_ref() == Some(outer_turn_id)
                                            && started.originator == response.originator
                                            && started.originator.is_user()
                                            && started.model == dispatch.checkpoint.model
                                            && started.operation == dispatch.checkpoint.operation
                                            && self
                                                .outer_turns
                                                .by_id
                                                .get(outer_turn_id)
                                                .is_some_and(|turn| {
                                                    turn.session_id == started.session_id
                                                })
                                    })
                        })
                    && self
                        .outer_turns
                        .by_id
                        .get(outer_turn_id)
                        .is_some_and(|turn| !turn.finished)
                    && self.outer_turns.active.as_ref() == Some(outer_turn_id)
                    && self.output_length_budget_spent_outer_turn().is_none()
                    && !self
                        .inference_dispatches
                        .contains_key(successor_agent_prompt_id);
                if !eligible {
                    return Err(AgentEventValidationError::new(
                        "output-length plan requires one replay-safe reasoning-only inference",
                    ));
                }
            }
            tau_proto::OutputLengthDisposition::ContinuationTerminal {
                outer_turn_id,
                source_agent_prompt_id,
                ordinal,
                outcome,
                outer_turn_finish_owed,
            } => {
                let matches_owner = *ordinal == 1
                    && self
                        .output_length_lineage_owner_for_prompt(&response.agent_prompt_id)
                        .is_some_and(|owner| {
                            owner.source_agent_prompt_id == *source_agent_prompt_id
                                && owner.outer_turn_id == *outer_turn_id
                                && owner.ordinal == *ordinal
                        })
                    && self
                        .inference_dispatches
                        .get(&response.agent_prompt_id)
                        .is_some_and(|dispatch| {
                            let harness_pre_start_terminal = matches!(
                                outcome,
                                tau_proto::OutputLengthContinuationOutcome::Cancelled
                            ) || (matches!(
                                outcome,
                                tau_proto::OutputLengthContinuationOutcome::Failed
                            ) && response
                                .output_items
                                .is_empty()
                                && response.error.is_some()
                                && response.failure_kind
                                    == Some(tau_proto::ProviderFailureKind::Unknown)
                                && response.backend.is_none()
                                && response.usage.is_none()
                                && response.provider_attempt == tau_proto::ProviderAttempt::ONE);
                            harness_pre_start_terminal
                                || self
                                    .prompt_starts
                                    .get(&response.agent_prompt_id)
                                    .is_some_and(|started| {
                                        started.outer_turn_id.as_ref() == Some(outer_turn_id)
                                            && started.model == dispatch.checkpoint.model
                                            && started.operation == dispatch.checkpoint.operation
                                            && self
                                                .outer_turns
                                                .by_id
                                                .get(outer_turn_id)
                                                .is_some_and(|turn| {
                                                    turn.session_id == started.session_id
                                                })
                                    })
                        });
                let matches_outcome = match outcome {
                    tau_proto::OutputLengthContinuationOutcome::Completed => {
                        matches!(
                            response.stop_reason,
                            tau_proto::ProviderStopReason::EndTurn
                                | tau_proto::ProviderStopReason::ToolCalls
                                | tau_proto::ProviderStopReason::Continue
                        ) && response.error.is_none()
                            && response.failure_kind.is_none()
                    }
                    tau_proto::OutputLengthContinuationOutcome::Incomplete => {
                        response.stop_reason == tau_proto::ProviderStopReason::Length
                    }
                    tau_proto::OutputLengthContinuationOutcome::Failed => {
                        response.error.is_some()
                            || response.failure_kind.is_some()
                            || matches!(
                                response.stop_reason,
                                tau_proto::ProviderStopReason::Error
                                    | tau_proto::ProviderStopReason::RepetitionDetected
                            )
                    }
                    tau_proto::OutputLengthContinuationOutcome::Cancelled => {
                        response.stop_reason == tau_proto::ProviderStopReason::Error
                            && response.error.as_deref() == Some("cancelled")
                            && response.failure_kind.is_none()
                            && response.output_items.is_empty()
                    }
                };
                let finish_bit_valid = !*outer_turn_finish_owed
                    || (matches!(
                        response.recovery_disposition,
                        tau_proto::ContextRecoveryDisposition::None
                            | tau_proto::ContextRecoveryDisposition::CompactionGrowthStopped
                    ) && response.stop_reason != tau_proto::ProviderStopReason::Continue
                        && (response.stop_reason != tau_proto::ProviderStopReason::ToolCalls
                            || !response
                                .output_items
                                .iter()
                                .any(|item| matches!(item, ContextItem::ToolCall(_))))
                        && !(response.stop_reason == tau_proto::ProviderStopReason::EndTurn
                            && response
                                .output_items
                                .iter()
                                .any(|item| matches!(item, ContextItem::ToolCall(_)))));
                if !matches_owner || !matches_outcome || !finish_bit_valid {
                    return Err(AgentEventValidationError::new(
                        "output-length terminal mismatches its durable continuation owner",
                    ));
                }
            }
        }
        if let tau_proto::ContextRecoveryDisposition::OversizedDeliveryCompactionPlanned(digest) =
            response.recovery_disposition
            && (response.failure_kind
                != Some(tau_proto::ProviderFailureKind::EncodedMessageTooLarge)
                || self.repeats_oversized_delivery(&response.agent_prompt_id, digest))
        {
            return Err(AgentEventValidationError::new(
                "local capacity recovery requires a new oversized input",
            ));
        }
        if response.recovery_disposition.plans_compaction() {
            let eligible_checkpoint = self
                .inference_dispatches
                .get(&response.agent_prompt_id)
                .is_some_and(|dispatch| {
                    !dispatch.finished
                        && dispatch.checkpoint.operation == tau_proto::PromptOperation::Inference
                });
            if !eligible_checkpoint
                || self.preceding_compaction_grew(&response.agent_prompt_id)
                || !response
                    .failure_kind
                    .is_some_and(tau_proto::ProviderFailureKind::is_capacity_rejection)
                || response.stop_reason != tau_proto::ProviderStopReason::Error
                || !response.output_items.is_empty()
            {
                return Err(AgentEventValidationError::new(
                    "planned reactive compaction requires one canonical no-output inference rejection",
                ));
            }
        }
        if response.recovery_disposition
            == tau_proto::ContextRecoveryDisposition::CompactionGrowthStopped
            && (!self.preceding_compaction_grew(&response.agent_prompt_id)
                || !response
                    .failure_kind
                    .is_some_and(tau_proto::ProviderFailureKind::is_capacity_rejection)
                || response.stop_reason != tau_proto::ProviderStopReason::Error
                || !response.output_items.is_empty())
        {
            return Err(AgentEventValidationError::new(
                "growth stop requires renewed capacity rejection after a grown replacement",
            ));
        }
        let mut seen = HashSet::new();
        let mut requests_tool_calls = false;
        for item in &response.output_items {
            if matches!(item, ContextItem::ToolResult(_)) || !item.provider_content().is_empty() {
                return Err(AgentEventValidationError::new(
                    "provider response cannot contain input-side tool result items",
                ));
            }
            let ContextItem::ToolCall(call) = item else {
                continue;
            };
            requests_tool_calls = true;
            if call.call_id.as_str().is_empty() {
                return Err(AgentEventValidationError::new(
                    "agent response contained an empty tool call id",
                ));
            }
            if !seen.insert(call.call_id.clone()) {
                return Err(AgentEventValidationError::new(format!(
                    "agent response contained duplicate tool call id: {}",
                    call.call_id
                )));
            }
            if self.tool_call_rounds.contains_key(&call.call_id) {
                return Err(AgentEventValidationError::new(format!(
                    "agent response reused open tool call id: {}",
                    call.call_id
                )));
            }
        }
        if requests_tool_calls && !self.pending_tool_rounds.is_empty() {
            return Err(AgentEventValidationError::new(
                "agent tree already has an open foreground provider tool round",
            ));
        }
        Ok(())
    }

    fn validate_prompt_terminated(
        &self,
        head: Option<NodeId>,
        terminated: &tau_proto::AgentPromptTerminated,
    ) -> Result<(), AgentEventValidationError> {
        let Some(decision) = &terminated.automatic_compaction_decision else {
            return Ok(());
        };
        let prompt_owns_outer_turn = self
            .prompt_starts
            .get(&terminated.agent_prompt_id)
            .is_some_and(|started| started.outer_turn_id.as_ref() == Some(&decision.outer_turn_id));
        let valid = terminated.reason == tau_proto::AgentPromptTerminationReason::Canceled
            && decision.threshold > tau_proto::TokenCount::ZERO
            && decision.evidence.as_ref().is_none_or(|evidence| {
                evidence.threshold == decision.threshold
                    && self.historical_proactive_evidence_is_valid(evidence, &decision.model)
            })
            && !self
                .automatic_compaction_decisions
                .contains_key(&decision.transaction_id)
            && !self
                .compaction_transactions
                .contains_key(&decision.transaction_id)
            && self.outer_turns.active.as_ref() == Some(&decision.outer_turn_id)
            && self.pending_tool_rounds.is_empty()
            && prompt_owns_outer_turn
            && self
                .inference_dispatches
                .get(&terminated.agent_prompt_id)
                .is_some_and(|dispatch| {
                    // A failure closes the attempt, not its logical turn. Only
                    // the selected unclaimed retry may still own cancellation.
                    let retry = dispatch.finished
                        && dispatch.checkpoint.transaction_id.is_none()
                        && dispatch.checkpoint.through.as_option() == head
                        && self.provider_retry_is_unclaimed(&terminated.agent_prompt_id)
                        && self.pending_inference_retry().is_some_and(|failed| {
                            failed.agent_prompt_id == terminated.agent_prompt_id
                        });
                    (!dispatch.finished || retry)
                        && dispatch.checkpoint.operation == tau_proto::PromptOperation::Inference
                        && dispatch.checkpoint.model == decision.model
                });
        if valid {
            Ok(())
        } else {
            Err(AgentEventValidationError::new(
                "automatic compaction decision is not owned by this prompt termination",
            ))
        }
    }

    fn validate_head_moved(&self, moved: &AgentHeadMoved) -> Result<(), AgentEventValidationError> {
        if let AgentHead::Node(node_id) = moved.head
            && self.node(node_id).is_none()
        {
            return Err(AgentEventValidationError::new(format!(
                "head move referenced unknown node_id: {node_id}",
            )));
        }
        Ok(())
    }

    fn record_terminal_tool_result(&mut self, item: ToolResultItem) -> Option<NodeId> {
        let Some(assistant_node_id) = self.pending_tool_call_round_node_id(&item.call_id) else {
            panic!(
                "terminal tool result for unknown or already-closed call_id: {}",
                item.call_id
            );
        };
        let Some(round) = self.pending_tool_rounds.get_mut(&assistant_node_id) else {
            panic!(
                "tool call mapped to missing pending round: {}",
                item.call_id
            );
        };
        round.terminal_results.insert(item.call_id.clone(), item);
        if round.terminal_results.len() != round.call_order.len() {
            return None;
        }
        let selected_head = self.head;
        let round_is_selected = selected_head.is_some_and(|selected| {
            self.is_ancestor_head(
                AgentHead::Node(assistant_node_id),
                AgentHead::Node(selected),
            )
        });

        let round = self
            .pending_tool_rounds
            .remove(&assistant_node_id)
            .expect("pending round should exist when terminal");
        for call_id in &round.call_order {
            self.tool_call_rounds.remove(call_id);
        }
        let items: Vec<_> = round
            .call_order
            .iter()
            .map(|call_id| {
                round
                    .terminal_results
                    .get(call_id)
                    .cloned()
                    .expect("terminal round missing tool result")
            })
            .collect();
        let result_node_id = self.append_node_at(
            Some(round.assistant_node_id),
            AgentEntry::ToolResults {
                items: items.into(),
            },
        );
        for seq in round.native_source_occurrences {
            self.indexes
                .context_nodes_by_event_seq
                .insert(seq, result_node_id);
        }
        for call_id in &round.call_order {
            self.terminal_tool_result_nodes
                .insert(call_id.clone(), result_node_id);
        }
        let mut head = result_node_id;
        let mut pending = std::mem::take(&mut self.pending_context_inputs);
        pending.sort_by_key(|input| input.durable_event_seq.get());
        for input in pending {
            head = self.append_context_node_at(
                Some(head),
                input.durable_event_seq,
                input
                    .entry
                    .into_entry(self.recorded_at_for_event(input.durable_event_seq)),
                input.provenance,
            );
        }
        if !round_is_selected {
            self.head = selected_head;
        }
        Some(head)
    }

    fn is_exec_output(
        &self,
        call_id: &ToolCallId,
        name: &ToolName,
        tool_type: tau_proto::ToolType,
    ) -> bool {
        let Some(reference) = self.indexes.tool_output_calls.get(call_id) else {
            return false;
        };
        name.as_str() == "exec" && self.indexes.assistant_response_nodes_by_observation
            .get(&ObservationKey::from(reference.declaration))
            .and_then(|node| self.node(*node))
            .is_some_and(|node| matches!(&node.entry, AgentEntry::AssistantResponse { output_items, .. }
                if output_items.call_at(reference.item_index as usize).is_some_and(|c| c.id == call_id && c.exec == Some(tool_type))))
    }

    fn validate_background_tool_completion(
        &self,
        head: Option<NodeId>,
        call_id: &ToolCallId,
    ) -> Result<(), AgentEventValidationError> {
        if self.background_completed_tool_calls.contains(call_id) {
            return Err(AgentEventValidationError::new(format!(
                "duplicate background tool completion for call_id: {call_id}"
            )));
        }
        if !self.tool_call_rounds.contains_key(call_id)
            && !self.branch_backwards(head).any(|node| {
                matches!(&node.entry, AgentEntry::AssistantResponse { output_items, .. }
                    if output_items.calls().any(|call| call.id == call_id))
            })
        {
            return Err(AgentEventValidationError::new(format!(
                "background tool completion for unknown call_id: {call_id}"
            )));
        }
        Ok(())
    }

    fn validate_terminal_tool_result(
        &self,
        call_id: &ToolCallId,
    ) -> Result<(), AgentEventValidationError> {
        let Some(assistant_node_id) = self.tool_call_rounds.get(call_id) else {
            return Err(AgentEventValidationError::new(format!(
                "terminal tool result for unknown or already-closed call_id: {call_id}"
            )));
        };
        let Some(round) = self.pending_tool_rounds.get(assistant_node_id) else {
            return Err(AgentEventValidationError::new(format!(
                "tool call mapped to missing pending round: {call_id}"
            )));
        };
        if round.terminal_results.contains_key(call_id) {
            return Err(AgentEventValidationError::new(format!(
                "duplicate terminal tool result for call_id: {call_id}"
            )));
        }
        Ok(())
    }
}

fn durable_event_provider_image_bytes(event: &Event) -> u64 {
    match event {
        Event::ProviderToolResult(result) => tool_result_provider_image_bytes(result),
        Event::ToolBackgroundResult(result) => inline_image_bytes(&result.provider_content),
        Event::AgentCompacted(compacted) => compacted
            .replacement_window
            .iter()
            .map(context_item_provider_image_bytes)
            .sum(),
        _ => 0,
    }
}

fn context_item_provider_image_bytes(item: &ContextItem) -> u64 {
    inline_image_bytes(item.provider_content())
}

fn tool_result_provider_image_bytes(result: &tau_proto::ToolResult) -> u64 {
    inline_image_bytes(&result.provider_content)
}

fn inline_image_bytes(parts: &[tau_proto::ToolResultContentPart]) -> u64 {
    parts
        .iter()
        .filter(|part| !part.is_media_reference())
        .map(tau_proto::ToolResultContentPart::encoded_media_bytes)
        .sum()
}

fn validate_tool_result_provider_content(
    result: &tau_proto::ToolResult,
) -> Result<(), AgentEventValidationError> {
    if !result.provider_content.is_empty() && result.kind != ToolResultKind::Final {
        return Err(AgentEventValidationError::new(
            "background placeholders cannot carry images",
        ));
    }
    if result.tool_name.as_str() == "exec" {
        return validate_image_batch(&result.provider_content);
    }
    validate_provider_content_parts(result.tool_type, &result.provider_content)
}

fn validate_image_batch(
    parts: &[tau_proto::ToolResultContentPart],
) -> Result<(), AgentEventValidationError> {
    if parts.len() > tau_proto::MAX_EXEC_IMAGES {
        return Err(AgentEventValidationError::new("too many provider images"));
    }
    // Four individually bounded images cap aggregate content at 32 MiB.
    for part in parts {
        validate_single_image(std::slice::from_ref(part))?;
    }
    Ok(())
}

fn validate_context_items_provider_content(
    items: &[ContextItem],
) -> Result<(), AgentEventValidationError> {
    let mut exec_calls = HashSet::new();
    for item in items {
        if let ContextItem::ToolCall(call) = item
            && call.name.as_str() == "exec"
        {
            exec_calls.insert((&call.call_id, call.tool_type));
        }
        let ContextItem::ToolResult(result) = item else {
            continue;
        };
        if !matches!(result.status, tau_proto::ToolResultStatus::Success)
            && !result.provider_content.is_empty()
        {
            return Err(AgentEventValidationError::new(
                "non-successful tool result contains provider image content",
            ));
        }
        if exec_calls.contains(&(&result.call_id, result.tool_type)) {
            validate_image_batch(&result.provider_content)?;
        } else {
            validate_provider_content_parts(result.tool_type, &result.provider_content)?;
        }
    }
    Ok(())
}

/// Validates actual encoded media using the same bounded checks as inline
/// history.
///
/// This CPU-heavy check belongs off-loop for referenced-image admission. It
/// grants no tool authority and performs no filesystem access.
pub fn validate_inline_provider_image(
    image: &tau_proto::ImageContent,
) -> Result<(), AgentEventValidationError> {
    validate_provider_content_parts(
        tau_proto::ToolType::Function,
        &[tau_proto::ToolResultContentPart::Image(image.clone())],
    )
}

/// Validates only reference shape and logical size, never actual backing bytes.
pub fn validate_provider_image_reference(
    image: &tau_proto::ImageReference,
) -> Result<(), AgentEventValidationError> {
    validate_provider_content_parts(
        tau_proto::ToolType::Function,
        &[tau_proto::ToolResultContentPart::ImageReference(
            image.clone(),
        )],
    )
}

fn validate_provider_content_parts(
    tool_type: tau_proto::ToolType,
    provider_content: &[tau_proto::ToolResultContentPart],
) -> Result<(), AgentEventValidationError> {
    if !provider_content.is_empty() && tool_type != tau_proto::ToolType::Function {
        return Err(AgentEventValidationError::new(
            "typed image output requires a function tool result",
        ));
    }
    validate_single_image(provider_content)
}

/// Validates one inline payload or descriptor without accessing shared storage.
pub fn validate_provider_media(
    part: &tau_proto::ToolResultContentPart,
) -> Result<(), AgentEventValidationError> {
    validate_single_image(std::slice::from_ref(part))
}

fn validate_single_image(
    provider_content: &[tau_proto::ToolResultContentPart],
) -> Result<(), AgentEventValidationError> {
    const MAX_MEDIA_BYTES: usize = 8 * 1024 * 1024;
    const MAX_IMAGE_SIDE: u32 = 8192;
    const MAX_IMAGE_PIXELS: u64 = 16_777_216;
    const MAX_WEBP_IMAGE_PIXELS: u64 = 4_194_304;
    const MAX_IMAGE_DECODE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;

    if 1 < provider_content.len() {
        return Err(AgentEventValidationError::new(
            "tool result contains more than one provider image",
        ));
    }
    for part in provider_content {
        if part.encoded_media_bytes() == 0 || (MAX_MEDIA_BYTES as u64) < part.encoded_media_bytes()
        {
            return Err(AgentEventValidationError::new(
                "media bytes exceed provider-content limits",
            ));
        }
        let metadata;
        let image = match part {
            tau_proto::ToolResultContentPart::Audio(audio) => {
                if tau_proto::audio_mime_type(&audio.data).is_none() {
                    return Err(AgentEventValidationError::new("unknown audio format"));
                }
                continue;
            }
            tau_proto::ToolResultContentPart::AudioReference(_) => continue,
            tau_proto::ToolResultContentPart::Image(image) => image,
            tau_proto::ToolResultContentPart::ImageReference(reference) => {
                metadata = reference.metadata_only_image();
                &metadata
            }
        };
        let pixels = u64::from(image.width)
            .checked_mul(u64::from(image.height))
            .ok_or_else(|| AgentEventValidationError::new("image dimensions overflow"))?;
        if image.width == 0
            || image.height == 0
            || MAX_IMAGE_SIDE < image.width
            || MAX_IMAGE_SIDE < image.height
            || MAX_IMAGE_PIXELS < pixels
        {
            return Err(AgentEventValidationError::new(
                "image dimensions exceed provider-content limits",
            ));
        }
        if image.media_type == tau_proto::ImageMediaType::Webp && MAX_WEBP_IMAGE_PIXELS < pixels {
            return Err(AgentEventValidationError::new(
                "WebP image dimensions exceed provider-content limits",
            ));
        }
        // Runtime admission owns bounded off-loop descriptor/media verification
        // before canonical publication. Cold history validates reference shape
        // and per-image size without filesystem access.
        if part.is_media_reference() {
            continue;
        }
        let magic_matches = match image.media_type {
            tau_proto::ImageMediaType::Png => image.data.starts_with(b"\x89PNG\r\n\x1a\n"),
            tau_proto::ImageMediaType::Jpeg => image.data.starts_with(b"\xff\xd8\xff"),
            tau_proto::ImageMediaType::Webp => {
                image.data.starts_with(b"RIFF")
                    && image.data.get(8..12).is_some_and(|kind| kind == b"WEBP")
            }
        };
        if !magic_matches {
            return Err(AgentEventValidationError::new(
                "image media type does not match encoded bytes",
            ));
        }
        if provider_image_is_animated(&image.data, image.media_type) {
            return Err(AgentEventValidationError::new(
                "animated provider image content is not supported",
            ));
        }
        let format = match image.media_type {
            tau_proto::ImageMediaType::Png => image::ImageFormat::Png,
            tau_proto::ImageMediaType::Jpeg => image::ImageFormat::Jpeg,
            tau_proto::ImageMediaType::Webp => image::ImageFormat::WebP,
        };
        let mut reader =
            image::ImageReader::with_format(path_std_io::Cursor::new(&image.data), format);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_IMAGE_SIDE);
        limits.max_image_height = Some(MAX_IMAGE_SIDE);
        limits.max_alloc = Some(MAX_IMAGE_DECODE_ALLOC_BYTES);
        reader.limits(limits);
        use image::ImageDecoder as _;
        let decoder = reader.into_decoder().map_err(|error| {
            AgentEventValidationError::new(format!("cannot decode provider image header: {error}"))
        })?;
        if decoder.dimensions() != (image.width, image.height) {
            return Err(AgentEventValidationError::new(
                "provider image dimensions do not match encoded bytes",
            ));
        }
        let decoded_byte_limit = if image.media_type == tau_proto::ImageMediaType::Webp {
            MAX_IMAGE_DECODE_ALLOC_BYTES / 2
        } else {
            MAX_IMAGE_DECODE_ALLOC_BYTES
        };
        if decoded_byte_limit < decoder.total_bytes() {
            return Err(AgentEventValidationError::new(
                "decoded provider image exceeds allocation limit",
            ));
        }
        image::DynamicImage::from_decoder(decoder).map_err(|error| {
            AgentEventValidationError::new(format!("cannot fully decode provider image: {error}"))
        })?;
    }
    Ok(())
}

fn provider_image_is_animated(bytes: &[u8], media_type: tau_proto::ImageMediaType) -> bool {
    match media_type {
        tau_proto::ImageMediaType::Png => {
            let mut offset = 8_usize;
            while offset.checked_add(12).is_some_and(|end| end <= bytes.len()) {
                let length = u32::from_be_bytes([
                    bytes[offset],
                    bytes[offset + 1],
                    bytes[offset + 2],
                    bytes[offset + 3],
                ]) as usize;
                let kind = &bytes[offset + 4..offset + 8];
                if kind == b"acTL" {
                    return true;
                }
                if kind == b"IDAT" || kind == b"IEND" {
                    return false;
                }
                let Some(next) = offset
                    .checked_add(12)
                    .and_then(|offset| offset.checked_add(length))
                else {
                    return false;
                };
                if bytes.len() < next {
                    return false;
                }
                offset = next;
            }
            false
        }
        tau_proto::ImageMediaType::Webp => {
            let mut offset = 12_usize;
            while offset.checked_add(8).is_some_and(|end| end <= bytes.len()) {
                let kind = &bytes[offset..offset + 4];
                if kind == b"ANIM" || kind == b"ANMF" {
                    return true;
                }
                let length = u32::from_le_bytes([
                    bytes[offset + 4],
                    bytes[offset + 5],
                    bytes[offset + 6],
                    bytes[offset + 7],
                ]) as usize;
                let Some(next) = offset
                    .checked_add(8)
                    .and_then(|offset| offset.checked_add(length))
                    .and_then(|offset| offset.checked_add(length % 2))
                else {
                    return false;
                };
                if bytes.len() < next {
                    return false;
                }
                offset = next;
            }
            false
        }
        tau_proto::ImageMediaType::Jpeg => false,
    }
}

/// Typed publishing provenance retained with a persisted semantic event.
///
/// JSON and CBOR encode this externally tagged enum as a single-entry
/// `{"connection": id}` or `{"extension": name}` map.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistedEventSource {
    /// Run-local connection provenance captured when the event was published.
    Connection(ConnectionId),
    /// Stable configured extension publisher retained across replay.
    Extension(ExtensionName),
}

impl PersistedEventSource {
    /// Return the captured connection identity when this provenance names one.
    #[must_use]
    pub const fn connection_id(&self) -> Option<&ConnectionId> {
        match self {
            Self::Connection(connection_id) => Some(connection_id),
            Self::Extension(_) => None,
        }
    }
}

/// Private agent-journal transcript-fold semantics.
///
/// This discriminator never crosses the harness-extension protocol. Missing
/// fields decode as [`Self::CommitOrder`]. Both missing fields and the
/// persisted `legacy` spelling select the current commit-order behavior, so
/// historical node allocation remains byte-for-byte positional.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentJournalFoldSemantics {
    /// Place this occurrence in durable commit order.
    ///
    /// This is the current behavior for every event except marked ordinary
    /// inference checkpoints. Keep the historical serialized spelling so
    /// existing journals and absent discriminators retain this behavior.
    #[default]
    #[serde(rename = "legacy")]
    CommitOrder,
    /// Let one marked ordinary inference own later same-branch input placement.
    InferenceDeferredInputV1,
}

impl AgentJournalFoldSemantics {
    /// Select semantics for one newly authored event.
    pub(crate) fn for_new_event(event: &Event) -> Self {
        if Self::marked_checkpoint(event).is_some() {
            Self::InferenceDeferredInputV1
        } else {
            Self::CommitOrder
        }
    }

    /// Return the ordinary inference checkpoint eligible for V1 ownership.
    fn marked_checkpoint(event: &Event) -> Option<&tau_proto::AgentInferenceDispatchStarted> {
        let Event::AgentInferenceDispatchStarted(checkpoint) = event else {
            return None;
        };
        (checkpoint.transaction_id.is_none()
            && checkpoint.operation == tau_proto::PromptOperation::Inference)
            .then_some(checkpoint)
    }

    /// Validate that this marker is legal for the event it decorates.
    fn validates(self, event: &Event) -> bool {
        self == Self::CommitOrder || Self::marked_checkpoint(event).is_some()
    }
}

/// Immutable writer identity for authorizing agent loads and derived trace
/// projections.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentTraceOrigin {
    /// Session whose harness appended the occurrence.
    pub session_id: tau_proto::SessionId,
    /// Canonical startup project root as native Unix pathname bytes.
    #[serde(with = "serde_bytes")]
    pub project_root: Vec<u8>,
}

/// One durable agent-scoped protocol event.
///
/// `parent` is the explicit fold parent that was passed to
/// `AgentStore::append_agent_event_at` at write time. Carrying it on the
/// persisted record (rather than on the wire) preserves cross-conversation
/// branching across replay without requiring the publisher-side
/// `UiNavigateTree` head-bouncing dance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PersistedAgentEvent {
    /// Writer attribution for admission; absent on pre-attribution journals.
    /// The semantic replay fold does not depend on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_origin: Option<AgentTraceOrigin>,
    /// Opaque random identity used only for explicit observation references.
    ///
    /// This identity carries no ordering or causality semantics.
    pub observation_id: tau_proto::ObservationId,
    /// Sequence within this agent's durable `events.cbor` stream.
    ///
    /// This is persisted to catch reordered, duplicated, or spliced logs during
    /// load. The implied sequence from file order is still authoritative for
    /// replay; load rejects records where this stored value disagrees with the
    /// record's zero-based position.
    pub seq: PersistedAgentEventSeq,
    /// Typed publisher provenance, when known.
    pub source: Option<PersistedEventSource>,
    /// Agent-scoped protocol event.
    #[serde(deserialize_with = "crate::journal_event::deserialize")]
    pub event: Event,
    /// Explicit fold parent used when replaying this record into the agent
    /// tree.
    pub parent: AgentEventParent,
    /// Private projection semantics selected for this journal occurrence.
    #[serde(
        default,
        skip_serializing_if = "AgentJournalFoldSemantics::is_commit_order"
    )]
    pub fold_semantics: AgentJournalFoldSemantics,
    /// Wall-clock micros since UNIX epoch when the event was
    /// appended, matching the value carried by the harness event delivery and
    /// stamped in [`crate::AgentStore::append_agent_event_at`]. `UnixMicros(0)`
    /// on records written before this field existed (deserialized via
    /// `#[serde(default)]`). Used for offline inspection and stable envelope
    /// presentation, never for replay ordering, authority or activation.
    #[serde(default)]
    pub recorded_at: UnixMicros,
}

/// Crate-private proof that one exact borrowed record passed live validation.
pub(crate) struct PrevalidatedPersistedRecord<'tree> {
    /// Exact tree state against which the record was validated.
    tree: &'tree mut AgentTree,
    /// Exact owned record whose immutable fields were validated.
    record: PersistedAgentEvent,
}

impl PrevalidatedPersistedRecord<'_> {
    /// Borrows the immutable proven record for encoding and checkpoint staging.
    pub(crate) fn record(&self) -> &PersistedAgentEvent {
        &self.record
    }
}

impl AgentJournalFoldSemantics {
    /// Return whether this record uses commit-order placement.
    #[must_use]
    pub const fn is_commit_order(&self) -> bool {
        matches!(self, Self::CommitOrder)
    }
}

/// Canonical durable-session manifest at
/// `<sessions_dir>/<session_id>/meta.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionMeta {
    /// Canonical Unix epoch seconds when the durable session was first created.
    pub created_at: u64,
    /// Derived Unix epoch seconds used for ordering and retention.
    pub last_touched: u64,
}

mod exec_final;
mod fold_allocation;
mod message_acceptance;
mod outer_turn_state;
mod provider_retry;
mod response_continuation;
mod route_request;
#[cfg(test)]
mod tests;
mod tool_output;
