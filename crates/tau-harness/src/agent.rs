//! Per-agent runtime state tracked by the harness.
//!
//! An [`Agent`] is one live prompt/tool execution context loaded into the
//! current harness session. The semantic transcript lives in `tau-core`'s
//! `AgentTree`; this module stores the harness-owned runtime state layered on
//! top of that transcript: the selected branch head, queued prompts, turn
//! lifecycle, tool progress, and side-agent ancestry used for routing.
//!
//! The harness multiplexes incoming agent and tool events back to the owning
//! agent via two id maps it owns:
//! `prompt_agents: HashMap<AgentPromptId, AgentId>` and
//! `tool_agents: HashMap<ToolCallId, AgentId>`.

mod delivery_schedule;
mod dispatch_state;
mod execution_state;
mod foreground_tool_round;
mod identity_state;
mod idle_compaction;
mod loop_guard;
mod prompt_triggers;
mod turn_runtime_state;
pub(crate) use turn_runtime_state::PromptWatchTurn;
mod work_status;

use std::collections::{BTreeMap, HashSet, VecDeque};

pub(crate) use delivery_schedule::{DeliveryDeadlineKind, DeliverySchedule};
pub(crate) use dispatch_state::{
    AgentDispatchState, InlineCompaction, PromptCorrelation, ProviderDispatch,
};
pub(crate) use execution_state::AgentExecutionState;
pub(crate) use foreground_tool_round::ForegroundToolRound;
pub(crate) use identity_state::{AgentIdentityState, ContextModelSelection, PreparedAgentContext};
pub(crate) use idle_compaction::IdleCompaction;
pub(crate) use loop_guard::{LoopCycleState, LoopGuardState, LoopGuardTrigger, LoopTurnSignature};
use tau_core::{AgentPersistenceMode, NodeId};
use tau_proto::{
    AgentId, AgentPromptId, ConnectionId, ModelId, PromptMessageClass, PromptOriginator, SessionId,
    ToolUseStats,
};
pub(crate) use turn_runtime_state::{AgentTurnRuntimeState, ChallengeBranch};
pub use work_status::WorkStatusReport;
pub(crate) use work_status::{CrossedWaitThresholds, FinalStatusDecision, WorkStatus, WorkWaitCut};

use crate::dedup::ResultDedupMap;
use crate::harness::provider_retry_work::ProviderRetryWork;

/// Runtime ownership state for durable activation dispatch.
#[derive(Clone, Debug, Default)]
pub(crate) enum ActivationDispatchState {
    /// No standalone transaction is active or recovery-blocked.
    #[default]
    None,
    /// One durable transaction owns the compact provider request.
    Running {
        /// Durable transaction id.
        id: tau_proto::CompactionTransactionId,
        /// Immutable compact request cut.
        cut: tau_proto::AgentHead,
        /// Activation still owed inference.
        resume_through: Option<tau_proto::AgentHead>,
        /// Model operation identity captured by the durable start.
        model: ModelId,
        /// Explicit branch-navigation generation captured by the start.
        branch_generation: u64,
        /// Provider prompt id pre-minted before the durable start commits.
        compact_prompt_id: AgentPromptId,
        /// Current finite attempt; never replaces the transaction's original
        /// ID.
        active_attempt_id: AgentPromptId,
    },
    /// Compaction succeeded and the durable inference checkpoint is not
    /// committed yet.
    AwaitingCheckpoint {
        /// Reserved retry to return to scheduling if checkpoint admission is
        /// full.
        retry: Option<Box<ProviderRetryWork>>,
        /// Durable owner of the inference checkpoint.
        owner: InferenceCheckpointOwner,
        /// Exact provider prompt id reserved by the checkpoint.
        agent_prompt_id: AgentPromptId,
        /// Immutable inference snapshot covered by the checkpoint.
        through: tau_proto::AgentHead,
        /// Complete provider dispatch ownership captured before checkpoint
        /// commit.
        dispatch: InferenceDispatchOwnership,
    },
    /// The checkpoint committed; remote inference completion is not durable
    /// yet.
    DispatchUncertain {
        /// Durable owner of the uncertain inference dispatch.
        owner: InferenceCheckpointOwner,
        /// Exact provider prompt id committed in the checkpoint.
        agent_prompt_id: AgentPromptId,
        /// Immutable inference snapshot sent to the provider.
        through: tau_proto::AgentHead,
        /// Exact dispatch ownership captured by the durable checkpoint.
        dispatch: InferenceDispatchOwnership,
    },
    /// A durable planned context recovery awaits authoritative provider model
    /// discovery before it can be claimed or terminalized.
    ContextRecoveryPending {
        /// Ordinary inference checkpoint rejected for context length.
        checkpoint: tau_proto::AgentInferenceDispatchStarted,
    },
    /// One reactive claim has been enqueued but its durable start has not yet
    /// committed through interception.
    ContextRecoveryClaimPending {
        /// Source inference checkpoint claimed by the queued start.
        checkpoint: tau_proto::AgentInferenceDispatchStarted,
        /// Durable transaction reserved by the queued start.
        transaction_id: tau_proto::CompactionTransactionId,
    },
}

/// Complete provider-facing ownership of an inference dispatch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct InferenceDispatchOwnership {
    /// Exact provider-qualified model owned by the checkpoint.
    pub(crate) model: ModelId,
    /// Provider operation owned by the checkpoint.
    pub(crate) operation: tau_proto::PromptOperation,
    /// Immutable activation cut owned by the checkpoint.
    pub(crate) activation_cut: tau_proto::AgentHead,
}

/// Runtime plan whose exact steer has not committed yet.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OutputLengthContinuationPlan {
    /// Reserved provider prompt correlation.
    pub(crate) agent_prompt_id: AgentPromptId,
    /// Durable source and outer-turn correlation.
    pub(crate) owner: tau_proto::OutputLengthContinuationOwner,
    /// Provider model and immutable activation authority captured by the
    /// source.
    pub(crate) dispatch: InferenceDispatchOwnership,
}

/// Owner-ready runtime data after the exact continuation steer commits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OutputLengthContinuationDispatch {
    /// Reserved prompt, source owner, and provider dispatch authority.
    pub(crate) plan: OutputLengthContinuationPlan,
    /// Exact committed steer cut that the successor owner must extend.
    pub(crate) through: tau_proto::AgentHead,
}

/// Runtime ownership of one ordinary outer turn and its durable finish.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum OuterTurnRuntimeState {
    /// No ordinary outer turn is open.
    #[default]
    None,
    /// The turn is open and may own same-turn continuation work.
    Active(tau_proto::AgentOuterTurnId),
    /// The exact settled finish is queued or intercepted.
    FinishInFlight(tau_proto::AgentOuterTurnId),
    /// The exact settled finish was append-rejected and may be retried.
    FinishRetry(tau_proto::AgentOuterTurnId),
}

impl OuterTurnRuntimeState {
    /// New work must wait until the exact outer-turn finish commits.
    pub(crate) fn finish_pending(&self) -> bool {
        matches!(self, Self::FinishInFlight(_) | Self::FinishRetry(_))
    }
    /// Returns the turn id only while new same-turn work remains legal.
    pub(crate) fn active_id(&self) -> Option<&tau_proto::AgentOuterTurnId> {
        match self {
            Self::Active(id) => Some(id),
            Self::None | Self::FinishInFlight(_) | Self::FinishRetry(_) => None,
        }
    }

    /// Returns the turn id in every open or finish-pending phase.
    pub(crate) fn owned_id(&self) -> Option<&tau_proto::AgentOuterTurnId> {
        match self {
            Self::Active(id) | Self::FinishInFlight(id) | Self::FinishRetry(id) => Some(id),
            Self::None => None,
        }
    }
}

/// Runtime projection of one output-length successor per reasoning-only run.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum OutputLengthContinuationState {
    /// This outer turn has not planned a continuation.
    #[default]
    None,
    /// The plan committed and its exact continuation steer remains owed.
    Planned(OutputLengthContinuationPlan),
    /// The steer committed and its reserved successor awaits dispatch
    /// ownership.
    OwnerReady(OutputLengthContinuationDispatch),
    /// The successor owner publication was claimed but has not committed.
    OwnerPending(OutputLengthContinuationDispatch),
    /// The successor owner committed and now permits one terminal response.
    Active(OutputLengthContinuationDispatch),
    /// The continuation ended while the outer turn remains open.
    Spent {
        /// Outer turn whose current reasoning-only run consumed its budget.
        outer_turn_id: tau_proto::AgentOuterTurnId,
    },
}

impl OutputLengthContinuationState {
    /// Atomically claim the pending successor for either dispatch path.
    pub(crate) fn claim_pending(&mut self) -> Option<OutputLengthContinuationDispatch> {
        let Self::OwnerReady(dispatch) = self else {
            return None;
        };
        let dispatch = dispatch.clone();
        *self = Self::OwnerPending(dispatch.clone());
        Some(dispatch)
    }

    /// Return the outer turn that has consumed its continuation budget.
    pub(crate) fn outer_turn_id(&self) -> Option<&tau_proto::AgentOuterTurnId> {
        match self {
            Self::None => None,
            Self::Planned(dispatch) => Some(&dispatch.owner.outer_turn_id),
            Self::OwnerReady(dispatch) | Self::OwnerPending(dispatch) | Self::Active(dispatch) => {
                Some(&dispatch.plan.owner.outer_turn_id)
            }
            Self::Spent { outer_turn_id } => Some(outer_turn_id),
        }
    }

    /// Whether a committed continuation owner pins this prompt to this model.
    pub(crate) fn owns_prompt_model(
        &self,
        agent_prompt_id: &AgentPromptId,
        model: &ModelId,
    ) -> bool {
        matches!(
            self,
            Self::Active(dispatch)
                if &dispatch.plan.agent_prompt_id == agent_prompt_id
                    && &dispatch.plan.dispatch.model == model
        )
    }
}

/// Durable inference checkpoint ownership.
#[derive(Clone, Debug)]
pub(crate) enum InferenceCheckpointOwner {
    /// Ordinary inference activation unrelated to standalone compaction.
    Inference,
    /// Inference owed by one successful standalone compaction.
    Standalone {
        /// Successful transaction id.
        id: tau_proto::CompactionTransactionId,
    },
}

impl InferenceCheckpointOwner {
    /// Returns standalone transaction ownership, if this checkpoint has it.
    pub(crate) fn transaction_id(&self) -> Option<&tau_proto::CompactionTransactionId> {
        match self {
            Self::Inference => None,
            Self::Standalone { id } => Some(id),
        }
    }
}

/// Compact delivered-message identity owned by an existing scheduler wake.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingMessageIdentity {
    /// Harness-stamped configured publisher, not a report's claimed identity.
    pub(crate) publisher: tau_proto::MessagePublisherId,
    /// Publisher-local delivered-message ID.
    pub(crate) message_id: tau_proto::MessageFactId,
}

impl PendingMessageIdentity {
    /// Capture identity while canonical data is available, before hot pruning.
    pub(crate) fn from_event(event: &tau_proto::Event) -> Option<Self> {
        let tau_proto::Event::MessageDelivered(message) = event else {
            return None;
        };
        Some(Self {
            publisher: message.publisher_extension_id.clone(),
            message_id: message.message_id.clone(),
        })
    }
}

/// Typed source of one committed message activation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PendingMessageWakeSource {
    /// Accepted output already owns context; this is only a wake cause.
    ToolOutput {
        /// Exact declaration, even if a later invocation reuses the display ID.
        call: tau_proto::ToolCallRef,
        /// Display identity from the accepted canonical output occurrence.
        call_id: tau_proto::ToolCallId,
        /// Exact canonical occurrence in the owning agent journal.
        durable_event_seq: tau_core::PersistedAgentEventSeq,
        /// Only nonterminal updates are suppressible by completion-only waits.
        terminal: bool,
    },
    /// Harness-owned inbound agent-message occurrence.
    AgentMessageReceived {
        /// Whether the initiating receipt survived in this process.
        live_receipt: bool,
        /// Sequence of the canonical received fact in the owning agent log.
        durable_event_seq: tau_core::PersistedAgentEventSeq,
        /// Whether this input may create ordinary watcher lifecycle edges.
        activation_class: AgentMessageActivationClass,
        /// Peer body weight retained until checkpoint or lifecycle cleanup.
        peer_admission_bytes: Option<usize>,
    },
    /// Explicitly activating attributed extension output.
    ExtensionOutput {
        /// Sequence of the unique append in the target journal.
        durable_event_seq: tau_core::PersistedAgentEventSeq,
    },
    /// Canonical external-message fact activation.
    MessageFact {
        /// Sequence of the canonical raw fact in the owning agent log.
        durable_event_seq: tau_core::PersistedAgentEventSeq,
        /// Delivered-message identity retained independently of prunable
        /// history.
        identity: Option<PendingMessageIdentity>,
    },
}

impl PendingMessageWakeSource {
    /// Returns the canonical owning-journal sequence for this wake.
    pub(crate) fn durable_event_seq(&self) -> tau_core::PersistedAgentEventSeq {
        match self {
            Self::AgentMessageReceived {
                durable_event_seq, ..
            }
            | Self::ExtensionOutput { durable_event_seq }
            | Self::MessageFact {
                durable_event_seq, ..
            }
            | Self::ToolOutput {
                durable_event_seq, ..
            } => *durable_event_seq,
        }
    }

    /// Returns the lifecycle class used when coalescing selected-branch wakes.
    pub(crate) fn activation_class(&self) -> AgentMessageActivationClass {
        match self {
            Self::AgentMessageReceived {
                activation_class, ..
            } => *activation_class,
            Self::ExtensionOutput { .. } | Self::MessageFact { .. } | Self::ToolOutput { .. } => {
                AgentMessageActivationClass::OrdinaryAgentInput
            }
        }
    }

    /// Returns peer admission bytes retained by this wake, if any.
    pub(crate) fn peer_admission_bytes(&self) -> Option<usize> {
        match self {
            Self::AgentMessageReceived {
                peer_admission_bytes,
                ..
            } => *peer_admission_bytes,
            Self::ExtensionOutput { .. } | Self::MessageFact { .. } | Self::ToolOutput { .. } => {
                None
            }
        }
    }
}

/// Runtime lifecycle class for one activating received agent-message fact.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AgentMessageActivationClass {
    /// Ordinary agent input that can participate in normal lifecycle fanout.
    OrdinaryAgentInput,
    /// Isolated watch input that must not cascade watch lifecycle edges.
    IsolatedWatchNotification,
}

/// One committed message activation and its transcript placement.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingMessageWake {
    /// Read-only incoming message identity retained for UI queue projection.
    pub(crate) ui_context_item: Option<tau_proto::QueuedContextItem>,
    /// Typed durable source without cross-domain synthetic identifiers.
    pub(crate) source: PendingMessageWakeSource,
    /// Transcript node once tool-round adjacency permits materialization.
    pub(crate) node_id: Option<NodeId>,
    /// Exact activation observation allocated when this wake entered the queue.
    pub(crate) activation_observation: Option<tau_proto::ObservationId>,
    /// Canonical durable message occurrence that triggered this wake.
    pub(crate) source_observation: Option<tau_proto::ObservationId>,
    /// Runtime-only immutable delivery deadlines, absent for immediate classes.
    pub(crate) delivery_schedule: Option<DeliverySchedule>,
}

/// Per-agent outer-turn state from activating input through terminal response.
///
/// `AgentThinking` represents an inner model round and `ToolsRunning` an
/// intervening tool round. There is no global execution slot — each loaded
/// agent tracks whether its next prompt can be dispatched.
#[derive(Clone, Debug, Default)]
pub(crate) enum AgentTurnState {
    #[default]
    Idle,
    AgentThinking {
        #[allow(dead_code)]
        agent_prompt_id: AgentPromptId,
    },
    ToolsRunning {
        /// Immutable provider order plus exact live membership for this tool
        /// round.
        remaining_calls: ForegroundToolRound,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingCancel {
    /// UI that initiated this cancellation.
    pub(crate) requester_client_id: tau_proto::ConnectionId,
    /// Exact prompt whose canonical terminal this cancellation may claim, or
    /// `None` while cancellation owns only a non-provider tool phase.
    pub(crate) agent_prompt_id: Option<tau_proto::AgentPromptId>,
    /// Canonical cancellation reason.
    pub(crate) reason: String,
}

/// One loaded agent tracked by the harness.
///
/// The user's main interactive agent is always present while the harness runs.
/// Additional agents may be loaded for extension side work, delegated tasks, or
/// compaction flows, and can later be removed from live runtime state while
/// leaving their semantic transcripts intact (durable by default, memory-only
/// for ephemeral agents).
#[derive(Debug)]
pub(crate) struct Agent {
    /// Load-scoped transcript ownership, routing, and conversation
    /// configuration.
    pub(crate) identity: AgentIdentityState,
    /// Queued work and provider-prompt dispatch bookkeeping.
    pub(crate) dispatch: AgentDispatchState,
    /// State owned by the currently active outer turn.
    pub(crate) turn: AgentTurnRuntimeState,
    /// Per-branch execution counters, context telemetry, and guards.
    pub(crate) execution: AgentExecutionState,
}

/// Process-local invocation identity guarding retractable advisory publication.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ToolRuntimeReminderId {
    /// Invocation's display identity.
    pub(crate) call_id: tau_proto::ToolCallId,
    /// Fresh runtime generation, so reused display IDs cannot revive old
    /// advice.
    pub(crate) generation: tau_proto::ObservationId,
}

/// Volatile tool provenance retained through publication and retries.
#[derive(Clone)]
pub(crate) enum ToolPromptProvenance {
    /// Exact invocation required by a retractable reminder.
    Reminder(ToolRuntimeReminderId),
    /// This notice matched its live terminal receipt before queue handoff.
    LiveCompletion,
}

/// Where a queued prompt came from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PendingPromptSource {
    /// A normal user or harness steering prompt.
    General,
    /// A user-style prompt whose watchers should be notified when it becomes
    /// part of the watched agent's active turn.
    WatchNotifiedUser,
    /// Internal loop-guard pivot prompt.
    LoopGuard(std::sync::Arc<tau_proto::ObservationId>),
    /// Advice for the next request, never a reason to start one.
    TurnAdvisory,
    /// One steer in a challenged response's same-turn continuation.
    FinalChallenge {
        /// Folded response tail that authorized this batch.
        owner: tau_proto::AgentHead,
        /// CLI addresses to charge on commit; None for the status steer.
        replies: Option<Vec<String>>,
    },
    /// Advisory prompt created by a named context-size alert.
    ContextSizeAlert,
    /// Internal prompt emitted by a configured timer extension.
    Timer,
    /// Runtime advisory tied to one live invocation, retractable until
    /// delivery.
    ToolRuntimeReminder(ToolRuntimeReminderId),
    /// An activating notice for an unsuppressed background completion.
    ActivatingBackgroundCompletion,
    /// A passive background-completion notice that should be folded into the
    /// next real user prompt, but must not make an idle agent runnable by
    /// itself.
    PassiveBackgroundCompletion,
    /// A harness-authored restore notice that waits for a separate activation.
    PassiveRestoreNotice,
    /// Harness-owned continuation after replay-safe reasoning reached its cap.
    OutputLengthContinuation,
}

/// A queued prompt plus its user/internal classification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingPrompt {
    /// Optional output guidance for the first ordinary inference only.
    pub(crate) response_schema: Option<Box<serde_json::Value>>,
    /// Retained extension semantics for durable UI projection, not authority.
    pub(crate) internal_content: Option<tau_proto::InternalPromptContent>,
    /// Prompt text to fold into the conversation.
    pub(crate) text: String,
    /// Harness-authenticated byte spans in [`Self::text`].
    pub(crate) trusted_internal_spans: Vec<tau_proto::TrustedInternalSpan>,
    /// Whether this queued prompt is user text or internal model context.
    pub(crate) message_class: PromptMessageClass,
    /// Source marker for lifecycle decisions that must not confuse internal
    /// prompts.
    pub(crate) source: PendingPromptSource,
    /// Harness-stamped provenance carried into the durable prompt fact.
    pub(crate) submission_source: tau_proto::PromptSubmissionSource,
    /// Completed visible-response generation at authenticated UI submission.
    pub(crate) user_response_baseline: Option<u64>,
    /// Optional caller correlation id carried with this exact prompt.
    pub(crate) ctx_id: Option<String>,
    /// Original editable invocation while dispatch owns expanded skill text.
    pub(crate) recall_text: Option<String>,
    /// Resolve a non-literal user skill command against the target agent's
    /// frozen discovery snapshot immediately before durable submission.
    pub(crate) expand_user_skill_on_dispatch: bool,
    /// FIFO slot reserved for an explicit owner read; retained after success
    /// until dispatch. Independent of the durable activation observation.
    pub(crate) skill_read_reservation: Option<tau_proto::ObservationId>,
    /// Exact activation observation allocated when this prompt entered the
    /// queue.
    pub(crate) activation_observation: Option<tau_proto::ObservationId>,
    /// Runtime-only generation identity for one background completion notice.
    pub(crate) background_completion: Option<BackgroundCompletionCorrelation>,
    /// Proof frozen before wait consumption can retire the terminal receipt.
    pub(crate) live_background_completion: bool,
    /// Runtime-only immutable delivery deadlines, absent for immediate classes.
    pub(crate) delivery_schedule: Option<DeliverySchedule>,
    /// Correlation retained until this accepted initial prompt materializes.
    pub(crate) initial_prompt_correlation: Option<InitialPromptCorrelation>,
    /// Typed durable authority when this prompt delivers self compaction.
    pub(crate) self_compaction_terminal: Option<tau_proto::SelfCompactionTerminal>,
    /// Runtime-only owner for the accepted side-agent startup prompt.
    pub(crate) start_operation_id: Option<tau_proto::StartOperationId>,
}

/// Stable runtime identity carried by one background-completion prompt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BackgroundCompletionCorrelation {
    /// Provider-visible display call ID used in prompt text.
    pub(crate) call_id: tau_proto::ToolCallId,
    /// Exact source declaration when durable correlation is available.
    pub(crate) source_call: Option<tau_proto::ToolCallRef>,
    /// Exact source terminal when durable correlation is available.
    pub(crate) source_terminal: Option<tau_proto::ObservationId>,
}

/// Correlation for an accepted initial prompt before provider materialization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct InitialPromptCorrelation {
    /// Optional output guidance for the first ordinary inference only.
    pub(crate) response_schema: Option<Box<serde_json::Value>>,
    /// Create request that introduced the prompt.
    pub(crate) request_id: String,
    /// Created agent that owns the prompt.
    pub(crate) agent_id: tau_proto::AgentId,
    /// Prompt-chain correlation copied from the create request.
    pub(crate) ctx_id: String,
    /// Whether this exact initial prompt came from private serve bootstrap.
    pub(crate) bootstrap_prompt: bool,
    /// Exact committed activation watermark owned by this prompt.
    ///
    /// `None` until the initial prompt submission commits.
    pub(crate) activation_through: Option<tau_proto::AgentHead>,
}

impl From<String> for PendingPrompt {
    fn from(text: String) -> Self {
        Self::user(text)
    }
}

impl PartialEq<str> for PendingPrompt {
    fn eq(&self, other: &str) -> bool {
        self.text == other
    }
}

impl PartialEq<&str> for PendingPrompt {
    fn eq(&self, other: &&str) -> bool {
        self.text == *other
    }
}

impl PendingPrompt {
    /// Create a user-visible queued prompt.
    pub(crate) fn user(text: String) -> Self {
        Self {
            internal_content: None,
            text,
            trusted_internal_spans: Vec::new(),
            message_class: PromptMessageClass::User,
            source: PendingPromptSource::General,
            submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
            user_response_baseline: None,
            response_schema: None,
            ctx_id: None,
            recall_text: None,
            expand_user_skill_on_dispatch: false,
            skill_read_reservation: None,
            activation_observation: None,
            background_completion: None,
            live_background_completion: false,
            delivery_schedule: None,
            initial_prompt_correlation: None,
            self_compaction_terminal: None,
            start_operation_id: None,
        }
    }

    /// Create a prompt accepted from the authenticated interactive UI path.
    ///
    /// Delegated tasks use `delegated` to retain their separate source frame.
    pub(crate) fn human_ui(text: String) -> Self {
        let mut prompt = Self::user(text);
        prompt.submission_source = tau_proto::PromptSubmissionSource::HumanUi;
        prompt
    }

    /// Frame an accepted initial task as User while preserving the separately
    /// validated harness bootstrap spans and their instruction authority.
    pub(crate) fn delegated(text: String, bootstrap: Vec<tau_proto::TrustedInternalSpan>) -> Self {
        let mut prompt = Self::user(text);
        prompt.submission_source = tau_proto::PromptSubmissionSource::DelegatedTask;
        prompt.trusted_internal_spans = bootstrap;
        prompt
    }

    /// Create a watcher-notifying prompt from the interactive UI path.
    pub(crate) fn human_ui_watch_notified(text: String) -> Self {
        let mut prompt = Self::user(text);
        prompt.source = PendingPromptSource::WatchNotifiedUser;
        prompt.submission_source = tau_proto::PromptSubmissionSource::HumanUi;
        prompt
    }

    /// Create a hidden internal queued prompt.
    pub(crate) fn internal(text: String) -> Self {
        let end = u32::try_from(text.len()).expect("prompt length fits u32");
        Self {
            internal_content: None,
            text,
            trusted_internal_spans: vec![tau_proto::TrustedInternalSpan {
                authority: tau_proto::ContextAuthority::System,
                envelope: None,
                start: 0,
                end,
            }],
            message_class: PromptMessageClass::Internal,
            source: PendingPromptSource::General,
            submission_source: tau_proto::PromptSubmissionSource::HarnessInternal,
            user_response_baseline: None,
            response_schema: None,
            ctx_id: None,
            recall_text: None,
            expand_user_skill_on_dispatch: false,
            skill_read_reservation: None,
            activation_observation: None,
            background_completion: None,
            live_background_completion: false,
            delivery_schedule: None,
            initial_prompt_correlation: None,
            self_compaction_terminal: None,
            start_operation_id: None,
        }
    }

    /// Keep an advisory on the queue until another input authorizes dispatch.
    pub(crate) fn turn_advisory(mut self) -> Self {
        self.source = PendingPromptSource::TurnAdvisory;
        self
    }

    /// Select semantic framing without changing this prompt's scheduling class.
    pub(crate) fn semantic(text: String, envelope: tau_proto::SemanticEnvelope) -> Self {
        let mut prompt = Self::internal(text);
        prompt.trusted_internal_spans[0].envelope = Some(envelope);
        prompt
    }

    /// Render and retain extension content together, preserving its authority.
    pub(crate) fn extension_content(
        content: tau_proto::InternalPromptContent,
        name: tau_proto::ExtensionName,
        activation_kind: Option<tau_proto::InternalPromptActivationKind>,
    ) -> Self {
        let mut prompt = Self::semantic(
            content.render(),
            tau_proto::SemanticEnvelope::ExtensionOutput,
        );
        prompt.trusted_internal_spans[0].authority = content.authority();
        let timer_fired = activation_kind == Some(tau_proto::InternalPromptActivationKind::Timer);
        prompt.submission_source =
            tau_proto::PromptSubmissionSource::Extension { name, timer_fired };
        prompt.internal_content = Some(content);
        prompt
    }

    /// Create an internal-class prompt whose bytes came from an authenticated
    /// UI. Its class affects lifecycle only; its authority and source framing
    /// remain those of UI input rather than harness instructions.
    pub(crate) fn untrusted_internal(text: String) -> Self {
        let mut prompt = Self::human_ui(text);
        prompt.message_class = PromptMessageClass::Internal;
        prompt
    }

    /// Create an internal advisory prompt from a named context-size alert.
    pub(crate) fn context_size_alert(text: String) -> Self {
        let mut prompt = Self::semantic(text, tau_proto::SemanticEnvelope::ContextSizeAlert);
        prompt.source = PendingPromptSource::ContextSizeAlert;
        prompt
    }

    /// Create an internal loop-guard pivot prompt.
    pub(crate) fn loop_guard(
        text: String,
        pivot: std::sync::Arc<tau_proto::ObservationId>,
    ) -> Self {
        let mut prompt = Self::semantic(text, tau_proto::SemanticEnvelope::LoopGuard);
        prompt.activation_observation = Some(*pivot);
        prompt.source = PendingPromptSource::LoopGuard(pivot);
        prompt
    }

    /// Create a hidden background-completion notice that waits for the next
    /// user-driven continuation instead of starting a standalone agent turn.
    pub(crate) fn passive_background_completion(text: String) -> Self {
        let mut prompt = Self::semantic(text, tau_proto::SemanticEnvelope::ToolCompletion);
        prompt.source = PendingPromptSource::PassiveBackgroundCompletion;
        prompt
    }

    /// Create an inference-activating background-completion notice.
    pub(crate) fn activating_background_completion(text: String) -> Self {
        let mut prompt = Self::semantic(text, tau_proto::SemanticEnvelope::ToolCompletion);
        prompt.source = PendingPromptSource::ActivatingBackgroundCompletion;
        prompt
    }

    /// Create a hidden restore notice that waits for a separate activation.
    pub(crate) fn passive_restore_notice(text: String) -> Self {
        let mut prompt = Self::semantic(text, tau_proto::SemanticEnvelope::SessionNotice);
        prompt.source = PendingPromptSource::PassiveRestoreNotice;
        prompt
    }

    /// Create the exact inference-activating output-length instruction.
    pub(crate) fn output_length_continuation() -> Self {
        let mut prompt = Self::semantic(
            tau_proto::OUTPUT_LENGTH_CONTINUATION_INSTRUCTION.to_owned(),
            tau_proto::SemanticEnvelope::OutputContinuation,
        );
        prompt.source = PendingPromptSource::OutputLengthContinuation;
        prompt
    }

    /// Return whether this prompt is the reserved durable length successor
    /// steer.
    pub(crate) fn is_output_length_continuation(&self) -> bool {
        self.source == PendingPromptSource::OutputLengthContinuation
    }

    /// Attach a caller correlation id to this exact queued prompt.
    pub(crate) fn with_ctx_id(mut self, ctx_id: Option<String>) -> Self {
        self.ctx_id = ctx_id;
        self
    }

    /// Attach the typed one-shot self-compaction delivery carried by this
    /// internal prompt.
    pub(crate) fn with_self_compaction_terminal(
        mut self,
        terminal: tau_proto::SelfCompactionTerminal,
    ) -> Self {
        self.self_compaction_terminal = Some(terminal);
        for span in &mut self.trusted_internal_spans {
            span.authority = tau_proto::ContextAuthority::ToolData;
            span.envelope = Some(tau_proto::SemanticEnvelope::CompactionResult);
        }
        self
    }

    /// Whether this prompt is excluded from user-prompt metadata.
    ///
    /// A separately typed internal prompt may still have a UI presentation.
    #[must_use]
    pub(crate) fn is_internal(&self) -> bool {
        self.message_class.is_internal()
    }

    /// Whether this user prompt should produce a watcher context notification.
    #[must_use]
    pub(crate) fn should_notify_watchers(&self) -> bool {
        self.source == PendingPromptSource::WatchNotifiedUser
    }

    /// Whether this queued prompt is a loop-guard pivot.
    #[must_use]
    pub(crate) fn is_loop_guard(&self) -> bool {
        self.pivot().is_some()
    }

    /// Return the exact runtime owner of a loop-guard pivot, if any.
    pub(crate) fn pivot(&self) -> Option<&std::sync::Arc<tau_proto::ObservationId>> {
        match &self.source {
            PendingPromptSource::LoopGuard(pivot) => Some(pivot),
            _ => None,
        }
    }

    /// Whether this queued prompt came from a named context-size alert.
    #[must_use]
    pub(crate) fn is_context_size_alert(&self) -> bool {
        self.source == PendingPromptSource::ContextSizeAlert
    }

    /// Whether this prompt directly delivers a terminal self-compaction
    /// outcome and therefore survives cancellation cleanup.
    pub(crate) fn is_self_compaction_terminal(&self) -> bool {
        self.self_compaction_terminal.is_some()
    }

    /// Durable internal-prompt subtype stamped when this prompt is delivered.
    #[must_use]
    pub(crate) fn internal_kind(&self) -> Option<tau_proto::InternalPromptKind> {
        match self.source {
            PendingPromptSource::ContextSizeAlert => {
                Some(tau_proto::InternalPromptKind::ContextSizeAlert)
            }
            // Self-compaction shares completion-driven scheduling but owns a
            // distinct diagnostic projection, not the generic tool notice.
            PendingPromptSource::ActivatingBackgroundCompletion
                if self.self_compaction_terminal.is_none() =>
            {
                Some(tau_proto::InternalPromptKind::BackgroundToolCompletion)
            }
            PendingPromptSource::PassiveBackgroundCompletion => {
                Some(tau_proto::InternalPromptKind::BackgroundToolCompletion)
            }
            PendingPromptSource::OutputLengthContinuation => {
                Some(tau_proto::InternalPromptKind::OutputLengthContinuation)
            }
            PendingPromptSource::General
            | PendingPromptSource::WatchNotifiedUser
            | PendingPromptSource::FinalChallenge { .. }
            | PendingPromptSource::TurnAdvisory
            | PendingPromptSource::LoopGuard(_)
            | PendingPromptSource::Timer
            | PendingPromptSource::ToolRuntimeReminder(_)
            | PendingPromptSource::ActivatingBackgroundCompletion
            | PendingPromptSource::PassiveRestoreNotice => None,
        }
    }

    /// Whether this prompt is a passive background-completion notice.
    #[must_use]
    pub(crate) fn is_passive_background_completion(&self) -> bool {
        self.source == PendingPromptSource::PassiveBackgroundCompletion
    }

    /// Whether this prompt announces an unsuppressed background completion.
    #[must_use]
    pub(crate) fn is_activating_background_completion(&self) -> bool {
        self.source == PendingPromptSource::ActivatingBackgroundCompletion
    }

    /// Check whether this entry alone can wake an idle agent.
    pub(crate) fn is_runnable_at(
        &self,
        kind: DeliveryDeadlineKind,
        now: std::time::Instant,
    ) -> bool {
        self.creates_inference_activation()
            && self.source != PendingPromptSource::TurnAdvisory
            && self
                .delivery_schedule
                .as_ref()
                .is_none_or(|schedule| schedule.is_ready_at(kind, now))
    }

    /// Whether committing this prompt creates checkpoint-governed inference.
    #[must_use]
    pub(crate) fn creates_inference_activation(&self) -> bool {
        !self
            .delivery_schedule
            .as_ref()
            .is_some_and(DeliverySchedule::is_pull_only)
            && !matches!(
                self.source,
                PendingPromptSource::PassiveBackgroundCompletion
                    | PendingPromptSource::PassiveRestoreNotice
            )
    }

    /// Maps this accepted queue item to its content-free activation class.
    #[must_use]
    pub(crate) fn activation_kind(&self) -> tau_proto::ActivationKind {
        match self.source {
            PendingPromptSource::LoopGuard(_) => tau_proto::ActivationKind::LoopGuard,
            PendingPromptSource::Timer => tau_proto::ActivationKind::Timer,
            PendingPromptSource::ActivatingBackgroundCompletion => {
                tau_proto::ActivationKind::BackgroundCompletion
            }
            PendingPromptSource::WatchNotifiedUser => tau_proto::ActivationKind::VisibleUser,
            PendingPromptSource::General
                if self.submission_source == tau_proto::PromptSubmissionSource::HumanUi
                    && !self.is_internal() =>
            {
                tau_proto::ActivationKind::VisibleUser
            }
            PendingPromptSource::General
            | PendingPromptSource::FinalChallenge { .. }
            | PendingPromptSource::TurnAdvisory
            | PendingPromptSource::ContextSizeAlert
            | PendingPromptSource::ToolRuntimeReminder(_) => {
                tau_proto::ActivationKind::InternalPrompt
            }
            PendingPromptSource::OutputLengthContinuation => {
                tau_proto::ActivationKind::InternalPrompt
            }
            PendingPromptSource::PassiveBackgroundCompletion
            | PendingPromptSource::PassiveRestoreNotice => tau_proto::ActivationKind::Other,
        }
    }

    /// Retain the live tool provenance through publication and retries.
    pub(crate) fn tool_prompt_provenance(&self) -> Option<ToolPromptProvenance> {
        match &self.source {
            PendingPromptSource::ToolRuntimeReminder(id) => {
                Some(ToolPromptProvenance::Reminder(id.clone()))
            }
            PendingPromptSource::ActivatingBackgroundCompletion
                if self.live_background_completion =>
            {
                Some(ToolPromptProvenance::LiveCompletion)
            }
            _ => None,
        }
    }
}

impl Agent {
    /// Return the immutable transcript head selected by current dispatch
    /// ownership.
    pub(crate) fn selected_prompt_context_head(&self) -> Option<NodeId> {
        match &self.dispatch.activation_dispatch {
            ActivationDispatchState::Running { cut, .. } => cut.as_option(),
            ActivationDispatchState::DispatchUncertain { through, .. } => through.as_option(),
            _ => self.identity.head,
        }
    }

    pub(crate) fn new(
        id: AgentId,
        runtime_incarnation: u64,
        session_id: SessionId,
        originator: PromptOriginator,
        head: Option<NodeId>,
        source_connection: Option<ConnectionId>,
    ) -> Self {
        Self {
            identity: AgentIdentityState {
                id,
                runtime_incarnation,
                session_id,
                originator,
                head,
                branch_generation: 0,
                source_connection,
                start_operation_id: None,
                parent_tool_call_id: None,
                parent_agent_id: None,
                restored_tool_backed_start: false,
                display_name: None,
                task_name: None,
                delegate_input_stats: ToolUseStats::default(),
                role: None,
                model_override: None,
                context_model: Default::default(),
                effort_override: None,
                agent_id: None,
                persistence: AgentPersistenceMode::Durable,
                peer_entrypoint_endpoint: false,
                bridge_receiver_endpoint: false,
                preserve_runtime: false,
                reloaded_delegate: false,
            },
            dispatch: AgentDispatchState {
                provider_switch_warning: Default::default(),
                turn_not_before: None,
                last_provider_dispatch: None,
                visible_response_generation: 0,
                in_flight_prompt: None,
                pending_prompts: VecDeque::new(),
                discovery_fold_pending: false,
                pending_message_wakes: VecDeque::new(),
                restored_tool_output_debt: false,
                pending_replay_activation: false,
                prompt_triggers: Default::default(),
                terminating: false,
                activation_dispatch: ActivationDispatchState::None,
                pending_cancel: None,
                last_prompt_id: None,
                catalog: None,
                next_prompt_index: 0,
                prompt_index_initialized: false,
                inline_compaction_generation: 0,
                inline_compaction: None,
                next_prompt: None,
            },
            turn: AgentTurnRuntimeState {
                turn_state: AgentTurnState::Idle,
                published_runtime_state: tau_proto::AgentRuntimeState::Idle,
                turn_generation: tau_proto::AgentOuterTurnGeneration::initial(),
                pending_prompt_watchers: Default::default(),
                prompt_watch_deliveries: None,
                work_status: WorkStatus::default(),
                challenge_branch: None,
                terminal_status_was_available: false,
                terminal_notice_eligible: false,
                finished_normally: false,
                terminal_outer_turn_id: None,
                idle_compaction: None,
                terminal_context_size_alerts: BTreeMap::new(),
                automatic_compaction: Default::default(),
                outer_turn: OuterTurnRuntimeState::None,
                advance_queue_after_finish: false,
                output_length_continuation: OutputLengthContinuationState::None,
                lifecycle_notification_only_turn: false,
            },
            execution: AgentExecutionState {
                tools_in_flight: 0,
                tools_total: 0,
                context_input_tokens: None,
                context_usage_head: None,
                context_usage_model: None,
                context_usage_prompt_id: None,
                context_cached_tokens: None,
                context_percent_used: None,
                fired_context_size_alerts: HashSet::new(),
                result_dedup: ResultDedupMap::new(),
                loop_guard: LoopGuardState::default(),
            },
        }
    }
}
