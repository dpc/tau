//! Event-emission interception subsystem.
//!
//! Owns the [`InterceptorRegistry`] (exact + prefix selectors keyed by
//! full `(priority, component_name, connection_id)` registration order), the
//! [`PendingIntercept`] / [`DeferredPublish`]
//! queue state, and the methods that drive the interception chain.
//!
//! Flow: a publish enters via [`Harness::enqueue_publish`]. If no intercept
//! is in flight, [`Harness::dispatch_publish_step`] consults the registry —
//! either dispatching an `InterceptRequest` and parking the publish in
//! `pending_intercept`, or handing the resolved publish to commit. While a
//! publish is parked, further publishes queue onto `deferred_publishes` so
//! the log order matches the original publish order. A resolved publication
//! awaiting a retired agent's writer is held in that agent's own queue.
//!
//! Replies and disconnects feed back through
//! [`Harness::handle_intercept_reply`]
//! / [`Harness::fail_pending_intercept_for_disconnect`], which advance the
//! chain and then drain the deferred queue.

#[cfg(test)]
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use tau_proto::{
    AgentId, Event, EventName, EventSelector, ExtensionName, HarnessOutputMessage, InterceptAction,
    InterceptReply, InterceptRequest, InterceptionPriority,
};

use super::gated_final::GatedFinalDisposition;
use super::prompt_materialization_timing::PromptMaterializationTiming;
use super::prompt_runtime_state::UncertainInferenceTerminal;
use super::start_coordinator::{StartPhase, StartPhaseOwner};
use crate::debug_log::DebugEventSensitivity;
use crate::harness::compaction_runtime_state::ManualCompactionRequestKey;
use crate::harness::prompt_acceptance_timing::PromptAcceptanceTiming;
use crate::harness::standalone_execution_accounting_state::StandaloneAccountingPublicationKey;
use crate::harness::{InferenceDispatchSelectionError, SessionGeneration};
use crate::{agent as path_crate_agent, extension as path_crate_extension};

/// Materialization-phase owner of one full prompt until the compact fact
/// commits and [`Self::into_delivery`] moves the prompt into its event
/// envelope.
#[derive(Clone)]
pub(crate) struct PromptDispatchContinuation {
    /// Compact prompt authority retained after the full prompt moves onward.
    pub(crate) authority: PromptDispatchAuthority,
    /// Full transient provider work envelope owned only during materialization.
    pub(crate) prompt: Arc<tau_proto::AgentPromptCreated>,
}

/// Prompt identity and route authority shared by both one-shot dispatch phases.
#[derive(Clone)]
pub(crate) struct PromptDispatchAuthority {
    /// Frozen replay choices to validate and report on delivery.
    pub(crate) replay: crate::prompt::ProviderReplay,
    /// Content-only rebuild inputs owned until this exact request is delivered.
    pub(crate) discovery_render: super::prompt_discovery_render::PromptDiscoveryRender,
    /// Exact compact fact that owns this continuation.
    pub(crate) started: tau_proto::AgentPromptStarted,
    /// Provider route resolved from the captured model at admission.
    pub(crate) provider_connection_id: tau_proto::ConnectionId,
    /// Loaded runtime instance that materialized the request.
    pub(crate) runtime_incarnation: u64,
    /// Optional process-local, content-free materialization diagnostic.
    pub(crate) materialization_timing: Option<PromptMaterializationTiming>,
}

impl PromptDispatchContinuation {
    /// Moves the full prompt into its delivery phase while retaining only its
    /// compact dispatch authority for post-commit validation.
    pub(crate) fn into_delivery(self) -> (tau_proto::AgentPromptCreated, PromptDispatchAuthority) {
        (take_owned_prompt(self.prompt), self.authority)
    }
}

/// Consumes the sole full-prompt owner without cloning its constituent
/// allocations, while retaining a conservative fallback for copied test or
/// interception state.
pub(crate) fn take_owned_prompt(
    prompt: Arc<tau_proto::AgentPromptCreated>,
) -> tau_proto::AgentPromptCreated {
    Arc::try_unwrap(prompt).unwrap_or_else(|prompt| (*prompt).clone())
}

/// Phase of an envelope-bound prompt continuation.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum PromptDispatchPhase {
    /// The compact materialization fact has not committed yet.
    Materialization,
    /// The compact fact committed and the full transient envelope may deliver.
    Delivery,
}

/// Exactly one action that may become runnable after a synchronized append.
#[derive(Clone)]
pub(crate) enum PostCommitContinuation {
    /// Retire the pending Python reset notice after its passive append.
    ExecReset,
    /// Agent publication completion.
    AgentPublish(Box<AgentPublishCompletion>),
    /// Compact prompt fact awaiting its authoritative append.
    PromptMaterialization(PromptDispatchContinuation),
    /// Prompt-free authority for a full prompt already owned by its event
    /// envelope.
    PromptDelivery(PromptDispatchAuthority),
    /// Unexpected watched-agent retirement awaiting one exact lifecycle append.
    WatchRetirement(WatchRetirementCompletion),
}

/// Correlation for one watcher delivery in a pending topology-retirement
/// barrier.
#[derive(Clone)]
pub(crate) struct WatchRetirementCompletion {
    /// Endpoint whose watch topology is retiring.
    pub(crate) watched_agent_id: tau_proto::AgentId,
    /// Surviving watcher receiving the lifecycle fact.
    pub(crate) watcher_id: tau_proto::AgentId,
    /// Exact lifecycle message identity.
    pub(crate) message_id: tau_proto::AgentMessageId,
}

use crate::harness::Harness;
use crate::harness::extensions::ExtensionFrameAdmission;

/// A queue entry describes either a wake hint or the branch authority it must
/// preserve. Only durable occurrences may wait for a node to materialize.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DeferredActivationObligation {
    OrdinaryPublishIdle,
    /// Return the original answer if navigation deselects the receipt before
    /// the deferred same-turn dispatch can take its checkpoint.
    DelegateReceipt {
        prompt: tau_proto::AgentPromptId,
        name: ExtensionName,
        result: Arc<tau_proto::StartAgentResult>,
        source: Option<tau_proto::ConnectionId>,
    },
    OutputLengthPublishIdle,
    OccurrenceAwaitingNode(tau_core::PersistedAgentEventSeq),
    SelectedOccurrence {
        seq: tau_core::PersistedAgentEventSeq,
        through: tau_proto::AgentHead,
        cut: tau_proto::AgentHead,
    },
    Watermark {
        through: tau_proto::AgentHead,
        cut: Option<tau_proto::AgentHead>,
    },
    BatchFallback {
        through: tau_proto::AgentHead,
        cut: Option<tau_proto::AgentHead>,
    },
    /// Immutable source; checkpoint construction independently selects its
    /// final through head.
    Continuation {
        prompt: tau_proto::AgentPromptId,
        boundary: tau_proto::AgentHead,
        cut: Option<tau_proto::AgentHead>,
    },
}

impl DeferredActivationObligation {
    /// Whether an entry retains semantic work rather than a dispatch hint.
    pub(crate) fn is_committed(&self) -> bool {
        !matches!(
            self,
            Self::OrdinaryPublishIdle | Self::OutputLengthPublishIdle
        )
    }
}

/// One agent's place in the existing fair publication-idle scan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DeferredPromptDispatch {
    pub(crate) cid: AgentId,
    pub(crate) obligation: DeferredActivationObligation,
}

impl DeferredPromptDispatch {
    pub(crate) fn activation_through(&self) -> Option<tau_proto::AgentHead> {
        use DeferredActivationObligation::*;
        match self.obligation {
            SelectedOccurrence { through, .. }
            | Watermark { through, .. }
            | BatchFallback { through, .. }
            | Continuation {
                boundary: through, ..
            } => Some(through),
            _ => None,
        }
    }
    pub(crate) fn activation_cut(&self) -> Option<tau_proto::AgentHead> {
        use DeferredActivationObligation::*;
        match self.obligation {
            SelectedOccurrence { cut, .. } => Some(cut),
            Watermark { cut, .. } | BatchFallback { cut, .. } | Continuation { cut, .. } => cut,
            _ => None,
        }
    }
}

/// Snapshot of a publish that's currently waiting on an interceptor's
/// reply. The harness stops draining further publishes while one of
/// these is alive so the persisted log order matches publish order.
pub(crate) struct PendingIntercept {
    /// Connection that owes us an [`InterceptReply`].
    pub(crate) conn_id: tau_proto::ConnectionId,
    /// Event sent in the [`InterceptRequest`]. Returned to the chain
    /// if the reply is `Pass(None)`, replaced if `Pass(Some(_))`.
    pub(crate) event: Event,
    /// Whether the original publisher requested semantic persistence.
    /// Carried so the eventual commit honours the call site's intent.
    pub(crate) persist: bool,
    /// Immutable source envelope captured when publication entered the generic
    /// queue.
    source: PublicationSource,
    /// If `true`, an interceptor returning `Drop` is overridden:
    /// `tracing::warn!` and continue with the original event.
    pub(crate) must_pass: bool,
    /// Agent that originated this publish, if any. When the
    /// event eventually commits, the harness syncs this
    /// conversation's `head` to the post-fold `tree.head()`. Set
    /// only by `publish_for_agent*`; `publish_event` leaves
    /// it `None`.
    pub(crate) sync_head_for: Option<ConversationHeadSync>,
    /// Cursor for the next interceptor lookup *after* this reply
    /// resolves. Set to the registration we just dispatched to, so
    /// the chain advances strictly past it.
    pub(crate) cursor: InterceptorCursor,
}

impl PendingIntercept {
    /// Return the exact provider prompt route captured at report admission.
    pub(crate) fn provider_terminal_owner(
        &self,
    ) -> Option<&(tau_proto::AgentId, tau_proto::AgentPromptId)> {
        self.source
            .peer_context
            .extension
            .as_ref()
            .and_then(|extension| extension.provider_terminal_prompt_owner.as_ref())
    }

    /// Return whether this parked report captured the exact provider route
    /// owner.
    pub(crate) fn provider_terminal_owner_matches(
        &self,
        cid: &AgentId,
        agent_prompt_id: &tau_proto::AgentPromptId,
    ) -> bool {
        self.provider_terminal_owner()
            .is_some_and(|(owner, prompt_id)| owner == cid && prompt_id == agent_prompt_id)
    }

    /// Return immutable original-route privacy captured before any interceptor
    /// replacement in this publication chain.
    pub(crate) fn original_publication_suppresses_debug(&self) -> bool {
        self.source.peer_context.suppress_debug
    }

    /// Select bootstrap sensitivity only for this interceptor's exact matching
    /// prompt replacement reply.
    pub(crate) fn reply_debug_sensitivity(
        &self,
        connection_id: &tau_proto::ConnectionId,
        message: &tau_proto::HarnessInputMessage,
    ) -> DebugEventSensitivity {
        if self.source.peer_context.debug_sensitivity != DebugEventSensitivity::BootstrapPrompt
            || &self.conn_id != connection_id
        {
            return DebugEventSensitivity::Ordinary;
        }
        let tau_proto::HarnessInputMessage::InterceptReply(reply) = message else {
            return DebugEventSensitivity::Ordinary;
        };
        let tau_proto::InterceptAction::Pass(Some(event)) = &reply.action else {
            return DebugEventSensitivity::Ordinary;
        };
        if event.name() == self.event.name()
            && matches!(
                event.as_ref(),
                Event::AgentPromptQueued(_) | Event::AgentPromptSubmitted(_)
            )
        {
            DebugEventSensitivity::BootstrapPrompt
        } else {
            DebugEventSensitivity::Ordinary
        }
    }
}

/// Immutable authenticated configured-extension publication identity.
#[derive(Clone)]
pub(crate) struct AuthenticatedExtensionPublication {
    /// Stable configured extension publisher.
    pub(crate) publisher: tau_proto::ExtensionName,
    /// Configured extension connection that authored this publish.
    pub(crate) source: tau_proto::ConnectionId,
    /// Authenticated configured extension kind captured at admission.
    pub(crate) kind: tau_proto::ClientKind,
    /// Optional peer authorities captured at admission.
    pub(crate) capabilities: std::collections::BTreeSet<tau_proto::PeerCapability>,
    /// Stable configured instance identity captured at admission.
    pub(crate) instance_id: tau_proto::ExtensionInstanceId,
    /// Session binding current when the peer frame originally arrived.
    pub(super) admission: ExtensionFrameAdmission,
    /// Activation-stage reservation made before interception.
    pub(crate) activation_reservation: Option<ActivationReservation>,
    /// Exact ordinary inference route owned when a terminal report was
    /// admitted. Standalone terminals always require their provider
    /// generation to stay live.
    pub(crate) provider_terminal_prompt_owner:
        Option<(tau_proto::AgentId, tau_proto::AgentPromptId)>,
}

/// Pre-activation quota reservation for one intercepted declaration.
#[derive(Clone, Copy)]
pub(crate) struct ActivationReservation {
    /// Encoded input-envelope bytes charged before interception.
    pub(crate) encoded_bytes: usize,
    /// Original persistence metadata retained across same-name replacement.
    pub(crate) persist: bool,
    /// Declaration family whose pre-activation pending count owns this charge.
    pub(crate) declaration_family: ActivationDeclarationFamily,
}

/// Pre-activation declaration family bound to one quota reservation.
#[derive(Clone, Copy)]
pub(crate) enum ActivationDeclarationFamily {
    /// Provider model replacement declaration.
    ProviderModels,
    /// Tool registration or unregistration declaration.
    ToolLifecycle,
    /// Complete Action schema snapshot.
    ActionSchema,
    /// Extension-level prompt-fragment declaration.
    PromptFragment,
    /// Session-provider registration, skill, or AGENTS.md declaration.
    SessionDiscovery,
    /// Per-agent context registration or value declaration.
    AgentContext,
}

/// Direct dispatch pins the entire send. For other starts retain only
/// enough information to settle an invalid rewrite to a hidden backing.
#[derive(Clone)]
pub(super) enum StartGuard {
    Direct(Arc<tau_proto::ToolStarted>),
    Ordinary(Arc<(tau_proto::ToolCallId, tau_proto::PromptOriginator)>),
}

/// Source and timing metadata carried beside one generic peer publish.
#[derive(Clone, Default)]
pub(crate) struct PeerPublicationContext {
    /// Reply address only; canonical metadata remains harness-authored.
    pub(super) metadata_requester: Option<Box<AuthenticatedExtensionPublication>>,
    /// Journal occurrence represented by this transient terminal display.
    pub(super) derived_agent_observation: Option<tau_proto::ObservationId>,
    /// Original report selection, never inherited by derived events.
    pub(super) report_route: Option<Arc<super::message_routing::ReportRoute>>,
    /// Preserve direct native intent across delayed interception.
    pub(super) start_guard: Option<StartGuard>,
    /// A capacity retry cannot park the same approved start again.
    pub(super) retrying_start: bool,
    /// Private nested-tool authority carried by only this original request.
    pub(super) exec: Option<Arc<super::codemode_routing::ExecPublication>>,
    /// Exact explicit membership handoff; absence conveys no writer authority.
    pub(super) reload: Option<Arc<super::retired_agent_storage::ReloadTicket>>,
    /// Exact expiry-origin publication; never inherited by derived events.
    pub(crate) tool_cancellation_expiry: bool,
    /// Original receipt cut; None after enqueue means cold recovered input.
    pub(crate) received_at: Option<Instant>,
    /// Record timestamp selected before deferring a resolved publication.
    pub(super) recorded_at: Option<tau_proto::UnixMicros>,
    /// Exact directed acceptance attempt retained through canonical
    /// publication.
    pub(crate) message_acceptance: Option<Box<super::message_acceptance::PendingMessageAcceptance>>,
    /// Authenticated original publisher, frozen before interception.
    pub(crate) publisher: Option<tau_proto::EventPublisher>,
    /// Original generic privacy scope suppresses diagnostic payload capture.
    pub(crate) suppress_debug: bool,
    /// Configured extension identity, when this publish came from one.
    pub(crate) extension: Option<AuthenticatedExtensionPublication>,
    /// Exact diagnostic sensitivity selected at original publication admission.
    pub(crate) debug_sensitivity: DebugEventSensitivity,
}

/// Explicit ingress ownership distinguishes cold release from synthetic
/// enqueue.
enum PublicationReceipt {
    /// The source occurrence still owns a live monotonic receipt.
    Live(Instant),
    /// Durable source advice survived restart, but its monotonic clock did not.
    Recovered,
}

impl PeerPublicationContext {
    /// Preserve captured attribution on every live publication projection.
    pub(crate) fn live_delivery(
        &self,
        recorded_at: tau_proto::UnixMicros,
        event: Event,
    ) -> tau_proto::HarnessOutputMessage {
        let mut delivery = tau_proto::EventDelivery::live(recorded_at, event);
        delivery.publisher = self.publisher.clone();
        tau_proto::HarnessOutputMessage::Deliver(delivery)
    }
}

/// Inputs that survive setup until the generic publish dispatcher takes
/// ownership.
struct EnqueuePublishOptions {
    /// Original extension awaiting a correlated metadata outcome.
    metadata_requester: Option<Box<AuthenticatedExtensionPublication>>,
    /// Canonical terminal identity captured before queueing its projection.
    derived_agent_observation: Option<tau_proto::ObservationId>,
    /// Original report selection, never inherited by derived events.
    pub(super) report_route: Option<Arc<super::message_routing::ReportRoute>>,
    /// Original VM callback; never derived from event payload fields.
    exec: Option<Arc<super::codemode_routing::ExecPublication>>,
    /// Explicit reload ticket retained through ordinary interception.
    reload: Option<Arc<super::retired_agent_storage::ReloadTicket>>,
    /// One visible UI input awaiting this interaction's commit.
    ui_interaction: Option<Box<super::ui_interaction::PendingUiInteraction>>,
    /// Whether ordinary eligible semantic persistence was requested.
    persist: bool,
    /// Whether an interceptor drop must preserve the original event.
    must_pass: bool,
    /// Conversation cursor synchronized after an ordinary transcript fold.
    sync_head_for: Option<ConversationHeadSync>,
    /// Immutable session/generation captured for a peer publication.
    admission: Option<ExtensionFrameAdmission>,
    /// Process-local aggregate timing for one eligible UI prompt.
    prompt_acceptance: Option<PromptAcceptanceTiming>,
    /// Exact diagnostic sensitivity retained through deferral and interception.
    debug_sensitivity: DebugEventSensitivity,
    /// Optional single-event startup outcome owner.
    start_owner: Option<StartPhaseOwner>,
    /// Directed message request awaiting acceptance.
    message_acceptance: Option<Box<super::message_acceptance::PendingMessageAcceptance>>,
    /// Explicit receipt cut, including a recovered receive with no live clock.
    received_at: Option<PublicationReceipt>,
    /// Whether a scheduled expiry owns this cancellation request.
    tool_cancellation_expiry: bool,
}

impl EnqueuePublishOptions {
    fn new(persist: bool, must_pass: bool) -> Self {
        Self {
            persist,
            must_pass,
            derived_agent_observation: None,
            report_route: None,
            exec: None,
            reload: None,
            ui_interaction: None,
            sync_head_for: None,
            admission: None,
            prompt_acceptance: None,
            debug_sensitivity: DebugEventSensitivity::Ordinary,
            start_owner: None,
            metadata_requester: None,
            message_acceptance: None,
            received_at: None,
            tool_cancellation_expiry: false,
        }
    }
}

/// Source envelope retained through generic interception and commit.
struct PublicationSource {
    /// One visible UI input awaiting this interaction's commit.
    ui_interaction: Option<Box<super::ui_interaction::PendingUiInteraction>>,
    /// Original connection for persistence and bus delivery metadata.
    connection_id: Option<tau_proto::ConnectionId>,
    /// Immutable authenticated identity captured at admission.
    peer_context: PeerPublicationContext,
    /// Process-local aggregate timing for one eligible UI prompt.
    prompt_acceptance: Option<PromptAcceptanceTiming>,
    /// Optional single-event startup outcome owner.
    start_owner: Option<StartPhaseOwner>,
}

/// Independent one-shot owners consumed by a canonical publication outcome.
pub(crate) struct PublicationOutcomeOwners {
    /// One visible UI input awaiting this interaction's commit.
    pub(super) ui_interaction: Option<Box<super::ui_interaction::PendingUiInteraction>>,
    /// Optional UI prompt latency accounting.
    pub(crate) prompt_acceptance: Option<PromptAcceptanceTiming>,
    /// Optional startup phase transition owner.
    pub(crate) start: Option<StartPhaseOwner>,
}

/// One compact must-pass startup terminal retained across live publication
/// capacity rejection.
pub(crate) struct RetainedStartTerminal {
    /// Exact terminal event; no startup request payload is duplicated.
    pub(crate) event: Event,
    /// One-event owner consumed by the eventual committed publication.
    pub(crate) owner: StartPhaseOwner,
}

/// A publish that arrived while another publish was in interception limbo.
pub(crate) struct DeferredPublish {
    /// Immutable source envelope captured at queue admission.
    source: PublicationSource,
    /// Event carried through queueing, interception, and commit.
    event: Event,
    /// Whether ordinary eligible semantic persistence was requested.
    persist: bool,
    /// Whether an interceptor drop must preserve the original event.
    must_pass: bool,
    /// Conversation cursor synchronized after an ordinary transcript fold.
    sync_head_for: Option<ConversationHeadSync>,
}

impl DeferredPublish {
    fn finish_interception(mut self, harness: &mut Harness) {
        // Only interceptors receive the complete report. Choose the final
        // call's view before publication, including for queued replacements.
        if let Err(reason) = harness.select_tool_report(&mut self.event) {
            tracing::warn!(reason, "invalid terminal report after interception");
            return;
        }
        if self.source.peer_context.message_acceptance.is_none()
            && let Some(agent_id) = harness.retired_publication_target(&self.event)
            && (self.event.message_agent_target().is_some()
                || super::semantic_event_router::should_persist_event(&self.event, self.persist))
        {
            self.source.peer_context.recorded_at = Some(tau_proto::UnixMicros::now());
            harness.defer_retired_publication(agent_id, RetiredPublication(self));
        } else {
            self.commit(harness);
        }
    }

    fn commit(self, harness: &mut Harness) {
        let Self {
            source,
            event,
            persist,
            sync_head_for,
            ..
        } = self;
        harness.commit_event(
            source.connection_id.as_ref(),
            &source.peer_context,
            event,
            persist,
            sync_head_for,
            PublicationOutcomeOwners {
                ui_interaction: source.ui_interaction,
                prompt_acceptance: source.prompt_acceptance,
                start: source.start_owner,
            },
        );
    }
}

/// One fully intercepted publication awaiting write access to its final agent.
pub(super) struct RetiredPublication(
    /// The resolved publication, including the original source and owners.
    DeferredPublish,
);

impl RetiredPublication {
    /// Inspect the final event without changing its source or ownership.
    pub(super) fn event(&self) -> &Event {
        &self.0.event
    }

    /// Commit with the installed writer, without running interceptors again.
    pub(super) fn commit(self, harness: &mut Harness) {
        self.0.commit(harness);
    }

    /// Reject without publication and dispose of any owned continuation.
    pub(super) fn reject(self, harness: &mut Harness, reason: &str) {
        harness.discard_deferred_publish(self.0, reason);
    }
}

impl DeferredPublish {
    /// Match both the publishing conversation and the invocation.
    pub(super) fn is_cancellation_for(
        &self,
        cid: &AgentId,
        call_id: &tau_proto::ToolCallId,
    ) -> bool {
        matches!(&self.event, Event::ToolCancelled(c) if &c.call_id == call_id)
            && self
                .sync_head_for
                .as_ref()
                .is_some_and(|sync| &sync.cid == cid)
    }

    /// Borrow the event independent of its eventual commit path.
    pub(crate) fn event(&self) -> &Event {
        &self.event
    }

    /// Borrow the synchronized completion carried by this deferred publication.
    pub(crate) fn completion(&self) -> Option<&AgentPublishCompletion> {
        self.sync_head_for
            .as_ref()
            .and_then(ConversationHeadSync::completion)
    }

    /// Return whether this deferred report captured the exact provider route
    /// owner.
    pub(crate) fn provider_terminal_owner_matches(
        &self,
        cid: &AgentId,
        agent_prompt_id: &tau_proto::AgentPromptId,
    ) -> bool {
        self.source
            .peer_context
            .extension
            .as_ref()
            .and_then(|extension| extension.provider_terminal_prompt_owner.as_ref())
            .is_some_and(|(owner, prompt_id)| owner == cid && prompt_id == agent_prompt_id)
    }
}

/// Carried on a publish so that, once the event commits and the
/// `AgentTree` fold advances `tree.head()`, the harness can sync
/// the originating conversation's cached `head` to the new node and
/// still attribute conversation-scoped events to the owning agent even
/// if call-level tracking has been cleared while the publish was
/// deferred.
/// Replaces the old "publish then read `tree.head()`" idiom which
/// breaks when an interceptor parks the publish.
#[derive(Clone)]
pub(crate) struct ConversationHeadSync {
    /// Exact live invocation required by a retractable, uncommitted reminder.
    pub(crate) tool_runtime_reminder: Option<crate::agent::ToolRuntimeReminderId>,
    /// Authenticated UI submission baseline retained until semantic admission.
    pub(crate) user_response_baseline: Option<u64>,
    /// Runtime conversation whose durable branch advances on commit.
    pub(crate) cid: AgentId,
    /// Durable agent identity retained if the runtime conversation disappears.
    pub(crate) agent_id: Option<AgentId>,
    /// Harness session generation that owned this publication at enqueue time.
    pub(crate) session_generation: SessionGeneration,
    /// Exact durable fold parent override for inference-owned completion.
    pub(crate) fold_parent: Option<tau_core::AgentEventParent>,
    /// Suppress the ordinary activation obligation because a stronger
    /// envelope-bound continuation owns this publication batch.
    pub(crate) suppress_activation_dispatch: bool,
    /// Mutually exclusive action that becomes runnable only after this append.
    pub(crate) continuation: Option<PostCommitContinuation>,
    /// Whether successful commit notifies this agent's watchers using the exact
    /// post-interception event text.
    pub(crate) notify_watchers: bool,
}

impl ConversationHeadSync {
    /// Returns the exclusive agent-publication completion, when present.
    pub(crate) fn completion(&self) -> Option<&AgentPublishCompletion> {
        match self.continuation.as_ref() {
            Some(PostCommitContinuation::AgentPublish(completion)) => Some(completion.as_ref()),
            _ => None,
        }
    }

    /// Returns the prompt continuation for either exclusive prompt phase.
    pub(crate) fn prompt_dispatch(&self) -> Option<&PromptDispatchAuthority> {
        match self.continuation.as_ref() {
            Some(PostCommitContinuation::PromptMaterialization(continuation)) => {
                Some(&continuation.authority)
            }
            Some(PostCommitContinuation::PromptDelivery(authority)) => Some(authority),
            _ => None,
        }
    }

    /// Returns one unexpected watch-retirement delivery correlation.
    pub(crate) fn watch_retirement(&self) -> Option<&WatchRetirementCompletion> {
        match self.continuation.as_ref() {
            Some(PostCommitContinuation::WatchRetirement(completion)) => Some(completion),
            _ => None,
        }
    }

    /// Returns which exclusive prompt continuation phase is present.
    pub(crate) fn prompt_dispatch_phase(&self) -> Option<PromptDispatchPhase> {
        match self.continuation.as_ref() {
            Some(PostCommitContinuation::PromptMaterialization(_)) => {
                Some(PromptDispatchPhase::Materialization)
            }
            Some(PostCommitContinuation::PromptDelivery(_)) => Some(PromptDispatchPhase::Delivery),
            _ => None,
        }
    }
}

/// Harness-owned continuation bound to one exact agent publication envelope.
#[derive(Clone)]
pub(crate) enum DormantOutputLengthCompletion {
    /// Derive the synthetic owner after the dormant steer commits.
    Steer {
        /// Exact planned-response parent retained across append rejection.
        fold_parent: tau_core::AgentEventParent,
    },
    /// Retire the exact dormant activation after its synthetic owner commits.
    Owner {
        /// Exact dormant steer parent retained across append rejection.
        fold_parent: tau_core::AgentEventParent,
        /// Exact closed provider cut captured for the dormant activation.
        activation_cut: tau_proto::AgentHead,
        /// Exact committed steer watermark consumed by the synthetic owner.
        steer: tau_proto::AgentHead,
    },
    /// Derive the owed finish after the synthetic terminal commits.
    Terminal {
        /// Exact synthetic-owner parent retained across append rejection.
        fold_parent: tau_core::AgentEventParent,
    },
    /// Settle runtime and publish the branch-failure notice after owed finish.
    Finish {
        /// Exact dormant terminal parent retained across append rejection.
        fold_parent: tau_core::AgentEventParent,
    },
}

impl DormantOutputLengthCompletion {
    /// Exact explicit parent for this repair fact.
    pub(crate) const fn fold_parent(&self) -> tau_core::AgentEventParent {
        match self {
            Self::Steer { fold_parent }
            | Self::Owner { fold_parent, .. }
            | Self::Terminal { fold_parent }
            | Self::Finish { fold_parent } => *fold_parent,
        }
    }
}

/// Exact interceptor-approved publication retained for one already-owed fact.
#[derive(Clone)]
pub(crate) struct OwnedPublication {
    /// Exact event after the interceptor chain approved any replacement.
    pub(crate) approved_event: Box<Event>,
    /// Exact semantic parent used by the publication's first admission attempt.
    pub(crate) semantic_parent: tau_core::AgentEventParent,
    /// Branch selection contract that gates retry without changing ownership.
    pub(crate) owning_branch: OwnedPublicationBranch,
    /// Explicit retry contract for this already-owed publication.
    pub(crate) retry_policy: OwnedPublicationRetryPolicy,
}

/// Existing branch-selection guards for an already-owed publication.
#[derive(Clone, Copy)]
pub(crate) enum OwnedPublicationBranch {
    /// Retry does not depend on the currently selected branch.
    SemanticParent,
    /// Session context follows its unsubmitted user onto the head selected
    /// at admission. Retain approved bytes, not a branch reservation.
    SelectedAtAdmission,
    /// Retry only while this exact head is selected.
    Exact(tau_proto::AgentHead),
    /// Retry while the selected head descends from this owning head.
    DescendantOf(tau_proto::AgentHead),
}

/// Existing retry behavior for an already-owed publication.
#[derive(Clone, Copy)]
pub(crate) enum OwnedPublicationRetryPolicy {
    /// Retry the exact approved event without running interception again.
    ApprovedEventWithoutInterception,
}

/// Process-local identity for one folded ordinary queued-steer suffix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct OrdinarySteerBatchId(pub(crate) u64);

/// Selected ordinary input waiting for its coalesced predecessors to commit.
#[derive(Clone)]
pub(crate) enum OrdinarySteerSuccessor {
    /// Resume input selection after coalescing queued predecessors.
    Coalesced {
        prompt: Box<crate::agent::PendingPrompt>,
        order: super::dispatch::PromptSubmissionOrder,
    },
    /// Completion snapshots may be cloned during retry, but only one owns
    /// the remaining submissions and the UI acceptance timing guard.
    Restore(Arc<std::sync::Mutex<super::dispatch::RestoreProgress>>),
}

/// Harness-owned continuation bound to one exact agent publication envelope.
#[derive(Clone)]
pub(crate) enum AgentPublishCompletion {
    /// Retain one failed finite attempt without publishing assistant output.
    ProviderAttemptFailed {
        /// Exact finite attempt whose retry obligation must commit.
        agent_prompt_id: tau_proto::AgentPromptId,
    },
    /// Dispatch inline compaction only after its trigger commits. Rejection
    /// abandons this process-local intent rather than creating retry ownership.
    InlineCompactionDispatch {
        model: tau_proto::ModelId,
        generation: u64,
    },
    /// Retain a local pre-delivery failure or retry cancellation until its
    /// terminal fact commits.
    LocalDispatchFailure {
        /// Exact prompt whose terminal requires no further provider outcome.
        agent_prompt_id: tau_proto::AgentPromptId,
        /// Navigation retires only the abandoned retry, even if publication
        /// waits.
        abandoned_retry: bool,
    },
    /// Release one exact ordinary uncertain inference only after Stale commits.
    UncertainSupersession {
        /// Exact old prompt whose marked owner remains authoritative until
        /// commit.
        agent_prompt_id: tau_proto::AgentPromptId,
    },
    /// Retain one canonical foreground tool terminal until its durable append
    /// commits.
    ToolTerminal {
        /// Private worker request, never reconstructed from the receipt.
        finish: Option<super::exec_final::StagedFinish>,
        /// Exact call whose terminal already won runtime arbitration.
        call_id: tau_proto::ToolCallId,
    },
    /// Resolve the foreground round without a successor only on commit.
    ExecFinal {
        /// Original VM, for revalidation across interception and retries.
        vm: Arc<AtomicBool>,
        /// Lowest frozen terminal policy threshold.
        threshold: Option<tau_proto::TokenCount>,
        /// Frozen status capability of the originating prompt.
        status_available: bool,
    },
    /// Install correlation and continue a mixed FIFO cohort after submission.
    SubmittedPrompt {
        /// Loop guard activation owned until admission or rejection.
        pivot: Option<Arc<tau_proto::ObservationId>>,
        /// Correlation asserted by the submitter, if present.
        ctx_id: Option<String>,
        /// Decoding guidance to bind to the committed occurrence.
        response_schema: Option<Box<serde_json::Value>>,
        /// Pull eligible following entries only after this submission.
        fold_queued_suffix: bool,
    },
    /// Report a correlated initial-prompt failure if its canonical submission
    /// cannot commit.
    InitialPromptSubmission {
        /// Accepted initial-prompt identity.
        correlation: crate::agent::InitialPromptCorrelation,
    },
    /// Apply one gated-final disposition only after its durable append
    /// commits.
    GatedFinal {
        /// One-shot terminal alternative if cancellation wins admission.
        cancellation: Option<Box<super::gated_final::ProviderCancellation>>,
        /// Model-authored controls applied in order after this append.
        response_trailers: Vec<super::response_trailer::ResponseTrailer>,
        /// Retained projection without main-only controls if live authority
        /// lapses.
        trailer_admission: Option<Box<super::gated_final::TrailerAdmission>>,
        /// Selected transcript head that owned the provider response.
        batch_parent: tau_proto::AgentHead,
        /// Exact post-commit terminal or continuation behavior.
        disposition: super::gated_final::GatedFinalDisposition,
    },
    /// Start the single output-length successor only after the planned source
    /// response has committed on its owning branch.
    OutputLengthContinuation {
        /// One-shot terminal alternative if cancellation wins admission.
        cancellation: Option<Box<super::gated_final::ProviderCancellation>>,
        /// Selected transcript head that owns the source response.
        batch_parent: tau_proto::AgentHead,
        /// Typed post-commit transition for the committed response.
        reducer: super::output_length_continuation_reducer::CommittedOutputLengthContinuation,
    },
    /// Retain the exact planned continuation steer until its plan branch
    /// accepts the durable append.
    OutputLengthSteer {
        /// Exact planned-response node that this steer must extend.
        batch_parent: tau_proto::AgentHead,
    },
    /// Publish one reserved successor failure only after its synthetic
    /// prompt-start authority commits.
    OutputLengthPreDeliveryFailure {
        /// Exact owner branch on which prompt-start must commit.
        batch_parent: tau_proto::AgentHead,
        /// Harness-synthesized terminal retained across append rejection.
        response: Box<tau_proto::ProviderResponseFinished>,
    },
    /// Advance one explicit-parent dormant output-length repair only after its
    /// exact durable append commits.
    OutputLengthDormantRepair {
        /// Semantically valid next action after commit.
        step: DormantOutputLengthCompletion,
    },
    /// Start reactive compaction only after its exact rejection response
    /// commits.
    ReactiveContextRecovery {
        /// Typed post-commit transition for the committed rejection.
        reducer: super::reactive_context_recovery_reducer::CommittedReactiveContextRecovery,
    },
    /// Retain the exact reactive transaction claim until its start commits.
    ReactiveContextRecoveryStart {
        /// Failed inference owner whose selected branch authorizes this claim.
        checkpoint: tau_proto::AgentInferenceDispatchStarted,
        /// Exact failure that must follow this committed synthetic claim.
        failure_after_commit: Option<Box<tau_proto::AgentStandaloneCompactionFailed>>,
    },
    /// Commit one canonical standalone context rejection before deriving and
    /// appending its typed failure and retreat plan.
    StandaloneContextRejection {
        /// Typed post-commit transition for the committed provider rejection.
        reducer: super::standalone_compaction_terminal_reducer::CommittedStandaloneContextRejection,
    },
    /// Retain one documented owed compaction fact until its semantic append
    /// commits.
    OwedCompactionFact {
        /// Exact semantic parent captured when the owed fact was derived.
        batch_parent: tau_proto::AgentHead,
        /// Received provider terminal whose route this committed outcome
        /// retires.
        finished_prompt_to_clear: Option<tau_proto::AgentPromptId>,
    },
    /// Retain one standalone accounting fact in its prompt/attempt keyed owner.
    StandaloneExecutionAccounting {
        /// Prompt/attempt/phase key for independent retention.
        key: StandaloneAccountingPublicationKey,
    },
    /// Retain a successful pass's exact rolling successor until its durable
    /// start append commits.
    RollingCompactionStart,
    /// Retain one ordinary queued steer and its untouched FIFO suffix through
    /// append rejection.
    OrdinarySteer {
        /// Runtime-only identity shared by exactly this folded suffix.
        batch_id: OrdinarySteerBatchId,
        /// Uncommitted suffix beginning with this exact publication.
        retry_prompts: Vec<crate::agent::PendingPrompt>,
        /// Submit this selected input only after the entire suffix commits.
        /// It retains the ordinary Submitted authority and correlation
        /// boundary.
        successor: Option<OrdinarySteerSuccessor>,
        /// Whether commit must resume the untouched suffix and dispatch seam.
        resume_suffix_on_commit: bool,
    },
    /// Resume the successful standalone compaction after the final steer in its
    /// completion batch commits.
    StandaloneContinuation {
        /// Durable standalone transaction that owns the continuation.
        transaction_id: tau_proto::CompactionTransactionId,
        /// Provider-qualified model captured by that transaction.
        model: tau_proto::ModelId,
        /// Immutable closed transcript cut immediately before its activation.
        activation_cut: tau_proto::AgentHead,
        /// Selected compaction boundary that must remain an ancestor on retry.
        batch_parent: tau_proto::AgentHead,
        /// Original completion source reused for the checkpoint publication.
        source: Option<tau_proto::ConnectionId>,
        /// Uncommitted suffix beginning with this exact batch publication.
        retry_prompts: Vec<crate::agent::PendingPrompt>,
        /// Whether this member owns continuation execution after commit.
        complete_on_commit: bool,
    },
}

impl AgentPublishCompletion {
    /// Identify only the prompt being published, never an unsent suffix.
    pub(super) fn pivot(&self) -> Option<&Arc<tau_proto::ObservationId>> {
        match self {
            Self::SubmittedPrompt { pivot, .. } => pivot.as_ref(),
            Self::OrdinarySteer { retry_prompts, .. }
            | Self::StandaloneContinuation { retry_prompts, .. } => retry_prompts.first()?.pivot(),
            _ => None,
        }
    }

    /// A modified correlation or a steer is no longer the requested inference.
    pub(super) fn retain_matching_response_schema(&mut self, event: &Event) {
        let (ctx_id, hint) = match self {
            Self::SubmittedPrompt {
                ctx_id: Some(ctx_id),
                response_schema,
                ..
            } => (&*ctx_id, response_schema),
            Self::InitialPromptSubmission { correlation } => {
                (&correlation.ctx_id, &mut correlation.response_schema)
            }
            _ => return,
        };
        if !matches!(event, Event::AgentPromptSubmitted(prompt)
            if prompt.ctx_id.as_ref() == Some(ctx_id) && prompt.inference_activation)
        {
            *hint = None;
        }
    }

    /// Tool declarations reserved by this exact publication until its
    /// disposition settles.
    pub(super) fn frozen_tool_calls(&self) -> Option<&super::NormalizedFinishedToolCalls> {
        if let Self::GatedFinal {
            disposition: GatedFinalDisposition::Accept { terminal },
            ..
        } = self
            && let super::CommittedOutputLengthToolEffect::Dispatch(calls) = &terminal.tool_effect
        {
            Some(calls)
        } else {
            None
        }
    }

    /// Preserve each retained family's existing branch-selection retry guard.
    pub(super) const fn owned_publication_branch(&self) -> Option<OwnedPublicationBranch> {
        match self {
            Self::GatedFinal { batch_parent, .. }
            | Self::OutputLengthContinuation { batch_parent, .. }
            | Self::OutputLengthSteer { batch_parent, .. }
            | Self::OutputLengthPreDeliveryFailure { batch_parent, .. } => {
                Some(OwnedPublicationBranch::Exact(*batch_parent))
            }
            Self::StandaloneContinuation { batch_parent, .. } => {
                Some(OwnedPublicationBranch::DescendantOf(*batch_parent))
            }
            Self::OrdinarySteer {
                successor: Some(OrdinarySteerSuccessor::Restore(_)),
                ..
            } => Some(OwnedPublicationBranch::SelectedAtAdmission),
            Self::ProviderAttemptFailed { .. }
            | Self::LocalDispatchFailure { .. }
            | Self::UncertainSupersession { .. }
            | Self::ExecFinal { .. }
            | Self::ToolTerminal { .. }
            | Self::OutputLengthDormantRepair { .. }
            | Self::ReactiveContextRecovery { .. }
            | Self::ReactiveContextRecoveryStart { .. }
            | Self::StandaloneContextRejection { .. }
            | Self::OwedCompactionFact { .. }
            | Self::StandaloneExecutionAccounting { .. }
            | Self::RollingCompactionStart
            | Self::OrdinarySteer { .. } => Some(OwnedPublicationBranch::SemanticParent),
            Self::SubmittedPrompt { .. }
            | Self::InitialPromptSubmission { .. }
            | Self::InlineCompactionDispatch { .. } => None,
        }
    }
}
/// A completion waiting for an eligible retry in the per-agent slot.
pub(super) struct RetainedAgentPublish {
    /// Continuation to run once publication commits.
    pub(super) completion: AgentPublishCompletion,
    /// Cold standalone continuations still need interception.
    pub(super) publication: Option<OwnedPublication>,
}

impl RetainedAgentPublish {
    /// An owed outcome belongs to its transaction even without a provider
    /// route.
    pub(super) fn matches_compaction_outcome(
        &self,
        agent_id: &tau_proto::AgentId,
        transaction_id: &tau_proto::CompactionTransactionId,
    ) -> bool {
        let RetainedAgentPublish {
            publication: Some(publication),
            completion: AgentPublishCompletion::OwedCompactionFact { .. },
        } = self
        else {
            return false;
        };
        match publication.approved_event.as_ref() {
            Event::AgentCompacted(outcome) => {
                &outcome.agent_id == agent_id && &outcome.transaction_id == transaction_id
            }
            Event::AgentStandaloneCompactionFailed(outcome) => {
                &outcome.agent_id == agent_id && &outcome.transaction_id == transaction_id
            }
            _ => false,
        }
    }

    fn approved_response(&self) -> Option<&tau_proto::ProviderResponseFinished> {
        match self.publication.as_ref()?.approved_event.as_ref() {
            Event::ProviderResponseFinished(response) => Some(response),
            _ => None,
        }
    }

    /// Return the exact provider terminal prompt retained by this completion.
    pub(super) fn provider_terminal_prompt_id(&self) -> Option<&tau_proto::AgentPromptId> {
        if let AgentPublishCompletion::ProviderAttemptFailed {
            agent_prompt_id, ..
        }
        | AgentPublishCompletion::LocalDispatchFailure {
            agent_prompt_id, ..
        } = &self.completion
        {
            return Some(agent_prompt_id);
        }
        let response = match &self.completion {
            AgentPublishCompletion::GatedFinal {
                disposition: GatedFinalDisposition::Accept { terminal },
                ..
            } => Some(&terminal.response),
            AgentPublishCompletion::StandaloneContextRejection { reducer, .. } => {
                Some(reducer.response.as_ref())
            }
            AgentPublishCompletion::OutputLengthContinuation { reducer, .. } => {
                Some(reducer.response.as_ref())
            }
            AgentPublishCompletion::OutputLengthPreDeliveryFailure { response, .. } => {
                Some(response.as_ref())
            }
            AgentPublishCompletion::GatedFinal { .. } => self.approved_response(),
            _ => None,
        };
        response.map(|response| &response.agent_prompt_id)
    }

    /// Whether this retained completion owns a provider terminal for the
    /// prompt.
    pub(super) fn owns_provider_terminal(
        &self,
        agent_prompt_id: &tau_proto::AgentPromptId,
    ) -> bool {
        self.provider_terminal_prompt_id() == Some(agent_prompt_id)
    }

    /// Whether this retained completion owns one terminal for the prompt.
    pub(super) fn owns_output_length_terminal(
        &self,
        agent_prompt_id: &tau_proto::AgentPromptId,
    ) -> bool {
        let response = match &self.completion {
            AgentPublishCompletion::OutputLengthContinuation { reducer, .. } => {
                Some(reducer.response.as_ref())
            }
            AgentPublishCompletion::OutputLengthPreDeliveryFailure { response, .. } => {
                Some(response.as_ref())
            }
            AgentPublishCompletion::GatedFinal { .. } => self.approved_response(),
            AgentPublishCompletion::ProviderAttemptFailed { .. }
            | AgentPublishCompletion::LocalDispatchFailure { .. }
            | AgentPublishCompletion::ExecFinal { .. }
            | AgentPublishCompletion::ToolTerminal { .. }
            | AgentPublishCompletion::UncertainSupersession { .. }
            | AgentPublishCompletion::SubmittedPrompt { .. }
            | AgentPublishCompletion::InitialPromptSubmission { .. }
            | AgentPublishCompletion::InlineCompactionDispatch { .. }
            | AgentPublishCompletion::OutputLengthSteer { .. }
            | AgentPublishCompletion::OutputLengthDormantRepair { .. }
            | AgentPublishCompletion::ReactiveContextRecovery { .. }
            | AgentPublishCompletion::ReactiveContextRecoveryStart { .. }
            | AgentPublishCompletion::StandaloneContextRejection { .. }
            | AgentPublishCompletion::OwedCompactionFact { .. }
            | AgentPublishCompletion::StandaloneExecutionAccounting { .. }
            | AgentPublishCompletion::RollingCompactionStart
            | AgentPublishCompletion::OrdinarySteer { .. }
            | AgentPublishCompletion::StandaloneContinuation { .. } => None,
        };
        response.is_some_and(|response| {
            &response.agent_prompt_id == agent_prompt_id
                && matches!(
                    response.output_length_disposition,
                    tau_proto::OutputLengthDisposition::ContinuationTerminal { .. }
                )
        })
    }
}

/// Event types where a `Drop` reply from an interceptor is
/// overridden into `Pass(None)` with a `tracing::warn!`.
///
/// These events carry state changes the harness can't reasonably
/// continue without — silently dropping an `AgentPromptSubmitted`, for
/// example, would make accepted user input vanish from the transcript.
/// Interceptors that try to
/// drop one of these are almost certainly buggy.
const MUST_PASS_BY_DEFAULT: &[EventName] = &[
    EventName::AGENT_TIMER_PRESETS_APPLIED,
    EventName::AGENT_PEER_MESSAGE_REVIEW_UPDATED,
    // User-message-bearing events: dropping any of these would
    // make the user's input vanish silently while the harness
    // believes the prompt was delivered.
    EventName::AGENT_PROMPT_SUBMITTED,
    EventName::AGENT_USER_MESSAGE_INJECTED,
    EventName::AGENT_PROMPT_STEERED,
    EventName::AGENT_COMPACTION_TRIGGERED,
    EventName::AGENT_MANUAL_COMPACTION_REQUESTED,
    EventName::AGENT_MANUAL_COMPACTION_REQUEST_FAILED,
    EventName::AGENT_MANUAL_COMPACTION_REQUEST_SATISFIED,
    EventName::AGENT_STANDALONE_COMPACTION_STARTED,
    EventName::AGENT_STANDALONE_COMPACTION_FAILED,
    EventName::AGENT_INFERENCE_DISPATCH_STARTED,
    EventName::PROVIDER_ATTEMPT_FAILED,
    EventName::AGENT_PROMPT_TERMINATED,
    EventName::AGENT_COMPACTED,
    EventName::AGENT_COMPACTION_ARCHIVE_READY,
    EventName::AGENT_ATTENTION_REQUESTED,
    // Session lifecycle facts drive extension/context-provider setup and
    // teardown. Dropping one can wedge startup or leave stale per-session
    // state.
    EventName::SESSION_STARTED,
    EventName::SESSION_SHUTDOWN,
    // Durable session membership facts anchor resume state. Dropping one leaves
    // live session state inconsistent with persisted membership.
    EventName::SESSION_CHANNEL_ROUTE_CHANGED,
    EventName::SESSION_PEER_CONSENT_CHANGED,
    EventName::SESSION_PEER_LANE_CHANGED,
    EventName::SESSION_AGENT_LOADED,
    EventName::SESSION_AGENT_UNLOADED,
    // Complete current operational snapshots carry shared navigation authority.
    EventName::AGENT_STATS_UPDATED,
    EventName::AGENT_RUNTIME_UNAVAILABLE,
    // Agent creation and message projection facts are harness-validated durable
    // transcript facts. Dropping or rewriting them after validation breaks
    // sender/recipient correlation and resume state.
    EventName::AGENT_STARTED,
    EventName::AGENT_MESSAGE_SENT,
    EventName::AGENT_MESSAGE_RECEIVED,
    EventName::MESSAGE_DELIVERED,
    EventName::MESSAGE_EDITED,
    EventName::MESSAGE_DELETED,
    EventName::MESSAGE_MOVED,
    EventName::MESSAGE_REACTION_ADDED,
    EventName::MESSAGE_REACTION_REMOVED,
    EventName::MESSAGE_SENT,
    // Canonical provider model state is harness-owned current state.
    // Declarations remain mutable and interceptable before this protected
    // projection.
    EventName::PROVIDER_MODELS_UPDATED,
    EventName::PROVIDER_MODEL_DECLARATION_DIAGNOSTIC,
    EventName::AGENT_INITIALIZATION_CONTEXT_SET,
    EventName::HARNESS_AGENT_CONTEXT_INITIALIZED,
    EventName::HARNESS_AGENT_DISCOVERY_REFRESH_REQUESTED,
    EventName::HARNESS_SESSION_SKILLS_AVAILABLE,
    EventName::TOOL_REGISTER,
    EventName::TOOL_UNREGISTER,
    EventName::TOOL_PROGRESS,
    EventName::TOOL_CANCELLATION_SCHEDULED,
    EventName::TOOL_OUTPUT_UPDATED,
    EventName::ACTION_SCHEMA_PUBLISHED,
    EventName::ACTION_RESULT,
    EventName::ACTION_ERROR,
    // Agent request life-cycle: the agent extension consumes normal
    // `AgentPromptCreated` turns to know when to talk to the LLM. Dropping
    // one wedges the conversation.
    EventName::AGENT_PROMPT_CREATED,
    // Lightweight prompt lifecycle: UIs and notification extensions use this
    // instead of the full provider prompt payload.
    EventName::AGENT_PROMPT_STARTED,
    EventName::AGENT_PROMPT_FAILED,
    EventName::AGENT_PROMPT_REJECTED,
    // Recall has already removed this text from the live queue. The
    // notification is how subscribed editors get it back.
    EventName::AGENT_PROMPT_RECALLED,
    EventName::AGENT_OUTER_TURN_STARTED,
    EventName::AGENT_EXEC_FINAL,
    EventName::AGENT_OUTER_TURN_FINISHED,
    // Agent response: dropping this would wedge `c.head` /
    // `prompt_agents` bookkeeping and the conversation
    // would never advance.
    EventName::PROVIDER_RESPONSE_FINISHED,
    EventName::PROVIDER_STANDALONE_EXECUTION_ACCOUNTED,
    EventName::PROVIDER_STANDALONE_EXECUTION_ACCOUNTING_CORRECTED,
    // Validated ephemeral provider current state must agree between live and
    // late-subscriber projections.
    EventName::HARNESS_PROVIDER_QUOTA_CHANGED,
    // Tool round-trip closure: a missing terminal completion,
    // cancellation, provider result, or background result for a tool
    // that was actually invoked leaves the agent waiting forever.
    EventName::TOOL_RESULT,
    EventName::TOOL_RESULT_DISPLAY,
    EventName::TOOL_ERROR,
    EventName::PROVIDER_TOOL_RESULT,
    EventName::PROVIDER_TOOL_ERROR,
    EventName::TOOL_CANCELLED,
    EventName::TOOL_BACKGROUND_RESULT,
    EventName::TOOL_BACKGROUND_RESULT_DISPLAY,
    EventName::TOOL_BACKGROUND_ERROR,
];

fn mandatory_harness_notice(event: &Event) -> bool {
    matches!(
        event,
        Event::HarnessNotice(info)
            if info.purpose == tau_proto::NoticePurpose::Alert
                || info.level == tau_proto::NoticeLevel::Critical
    )
}

fn event_is_effectively_must_pass(event: &Event, caller_must_pass: bool) -> bool {
    caller_must_pass
        || event_must_pass_by_default(&event.name())
        || mandatory_harness_notice(event)
        || matches!(
            event,
            Event::AgentMetadataSet(set) | Event::AgentMetadataSetRequest(set)
                if set.mutation_id.is_some()
        )
}

/// Return whether a deferred peer publication must commit during shutdown.
///
/// Process-global declarations/reports retain their semantic effect for the
/// still-current extension generation. Session-bound observation families
/// retain only their raw committed fact; the downstream admission-generation
/// barrier suppresses stale semantics.
fn shutdown_publication_must_commit(event: &Event) -> bool {
    Harness::peer_event_semantics_survive_shutdown(event)
        || matches!(
            event,
            Event::ToolRequest(_)
                | Event::StartAgentRequest(_)
                | Event::ExtInternalPromptSubmitRequest(_)
                | Event::ExtensionContextProviderRegister(_)
                | Event::ExtensionAgentDiscoverySnapshotDeclared(_)
                | Event::ExtAgentContextPublish(_)
                | Event::ExtensionContextReady(_)
                | Event::ExtensionSessionContextProviderRegister(_)
                | Event::ExtensionSessionDiscoverySnapshotDeclared(_)
                | Event::ExtensionSessionContextReady(_)
        )
}

fn mandatory_harness_notice_was_modified(original: &Event, replacement: &Event) -> bool {
    mandatory_harness_notice(original) && original != replacement
}

fn sanitize_harness_notice_replacement(original: &Event, replacement: &mut Event) {
    if let (Event::HarnessNotice(original), Event::HarnessNotice(replacement)) =
        (original, replacement)
    {
        replacement.kind.clone_from(&original.kind);
        replacement.level = original.level;
        replacement.purpose = original.purpose;
    }
}

fn preserve_agent_metadata_mutation_id(original: &Event, replacement: &mut Event) {
    let (original, replacement) = match (original, replacement) {
        (Event::AgentMetadataSet(original), Event::AgentMetadataSet(replacement))
        | (Event::AgentMetadataSetRequest(original), Event::AgentMetadataSetRequest(replacement)) => {
            (original, replacement)
        }
        _ => return,
    };
    if original.mutation_id.is_some() {
        replacement.agent_id = original.agent_id.clone();
        replacement.key = original.key.clone();
        replacement.inheritable = original.inheritable;
    }
    replacement.mutation_id = original.mutation_id.clone();
}

/// Prepared storage is captured harness authority, not interceptor-selected
/// persistence. Existing argument and web-policy replacement semantics remain.
pub(super) fn preserve_tool_start_authority(original: &Event, replacement: &mut Event) {
    if let (Event::ToolStarted(original), Event::ToolStarted(replacement)) = (original, replacement)
    {
        // A scoped start is one indivisible native admission. Preserve it even
        // if an older interceptor decodes and re-encodes only the known fields.
        if original.invocation_policy.live_handoff.is_some() {
            *replacement = original.clone();
            return;
        }
        replacement.invocation_policy.live_handoff = None;
        if original.invocation_policy.response_phase.is_some() {
            replacement.call_id.clone_from(&original.call_id);
            replacement.agent_id.clone_from(&original.agent_id);
            replacement.tool_name.clone_from(&original.tool_name);
        }
        replacement
            .invocation_policy
            .response_phase
            .clone_from(&original.invocation_policy.response_phase);
        if replacement.call_id == original.call_id && replacement.agent_id == original.agent_id {
            replacement
                .parent_call_id
                .clone_from(&original.parent_call_id);
            replacement
                .model_visible_name
                .clone_from(&original.model_visible_name);
            replacement.invocation_policy.prepared_image_storage =
                original.invocation_policy.prepared_image_storage;
        } else {
            // Identity edits cannot move a Blob grant or a presentation parent
            // to another invocation.
            replacement.parent_call_id = None;
            replacement.model_visible_name = None;
            replacement.invocation_policy.prepared_image_storage =
                tau_proto::PreparedImageStorage::Inline;
        }
    }
}

/// Reject a replacement that cannot carry tool-call correlation.
fn invalid_tool_request_replacement(event: &Event) -> bool {
    matches!(event, Event::ToolRequest(request) if request.call_id.is_empty())
}

pub(super) fn immutable_protected_fact_was_modified(original: &Event, replacement: &Event) -> bool {
    matches!(
        original,
        Event::StartAgentAccepted(_)
            | Event::PeerMessageReviewUpdated(_)
            | Event::AgentPassiveContextAppended(_)
            | Event::ExtPassiveContextAppendResult(_)
            | Event::ExtActivityLeaseRequest(_)
            | Event::ExtActivityLeaseResult(_)
            | Event::AgentStartFailed(_)
            | Event::AgentStarted(_)
            | Event::AgentUserInteractionRecorded(_)
            | Event::AgentMessageSent(_)
            | Event::AgentMessageReceived(_)
            | Event::MessageDelivered(_)
            | Event::MessageEdited(_)
            | Event::MessageDeleted(_)
            | Event::MessageMoved(_)
            | Event::MessageReactionAdded(_)
            | Event::MessageReactionRemoved(_)
            | Event::MessageSent(_)
            | Event::ProviderModelsUpdated(_)
            | Event::ProviderModelDeclarationDiagnostic(_)
            | Event::AgentInitializationContextSet(_)
            | Event::AgentTimerPresetsApplied(_)
            | Event::HarnessAgentContextInitialized(_)
            | Event::HarnessAgentDiscoveryRefreshRequested(_)
            | Event::HarnessSessionSkillsAvailable(_)
            | Event::ToolRegister(_)
            | Event::ToolUnregister(_)
            | Event::ToolProgress(_)
            | Event::ToolCancellationScheduled(_)
            | Event::ActionSchemaPublished(_)
            | Event::ActionResult(_)
            | Event::ActionError(_)
            | Event::SessionStarted(_)
            | Event::SessionShutdown(_)
            | Event::SessionChannelRouteChanged(_)
            | Event::SessionPeerConsentChanged(_)
            | Event::SessionPeerLaneChanged(_)
            | Event::SessionAgentLoaded(_)
            | Event::SessionAgentUnloaded(_)
            | Event::AgentStatsUpdated(_)
            | Event::AgentRuntimeUnavailable(_)
            | Event::AgentCompactionTriggered(_)
            | Event::AgentCompacted(_)
            | Event::AgentCompactionArchiveReady(_)
            | Event::AgentAttentionRequested(_)
            | Event::AgentManualCompactionRequested(_)
            | Event::AgentManualCompactionRequestFailed(_)
            | Event::AgentManualCompactionRequestSatisfied(_)
            | Event::AgentStandaloneCompactionStarted(_)
            | Event::AgentStandaloneCompactionFailed(_)
            | Event::AgentInferenceDispatchStarted(_)
            | Event::ProviderAttemptFailed(_)
            | Event::AgentPromptCreated(_)
            | Event::AgentPromptStarted(_)
            | Event::AgentPromptFailed(_)
            | Event::AgentPromptRejected(_)
            | Event::AgentPromptRecalled(_)
            | Event::AgentPromptTerminated(_)
            | Event::AgentOuterTurnStarted(_)
            | Event::AgentExecFinal(_)
            | Event::AgentOuterTurnFinished(_)
            | Event::ProviderResponseFinished(_)
            | Event::ProviderStandaloneExecutionAccounted(_)
            | Event::ProviderStandaloneExecutionAccountingCorrected(_)
            | Event::HarnessProviderQuotaChanged(_)
            | Event::ToolResult(_)
            | Event::ToolResultDisplay(_)
            | Event::ToolError(_)
            | Event::ProviderToolResult(_)
            | Event::ProviderToolError(_)
            | Event::ToolCancelled(_)
            | Event::ToolBackgroundResult(_)
            | Event::ToolBackgroundResultDisplay(_)
            | Event::ToolBackgroundError(_)
            | Event::ToolOutputUpdated(_)
    ) && original != replacement
}

pub(super) fn event_must_pass_by_default(name: &EventName) -> bool {
    MUST_PASS_BY_DEFAULT.contains(name)
}

/// Preserve transcript metadata and audio only while the content stays
/// unchanged. Interceptors may rewrite text, but cannot independently supply a
/// stale body.
fn preserve_internal_prompt_content(original: &Event, replacement: &mut Event) {
    match (original, replacement) {
        (
            Event::ExtInternalPromptSubmitRequest(original),
            Event::ExtInternalPromptSubmitRequest(replacement),
        ) => {
            replacement.content.clear_audio();
            if original.content.audio().is_some() && original.agent_id == replacement.agent_id {
                let mut transcript = original.content.clone();
                transcript.clear_audio();
                if transcript == replacement.content {
                    replacement.content = original.content.clone();
                }
            }
        }
        (Event::AgentPromptSubmitted(original), Event::AgentPromptSubmitted(replacement)) => {
            replacement.internal_content = (original.text == replacement.text)
                .then(|| original.internal_content.clone())
                .flatten();
        }
        (Event::AgentPromptSteered(original), Event::AgentPromptSteered(replacement)) => {
            replacement.internal_content = (original.text == replacement.text)
                .then(|| original.internal_content.clone())
                .flatten();
        }
        _ => {}
    }
}

/// After validating the interceptor left provenance and spans untouched,
/// keep the extension's whole-body frame around the rewritten text. This
/// also applies to later rewrites after the first cleared internal_content.
fn resize_extension_prompt_span(
    original: &Event,
    replacement: &mut Event,
) -> Result<(), std::num::TryFromIntError> {
    let (source, old_text, text, spans) = match (original, replacement) {
        (Event::AgentPromptSubmitted(old), Event::AgentPromptSubmitted(new)) => (
            &old.submission_source,
            &old.text,
            &new.text,
            &mut new.trusted_internal_spans,
        ),
        (Event::AgentPromptSteered(old), Event::AgentPromptSteered(new)) => (
            &old.submission_source,
            &old.text,
            &new.text,
            &mut new.trusted_internal_spans,
        ),
        _ => return Ok(()),
    };
    if matches!(source, tau_proto::PromptSubmissionSource::Extension { .. })
        && old_text != text
        && let [
            tau_proto::TrustedInternalSpan {
                start: 0,
                end,
                envelope: Some(tau_proto::SemanticEnvelope::ExtensionOutput),
                ..
            },
        ] = spans.as_mut_slice()
        && *end as usize == old_text.len()
    {
        *end = u32::try_from(text.len())?;
    }
    Ok(())
}

fn protected_prompt_fields_were_modified(original: &Event, replacement: &Event) -> bool {
    match (original, replacement) {
        (
            Event::ExtPassiveContextAppendRequest(original),
            Event::ExtPassiveContextAppendRequest(replacement),
        ) => {
            original.kind != replacement.kind
                || original.inference_activation != replacement.inference_activation
                || original.agent_id != replacement.agent_id
                || original.session_id != replacement.session_id
                || original.operation_id != replacement.operation_id
        }
        (
            Event::ExtInternalPromptSubmitRequest(original),
            Event::ExtInternalPromptSubmitRequest(replacement),
        ) => {
            let timer = Some(tau_proto::InternalPromptActivationKind::Timer);
            (original.activation_kind == timer) != (replacement.activation_kind == timer)
        }
        (Event::AgentPromptSubmitted(original), Event::AgentPromptSubmitted(replacement)) => {
            original.agent_id != replacement.agent_id
                || original.inference_activation != replacement.inference_activation
                || original.trusted_internal_spans != replacement.trusted_internal_spans
                || original.message_class != replacement.message_class
                || original.internal_kind != replacement.internal_kind
                || (matches!(
                    original.internal_kind,
                    Some(
                        tau_proto::InternalPromptKind::ContextSizeAlert
                            | tau_proto::InternalPromptKind::BackgroundToolCompletion
                    )
                ) && original.text != replacement.text)
                || original.originator != replacement.originator
                || original.submission_source != replacement.submission_source
                || original.delayed != replacement.delayed
        }
        (
            Event::AgentUserMessageInjected(original),
            Event::AgentUserMessageInjected(replacement),
        ) => {
            original.agent_id != replacement.agent_id
                || original.inference_activation != replacement.inference_activation
                || original.message_class != replacement.message_class
                || original.discovery_context != replacement.discovery_context
                || (original.discovery_context.is_some() && original.text != replacement.text)
        }
        (Event::AgentPromptSteered(original), Event::AgentPromptSteered(replacement)) => {
            original.agent_id != replacement.agent_id
                || original.inference_activation != replacement.inference_activation
                || original.trusted_internal_spans != replacement.trusted_internal_spans
                || original.submission_source != replacement.submission_source
                || original.delayed != replacement.delayed
                || original.message_class != replacement.message_class
                || original.internal_kind != replacement.internal_kind
                || original.self_compaction_terminal != replacement.self_compaction_terminal
                || (original.self_compaction_terminal.is_some()
                    && original.text != replacement.text)
                || (matches!(
                    original.internal_kind,
                    Some(
                        tau_proto::InternalPromptKind::ContextSizeAlert
                            | tau_proto::InternalPromptKind::BackgroundToolCompletion
                    )
                ) && original.text != replacement.text)
        }
        _ => false,
    }
}

/// Cursor pointing just past the interceptor registration that last handled a
/// parked publish.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct InterceptorCursor {
    /// Selector set that produced the parked interceptor. Exact selectors are
    /// exhausted before prefix selectors, so prefix chaining uses an
    /// independent cursor after the exact set is done.
    set: InterceptorSet,
    /// Full registration key used for same-set continuation.
    registration: InterceptorRegistration,
}

/// Which selector set matched an interceptor registration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InterceptorSet {
    /// Exact event-name selector.
    Exact,
    /// Prefix selector.
    Prefix,
}

/// Registry lookup result with the selector set that produced it.
#[derive(Clone, Debug, Eq, PartialEq)]
struct InterceptorMatch {
    /// Selector set used for cursor continuation.
    set: InterceptorSet,
    /// Matching registration.
    registration: InterceptorRegistration,
}

/// Interceptor registration ordered by priority, component name, then
/// connection id.
#[derive(Clone, Debug, Eq, PartialEq)]
struct InterceptorRegistration {
    priority: InterceptionPriority,
    component_name: ExtensionName,
    connection_id: tau_proto::ConnectionId,
}

impl Ord for InterceptorRegistration {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        #[cfg(test)]
        test_registration_order_comparison();
        self.priority
            .cmp(&other.priority)
            .then_with(|| {
                self.component_name
                    .as_str()
                    .cmp(other.component_name.as_str())
            })
            .then_with(|| self.connection_id.as_str().cmp(&other.connection_id))
    }
}

impl PartialOrd for InterceptorRegistration {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Default)]
pub(crate) struct InterceptorRegistry {
    exact: BTreeMap<tau_proto::EventName, BTreeSet<InterceptorRegistration>>,
    prefix: BTreeMap<String, BTreeSet<InterceptorRegistration>>,
}

impl InterceptorRegistry {
    pub(crate) fn replace_for_connection(
        &mut self,
        connection_id: &tau_proto::ConnectionId,
        component_name: ExtensionName,
        selectors: Vec<EventSelector>,
        priority: InterceptionPriority,
    ) {
        self.remove_connection(connection_id);
        let registration = InterceptorRegistration {
            priority,
            component_name,
            connection_id: connection_id.clone(),
        };
        for selector in selectors {
            match selector {
                EventSelector::Exact(name) => {
                    self.exact
                        .entry(name)
                        .or_default()
                        .insert(registration.clone());
                }
                EventSelector::Prefix(prefix) => {
                    self.prefix
                        .entry(prefix)
                        .or_default()
                        .insert(registration.clone());
                }
            }
        }
    }

    pub(crate) fn remove_connection(&mut self, connection_id: &tau_proto::ConnectionId) {
        for registrations in self.exact.values_mut() {
            registrations.retain(|r| r.connection_id != *connection_id);
        }
        self.exact
            .retain(|_, registrations| !registrations.is_empty());
        for registrations in self.prefix.values_mut() {
            registrations.retain(|r| r.connection_id != *connection_id);
        }
        self.prefix
            .retain(|_, registrations| !registrations.is_empty());
    }

    fn next_for(
        &self,
        event: &Event,
        cursor: Option<&InterceptorCursor>,
    ) -> Option<InterceptorMatch> {
        // A passive locator cannot park the publication FIFO or delay
        // inference.
        if matches!(event, Event::AgentCompactionArchiveReady(_)) {
            return None;
        }
        let name = event.name();
        if cursor.is_none_or(|cursor| cursor.set == InterceptorSet::Exact) {
            let exact_cursor = cursor
                .filter(|cursor| cursor.set == InterceptorSet::Exact)
                .map(|cursor| &cursor.registration);
            if let Some(registration) = self.next_in_set(self.exact.get(&name), exact_cursor) {
                return Some(InterceptorMatch {
                    set: InterceptorSet::Exact,
                    registration,
                });
            }
        }

        let prefix_cursor = cursor
            .filter(|cursor| cursor.set == InterceptorSet::Prefix)
            .map(|cursor| &cursor.registration);
        self.prefix
            .iter()
            .filter(|(prefix, _)| name.matches_prefix(prefix))
            .filter_map(|(_, registrations)| self.next_in_set(Some(registrations), prefix_cursor))
            .min()
            .map(|registration| InterceptorMatch {
                set: InterceptorSet::Prefix,
                registration,
            })
    }

    fn next_in_set(
        &self,
        registrations: Option<&BTreeSet<InterceptorRegistration>>,
        cursor: Option<&InterceptorRegistration>,
    ) -> Option<InterceptorRegistration> {
        let registrations = registrations?;
        match cursor {
            Some(cursor) => registrations
                .range((Excluded(cursor), Unbounded))
                .next()
                .cloned(),
            None => registrations.first().cloned(),
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Counts ordering comparisons for the current registry test thread.
static REGISTRATION_ORDER_COMPARISONS: std::cell::Cell<usize> = const {
        Cell::new(0)
    };
}

#[cfg(test)]
fn test_registration_order_comparison() {
    REGISTRATION_ORDER_COMPARISONS.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
fn reset_registration_order_comparisons() {
    REGISTRATION_ORDER_COMPARISONS.with(|count| count.set(0));
}

#[cfg(test)]
fn registration_order_comparisons() -> usize {
    REGISTRATION_ORDER_COMPARISONS.with(Cell::get)
}

impl Harness {
    /// Returns whether interception or its FIFO retains target-owned accepted
    /// work.
    pub(super) fn has_agent_owned_publication(
        &self,
        cid: &AgentId,
        agent_id: &tau_proto::AgentId,
    ) -> bool {
        let targets_agent = |event: &Event, sync: Option<&ConversationHeadSync>| {
            sync.is_some_and(|sync| &sync.cid == cid)
                || matches!(event, Event::AgentMessageSent(sent) if &sent.sender_id == agent_id)
                || matches!(
                    event,
                    Event::AgentMessageReceived(received)
                        if &received.recipient_id == agent_id
                )
        };
        self.runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .is_some_and(|pending| targets_agent(&pending.event, pending.sync_head_for.as_ref()))
            || self
                .runtime_io
                .publication
                .deferred
                .iter()
                .any(|pending| targets_agent(&pending.event, pending.sync_head_for.as_ref()))
            || self
                .runtime_io
                .publication
                .idle_dispatches
                .iter()
                .any(|dispatch| &dispatch.cid == cid)
    }

    /// The provider terminal may already own the transaction even though
    /// interception or persistence has delayed the failure fact.
    pub(super) fn parked_compaction_failure(
        &self,
        cid: &AgentId,
        agent_id: &tau_proto::AgentId,
        id: &tau_proto::CompactionTransactionId,
    ) -> Option<&tau_proto::AgentStandaloneCompactionFailed> {
        let publication = &self.runtime_io.publication;
        let retained = self
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .get(cid)
            .and_then(|entry| entry.publication.as_ref())
            .map(|publication| publication.approved_event.as_ref());
        publication
            .pending_intercept
            .iter()
            .map(|pending| &pending.event)
            .chain(publication.deferred.iter().map(|pending| &pending.event))
            .chain(retained)
            .find_map(|event| match event {
                Event::AgentStandaloneCompactionFailed(failed)
                    if &failed.agent_id == agent_id && &failed.transaction_id == id =>
                {
                    Some(failed)
                }
                _ => None,
            })
    }

    /// A parked canonical rejection already owns the predecessor terminal,
    /// but its exact retreat identity is minted only after publication.
    pub(super) fn cancel_parked_compaction_rejection(
        &mut self,
        cid: &AgentId,
        agent_id: &tau_proto::AgentId,
        prompt_id: &tau_proto::AgentPromptId,
    ) -> bool {
        let publication = &mut self.runtime_io.publication;
        let retained = self
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .get_mut(cid)
            .map(|entry| &mut entry.completion);
        publication
            .pending_intercept
            .iter_mut()
            .filter_map(|p| p.sync_head_for.as_mut())
            .chain(
                publication
                    .deferred
                    .iter_mut()
                    .filter_map(|p| p.sync_head_for.as_mut()),
            )
            .filter_map(|sync| match sync.continuation.as_mut() {
                Some(PostCommitContinuation::AgentPublish(completion)) if &sync.cid == cid => {
                    Some(completion.as_mut())
                }
                _ => None,
            })
            .chain(retained)
            .any(|completion| {
                if let AgentPublishCompletion::StandaloneContextRejection { reducer, .. } =
                    completion
                    && &reducer.response.agent_id == agent_id
                    && &reducer.response.agent_prompt_id == prompt_id
                {
                    reducer.cancelled = true;
                    return true;
                }
                false
            })
    }

    /// Repeated queue drains must wait for the same passive append.
    pub(super) fn exec_reset_in_flight(&self, cid: &AgentId) -> bool {
        let publication = &self.runtime_io.publication;
        publication
            .pending_intercept
            .iter()
            .filter_map(|p| p.sync_head_for.as_ref())
            .chain(
                publication
                    .deferred
                    .iter()
                    .filter_map(|p| p.sync_head_for.as_ref()),
            )
            .any(|sync| {
                &sync.cid == cid
                    && matches!(sync.continuation, Some(PostCommitContinuation::ExecReset))
            })
    }

    fn is_synchronized_agent_checkpoint_or_completion(
        event: &Event,
        sync: Option<&ConversationHeadSync>,
    ) -> bool {
        sync.is_some_and(|sync| {
            // Lifecycle facts for surviving watchers are mandatory at shutdown,
            // not prompt-owned work to discard with an old admission
            // generation.
            sync.watch_retirement().is_none()
                && !matches!(
                    sync.completion(),
                    Some(AgentPublishCompletion::StandaloneExecutionAccounting { .. })
                )
                && (sync.continuation.is_some()
                    || matches!(event, Event::AgentInferenceDispatchStarted(_)))
        })
    }

    pub(super) fn suspend_interceptor_after_destructive_cancel(
        &mut self,
        connection_id: &tau_proto::ConnectionId,
    ) {
        self.runtime_io
            .publication
            .suspended_interceptor_connections
            .insert(connection_id.clone());
    }

    /// Remove only deferred continuation steers covered by the retained retry
    /// suffix.
    pub(crate) fn discard_deferred_standalone_continuation_batch(
        &mut self,
        cid: &AgentId,
        transaction_id: &tau_proto::CompactionTransactionId,
    ) {
        self.runtime_io.publication.deferred.retain(|publish| {
            !matches!(
                publish
                    .sync_head_for
                    .as_ref()
                    .filter(|sync| &sync.cid == cid)
                    .and_then(ConversationHeadSync::completion),
                Some(AgentPublishCompletion::StandaloneContinuation {
                    transaction_id: queued,
                    ..
                }) if queued == transaction_id
            )
        });
    }

    /// Remove only deferred members of one rejected ordinary steer suffix.
    pub(crate) fn discard_deferred_ordinary_steer_batch(
        &mut self,
        cid: &AgentId,
        batch_id: OrdinarySteerBatchId,
    ) {
        self.runtime_io.publication.deferred.retain(|publish| {
            !matches!(
                publish
                    .sync_head_for
                    .as_ref()
                    .filter(|sync| &sync.cid == cid)
                    .and_then(ConversationHeadSync::completion),
                Some(AgentPublishCompletion::OrdinarySteer {
                    batch_id: queued,
                    ..
                }) if *queued == batch_id
            )
        });
    }

    /// Fail uncommitted watch lifecycle deliveries addressed to a retiring
    /// agent. The caller establishes teardown and queues its terminal work
    /// before releasing the parked receive, then resumes the unblocked FIFO.
    pub(super) fn cancel_watch_retirement_publications(&mut self, cid: &AgentId) -> bool {
        fn delivery_for<'a>(
            sync: Option<&'a ConversationHeadSync>,
            cid: &AgentId,
        ) -> Option<&'a WatchRetirementCompletion> {
            sync.filter(|sync| &sync.cid == cid)
                .and_then(ConversationHeadSync::watch_retirement)
        }

        let mut canceled = Vec::new();
        let pending_completion = self
            .runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .and_then(|pending| delivery_for(pending.sync_head_for.as_ref(), cid))
            .cloned();
        self.runtime_io.publication.deferred.retain(|publish| {
            let Some(completion) = delivery_for(publish.sync_head_for.as_ref(), cid) else {
                return true;
            };
            canceled.push(completion.clone());
            false
        });
        // Settle with the receive still parked so a resulting prune snapshot
        // queues behind earlier work instead of overtaking it.
        for completion in canceled.iter().chain(pending_completion.iter()) {
            self.finish_watch_retirement_delivery(completion, false);
        }
        if pending_completion.is_some() {
            let pending = self
                .runtime_io
                .publication
                .pending_intercept
                .take()
                .expect("lifecycle intercept remained parked during settlement");
            self.suspend_interceptor_after_destructive_cancel(&pending.conn_id);
            true
        } else {
            false
        }
    }

    /// Discard queued updates and reservations with their unloaded owner.
    /// Preserve mandatory background cancellation facts on delegate teardown.
    fn cancel_on_agent_unload(event: &Event, sync: Option<&ConversationHeadSync>) -> bool {
        Self::is_synchronized_agent_checkpoint_or_completion(event, sync)
            || matches!(event, Event::ToolOutputUpdated(_))
            || matches!(event, Event::ProviderToolResult(r) if r.kind == tau_proto::ToolResultKind::BackgroundPlaceholder)
    }

    /// Cancel synchronized checkpoints/completions owned by one unloading
    /// agent, suspend an in-flight responder, and resume unrelated FIFO
    /// work.
    pub(crate) fn cancel_agent_synchronized_publications(&mut self, cid: &AgentId) {
        self.retire_agent_recall(cid);
        self.prompt_coordination
            .context_discovery
            .deferred_folds
            .remove(cid);
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.dispatch.discovery_fold_pending = false;
        }
        let canceled_interaction =
            self.cancel_ui_interactions_for_agent(cid, "agent teardown canceled pending UI input");
        self.prompt_coordination
            .prompt_runtime
            .pending_uncertain_supersessions
            .remove(cid);
        let mut canceled_prompt_ids = Vec::new();
        self.prompt_coordination
            .context_discovery
            .parked_prompts
            .retain(|_, publish| {
                let canceled = publish
                    .sync_head_for
                    .as_ref()
                    .is_some_and(|sync| &sync.cid == cid);
                if canceled
                    && let Some(authority) = publish
                        .sync_head_for
                        .as_ref()
                        .and_then(ConversationHeadSync::prompt_dispatch)
                {
                    canceled_prompt_ids.push(authority.started.agent_prompt_id.clone());
                }
                !canceled
            });
        self.prompt_coordination
            .context_discovery
            .parked_materializations
            .retain(|_, parked| &parked.cid != cid);
        let mut canceled_initial_prompts = Vec::new();
        let removed_pending = self
            .runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .is_some_and(|pending| {
                pending
                    .sync_head_for
                    .as_ref()
                    .is_some_and(|sync| &sync.cid == cid)
                    && Self::cancel_on_agent_unload(&pending.event, pending.sync_head_for.as_ref())
            });
        if removed_pending {
            let pending = self
                .runtime_io
                .publication
                .pending_intercept
                .take()
                .expect("matched pending intercept");
            if let Some(prompt_id) = pending
                .sync_head_for
                .as_ref()
                .and_then(ConversationHeadSync::prompt_dispatch)
                .map(|continuation| continuation.started.agent_prompt_id.clone())
            {
                canceled_prompt_ids.push(prompt_id);
            }
            if let Some(AgentPublishCompletion::InitialPromptSubmission { correlation }) = pending
                .sync_head_for
                .as_ref()
                .and_then(ConversationHeadSync::completion)
            {
                canceled_initial_prompts.push(correlation.clone());
            }
            self.suspend_interceptor_after_destructive_cancel(&pending.conn_id);
            self.rollback_rejected_activation_successor(&pending.event);
        }
        self.runtime_io.publication.deferred.retain(|publish| {
            let canceled = publish
                .sync_head_for
                .as_ref()
                .is_some_and(|sync| &sync.cid == cid)
                && Self::cancel_on_agent_unload(&publish.event, publish.sync_head_for.as_ref());
            if canceled
                && let Some(prompt_id) = publish
                    .sync_head_for
                    .as_ref()
                    .and_then(ConversationHeadSync::prompt_dispatch)
                    .map(|continuation| continuation.started.agent_prompt_id.clone())
            {
                canceled_prompt_ids.push(prompt_id);
            }
            if canceled
                && let Some(AgentPublishCompletion::InitialPromptSubmission { correlation }) =
                    publish
                        .sync_head_for
                        .as_ref()
                        .and_then(ConversationHeadSync::completion)
            {
                canceled_initial_prompts.push(correlation.clone());
            }
            !canceled
        });
        for prompt_id in canceled_prompt_ids {
            self.dispose_prompt_dispatch_bookkeeping(&prompt_id);
        }
        for correlation in canceled_initial_prompts {
            self.publish_initial_prompt_failed(
                correlation,
                tau_proto::AgentPromptFailureStage::LifecycleTeardown,
                "agent teardown discarded initial prompt submission",
            );
        }
        let canceled_watch_retirement = self.cancel_watch_retirement_publications(cid);
        if removed_pending || canceled_interaction || canceled_watch_retirement {
            // Canceling one agent's intercepted completion unblocks the global
            // FIFO. Preserve and resume every publication not owned by that
            // completion; another agent's durable work must not disappear with
            // the unloading owner.
            self.drain_deferred_publishes();
            self.drain_publish_idle_dispatches();
        }
    }

    /// Remove the one uncommitted publication owned by `start_id`.
    ///
    /// The caller owns the terminal outcome. This method only removes the
    /// envelope and performs the same local continuation cleanup as an
    /// interceptor drop.
    pub(super) fn cancel_start_phase_publication(
        &mut self,
        start_id: tau_proto::StartOperationId,
    ) -> Option<StartPhaseOwner> {
        let pending_matches = self
            .runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .is_some_and(|pending| {
                pending
                    .source
                    .start_owner
                    .as_ref()
                    .is_some_and(|owner| owner.start_id == start_id)
            });
        let mut removed_pending = false;
        let mut owner = None;
        if pending_matches {
            let pending = self
                .runtime_io
                .publication
                .pending_intercept
                .take()
                .expect("matched startup publication");
            self.suspend_interceptor_after_destructive_cancel(&pending.conn_id);
            let deferred = DeferredPublish {
                source: pending.source,
                event: pending.event,
                persist: pending.persist,
                must_pass: pending.must_pass,
                sync_head_for: pending.sync_head_for,
            };
            owner = self.discard_deferred_publish_without_start_outcome(
                deferred,
                "startup publication was terminally canceled",
            );
            removed_pending = true;
        }
        if let Some(index) = self
            .runtime_io
            .publication
            .deferred
            .iter()
            .position(|publish| {
                publish
                    .source
                    .start_owner
                    .as_ref()
                    .is_some_and(|candidate| candidate.start_id == start_id)
            })
        {
            let deferred = self
                .runtime_io
                .publication
                .deferred
                .remove(index)
                .expect("matched deferred startup publication");
            let deferred_owner = self.discard_deferred_publish_without_start_outcome(
                deferred,
                "startup publication was terminally canceled",
            );
            // ast-grep-ignore: debug-assert-expression-must-not-mutate
            debug_assert!(
                owner.is_none(),
                "one start phase owns at most one publication"
            );
            owner = deferred_owner;
        }
        if removed_pending {
            self.drain_deferred_publishes();
            self.drain_publish_idle_dispatches();
        }
        owner
    }

    /// Cancel exact pre-commit model-compaction acceptances whose caller or
    /// target is being torn down, without disturbing other target work.
    pub(super) fn cancel_staged_model_acceptance_publications(
        &mut self,
        request_keys: &[ManualCompactionRequestKey],
    ) {
        let matches_request = |event: &Event| {
            matches!(
                event,
                Event::AgentManualCompactionRequested(request)
                    if request_keys.contains(&ManualCompactionRequestKey::for_request(request))
            )
        };
        let removed_pending = self
            .runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .is_some_and(|pending| matches_request(&pending.event));
        if removed_pending {
            let pending = self
                .runtime_io
                .publication
                .pending_intercept
                .take()
                .expect("matched staged acceptance");
            self.suspend_interceptor_after_destructive_cancel(&pending.conn_id);
        }
        self.runtime_io
            .publication
            .deferred
            .retain(|pending| !matches_request(pending.event()));
        self.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .retain(|_, completion| {
                !matches!(
                    completion,
                    RetainedAgentPublish {
                        completion: AgentPublishCompletion::OwedCompactionFact { .. },
                        publication: Some(publication),
                    } if matches_request(&publication.approved_event)
                )
            });
        if removed_pending {
            self.drain_deferred_publishes();
            self.drain_publish_idle_dispatches();
        }
    }

    /// Quiesce synchronized publications for final session shutdown: cancel
    /// checkpoints/completions, retain required publications, run
    /// Drop-equivalent cleanup, suspend in-flight responders, and drain the
    /// retained FIFO.
    pub(crate) fn quiesce_synchronized_publications_for_shutdown(&mut self) {
        if let Some(pending) = self.runtime_io.publication.pending_intercept.take() {
            self.suspend_interceptor_after_destructive_cancel(&pending.conn_id);
            if Self::is_synchronized_agent_checkpoint_or_completion(
                &pending.event,
                pending.sync_head_for.as_ref(),
            ) {
                if let Some(prompt_id) = pending
                    .sync_head_for
                    .as_ref()
                    .and_then(ConversationHeadSync::prompt_dispatch)
                    .map(|continuation| continuation.started.agent_prompt_id.clone())
                {
                    self.dispose_prompt_dispatch_bookkeeping(&prompt_id);
                }
                if let Some(AgentPublishCompletion::InitialPromptSubmission { correlation }) =
                    pending
                        .sync_head_for
                        .as_ref()
                        .and_then(ConversationHeadSync::completion)
                {
                    self.publish_initial_prompt_failed(
                        correlation.clone(),
                        tau_proto::AgentPromptFailureStage::LifecycleTeardown,
                        "session shutdown discarded initial prompt submission",
                    );
                }
                self.rollback_rejected_activation_successor(&pending.event);
            } else {
                // Shutdown already advanced session generation. Commit the
                // accepted observation through its normal path; stale admission
                // can no longer create or retarget work in the replacement
                // shutting-down session.
                self.advance_pending_intercept(pending, InterceptAction::Pass(None));
            }
        }
        // Specialized session teardown has already completed admission, ACK,
        // and peer failure paths. Retain mandatory terminal/lifecycle
        // publications, including SessionShutdown, and force their interception
        // chains to completion before retiring the bound session.
        let mut retained = VecDeque::with_capacity(self.runtime_io.publication.deferred.len());
        while let Some(publish) = self.runtime_io.publication.deferred.pop_front() {
            if let Some(AgentPublishCompletion::InitialPromptSubmission { correlation }) = publish
                .sync_head_for
                .as_ref()
                .and_then(ConversationHeadSync::completion)
            {
                let correlation = correlation.clone();
                self.discard_deferred_publish(
                    publish,
                    "session shutdown canceled initial prompt submission",
                );
                self.publish_initial_prompt_failed(
                    correlation,
                    tau_proto::AgentPromptFailureStage::LifecycleTeardown,
                    "session shutdown discarded initial prompt submission",
                );
                continue;
            }
            if event_is_effectively_must_pass(&publish.event, publish.must_pass)
                || shutdown_publication_must_commit(&publish.event)
            {
                retained.push_back(publish);
            } else {
                self.discard_deferred_publish(publish, "session shutdown canceled publication");
            }
        }
        self.runtime_io.publication.deferred = retained;
        loop {
            self.drain_deferred_publishes();
            let Some(pending_must_pass) = self.runtime_io.publication.pending_intercept.take()
            else {
                break;
            };
            self.suspend_interceptor_after_destructive_cancel(&pending_must_pass.conn_id);
            self.advance_pending_intercept(pending_must_pass, InterceptAction::Pass(None));
        }
    }

    /// Cancel UI prompt publications whose aggregate timing must end at final
    /// teardown rather than being accepted by a later lifecycle publication.
    pub(crate) fn cancel_ui_prompt_publications_for_shutdown(&mut self) {
        if self
            .runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .is_some_and(|pending| {
                pending.source.prompt_acceptance.is_some()
                    || pending.source.ui_interaction.is_some()
            })
        {
            let pending = self
                .runtime_io
                .publication
                .pending_intercept
                .take()
                .expect("matched pending UI prompt");
            self.suspend_interceptor_after_destructive_cancel(&pending.conn_id);
            self.rollback_rejected_activation_successor(&pending.event);
            self.discard_deferred_publish(
                DeferredPublish {
                    source: pending.source,
                    event: pending.event,
                    persist: pending.persist,
                    must_pass: pending.must_pass,
                    sync_head_for: pending.sync_head_for,
                },
                "harness shutdown canceled UI prompt publication",
            );
        }
        let mut retained = VecDeque::with_capacity(self.runtime_io.publication.deferred.len());
        while let Some(deferred) = self.runtime_io.publication.deferred.pop_front() {
            if deferred.source.prompt_acceptance.is_some()
                || deferred.source.ui_interaction.is_some()
            {
                self.rollback_rejected_activation_successor(&deferred.event);
                self.discard_deferred_publish(
                    deferred,
                    "harness shutdown canceled UI prompt publication",
                );
            } else {
                retained.push_back(deferred);
            }
        }
        self.runtime_io.publication.deferred = retained;
    }

    /// Reject every unaccepted visible input for one agent, without admitting
    /// unrelated deferred work until the caller finishes its cancellation.
    pub(super) fn cancel_ui_interactions_for_agent(&mut self, cid: &AgentId, reason: &str) -> bool {
        self.cancel_ui_interactions_matching(|owner| &owner.cid == cid, reason)
    }

    /// Cancel this agent's prompt input without withdrawing branch navigation.
    pub(super) fn cancel_ui_prompt_input_for_agent(&mut self, cid: &AgentId) {
        self.cancel_ui_interactions_matching(
            |owner| owner.is_prompt_input() && &owner.cid == cid,
            "pending UI input was canceled by user",
        );
    }

    /// Reject all unaccepted inputs before shutdown can wait on durable
    /// accounting.
    pub(super) fn cancel_ui_interactions_for_shutdown(&mut self) {
        self.cancel_ui_interactions_matching(
            |_| true,
            "harness shutdown canceled pending UI input",
        );
    }

    /// Remove matching interaction envelopes while preserving the unrelated
    /// FIFO.
    fn cancel_ui_interactions_matching(
        &mut self,
        matches: impl Fn(&super::ui_interaction::PendingUiInteraction) -> bool,
        reason: &str,
    ) -> bool {
        let removed_pending = self
            .runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .is_some_and(|pending| {
                pending
                    .source
                    .ui_interaction
                    .as_ref()
                    .is_some_and(|owner| matches(owner))
            });
        if removed_pending {
            let pending = self
                .runtime_io
                .publication
                .pending_intercept
                .take()
                .expect("matched UI interaction");
            self.suspend_interceptor_after_destructive_cancel(&pending.conn_id);
            self.discard_deferred_publish(
                DeferredPublish {
                    source: pending.source,
                    event: pending.event,
                    persist: pending.persist,
                    must_pass: pending.must_pass,
                    sync_head_for: pending.sync_head_for,
                },
                reason,
            );
        }
        let mut retained = VecDeque::with_capacity(self.runtime_io.publication.deferred.len());
        while let Some(publish) = self.runtime_io.publication.deferred.pop_front() {
            if publish
                .source
                .ui_interaction
                .as_ref()
                .is_some_and(|owner| matches(owner))
            {
                self.discard_deferred_publish(publish, reason);
            } else {
                retained.push_back(publish);
            }
        }
        self.runtime_io.publication.deferred = retained;
        removed_pending
    }

    /// Commit an already interceptor-approved retry event without restarting
    /// the interception chain.
    pub(super) fn commit_approved_tool_retry(
        &mut self,
        cid: &AgentId,
        publication: super::tool_output_runtime::ApprovedToolPublication,
    ) {
        let event = *publication.event;
        let agent_id = self.agent_id_for_event(&event);
        self.commit_event(
            publication.source.as_ref(),
            &PeerPublicationContext::default(),
            event,
            true,
            Some(ConversationHeadSync {
                tool_runtime_reminder: None,
                user_response_baseline: None,
                cid: cid.clone(),
                agent_id,
                session_generation: self.session_runtime.current_session_generation,
                fold_parent: None,
                suppress_activation_dispatch: true,
                continuation: None,
                notify_watchers: false,
            }),
            PublicationOutcomeOwners {
                ui_interaction: None,
                prompt_acceptance: None,
                start: None,
            },
        );
        self.drain_deferred_publishes();
    }

    /// Commit an already interceptor-approved retry event without restarting
    /// the interception chain.
    pub(crate) fn commit_approved_agent_retry(
        &mut self,
        cid: &AgentId,
        event: Event,
        completion: AgentPublishCompletion,
        semantic_parent: tau_core::AgentEventParent,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        let debug_sensitivity = match &completion {
            AgentPublishCompletion::InitialPromptSubmission { correlation }
                if correlation.bootstrap_prompt =>
            {
                DebugEventSensitivity::BootstrapPrompt
            }
            _ => DebugEventSensitivity::Ordinary,
        };
        let retry_prompt = match &completion {
            AgentPublishCompletion::OrdinarySteer { retry_prompts, .. }
            | AgentPublishCompletion::StandaloneContinuation { retry_prompts, .. } => {
                retry_prompts.first()
            }
            AgentPublishCompletion::ProviderAttemptFailed { .. }
            | AgentPublishCompletion::LocalDispatchFailure { .. }
            | AgentPublishCompletion::ExecFinal { .. }
            | AgentPublishCompletion::ToolTerminal { .. }
            | AgentPublishCompletion::UncertainSupersession { .. }
            | AgentPublishCompletion::GatedFinal { .. }
            | AgentPublishCompletion::OutputLengthContinuation { .. }
            | AgentPublishCompletion::OutputLengthSteer { .. }
            | AgentPublishCompletion::OutputLengthPreDeliveryFailure { .. }
            | AgentPublishCompletion::OutputLengthDormantRepair { .. }
            | AgentPublishCompletion::ReactiveContextRecovery { .. }
            | AgentPublishCompletion::ReactiveContextRecoveryStart { .. }
            | AgentPublishCompletion::StandaloneContextRejection { .. }
            | AgentPublishCompletion::OwedCompactionFact { .. }
            | AgentPublishCompletion::StandaloneExecutionAccounting { .. }
            | AgentPublishCompletion::RollingCompactionStart
            | AgentPublishCompletion::SubmittedPrompt { .. }
            | AgentPublishCompletion::InitialPromptSubmission { .. }
            | AgentPublishCompletion::InlineCompactionDispatch { .. } => None,
        };
        let agent_id = self.agent_id_for_event(&event).or_else(|| {
            self.agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| agent.identity.agent_id.clone())
        });
        let suppress_activation_dispatch = !matches!(
            &completion,
            AgentPublishCompletion::UncertainSupersession { .. }
                | AgentPublishCompletion::OrdinarySteer { .. }
        );
        let notify_watchers =
            retry_prompt.is_some_and(path_crate_agent::PendingPrompt::should_notify_watchers);
        let user_response_baseline = retry_prompt.and_then(|prompt| prompt.user_response_baseline);
        let persist = event.defaults_to_persist()
            || matches!(
                &event,
                Event::AgentPromptTerminated(_)
                    if matches!(
                        &completion,
                        AgentPublishCompletion::UncertainSupersession { .. }
                            // Retry cancellation has a durable semantic parent even
                            // though prompt termination defaults to live-only.
                            | AgentPublishCompletion::LocalDispatchFailure { .. }
                    )
            );
        let resume_interrupted = matches!(
            &completion,
            AgentPublishCompletion::ToolTerminal { .. }
                | AgentPublishCompletion::UncertainSupersession { .. }
        ) && self
            .prompt_coordination
            .prompt_runtime
            .pending_uncertain_supersessions
            .get(cid)
            .is_some_and(|pending| {
                matches!(pending.terminal, UncertainInferenceTerminal::Interrupted(_))
            });
        self.commit_event(
            source,
            &PeerPublicationContext {
                debug_sensitivity,
                ..PeerPublicationContext::default()
            },
            event,
            persist,
            Some(ConversationHeadSync {
                tool_runtime_reminder: retry_prompt
                    .and_then(path_crate_agent::PendingPrompt::tool_runtime_reminder_id),
                user_response_baseline,
                cid: cid.clone(),
                agent_id,
                session_generation: self.session_runtime.current_session_generation,
                fold_parent: Some(semantic_parent),
                suppress_activation_dispatch,
                continuation: Some(PostCommitContinuation::AgentPublish(Box::new(completion))),
                notify_watchers,
            }),
            PublicationOutcomeOwners {
                ui_interaction: None,
                prompt_acceptance: None,
                start: None,
            },
        );
        self.drain_deferred_publishes();
        // Retrying a tool terminal can release the last blocker, and retrying
        // the interrupted terminal itself can leave a successor ready to run.
        if resume_interrupted {
            self.try_publish_ready_uncertain_supersession(cid);
            self.drain_publish_idle_dispatches();
        }
    }

    /// Rewrite queued canonical model state to an empty snapshot after its
    /// provider generation disconnects.
    pub(crate) fn clear_parked_provider_model_updates(
        &mut self,
        publisher: &tau_proto::ExtensionName,
    ) -> bool {
        let mut cleared = false;
        if let Some(Event::ProviderModelsUpdated(update)) = self
            .runtime_io
            .publication
            .pending_intercept
            .as_mut()
            .map(|pending| &mut pending.event)
            && &update.publisher_extension_id == publisher
        {
            update.models.clear();
            cleared = true;
        }
        for deferred in &mut self.runtime_io.publication.deferred {
            if let Event::ProviderModelsUpdated(update) = &mut deferred.event
                && &update.publisher_extension_id == publisher
            {
                update.models.clear();
                cleared = true;
            }
        }
        cleared
    }

    /// Remove canceled peer receives from current and deferred interception
    /// without exposing their content to another interceptor or commit path.
    pub(crate) fn discard_canceled_peer_receive_publishes(
        &mut self,
        canceled: &std::collections::HashSet<tau_proto::AgentMessageId>,
    ) {
        if self
            .runtime_io
            .publication
            .pending_intercept
            .as_ref()
            .is_some_and(|pending| {
                matches!(
                    &pending.event,
                    Event::AgentMessageReceived(received)
                        if canceled.contains(&received.message_id)
                )
            })
        {
            let pending = self
                .runtime_io
                .publication
                .pending_intercept
                .take()
                .expect("matched peer receive");
            self.suspend_interceptor_after_destructive_cancel(&pending.conn_id);
            self.fail_pending_external_receive(
                &pending.event,
                "target session changed before receive commit",
                tau_proto::ExternalAgentMessageFailure::TargetSessionChanged,
            );
            self.discard_peer_activation_reservation(&pending.source.peer_context);
        }
        let mut retained = VecDeque::with_capacity(self.runtime_io.publication.deferred.len());
        while let Some(deferred) = self.runtime_io.publication.deferred.pop_front() {
            if matches!(
                deferred.event(),
                Event::AgentMessageReceived(received)
                    if canceled.contains(&received.message_id)
            ) {
                self.discard_deferred_publish(
                    deferred,
                    "target session changed before receive commit",
                );
            } else {
                retained.push_back(deferred);
            }
        }
        self.runtime_io.publication.deferred = retained;
        self.drain_deferred_publishes();
        self.drain_publish_idle_dispatches();
    }

    /// Cancel one queued publication through the same reservation/ACK cleanup
    /// owned by an interceptor Drop, without exposing it to another
    /// interceptor.
    fn discard_deferred_publish(&mut self, deferred: DeferredPublish, reason: &str) {
        if let Some(owner) = self.discard_deferred_publish_without_start_outcome(deferred, reason) {
            self.reject_start_phase(owner, tau_proto::AgentStartFailure::Internal);
        }
    }

    /// Discard one envelope while returning its startup outcome owner to the
    /// caller, if any.
    fn discard_deferred_publish_without_start_outcome(
        &mut self,
        deferred: DeferredPublish,
        reason: &str,
    ) -> Option<StartPhaseOwner> {
        let DeferredPublish {
            mut source,
            event,
            persist: _,
            must_pass: _,
            sync_head_for,
        } = deferred;
        if let Event::AgentMetadataSet(set) = &event {
            self.reject_metadata_set(
                source.peer_context.metadata_requester.as_deref(),
                set,
                reason.to_owned(),
            );
        }
        self.reject_discarded_start(&source.peer_context);
        self.fail_passive_context_append(&event, reason);
        if let Some(pending) = source.peer_context.message_acceptance.as_deref() {
            self.finish_message_acceptance(
                pending,
                tau_proto::MessageAcceptanceOutcome::Rejected {
                    reason: "canonical message publication was discarded before commit".to_owned(),
                },
            );
        }
        if let Some(prompt_id) = sync_head_for
            .as_ref()
            .and_then(ConversationHeadSync::prompt_dispatch)
            .map(|continuation| continuation.started.agent_prompt_id.clone())
        {
            self.dispose_prompt_dispatch_bookkeeping(&prompt_id);
        }
        if Self::pending_external_receive_message_id(&event).is_some_and(|id| {
            self.peer_messaging
                .pending_external_receive_acks
                .contains_key(id)
        }) {
            self.fail_pending_external_receive(
                &event,
                reason,
                tau_proto::ExternalAgentMessageFailure::Rejected,
            );
        }
        self.discard_peer_activation_reservation(&source.peer_context);
        if let Some(owner) = source.ui_interaction.take() {
            self.reject_ui_interaction(*owner, reason);
        }
        source.start_owner.take()
    }

    /// True when no event is parked in interception and no publish is
    /// queued behind one.
    pub(super) fn publish_chain_is_idle(&self) -> bool {
        self.runtime_io.publication.pending_intercept.is_none()
            && self.runtime_io.publication.deferred.is_empty()
    }

    /// True when `cid` already has a prompt dispatch waiting for a
    /// publish/interception condition.
    pub(crate) fn has_deferred_prompt_dispatch_for(&self, cid: &AgentId) -> bool {
        self.has_ordered_prompt_batch(cid)
            || self
                .runtime_io
                .publication
                .idle_dispatches
                .iter()
                .any(|queued| {
                    &queued.cid == cid
                        && (!queued.obligation.is_committed()
                            || queued.activation_through().is_none()
                            || self.deferred_activation_is_selected(queued))
                })
    }

    /// Other activations cannot overtake the ordered predecessor/submission
    /// boundary or pull a following FIFO entry before the submission commits.
    pub(super) fn has_ordered_prompt_batch(&self, cid: &AgentId) -> bool {
        let owns_batch = |completion: &AgentPublishCompletion| {
            matches!(
                completion,
                AgentPublishCompletion::OrdinarySteer {
                    successor: Some(_),
                    ..
                } | AgentPublishCompletion::SubmittedPrompt {
                    fold_queued_suffix: true,
                    ..
                }
            )
        };
        let sync_owns_batch = |sync: &ConversationHeadSync| {
            &sync.cid == cid && sync.completion().is_some_and(owns_batch)
        };
        self.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .get(cid)
            .is_some_and(|entry| owns_batch(&entry.completion))
            || self
                .prompt_coordination
                .context_discovery
                .deferred_folds
                .get(cid)
                .and_then(|fold| fold.completion.as_ref())
                .is_some_and(owns_batch)
            || self
                .runtime_io
                .publication
                .pending_intercept
                .as_ref()
                .and_then(|pending| pending.sync_head_for.as_ref())
                .is_some_and(sync_owns_batch)
            || self
                .runtime_io
                .publication
                .deferred
                .iter()
                .filter_map(|pending| pending.sync_head_for.as_ref())
                .any(sync_owns_batch)
    }

    /// Send `cid`'s prompt now if the publish chain is idle; otherwise
    /// park it until interception and deferred publishes fully drain.
    pub(crate) fn dispatch_prompt_after_publish_idle(&mut self, cid: &AgentId) {
        self.dispatch_or_defer_prompt(cid);
    }

    /// Wait for the whole publish batch, then run activation compaction before
    /// inference using the final active fact's parent as the immutable cut.
    pub(crate) fn dispatch_activation_after_publish_idle(&mut self, cid: &AgentId) {
        if !self.publish_chain_is_idle() {
            if self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_some_and(|agent| {
                    matches!(
                        agent.turn.output_length_continuation,
                        crate::agent::OutputLengthContinuationState::Planned(_)
                            | crate::agent::OutputLengthContinuationState::OwnerReady(_)
                    )
                })
            {
                self.defer_prompt_dispatch(
                    cid.clone(),
                    DeferredActivationObligation::OutputLengthPublishIdle,
                );
                return;
            }
            if !self.has_ordered_prompt_batch(cid)
                && !self.has_selected_committed_activation(cid)
                && let Some(through) = self.selected_head_for_agent(cid)
            {
                self.enqueue_activation_dispatch(
                    cid.clone(),
                    DeferredActivationObligation::BatchFallback {
                        through,
                        cut: self.activation_cut_before_current_head(cid),
                    },
                );
            }
            return;
        }
        if !self.has_selected_committed_activation(cid) {
            self.enqueue_committed_activation_dispatch(
                cid.clone(),
                self.activation_cut_before_current_head(cid),
                self.selected_head_for_agent(cid),
            );
        }
        self.drain_publish_idle_dispatches();
    }

    /// Whether a queued committed activation still owns the selected branch.
    pub(super) fn has_selected_committed_activation(&self, cid: &AgentId) -> bool {
        self.runtime_io
            .publication
            .idle_dispatches
            .iter()
            .any(|deferred| {
                deferred.cid == *cid
                    && deferred.obligation.is_committed()
                    && (deferred.activation_through().is_none()
                        || self.deferred_activation_is_selected(deferred))
            })
    }

    /// Only a materialized branch owner may transfer inference to a UI start.
    pub(super) fn selected_activation_watermark(
        &self,
        cid: &AgentId,
    ) -> Option<tau_proto::AgentHead> {
        self.runtime_io
            .publication
            .idle_dispatches
            .iter()
            .find(|entry| &entry.cid == cid && self.deferred_activation_is_selected(entry))
            .and_then(DeferredPromptDispatch::activation_through)
            .or_else(|| {
                self.runtime_io
                    .publication
                    .capacity_rejected_activations
                    .get(cid)
                    .filter(|checkpoint| {
                        self.capacity_rejected_activation_is_current(cid, checkpoint)
                    })
                    .map(|checkpoint| checkpoint.through)
            })
    }

    fn dispatch_or_defer_prompt(&mut self, cid: &AgentId) {
        if self.turn_is_paced(cid) || !self.publish_chain_is_idle() {
            self.defer_prompt_dispatch(
                cid.clone(),
                DeferredActivationObligation::OrdinaryPublishIdle,
            );
            return;
        }
        if self.refresh_discovery_if_due(cid) || !self.agent_context_ready_for(cid) {
            self.defer_prompt_dispatch(
                cid.clone(),
                DeferredActivationObligation::OrdinaryPublishIdle,
            );
            return;
        }
        // This dispatch may itself be a reactive summary. A UI request
        // accepted during inference must wait for its outcome.
        if !self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| {
                matches!(
                    agent.dispatch.activation_dispatch,
                    crate::agent::ActivationDispatchState::Running { .. }
                )
            })
            && !matches!(
                self.try_start_queued_ui_compaction(cid),
                super::provider_closed_boundary::BoundaryOutcome::NoRequest
                    | super::provider_closed_boundary::BoundaryOutcome::Ordinary
                    | super::provider_closed_boundary::BoundaryOutcome::TerminalCommitted
            )
        {
            return;
        }
        // A direct post-tool continuation can bypass the idle queue. When it
        // owes shell state, let that queue retain the dispatch until the
        // passive receipt commits; an interceptor may park publication.
        if self.writable_discovery_delta(cid).is_some() {
            self.defer_prompt_dispatch(
                cid.clone(),
                DeferredActivationObligation::OrdinaryPublishIdle,
            );
            self.drain_publish_idle_dispatches();
            return;
        }
        self.checkpoint_or_send_prompt(cid, None);
    }

    /// The delegate still owes its first result until a checkpoint consumes
    /// the receipt. Navigation can intervene during publication or preparation.
    fn settle_dormant_delegate_receipt(&mut self, cid: &AgentId) -> bool {
        let Some(index) = self
            .runtime_io
            .publication
            .idle_dispatches
            .iter()
            .position(|entry| {
                entry.cid == *cid
                    && matches!(&entry.obligation,
                DeferredActivationObligation::DelegateReceipt { prompt, .. }
                if !self.has_ready_agent_receipt_after_terminal(cid, prompt))
            })
        else {
            return false;
        };
        let deferred = self
            .runtime_io
            .publication
            .idle_dispatches
            .remove(index)
            .expect("selected entry");
        let DeferredActivationObligation::DelegateReceipt {
            prompt,
            name,
            result,
            source,
        } = deferred.obligation
        else {
            unreachable!("selected delegate receipt");
        };
        self.release_provider_attempt_for_agent(cid);
        self.deliver_finished_side_conversation_result(
            cid,
            &name,
            &result.query_id,
            result.as_ref().clone(),
            source.as_ref(),
        );
        self.complete_finished_side_conversation(cid, Some(&prompt));
        true
    }

    /// Commit an immutable inference watermark before live inference dispatch.
    ///
    /// Standalone compact operations already have their own durable start and
    /// are sent directly. Ordinary inference first enters
    /// `AwaitingCheckpoint`; only the checkpoint's post-commit reaction sends
    /// the exact reserved prompt id and head.
    pub(super) fn checkpoint_or_send_prompt(
        &mut self,
        cid: &AgentId,
        captured_activation_cut: Option<tau_proto::AgentHead>,
    ) {
        if self.agent_shutdown_requested() || self.has_retained_output_length_repair(cid) {
            return;
        }
        if self.turn_is_paced(cid)
            && let Some(retry) = self
                .prompt_coordination
                .provider_admission
                .retries
                .get_mut(cid)
        {
            retry.waiting_for_turn_floor = true;
            return;
        }
        let _ = self.ensure_agent_id_for_agent(cid);
        let state = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .map(|agent| agent.dispatch.activation_dispatch.clone());
        if matches!(
            state,
            Some(
                crate::agent::ActivationDispatchState::Running { .. }
                    | crate::agent::ActivationDispatchState::DispatchUncertain { .. }
            )
        ) {
            let _ = self.send_prompt_to_agent_for(cid);
            return;
        }
        if !matches!(state, Some(crate::agent::ActivationDispatchState::None)) {
            return;
        }
        if self.ui_compaction_start_pending(cid)
            || self.settle_dormant_delegate_receipt(cid)
            || !self.agent_can_start_deferred_inference_dispatch(cid)
        {
            return;
        }
        let output_length_owner_ready = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| {
                matches!(
                    agent.turn.output_length_continuation,
                    path_crate_agent::OutputLengthContinuationState::OwnerReady(_)
                )
            });
        if !output_length_owner_ready && !self.validate_prompt_render_for_dispatch(cid) {
            self.fail_start_dispatch_for_agent(cid, tau_proto::AgentStartFailure::DispatchRejected);
            return;
        }
        let selection = match self.select_inference_dispatch(cid, captured_activation_cut) {
            Ok(selection) => selection,
            Err(InferenceDispatchSelectionError::MissingModel) => {
                let role_name = self.role_name_for_agent_id(cid);
                self.emit_info(&format!(
                    "role `{role_name}` has no available model — use :role to pick a role, :model <provider>/<model> to pick an agent model, or enable a provider"
                ));
                self.set_agent_turn_state(cid, path_crate_agent::AgentTurnState::Idle);
                self.fail_start_dispatch_for_agent(
                    cid,
                    tau_proto::AgentStartFailure::DispatchRejected,
                );
                return;
            }
            Err(InferenceDispatchSelectionError::OutputLengthBranchInvalid) => {
                self.cancel_provider_retry(cid, None);
                self.release_provider_attempt_for_agent(cid);
                self.fail_start_dispatch_for_agent(
                    cid,
                    tau_proto::AgentStartFailure::DispatchRejected,
                );
                self.repair_dormant_output_length_lineage(cid);
                return;
            }
            Err(InferenceDispatchSelectionError::MissingActivationCut) => {
                self.fail_start_dispatch_for_agent(
                    cid,
                    tau_proto::AgentStartFailure::DispatchRejected,
                );
                return;
            }
        };
        if !self.prepare_inference_attempt(cid, &selection) {
            return;
        }
        let Some(checkpoint) = self.claim_inference_checkpoint(cid, selection) else {
            self.fail_start_dispatch_for_agent(cid, tau_proto::AgentStartFailure::DispatchRejected);
            return;
        };
        self.publish_for_agent(
            cid,
            Event::AgentInferenceDispatchStarted(tau_proto::AgentInferenceDispatchStarted {
                agent_id: checkpoint.durable_agent_id,
                transaction_id: None,
                agent_prompt_id: checkpoint.agent_prompt_id,
                through: checkpoint.through,
                model: checkpoint.selection.model,
                operation: checkpoint.selection.operation,
                activation_cut: checkpoint.selection.activation_cut,
                output_length_continuation: checkpoint.output_length_continuation,
            }),
        );
    }

    fn defer_prompt_dispatch(&mut self, cid: AgentId, obligation: DeferredActivationObligation) {
        let output_length_continuation = self
            .agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .is_some_and(|agent| {
                matches!(
                    agent.turn.output_length_continuation,
                    crate::agent::OutputLengthContinuationState::Planned(_)
                        | crate::agent::OutputLengthContinuationState::OwnerReady(_)
                )
            });
        if self.has_deferred_prompt_dispatch_for(&cid) {
            return;
        }
        self.runtime_io
            .publication
            .idle_dispatches
            .push_back(DeferredPromptDispatch {
                cid,
                obligation: if output_length_continuation {
                    DeferredActivationObligation::OutputLengthPublishIdle
                } else {
                    obligation
                },
            });
    }

    /// Whether an ordinary deferred obligation may create its durable
    /// checkpoint.
    ///
    /// A committed provider response can synchronously activate a continuation
    /// before its outer handler changes the live turn projection from
    /// `AgentThinking`; that response has already released dispatch ownership,
    /// so requiring a projected `Idle` state here would strand valid
    /// message and tool-completion continuations. A foreground tool round
    /// is different: `send_prompt_to_agent_for` explicitly refuses it, so
    /// checkpointing would create a durable dispatch with no possible
    /// provider request.
    fn agent_can_start_deferred_inference_dispatch(&self, cid: &AgentId) -> bool {
        !self.has_ordered_prompt_batch(cid)
            && self.agent_context_ready_for(cid)
            && self.inference_compaction_failure(cid, None).is_none()
            && !self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_some_and(|agent| agent.dispatch.discovery_fold_pending)
            && self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_some_and(|agent| {
                    !agent.dispatch.terminating
                        && matches!(
                            agent.turn.outer_turn,
                            path_crate_agent::OuterTurnRuntimeState::None
                                | path_crate_agent::OuterTurnRuntimeState::Active(_)
                        )
                        && matches!(
                            agent.dispatch.activation_dispatch,
                            crate::agent::ActivationDispatchState::None
                        )
                        && !matches!(
                            agent.turn.turn_state,
                            crate::agent::AgentTurnState::ToolsRunning { .. }
                        )
                        && !self.agent_has_open_foreground_tool_round(cid)
                })
    }

    fn same_deferred_prompt_dispatch(
        left: &DeferredPromptDispatch,
        right: &DeferredPromptDispatch,
    ) -> bool {
        left == right
    }

    fn deferred_prompt_dispatch_is_actionable(&self, deferred: &DeferredPromptDispatch) -> bool {
        if self.turn_is_paced(&deferred.cid) {
            return false;
        }
        if self
            .agent_runtime
            .agent_registry
            .agents
            .get(&deferred.cid)
            .is_some_and(|agent| agent.dispatch.discovery_fold_pending)
        {
            return false;
        }
        // A delegate must settle even when its receipt is no longer selected,
        // but never take over dispatch from a protected compaction.
        let delegate = matches!(
            deferred.obligation,
            DeferredActivationObligation::DelegateReceipt { .. }
        );
        let selected = delegate
            || !deferred.obligation.is_committed()
            || self.deferred_activation_is_selected(deferred);
        // A committed steer gets its established cut policy. Keep the round
        // itself until admission: rewinding away from the steer can expose it
        // again.
        if matches!(
            deferred.obligation,
            DeferredActivationObligation::Continuation { .. }
        ) && self
            .runtime_io
            .publication
            .idle_dispatches
            .iter()
            .any(|other| {
                other.cid == deferred.cid
                    && matches!(
                        other.obligation,
                        DeferredActivationObligation::SelectedOccurrence { .. }
                    )
                    && self.deferred_activation_is_selected(other)
            })
        {
            return false;
        }
        if !selected {
            return false;
        }
        if !self
            .agent_runtime
            .agent_registry
            .agents
            .contains_key(&deferred.cid)
        {
            return true;
        }
        let owner_can_advance = self
            .agent_runtime
            .agent_registry
            .agents
            .get(&deferred.cid)
            .is_some_and(|agent| {
                (!delegate
                    && matches!(
                        agent.dispatch.activation_dispatch,
                        crate::agent::ActivationDispatchState::Running { .. }
                    )
                    && !agent.dispatch.terminating
                    && self.agent_context_ready_for(&deferred.cid))
                    || self.agent_can_start_deferred_inference_dispatch(&deferred.cid)
            });
        owner_can_advance
            && !self
                .prompt_coordination
                .prompt_runtime
                .pending_publish_completions
                .contains_key(&deferred.cid)
    }

    /// Returns the runtime-selected durable head for one loaded agent.
    pub(super) fn selected_head_for_agent(&self, cid: &AgentId) -> Option<tau_proto::AgentHead> {
        self.agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .map(|agent| {
                agent
                    .identity
                    .head
                    .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node)
            })
    }

    /// Returns whether one branch-owned deferred activation is selected now.
    fn deferred_activation_is_selected(&self, deferred: &DeferredPromptDispatch) -> bool {
        let Some(owner) = deferred.activation_through() else {
            return false;
        };
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(&deferred.cid) else {
            return false;
        };
        let Some(tree) = agent
            .identity
            .agent_id
            .as_deref()
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
        else {
            return false;
        };
        if let DeferredActivationObligation::Continuation {
            ref prompt,
            boundary,
            ..
        } = deferred.obligation
        {
            return tree
                .pending_inference_boundary()
                .is_some_and(|(source, closed)| {
                    &source.agent_prompt_id == prompt && boundary == closed
                });
        }
        let selected = agent
            .identity
            .head
            .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
        tree.is_ancestor_head(owner, selected)
    }

    /// Queue one exact committed activation obligation.
    ///
    /// Comparable obligations remain distinct here. A later committed successor
    /// acknowledges every covered watermark on its selected branch.
    pub(crate) fn enqueue_committed_activation_dispatch(
        &mut self,
        cid: AgentId,
        activation_cut: Option<tau_proto::AgentHead>,
        activation_through: Option<tau_proto::AgentHead>,
    ) {
        if let Some(through) = activation_through {
            self.enqueue_activation_dispatch(
                cid,
                DeferredActivationObligation::Watermark {
                    through,
                    cut: activation_cut,
                },
            );
        }
    }

    pub(super) fn enqueue_activation_dispatch(
        &mut self,
        cid: AgentId,
        obligation: DeferredActivationObligation,
    ) {
        if matches!(
            obligation,
            DeferredActivationObligation::Continuation { .. }
        ) && self
            .runtime_io
            .publication
            .idle_dispatches
            .iter()
            .any(|entry| entry.cid == cid && entry.obligation == obligation)
        {
            return;
        }
        self.runtime_io
            .publication
            .idle_dispatches
            .retain(|deferred| deferred.cid != cid || deferred.obligation.is_committed());
        self.runtime_io
            .publication
            .idle_dispatches
            .push_back(DeferredPromptDispatch { cid, obligation });
    }

    /// Queue one committed activation by durable occurrence until it
    /// materializes.
    pub(crate) fn enqueue_committed_activation_occurrence(
        &mut self,
        cid: AgentId,
        source_seq: tau_core::PersistedAgentEventSeq,
        activation_through: Option<tau_proto::AgentHead>,
    ) {
        let tree = self
            .agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id));
        let activation_cut = activation_through.and_then(|_| {
            tree.and_then(|tree| {
                tree.node_for_durable_event_seq(source_seq)
                    .and_then(|node_id| tree.node(node_id))
            })
            .map(|node| {
                node.parent_id
                    .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node)
            })
        });
        self.runtime_io
            .publication
            .idle_dispatches
            .retain(|deferred| {
                deferred.cid != cid
                    || (deferred.obligation.is_committed()
                        && !(matches!(
                            deferred.obligation,
                            DeferredActivationObligation::BatchFallback { .. }
                        ) && deferred
                            .activation_through()
                            .zip(activation_through)
                            .is_some_and(|(fallback, through)| {
                                tree.is_some_and(|tree| tree.is_ancestor_head(fallback, through))
                            })))
            });
        self.runtime_io
            .publication
            .idle_dispatches
            .push_back(DeferredPromptDispatch {
                cid,
                obligation: match activation_through.zip(activation_cut) {
                    Some((through, cut)) => DeferredActivationObligation::SelectedOccurrence {
                        seq: source_seq,
                        through,
                        cut,
                    },
                    None => DeferredActivationObligation::OccurrenceAwaitingNode(source_seq),
                },
            });
    }

    /// Retire the exact committed activation that cannot materialize.
    ///
    /// Ordinary deferred dispatches and other branch watermarks remain
    /// retryable.
    pub(super) fn retire_deferred_activation(
        &mut self,
        cid: &AgentId,
        activation_through: Option<tau_proto::AgentHead>,
    ) {
        self.runtime_io
            .publication
            .idle_dispatches
            .retain(|deferred| {
                deferred.cid != *cid
                    || !deferred.obligation.is_committed()
                    || deferred.activation_through() != activation_through
            });
    }

    /// Transfer every selected-branch activation obligation covered by a
    /// committed inference checkpoint or standalone-compaction start.
    pub(crate) fn acknowledge_deferred_activations_through(
        &mut self,
        cid: &AgentId,
        through: tau_proto::AgentHead,
    ) {
        let tree = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id));
        let Some(tree) = tree else {
            return;
        };
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
            && agent
                .turn
                .challenge_branch
                .is_some_and(|branch| tree.is_ancestor_head(branch.through, through))
        {
            agent.turn.challenge_branch = None;
        }
        // A protected compaction takes over the trigger just as a covering
        // checkpoint does. Its now-passive receipt is not an abandoned turn.
        let transfer_delegate = self
            .runtime_io
            .publication
            .idle_dispatches
            .iter()
            .any(|entry| {
                entry.cid == *cid
                    && matches!(
                        entry.obligation,
                        DeferredActivationObligation::DelegateReceipt { .. }
                    )
            })
            && self.has_ready_agent_receipt_through(cid, through, None);
        self.runtime_io
            .publication
            .idle_dispatches
            .retain(|deferred| {
                if transfer_delegate
                    && deferred.cid == *cid
                    && matches!(
                        deferred.obligation,
                        DeferredActivationObligation::DelegateReceipt { .. }
                    )
                {
                    return false;
                }
                deferred.cid != *cid
                    || !deferred.obligation.is_committed()
                    || deferred
                        .activation_through()
                        .is_none_or(|owner| !tree.is_ancestor_head(owner, through))
            });
    }

    /// Retire both possible runtime forms of one exact dormant output-length
    /// activation after its synthetic owner commits.
    pub(crate) fn retire_dormant_output_length_activation(
        &mut self,
        cid: &AgentId,
        activation_cut: tau_proto::AgentHead,
        steer: tau_proto::AgentHead,
    ) {
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.dispatch.pending_replay_activation = false;
        }
        self.runtime_io
            .publication
            .idle_dispatches
            .retain(|deferred| {
                if deferred.cid != *cid {
                    return true;
                }
                if deferred.obligation.is_committed() {
                    return deferred.activation_through() != Some(steer);
                }
                deferred.obligation != DeferredActivationObligation::OutputLengthPublishIdle
                    || deferred
                        .activation_cut()
                        .is_some_and(|cut| cut != activation_cut)
            });
    }

    /// Computes the closed provider prefix immediately before the selected
    /// head.
    ///
    /// Callers capture this only while the selected head is the activation's
    /// exact committed watermark. Returns `None` if the runtime agent is
    /// absent, selects Root, lacks a durable id, its tree is unloaded, or
    /// its selected node is missing from that tree.
    pub(crate) fn activation_cut_before_current_head(
        &self,
        cid: &AgentId,
    ) -> Option<tau_proto::AgentHead> {
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        let head = agent.identity.head?;
        let tree = self
            .session_runtime
            .agent_store
            .agent(agent.identity.agent_id.as_deref()?)?;
        let provisional = tree
            .node(head)?
            .parent_id
            .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
        Some(
            self.closed_provider_prefix_for_agent(agent.identity.agent_id.as_deref()?, provisional),
        )
    }

    /// Retain exact live VM intent until this independent request commits.
    pub(super) fn enqueue_exec_publication(
        &mut self,
        event: Event,
        intent: super::codemode_routing::ExecPublication,
    ) {
        let persist = false;
        let must_pass = false;
        self.enqueue_publish_inner(
            Some(super::harness_connection_id()),
            event,
            EnqueuePublishOptions {
                exec: Some(Arc::new(intent)),
                ..EnqueuePublishOptions::new(persist, must_pass)
            },
        );
    }

    /// Entry point for any publish call. Defers if interception is
    /// in flight; otherwise drives the publish through the
    /// interception chain and into the bus.
    pub(crate) fn enqueue_publish(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        event: Event,
        persist: bool,
        must_pass: bool,
        sync_head_for: Option<ConversationHeadSync>,
    ) {
        self.enqueue_publish_inner(
            source,
            event,
            EnqueuePublishOptions {
                sync_head_for,
                ..EnqueuePublishOptions::new(persist, must_pass)
            },
        );
    }

    /// Carry a private refusal route through canonical interception without
    /// transferring publisher identity or changing commit delivery.
    pub(super) fn enqueue_metadata_set(
        &mut self,
        set: tau_proto::AgentMetadataSet,
        requester: Option<&AuthenticatedExtensionPublication>,
    ) {
        let metadata_requester = requester
            .filter(|_| set.mutation_id.is_some())
            .cloned()
            .map(Box::new);
        self.enqueue_publish_inner(
            Some(super::harness_connection_id()),
            Event::AgentMetadataSet(set),
            EnqueuePublishOptions {
                metadata_requester,
                ..EnqueuePublishOptions::new(true, false)
            },
        );
    }

    /// Publish membership for the owner of the exact transient writer.
    pub(super) fn enqueue_retired_reload(
        &mut self,
        reload: Arc<super::retired_agent_storage::ReloadTicket>,
        start: Option<tau_proto::StartOperationId>,
    ) {
        let persist = true;
        let must_pass = false;
        self.enqueue_publish_inner(
            Some(super::harness_connection_id()),
            Event::SessionAgentLoaded(reload.loaded.clone()),
            EnqueuePublishOptions {
                reload: Some(reload),
                start_owner: start.map(|start_id| StartPhaseOwner {
                    start_id,
                    expected_phase: StartPhase::AwaitLoadedCommit,
                    expected_event: tau_proto::EventName::SESSION_AGENT_LOADED,
                }),
                ..EnqueuePublishOptions::new(persist, must_pass)
            },
        );
    }

    /// Enqueue one ordinary event whose committed or rejected outcome advances
    /// startup.
    pub(super) fn enqueue_start_phase(
        &mut self,
        event: Event,
        persist: bool,
        must_pass: bool,
        owner: StartPhaseOwner,
    ) {
        self.enqueue_publish_inner(
            Some(crate::harness::harness_connection_id()),
            event,
            EnqueuePublishOptions {
                start_owner: Some(owner),
                ..EnqueuePublishOptions::new(persist, must_pass)
            },
        );
    }

    /// Enqueue an agent-scoped event with one startup outcome owner.
    pub(super) fn enqueue_publish_with_start_owner(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        event: Event,
        persist: bool,
        must_pass: bool,
        sync_head_for: Option<ConversationHeadSync>,
        owner: StartPhaseOwner,
    ) {
        self.enqueue_publish_inner(
            source,
            event,
            EnqueuePublishOptions {
                sync_head_for,
                start_owner: Some(owner),
                ..EnqueuePublishOptions::new(persist, must_pass)
            },
        );
    }

    /// Retain the canonical occurrence and conversation owner through
    /// interception. Runtime-only terminals have no occurrence.
    pub(super) fn publish_tool_display(
        &mut self,
        cid: Option<&AgentId>,
        source: Option<&tau_proto::ConnectionId>,
        mut event: Event,
        derived_agent_observation: Option<tau_proto::ObservationId>,
    ) {
        let source = self.resolved_publish_source(source);
        let mut options = EnqueuePublishOptions::new(false, false);
        options.derived_agent_observation = derived_agent_observation;
        if let Some(cid) = cid
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid)
        {
            event = super::stamp_tool_event_originator(event, agent.identity.originator.clone());
            options.sync_head_for = Some(ConversationHeadSync {
                tool_runtime_reminder: None,
                user_response_baseline: None,
                cid: cid.clone(),
                agent_id: agent.identity.agent_id.clone(),
                session_generation: self.session_runtime.current_session_generation,
                fold_parent: None,
                suppress_activation_dispatch: false,
                continuation: None,
                notify_watchers: false,
            });
        }
        self.enqueue_publish_inner(source.as_ref(), event, options);
    }

    /// Enqueue one event with exact harness-owned diagnostic sensitivity.
    pub(super) fn enqueue_publish_with_debug_sensitivity(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        event: Event,
        persist: bool,
        must_pass: bool,
        sync_head_for: Option<ConversationHeadSync>,
        debug_sensitivity: DebugEventSensitivity,
    ) {
        self.enqueue_publish_inner(
            source,
            event,
            EnqueuePublishOptions {
                sync_head_for,
                debug_sensitivity,
                ..EnqueuePublishOptions::new(persist, must_pass)
            },
        );
    }

    /// Enqueue one eligible UI prompt with its bounded acceptance timing owner.
    pub(super) fn enqueue_publish_with_prompt_acceptance(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        event: Event,
        persist: bool,
        must_pass: bool,
        sync_head_for: Option<ConversationHeadSync>,
        prompt_acceptance: PromptAcceptanceTiming,
    ) {
        let debug_sensitivity = sync_head_for
            .as_ref()
            .and_then(|sync| match sync.continuation.as_ref() {
                Some(PostCommitContinuation::AgentPublish(completion))
                    if matches!(
                        completion.as_ref(),
                        AgentPublishCompletion::InitialPromptSubmission { correlation }
                            if correlation.bootstrap_prompt
                    ) =>
                {
                    Some(DebugEventSensitivity::BootstrapPrompt)
                }
                _ => None,
            })
            .unwrap_or_default();
        self.enqueue_publish_inner(
            source,
            event,
            EnqueuePublishOptions {
                sync_head_for,
                prompt_acceptance: Some(prompt_acceptance),
                debug_sensitivity,
                ..EnqueuePublishOptions::new(persist, must_pass)
            },
        );
    }

    /// Enqueue a peer publication with its immutable frame-admission session.
    pub(super) fn enqueue_publish_with_admission(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        event: Event,
        persist: bool,
        must_pass: bool,
        sync_head_for: Option<ConversationHeadSync>,
        admission: ExtensionFrameAdmission,
    ) {
        self.enqueue_publish_inner(
            source,
            event,
            EnqueuePublishOptions {
                sync_head_for,
                admission: Some(admission),
                ..EnqueuePublishOptions::new(persist, must_pass)
            },
        );
    }

    /// Preserve the report journal decision through must-pass interception.
    pub(super) fn enqueue_message_report(
        &mut self,
        event: Event,
        route: super::message_routing::ReportRoute,
    ) {
        let persist = true;
        let must_pass = true;
        self.enqueue_publish_inner(
            Some(super::harness_connection_id()),
            event,
            EnqueuePublishOptions {
                admission: Some(route.admission.clone()),
                report_route: Some(Arc::new(route)),
                ..EnqueuePublishOptions::new(persist, must_pass)
            },
        );
    }

    /// Publish the ordinary interaction fact with its one-shot UI admission
    /// owner.
    pub(super) fn enqueue_publish_with_ui_interaction(
        &mut self,
        event: Event,
        sync: ConversationHeadSync,
        owner: super::ui_interaction::PendingUiInteraction,
    ) {
        // Unlike a prompt admission fact, a requested branch move is droppable.
        let must_pass = !matches!(event, Event::AgentHeadMoved(_));
        let persist = true;
        self.enqueue_publish_inner(
            None,
            event,
            EnqueuePublishOptions {
                ui_interaction: Some(Box::new(owner)),
                sync_head_for: Some(sync),
                ..EnqueuePublishOptions::new(persist, must_pass)
            },
        );
    }

    /// Publish one cooperative expiry request with private origin custody.
    /// Lifecycle requests use the ordinary path and retain their own behavior.
    pub(super) fn publish_scheduled_tool_cancel_request(
        &mut self,
        target_call_id: tau_proto::ToolCallId,
    ) {
        let event = Event::ToolCancelRequest(tau_proto::ToolCancelRequest { target_call_id });
        let persist = event.defaults_to_persist();
        let must_pass = false;
        self.enqueue_publish_inner(
            Some(super::harness_connection_id()),
            event,
            EnqueuePublishOptions {
                tool_cancellation_expiry: true,
                ..EnqueuePublishOptions::new(persist, must_pass)
            },
        );
    }

    /// Publish a local receive with the receipt cut captured by its ingress.
    pub(super) fn publish_agent_receive_at(
        &mut self,
        message: tau_proto::AgentMessageReceived,
        received_at: Instant,
    ) {
        self.publish_agent_receive_with_receipt(message, Some(received_at));
    }

    /// Publish a retained receive without inventing a new clock on cold
    /// release.
    pub(super) fn publish_agent_receive_with_receipt(
        &mut self,
        message: tau_proto::AgentMessageReceived,
        received_at: Option<Instant>,
    ) {
        let persist = true;
        let must_pass = false;
        self.enqueue_publish_inner(
            Some(super::harness_connection_id()),
            Event::AgentMessageReceived(message),
            EnqueuePublishOptions {
                received_at: Some(
                    received_at.map_or(PublicationReceipt::Recovered, PublicationReceipt::Live),
                ),
                ..EnqueuePublishOptions::new(persist, must_pass)
            },
        );
    }

    /// Carry directed request ownership through the normal canonical chain.
    pub(super) fn enqueue_message_acceptance(
        &mut self,
        event: Event,
        pending: super::message_acceptance::PendingMessageAcceptance,
    ) {
        let persist = true;
        let must_pass = true;
        self.enqueue_publish_inner(
            Some(super::harness_connection_id()),
            event,
            EnqueuePublishOptions {
                admission: Some(pending.admission.clone()),
                message_acceptance: Some(Box::new(pending)),
                ..EnqueuePublishOptions::new(persist, must_pass)
            },
        );
    }

    /// Reserve only final peer outcomes, never a background placeholder.
    /// The protected winner survives interception; teardown may register its
    /// disconnect batch but must leave settlement to that winner's commit.
    fn claim_peer_terminal(&mut self, event: &Event) -> bool {
        let id = match event {
            Event::ProviderToolResult(result)
                if result.kind == tau_proto::ToolResultKind::Final =>
            {
                &result.call_id
            }
            Event::ProviderToolError(error) => &error.call_id,
            Event::ToolCancelled(cancel) => &cancel.call_id,
            _ => return true,
        };
        let runtime = &mut self.tool_routing.tool_runtime;
        if !runtime.peer_internal_tool_agents.contains_key(id)
            && !runtime.peer_tool_requests.contains(id)
        {
            return true;
        }
        if !runtime.claimed_peer_terminals.insert(id.clone()) {
            return false;
        }
        // A private media child may still have verification in flight.
        runtime.images.cancel(id);
        true
    }

    /// Common enqueue implementation with optional private acceptance
    /// correlation.
    fn enqueue_publish_inner(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        mut event: Event,
        options: EnqueuePublishOptions,
    ) {
        if !self.claim_peer_terminal(&event) {
            return;
        }
        self.stamp_exec_terminal_parent(&mut event);
        let EnqueuePublishOptions {
            metadata_requester,
            derived_agent_observation,
            report_route,
            exec,
            reload,
            ui_interaction,
            persist,
            must_pass,
            sync_head_for,
            admission,
            prompt_acceptance,
            debug_sensitivity,
            mut start_owner,
            message_acceptance,
            received_at,
            tool_cancellation_expiry,
        } = options;
        if start_owner.is_none() {
            start_owner = self.start_phase_owner_for_event(&event);
        }
        let extension = source.and_then(|source_id| self.extensions.entries.get(source_id));
        let activation_reservation = extension
            .filter(|entry| entry.state != path_crate_extension::ExtensionState::Ready)
            .and_then(|_| {
                let declaration_family = match event {
                    Event::ProviderModelsDeclared(_) => ActivationDeclarationFamily::ProviderModels,
                    Event::ToolRegistrationDeclared(_) | Event::ToolUnregistrationDeclared(_) => {
                        ActivationDeclarationFamily::ToolLifecycle
                    }
                    Event::ActionSchemaDeclared(_) => ActivationDeclarationFamily::ActionSchema,
                    Event::ExtPromptFragmentPublish(_) => {
                        ActivationDeclarationFamily::PromptFragment
                    }
                    Event::ExtensionSessionContextProviderRegister(_)
                    | Event::ExtensionSessionDiscoverySnapshotDeclared(_) => {
                        ActivationDeclarationFamily::SessionDiscovery
                    }
                    Event::ExtensionContextProviderRegister(_)
                    | Event::ExtensionAgentDiscoverySnapshotDeclared(_)
                    | Event::ExtAgentContextPublish(_) => ActivationDeclarationFamily::AgentContext,
                    _ => return None,
                };
                Some(ActivationReservation {
                    encoded_bytes: Self::encoded_emit_size(&event, persist),
                    persist,
                    declaration_family,
                })
            });
        let ui_source = source.filter(|source| self.is_attached_socket_ui(source));
        let publisher = if let Some(entry) = extension {
            Some(tau_proto::EventPublisher::Extension {
                name: entry.name.clone(),
                instance_id: entry.instance_id,
                connection_id: entry.connection_id.clone(),
            })
        } else if let Some(source) = ui_source {
            Some(tau_proto::EventPublisher::Ui {
                connection_id: source.clone(),
            })
        } else if source.is_none() || source == Some(super::harness_connection_id()) {
            Some(tau_proto::EventPublisher::Harness)
        } else {
            None
        };
        let received_at = received_at.unwrap_or_else(|| {
            PublicationReceipt::Live(
                admission
                    .as_ref()
                    .map_or_else(Instant::now, |admission| admission.received_at),
            )
        });
        let received_at = match received_at {
            PublicationReceipt::Live(receipt) => Some(receipt),
            PublicationReceipt::Recovered => None,
        };
        let peer_context = PeerPublicationContext {
            metadata_requester,
            derived_agent_observation,
            report_route,
            retrying_start: false,
            start_guard: match &event {
                Event::ToolStarted(start)
                    if start
                        .model_visible_name
                        .as_ref()
                        .is_some_and(|n| n.as_str() == "message")
                        && self
                            .tool_routing
                            .registry
                            .resolve_provider(start.tool_name.as_str())
                            .is_some_and(|p| p.tool.is_direct_message_backing()) =>
                {
                    Some(StartGuard::Direct(Arc::new(start.clone())))
                }
                Event::ToolStarted(start) if exec.is_none() => Some(StartGuard::Ordinary(
                    Arc::new((start.call_id.clone(), start.originator.clone())),
                )),
                _ => None,
            },
            exec,
            reload,
            tool_cancellation_expiry,
            received_at,
            recorded_at: None,
            message_acceptance,
            publisher,
            suppress_debug: self.suppress_event_debug(&event, sync_head_for.as_ref()),
            extension: extension.map(|entry| AuthenticatedExtensionPublication {
                publisher: entry.name.clone(),
                source: entry.connection_id.clone(),
                kind: entry.kind.clone(),
                capabilities: entry.peer_capabilities.clone(),
                instance_id: entry.instance_id,
                admission: admission.unwrap_or_else(|| ExtensionFrameAdmission {
                    received_at: received_at.unwrap_or_else(Instant::now),
                    session_id: self.session_runtime.current_session_id.clone(),
                    session_generation: self.session_runtime.current_session_generation,
                }),
                activation_reservation,
                provider_terminal_prompt_owner: match &event {
                    Event::ProviderResponseFinishedReported(response) => {
                        Some(&response.agent_prompt_id)
                    }
                    Event::ProviderAttemptFailedReported(failed) => Some(&failed.agent_prompt_id),
                    _ => None,
                }
                .filter(|prompt| {
                    self.provider_runtime.pending_prompts.get(*prompt) == Some(&entry.connection_id)
                })
                .and_then(|prompt| {
                    self.agent_id_for_prompt(prompt)
                        // Only checkpoint-governed inference owns the stale-source
                        // exception in SPEC-provider-execution-reports-and-canonical-facts.
                        .filter(|cid| {
                            self.agent_runtime
                                .agent_registry
                                .agents
                                .get(cid)
                                .and_then(|agent| agent.identity.agent_id.as_deref())
                                .and_then(|id| self.session_runtime.agent_store.agent(id))
                                .is_some_and(|tree| {
                                    tree.marked_inference_checkpoint(prompt).is_some()
                                })
                        })
                        .map(|cid| (cid, prompt.clone()))
                }),
            }),
            debug_sensitivity,
        };
        let mut source = PublicationSource {
            ui_interaction,
            connection_id: source.cloned(),
            peer_context,
            prompt_acceptance,
            start_owner,
        };
        if let Some(timing) = source.prompt_acceptance.as_mut() {
            timing.finish_setup();
        }
        // Committing a resumed report can publish a new quota snapshot inline
        // while an older snapshot (e.g. a disconnect clear) is still queued.
        let publication = &mut self.runtime_io.publication;
        if publication.pending_intercept.is_some()
            || matches!(&event, Event::HarnessProviderQuotaChanged(changed) if
            publication.deferred.iter().any(|deferred| {
                matches!(&deferred.event, Event::HarnessProviderQuotaChanged(earlier)
                    if earlier.provider == changed.provider)
            }))
        {
            if let Some(timing) = source.prompt_acceptance.as_mut() {
                timing.begin_interception_wait();
            }
            publication.deferred.push_back(DeferredPublish {
                source,
                event,
                persist,
                must_pass,
                sync_head_for,
            });
            return;
        }
        self.dispatch_publish_step(source, event, persist, must_pass, sync_head_for, None);
    }

    /// Return the encoded input-envelope size charged for one emitted event.
    pub(super) fn encoded_emit_size(event: &Event, persist: bool) -> usize {
        let mut encoded = Vec::new();
        ciborium::into_writer(
            &tau_proto::HarnessInputMessage::emit_with_persist(event.clone(), persist),
            &mut encoded,
        )
        .expect("an admitted event remains encodable");
        encoded.len()
    }

    /// Shutdown can commit while a launch waits for interception or commit.
    /// Leave durable owners for restart instead of failing the prompt or
    /// starting more work while draining the queue.
    pub(super) fn discard_launch_after_agent_shutdown(
        &mut self,
        event: &Event,
        peer: &PeerPublicationContext,
        sync: Option<&ConversationHeadSync>,
    ) -> bool {
        let Some(sync) = sync.filter(|_| self.agent_shutdown_requested()) else {
            return false;
        };
        if let Some(authority) = sync.prompt_dispatch() {
            self.dispose_prompt_dispatch_bookkeeping(&authority.started.agent_prompt_id);
            return true;
        }
        // Peer requests and their starts are unsynchronized. Exec has its
        // own launch and settlement protocol.
        peer.exec.is_none() && matches!(event, Event::ToolRequest(_) | Event::ToolStarted(_))
    }

    /// One step through the interception chain for a single publish.
    ///
    /// `cursor` is `None` on the first dispatch and `Some` on subsequent steps
    /// so lookup advances strictly past the interceptor that just replied.
    /// Exact registrations are considered before prefix registrations; once
    /// exact registrations are exhausted, prefix lookup starts with an
    /// independent full-registration cursor. If a matching interceptor is
    /// found and the request is delivered, the publish parks in
    /// `pending_intercept` waiting for its reply. If delivery fails, that
    /// interceptor is removed/skipped and the chain continues. If no
    /// further interceptor matches, the event commits.
    fn dispatch_publish_step(
        &mut self,
        mut source: PublicationSource,
        mut event: Event,
        persist: bool,
        must_pass: bool,
        mut sync_head_for: Option<ConversationHeadSync>,
        mut cursor: Option<InterceptorCursor>,
    ) {
        if self.discard_launch_after_agent_shutdown(
            &event,
            &source.peer_context,
            sync_head_for.as_ref(),
        ) {
            return;
        }
        if self.discard_stale_challenge_steer(sync_head_for.as_ref()) {
            return;
        }
        if cursor.is_none()
            && let Event::AgentInitializationContextSet(context) = &event
            && !self.discovery_install_is_current(context)
        {
            return;
        }
        if cursor.is_none()
            && let Some(sync) = sync_head_for.as_ref()
            && let Some(authority) = sync.prompt_dispatch()
            && self.prompt_dispatch_runtime_matches(
                sync,
                authority,
                sync.prompt_dispatch_phase() == Some(PromptDispatchPhase::Delivery),
            )
        {
            if !self.agent_context_ready_for(&sync.cid) {
                let agent_id = authority.started.agent_id.clone();
                let previous = self
                    .prompt_coordination
                    .context_discovery
                    .parked_prompts
                    .insert(
                        agent_id,
                        DeferredPublish {
                            source,
                            event,
                            persist,
                            must_pass,
                            sync_head_for,
                        },
                    );
                assert!(
                    previous.is_none(),
                    "one live continuation owns each undelivered prompt"
                );
                return;
            }
            let refreshed = match sync_head_for
                .as_mut()
                .and_then(|sync| sync.continuation.as_mut())
            {
                Some(PostCommitContinuation::PromptMaterialization(continuation)) => self
                    .refresh_undelivered_prompt_discovery(
                        Arc::make_mut(&mut continuation.prompt),
                        &mut continuation.authority.discovery_render,
                    ),
                Some(PostCommitContinuation::PromptDelivery(authority)) => {
                    if let Event::AgentPromptCreated(prompt) = &mut event {
                        self.refresh_undelivered_prompt_discovery(
                            prompt,
                            &mut authority.discovery_render,
                        )
                    } else {
                        Ok(())
                    }
                }
                _ => Ok(()),
            };
            if let Err(error) = refreshed {
                self.fail_prompt_dispatch_continuation(sync_head_for.as_ref(), &error);
                return;
            }
        }
        loop {
            let Some(interceptor_match) = self
                .runtime_io
                .publication
                .interceptors
                .next_for(&event, cursor.as_ref())
            else {
                DeferredPublish {
                    source,
                    event,
                    persist,
                    must_pass,
                    sync_head_for,
                }
                .finish_interception(self);
                return;
            };
            let interceptor = interceptor_match.registration;
            if !self
                .runtime_io
                .bus
                .can_decode_event(&interceptor.connection_id, &event)
                || self
                    .runtime_io
                    .publication
                    .suspended_interceptor_connections
                    .contains(&interceptor.connection_id)
            {
                cursor = Some(InterceptorCursor {
                    set: interceptor_match.set,
                    registration: interceptor,
                });
                continue;
            }
            tracing::debug!(
                target: "tau_harness::interception",
                event = %event.name(),
                priority = interceptor.priority.get(),
                component = %interceptor.component_name,
                connection_id = %interceptor.connection_id,
                "intercepting event emission"
            );
            let conn_id = interceptor.connection_id.to_owned();
            // Interceptors see transcript-only prompt facts and the same
            // media-free immutable history as generic subscribers. Keep the
            // authoritative event parked for persistence and provider dispatch.
            let intercepted = match &event {
                Event::AgentPromptCreated(_)
                | Event::AgentCompacted(_)
                | Event::AgentPromptSubmitted(_)
                | Event::AgentPromptSteered(_)
                | Event::ExtInternalPromptSubmitRequest(_) => {
                    super::event_without_provider_image_bytes(&event)
                }
                _ => event.clone(),
            };
            let report = self.runtime_io.bus.send_to(
                &conn_id,
                None,
                HarnessOutputMessage::InterceptRequest(InterceptRequest {
                    event: Box::new(intercepted),
                    persist,
                }),
            );
            let delivered = report
                .as_ref()
                .is_ok_and(|report| report.delivered_to.iter().any(|id| id == &conn_id));
            if delivered {
                if let Some(timing) = source.prompt_acceptance.as_mut() {
                    timing.begin_interception_wait();
                }
                self.runtime_io.publication.pending_intercept = Some(PendingIntercept {
                    conn_id: conn_id.clone(),
                    event,
                    persist,
                    source,
                    must_pass,
                    sync_head_for,
                    cursor: InterceptorCursor {
                        set: interceptor_match.set,
                        registration: interceptor,
                    },
                });
                return;
            }
            tracing::warn!(
                target: "tau_harness::interception",
                event = %event.name(),
                connection_id = %conn_id,
                error = ?report.err(),
                "interceptor request delivery failed; skipping interceptor"
            );
            self.runtime_io
                .publication
                .interceptors
                .remove_connection(&conn_id);
            cursor = Some(InterceptorCursor {
                set: interceptor_match.set,
                registration: interceptor,
            });
        }
    }

    /// Wake only retained live continuations; never reconstruct replayed
    /// owners.
    pub(super) fn resume_discovery_dispatches(&mut self, agent_id: &tau_proto::AgentId) {
        if self
            .prompt_coordination
            .context_discovery
            .pending_agents
            .contains_key(agent_id)
        {
            return;
        }
        if let Some(parked) = self
            .prompt_coordination
            .context_discovery
            .parked_prompts
            .remove(agent_id)
        {
            let DeferredPublish {
                source,
                event,
                persist,
                must_pass,
                sync_head_for,
            } = parked;
            if self.runtime_io.publication.pending_intercept.is_some() {
                self.runtime_io
                    .publication
                    .deferred
                    .push_back(DeferredPublish {
                        source,
                        event,
                        persist,
                        must_pass,
                        sync_head_for,
                    });
            } else {
                self.dispatch_publish_step(source, event, persist, must_pass, sync_head_for, None);
            }
        }
        self.resume_parked_materialization(agent_id);
    }

    /// Revalidate a frozen checkpoint when either discovery or turn pacing
    /// wakes it.
    pub(super) fn resume_parked_materialization(&mut self, agent_id: &tau_proto::AgentId) {
        if let Some(parked) = self
            .prompt_coordination
            .context_discovery
            .parked_materializations
            .remove(agent_id)
        {
            let current = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&parked.cid)
                .is_some_and(|agent| {
                    agent.identity.runtime_incarnation == parked.runtime_incarnation
                        && agent.identity.agent_id.as_ref() == Some(agent_id)
                        && agent.dispatch.pending_cancel.is_none()
                        && match &agent.dispatch.activation_dispatch {
                            path_crate_agent::ActivationDispatchState::DispatchUncertain {
                                agent_prompt_id,
                                ..
                            } => agent_prompt_id == &parked.prompt_id,
                            path_crate_agent::ActivationDispatchState::Running {
                                active_attempt_id: compact_prompt_id,
                                ..
                            } => compact_prompt_id == &parked.prompt_id,
                            _ => false,
                        }
                });
            if current {
                self.send_prompt_to_agent_for_with_timing(&parked.cid, parked.timing);
            }
        }
    }

    /// Resolve a parked interception with the extension's reply.
    /// Advances the chain (next interceptor, or commit), then drains publishes
    /// that arrived while waiting until completion or a downstream failure.
    ///
    /// # Errors
    ///
    /// Returns an error when committing the resolved publish or a deferred
    /// publish triggers a fatal extension-activation failure.
    pub(crate) fn handle_intercept_reply(
        &mut self,
        conn_id: &tau_proto::ConnectionId,
        reply: InterceptReply,
    ) -> Result<(), crate::HarnessError> {
        if self
            .runtime_io
            .publication
            .suspended_interceptor_connections
            .remove(conn_id)
        {
            tracing::warn!(
                target: "tau_harness::interception",
                connection_id = %conn_id,
                "consuming stale reply for destructively canceled intercept request"
            );
            return Ok(());
        }
        let Some(pending) = self.runtime_io.publication.pending_intercept.take() else {
            tracing::warn!(
                target: "tau_harness::interception",
                connection_id = %conn_id,
                "InterceptReply received without a pending intercept; ignoring",
            );
            return Ok(());
        };
        if pending.conn_id != *conn_id {
            tracing::warn!(
                target: "tau_harness::interception",
                connection_id = %conn_id,
                expected = %pending.conn_id,
                "InterceptReply from unexpected connection; ignoring and \
                 continuing to wait",
            );
            // Restore — we're still waiting on the original responder.
            self.runtime_io.publication.pending_intercept = Some(pending);
            return Ok(());
        }
        let retained_before_reply = self
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let provider_terminal_owner = pending
            .provider_terminal_owner()
            .map(|(cid, _)| cid.clone());
        self.advance_pending_intercept(pending, reply.action);
        self.take_pending_publish_error()?;
        self.drain_deferred_publishes();
        self.take_pending_publish_error()?;
        self.drain_publish_idle_dispatches();
        if let Some(cid) = provider_terminal_owner {
            self.apply_pending_cancel_for_agent(&cid);
        }
        self.try_publish_ready_uncertain_supersessions();
        for cid in retained_before_reply {
            self.retry_pending_agent_publish_completion(&cid);
        }
        Ok(())
    }

    /// Resolve a pending intercept whose responder disconnected.
    /// Defaults to `Pass(None)` so the original event still flows —
    /// extensions cannot wedge the harness by going away mid-reply.
    pub(crate) fn fail_pending_intercept_for_disconnect(
        &mut self,
        conn_id: &tau_proto::ConnectionId,
    ) {
        let Some(pending) = self.runtime_io.publication.pending_intercept.take() else {
            return;
        };
        if pending.conn_id != *conn_id {
            self.runtime_io.publication.pending_intercept = Some(pending);
            return;
        }
        tracing::warn!(
            target: "tau_harness::interception",
            connection_id = %conn_id,
            "interceptor disconnected mid-reply; treating as Pass(None)",
        );
        let retained_before_reply = self
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let provider_terminal_owner = pending
            .provider_terminal_owner()
            .map(|(cid, _)| cid.clone());
        self.advance_pending_intercept(pending, InterceptAction::Pass(None));
        if self.runtime_io.publication.pending_error.is_none() {
            self.drain_deferred_publishes();
            self.drain_publish_idle_dispatches();
            if let Some(cid) = provider_terminal_owner {
                self.apply_pending_cancel_for_agent(&cid);
            }
            self.try_publish_ready_uncertain_supersessions();
            for cid in retained_before_reply {
                self.retry_pending_agent_publish_completion(&cid);
            }
        }
    }

    /// Keep the admitted route after applying any Blob grant downgrade.
    /// Direct and exec starts retain their own exact-match checks at commit.
    fn restore_ordinary_start_route(
        &self,
        peer: &PeerPublicationContext,
        original: &Event,
        mut replacement: Event,
    ) -> Option<Event> {
        if matches!(peer.start_guard, Some(StartGuard::Ordinary(_))) {
            // Reject attempts to select a direct backing before restoring
            // the name would hide the invalid replacement.
            if !self.direct_start_current(peer, &replacement) {
                return None;
            }
            if let (Event::ToolStarted(start), Event::ToolStarted(edited)) =
                (original, &mut replacement)
            {
                edited.call_id.clone_from(&start.call_id);
                edited.agent_id.clone_from(&start.agent_id);
                edited.tool_name.clone_from(&start.tool_name);
                edited
                    .model_visible_name
                    .clone_from(&start.model_visible_name);
                edited.originator.clone_from(&start.originator);
            }
        }
        Some(replacement)
    }

    /// Apply an [`InterceptAction`] to a pending intercept and drive
    /// the next chain step (or commit, or drop).
    pub(super) fn advance_pending_intercept(
        &mut self,
        pending: PendingIntercept,
        action: InterceptAction,
    ) {
        let PendingIntercept {
            conn_id: _,
            event: original_event,
            persist,
            mut source,
            must_pass,
            sync_head_for,
            cursor,
        } = pending;
        if let Some(timing) = source.prompt_acceptance.as_mut() {
            timing.end_interception_wait();
        }

        let event_name = original_event.name();
        let passive_context_append = match &original_event {
            Event::AgentPassiveContextAppended(appended) => Some(appended.clone()),
            _ => None,
        };
        let next_event = match action {
            InterceptAction::Pass(None) => Some(original_event),
            InterceptAction::Pass(Some(boxed)) => {
                let mut new_event = *boxed;
                if new_event.name() != event_name {
                    tracing::warn!(
                        target: "tau_harness::interception",
                        original = %event_name,
                        replacement = %new_event.name(),
                        "interceptor returned a different event type; \
                         falling back to the original",
                    );
                    if source.start_owner.is_some()
                        && !matches!(original_event, Event::AgentStartFailed(_))
                    {
                        None
                    } else {
                        Some(original_event)
                    }
                } else if let Err(reason) =
                    tau_proto::ToolReportView::validate_report_capture(&new_event)
                {
                    tracing::warn!(
                        reason,
                        "invalid replacement tool report; retaining original"
                    );
                    Some(original_event)
                } else if mandatory_harness_notice_was_modified(&original_event, &new_event) {
                    tracing::warn!(
                        target: "tau_harness::interception",
                        event = %event_name,
                        "interceptor tried to modify a mandatory harness.notice; \
                         publishing original instead",
                    );
                    Some(original_event)
                } else {
                    sanitize_harness_notice_replacement(&original_event, &mut new_event);
                    preserve_agent_metadata_mutation_id(&original_event, &mut new_event);
                    preserve_tool_start_authority(&original_event, &mut new_event);
                    preserve_internal_prompt_content(&original_event, &mut new_event);
                    // Only the original notice can discharge the reset receipt.
                    let changed_reset = sync_head_for.as_ref().is_some_and(|sync| {
                        matches!(sync.continuation, Some(PostCommitContinuation::ExecReset))
                    }) && original_event != new_event;
                    if changed_reset
                        || protected_prompt_fields_were_modified(&original_event, &new_event)
                    {
                        tracing::warn!(
                            target: "tau_harness::interception",
                            event = %event_name,
                            "interceptor tried to modify protected prompt fields; \
                             publishing original instead",
                        );
                        if source.start_owner.is_some()
                            && !matches!(original_event, Event::AgentStartFailed(_))
                        {
                            None
                        } else {
                            Some(original_event)
                        }
                    } else if immutable_protected_fact_was_modified(&original_event, &new_event)
                        || (source.peer_context.tool_cancellation_expiry
                            && original_event != new_event)
                        || (must_pass
                            && matches!(original_event, Event::UiCancelPrompt(_))
                            && original_event != new_event)
                    {
                        tracing::warn!(
                            target: "tau_harness::interception",
                            event = %event_name,
                            "interceptor tried to modify an immutable protected fact; \
                             publishing original instead",
                        );
                        if source.start_owner.is_some()
                            && !matches!(original_event, Event::AgentStartFailed(_))
                        {
                            None
                        } else {
                            Some(original_event)
                        }
                    } else if invalid_tool_request_replacement(&new_event) {
                        tracing::warn!(
                            target: "tau_harness::interception",
                            event = %event_name,
                            "interceptor returned a tool request with an empty call id; \
                             publishing original instead",
                        );
                        Some(original_event)
                    } else if let Err(error) =
                        self.validate_agent_metadata_interceptor_replacement(&new_event)
                    {
                        tracing::warn!(
                            target: "tau_harness::interception",
                            event = %event_name,
                            %error,
                            "interceptor returned invalid agent metadata; \
                             publishing original instead",
                        );
                        Some(original_event)
                    } else if resize_extension_prompt_span(&original_event, &mut new_event).is_err()
                    {
                        tracing::warn!(
                            target: "tau_harness::interception",
                            event = %event_name,
                            "rewritten extension prompt exceeds span limit; publishing original instead",
                        );
                        Some(original_event)
                    } else {
                        self.restore_ordinary_start_route(
                            &source.peer_context,
                            &original_event,
                            new_event,
                        )
                    }
                }
            }
            InterceptAction::Drop => {
                if source.start_owner.is_some()
                    && !matches!(original_event, Event::AgentStartFailed(_))
                {
                    None
                } else if Harness::pending_external_receive_message_id(&original_event).is_some_and(
                    |id| {
                        self.peer_messaging
                            .pending_external_receive_acks
                            .contains_key(id)
                    },
                ) {
                    self.fail_pending_external_receive(
                        &original_event,
                        "peer receive projection was rejected by interception",
                        tau_proto::ExternalAgentMessageFailure::Rejected,
                    );
                    None
                } else {
                    let must_pass_default = event_is_effectively_must_pass(&original_event, false);
                    if source.peer_context.tool_cancellation_expiry {
                        tracing::warn!(
                            target: "tau_harness::interception",
                            event = %event_name,
                            "interceptor tried to drop a scheduled cancellation; publishing original instead",
                        );
                        Some(original_event)
                    } else if event_is_effectively_must_pass(&original_event, must_pass) {
                        tracing::warn!(
                            target: "tau_harness::interception",
                            event = %event_name,
                            must_pass_caller = must_pass,
                            must_pass_default = must_pass_default,
                            "interceptor tried to Drop a must-pass event; \
                             publishing original instead",
                        );
                        Some(original_event)
                    } else {
                        tracing::debug!(
                            target: "tau_harness::interception",
                            event = %event_name,
                            "interceptor dropped event",
                        );
                        None
                    }
                }
            }
        };

        let Some(event) = next_event else {
            self.reject_invalid_start(&source.peer_context);
            if let Some(pending) = source.peer_context.message_acceptance.as_deref() {
                self.finish_message_acceptance(
                    pending,
                    tau_proto::MessageAcceptanceOutcome::Rejected {
                        reason: "canonical message publication was discarded before commit"
                            .to_owned(),
                    },
                );
            }
            if let Some(appended) = passive_context_append.as_ref() {
                self.passive_context_append_result(
                    appended,
                    tau_proto::PassiveContextAppendOutcome::Failed {
                        reason: "passive context append rejected by interception".to_owned(),
                    },
                );
            }
            self.discard_peer_activation_reservation(&source.peer_context);
            if let Some(owner) = source.ui_interaction.take() {
                self.reject_ui_interaction(
                    *owner,
                    "visible UI interaction publication was rejected",
                );
            }
            if let Some(owner) = source.start_owner.take() {
                self.reject_start_phase(owner, tau_proto::AgentStartFailure::InterceptionDropped);
            }
            return;
        };

        self.dispatch_publish_step(
            source,
            event,
            persist,
            must_pass,
            sync_head_for,
            Some(cursor),
        );
    }

    /// Drain `deferred_publishes` until either it's empty or one of
    /// them parks a new intercept.
    pub(super) fn drain_deferred_publishes(&mut self) {
        while self.runtime_io.publication.pending_intercept.is_none() {
            let Some(deferred) = self.runtime_io.publication.deferred.pop_front() else {
                break;
            };
            let DeferredPublish {
                mut source,
                event,
                persist,
                must_pass,
                sync_head_for,
            } = deferred;
            if let Some(timing) = source.prompt_acceptance.as_mut() {
                timing.end_interception_wait();
            }
            self.dispatch_publish_step(source, event, persist, must_pass, sync_head_for, None);
        }
    }

    /// Dispatch selected branch obligations only after publication becomes
    /// idle.
    ///
    /// Dormant sibling obligations remain queued. Not-ready agents, blocked
    /// ownership, and checkpoint ownership remain queued without consumption,
    /// while runnable obligations for other agents continue in the same bounded
    /// scan.
    /// A committed activation remains queued until its checkpoint or standalone
    /// start commits and acknowledges every covered selected-branch watermark;
    /// a rejected successor therefore remains retryable.
    pub(crate) fn drain_publish_idle_dispatches(&mut self) {
        self.resolve_retained_start(Instant::now());
        self.drain_retry_ready_discovery_installs();
        self.drain_publish_idle_dispatches_for(None);
    }

    pub(super) fn drain_capacity_rejected_idle_dispatches(&mut self, agents: &HashSet<AgentId>) {
        self.drain_publish_idle_dispatches_for(Some(agents));
    }

    /// Normal rechecks cannot spend a capacity-blocked agent's next prompt id.
    fn dispatch_scan_allows(
        &self,
        cid: &AgentId,
        capacity_ready: Option<&HashSet<AgentId>>,
    ) -> bool {
        capacity_ready.map_or_else(
            || {
                !self
                    .runtime_io
                    .publication
                    .capacity_rejected_activations
                    .contains_key(cid)
            },
            |allowed| allowed.contains(cid),
        )
    }

    fn drain_publish_idle_dispatches_for(&mut self, allowed: Option<&HashSet<AgentId>>) {
        let mut spent_capacity = HashSet::new();
        let mut attempted = Vec::new();
        let mut render_failed_agents = HashSet::new();
        // An interceptor reply can commit a shutdown result and still drain
        // already admitted input. Leave its activation for cold restore.
        while !self.agent_shutdown_requested() && self.publish_chain_is_idle() {
            for index in 0..self.runtime_io.publication.idle_dispatches.len() {
                if !self.dispatch_scan_allows(
                    &self.runtime_io.publication.idle_dispatches[index].cid,
                    allowed,
                ) {
                    continue;
                }
                let entry = &self.runtime_io.publication.idle_dispatches[index];
                if let DeferredActivationObligation::OccurrenceAwaitingNode(source_seq) =
                    entry.obligation
                {
                    let cid = entry.cid.clone();
                    let materialized = self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .get(&cid)
                        .and_then(|agent| agent.identity.agent_id.as_deref())
                        .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
                        .and_then(|tree| {
                            tree.node_for_durable_event_seq(source_seq)
                                .and_then(|node_id| {
                                    tree.node(node_id).map(|node| (node_id, node.parent_id))
                                })
                        });
                    let Some((node_id, parent_id)) = materialized else {
                        continue;
                    };
                    self.runtime_io.publication.idle_dispatches[index].obligation =
                        DeferredActivationObligation::SelectedOccurrence {
                            seq: source_seq,
                            through: tau_proto::AgentHead::Node(node_id),
                            cut: parent_id
                                .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                        };
                }
            }
            let Some(index) = self
                .runtime_io
                .publication
                .idle_dispatches
                .iter()
                .enumerate()
                .find_map(|(index, deferred)| {
                    if !self.dispatch_scan_allows(&deferred.cid, allowed) {
                        return None;
                    }
                    if spent_capacity.contains(&deferred.cid) {
                        return None;
                    }
                    if render_failed_agents.contains(&deferred.cid) {
                        return None;
                    }
                    if attempted
                        .iter()
                        .any(|prior| Self::same_deferred_prompt_dispatch(prior, deferred))
                    {
                        return None;
                    }
                    self.deferred_prompt_dispatch_is_actionable(deferred)
                        .then_some(index)
                })
            else {
                break;
            };
            let deferred = self.runtime_io.publication.idle_dispatches[index].clone();
            let cid = deferred.cid.clone();
            if !self.agent_runtime.agent_registry.agents.contains_key(&cid) {
                self.runtime_io.publication.idle_dispatches.remove(index);
                continue;
            }
            if matches!(
                deferred.obligation,
                DeferredActivationObligation::DelegateReceipt { .. }
            ) && self.settle_dormant_delegate_receipt(&cid)
            {
                continue;
            }
            let before = self.selected_head_for_agent(&cid);
            if self.refresh_discovery_if_due(&cid) {
                attempted.push(deferred);
                continue;
            }
            if self.deliver_exec_reset_for_activation(&cid)
                || self.deliver_discovery_for_activation(&cid)
            {
                if self.selected_head_for_agent(&cid) == before {
                    attempted.push(deferred);
                }
                continue;
            }
            if !deferred.obligation.is_committed() {
                self.runtime_io.publication.idle_dispatches.remove(index);
            }
            // A delegate receipt retains an answer through provider admission,
            // but continues the same turn just like OrdinaryPublishIdle. It
            // does not start a fresh before-inference compaction boundary.
            let fresh_activation = deferred.obligation.is_committed()
                && !matches!(
                    deferred.obligation,
                    DeferredActivationObligation::DelegateReceipt { .. }
                );
            if fresh_activation && !self.validate_prompt_render_for_dispatch(&cid) {
                render_failed_agents.insert(cid);
                continue;
            }
            if allowed.is_some() {
                spent_capacity.insert(cid.clone());
            }
            if fresh_activation {
                use super::provider_closed_boundary::BoundaryOutcome;
                match self.arbitrate_inference_boundary(&cid, deferred.activation_through()) {
                    BoundaryOutcome::Ordinary | BoundaryOutcome::NoRequest => {}
                    BoundaryOutcome::TerminalCommitted => {
                        spent_capacity.remove(&cid);
                        continue;
                    }
                    BoundaryOutcome::Blocked(_)
                    | BoundaryOutcome::StartSubmitted
                    | BoundaryOutcome::TerminalPending => {
                        attempted.push(deferred);
                        continue;
                    }
                }
            }
            self.checkpoint_or_send_prompt(&cid, deferred.activation_cut());
            if deferred.obligation.is_committed()
                && self
                    .runtime_io
                    .publication
                    .idle_dispatches
                    .iter()
                    .any(|queued| Self::same_deferred_prompt_dispatch(queued, &deferred))
            {
                attempted.push(deferred);
            }
        }
    }
}

#[cfg(test)]
mod tests;
