//! Owns inter-agent message activation and selected-branch wake bookkeeping.
//!
//! Durable fact publication and external receive commit continuations remain
//! with the publication coordinator.

use super::selected_branch_wake_view::{SelectedBranchWakeProbe, SelectedBranchWakeView};
use super::start_coordinator::StartPhase;
use super::*;

/// Runtime-only authentication, delivery, and fair routing state for
/// cooperative inter-harness peers and exact-session local CLI callers.
///
/// Socket admission follows connection lifetime. Callback capabilities,
/// receive acknowledgements, rate admission, auto-start tracking, I/O
/// cancellation, and fairness belong to the active session generation. Final
/// shutdown first invalidates callback authority, then resolves parked receive
/// acknowledgements, signals and drains I/O handles, and resets rate and
/// fairness state. Connection teardown removes socket admission and inbound
/// handles. Durable receive publication remains with the publication
/// coordinator, and this state has no independent drop side effects.
#[derive(Default)]
pub(super) struct PeerMessagingState {
    /// Live content-free discovery and consent callbacks.
    pub(super) probes: super::peer_access::PendingProbes,
    /// Throttle process-local operator notices when selected assignments are
    /// inactive.
    pub(super) last_inactive_notice: Option<std::time::Instant>,
    /// Fresh per-process endpoint binding, absent until first peer selection.
    pub(super) lane_binding: std::sync::OnceLock<tau_proto::ObservationId>,
    /// Body and authority stay local until a content-free selection succeeds.
    pub(super) selecting: HashMap<tau_proto::ObservationId, super::peer_send::Selection>,
    /// Pending canonical-main operations, each bound to its exact live tool
    /// call.
    pub(super) consent_controls: Vec<super::peer_consent_control::Pending>,
    /// Live tool continuations for committed review decisions; never replayed.
    pub(super) reviews:
        HashMap<tau_proto::PeerMessageReviewReference, super::peer_review::PendingReview>,
    /// One request per CLI socket, with its pinned session generation.
    pub(super) cli_connections: HashMap<tau_proto::ConnectionId, SessionGeneration>,
    /// Single-use local reply capabilities, never restored from journals.
    pub(super) cli_replies: HashMap<String, super::cli_messaging::CliReplyEndpoint>,
    /// Socket clients authenticated for the external-message RPC.
    pub(super) external_message_peers: HashSet<tau_proto::ConnectionId>,
    /// Negotiated protocol revision for each authenticated external-message
    /// peer.
    pub(super) external_message_peer_versions:
        HashMap<tau_proto::ConnectionId, tau_proto::ProtocolVersion>,
    /// Outbound messages awaiting callback authentication by logical message
    /// id.
    pub(super) pending_external_message_auth:
        HashMap<tau_proto::AgentMessageId, PendingExternalAgentMessageAuth>,
    /// Remote acknowledgements retained until their durable receive commits.
    pub(super) pending_external_receive_acks:
        HashMap<tau_proto::AgentMessageId, PendingExternalReceiveAck>,
    /// Rolling accepted-input timestamps for each concrete peer endpoint.
    pub(super) peer_input_rate: HashMap<tau_proto::AgentId, VecDeque<std::time::Instant>>,
    /// Weak cancellation handles for outbound peer I/O in the active session.
    pub(super) peer_io_cancellations: Vec<std::sync::Weak<path_std_sync::atomic::AtomicBool>>,
    /// Inbound callback cancellation handles grouped by owning socket.
    pub(super) inbound_peer_io_cancellations:
        HashMap<tau_proto::ConnectionId, Vec<std::sync::Weak<path_std_sync::atomic::AtomicBool>>>,
}

pub(crate) const EXTERNAL_AGENT_MESSAGE_CLIENT_NAME: &str = "tau-external-agent-message";

/// The live tool attempt whose authority a connected sender confirms.
#[derive(Clone, Debug)]
pub(crate) struct ActivePeerSend {
    pub(super) sender_incarnation: u64,
    pub(super) selection: super::Submission,
    pub(super) conversation: AgentId,
    pub(super) call: ToolCallId,
    pub(super) generation: SessionGeneration,
    pub(super) release: Option<tau_proto::PeerMessageReviewReference>,
}

#[derive(Clone, Debug)]
pub(crate) struct PendingExternalAgentMessageAuth {
    /// Exact connected selection bound to the callback on wire operations.
    pub(crate) pin: Option<Box<ActivePeerSend>>,
    /// Exact source advice bound to this outbound capability.
    pub(crate) delivery_delay: Option<Duration>,
    /// Sender-minted bearer capability authorizing one outbound message.
    pub(crate) capability: String,
    /// Sender session active when the outbound message was created.
    pub(crate) sender_session_id: tau_proto::SessionId,
    /// Agent id claimed as sender by the outbound message.
    pub(crate) sender_id: tau_proto::AgentId,
    /// Recipient session targeted by the outbound message.
    pub(crate) recipient_session_id: tau_proto::SessionId,
    /// Typed recipient authority targeted by the outbound message.
    pub(crate) recipient: tau_proto::ExternalAgentMessageRecipient,
    /// Delivery kind authorized by the harness-owned source path.
    pub(crate) kind: tau_proto::AgentMessageKind,
    /// Sender-session advisory text authorized with the message body.
    pub(crate) sender_notice: Option<tau_proto::InterSessionNotice>,
    /// Message body authorized by the harness-owned source path.
    pub(crate) message: tau_proto::ContextMessage,
}

/// Remote acknowledgement held until the exact receive projection commits.
pub(crate) struct PendingExternalReceiveAck {
    /// Target session generation in which validation and selection occurred.
    pub(crate) session_generation: SessionGeneration,
    /// Typed authority whose semantics must still hold at commit.
    pub(crate) recipient: tau_proto::ExternalAgentMessageRecipient,
    /// Exact immutable projection, including the concrete recipient selected
    /// before interception (which can differ from the requested authority).
    pub(crate) expected_receive: tau_proto::AgentMessageReceived,
    /// Whether disconnect or shutdown canceled this parked continuation.
    pub(crate) canceled: bool,
    /// Whether resolving this delivery created its recipient.
    pub(crate) started: bool,
    /// Rolling-rate admission to release if this receive never commits.
    pub(crate) rate_admitted_at: std::time::Instant,
    /// Completion released by the receive projection's commit hook.
    pub(crate) completion: PendingPeerReceiveCompletion,
}

/// Live-only completion waiting for one exact peer receive commit.
pub(crate) enum PendingPeerReceiveCompletion {
    /// One local unsent draft; never resumes a send.
    Draft(Box<super::channel_route::DraftCompletion>),
    /// A local assignment notice or a forwarded input.
    RouteWorker(super::channel_route::WorkerReceive),
    /// Separate guidance must commit before the reviewed message is released.
    ReviewNotice {
        /// Owning retained review and live decision continuation.
        source: tau_proto::PeerMessageReviewReference,
        /// Exact tool attempt; a canceled notice cannot consume a later retry.
        call_id: ToolCallId,
    },
    /// Main's immutable approval, completed only by the worker receipt commit.
    Release {
        /// Conversation whose live tool invocation authorized the release.
        conversation_id: AgentId,
        /// Tool call awaiting the linked receipt.
        call_id: ToolCallId,
        /// Visible tool name.
        tool_name: ToolName,
        /// Declared tool type.
        tool_type: tau_proto::ToolType,
    },
    /// Exact-session local CLI delivery acknowledgement, without a sender fact.
    Cli {
        /// Caller connection owning this delivery and optional reply endpoint.
        client_id: tau_proto::ConnectionId,
    },
    /// Remote socket acknowledgement.
    Remote {
        /// Socket connection awaiting the result.
        client_id: tau_proto::ConnectionId,
        /// RPC request id echoed in the result.
        request_id: String,
        /// Exact bilateral selection; present on real connected wire
        /// submissions.
        pin: Option<Box<super::Submission>>,
    },
    /// Current-session sender projection and tool completion.
    Local {
        /// Original local authorization for a connected send awaiting review
        /// retention.
        outbound_pin: Option<Box<tau_proto::peer_lane::PeerMessagePin>>,
        /// Conversation owning the message tool call.
        conversation_id: AgentId,
        /// Tool call to complete after receive commit.
        call_id: ToolCallId,
        /// Visible tool name.
        tool_name: ToolName,
        /// Declared tool type.
        tool_type: tau_proto::ToolType,
        /// Harness-authored sender id.
        sender_id: tau_proto::AgentId,
        /// Original message body for the sent projection.
        message: tau_proto::ContextMessage,
        /// Body-free compact metadata retained until terminal publication.
        display: Box<tau_proto::ToolUseState>,
    },
}

/// Message recipient state used to report precise tool errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AgentMessageRecipientStatus {
    /// The recipient is known and can receive messages now.
    Live,
    /// The restored transcript remains inspectable, but its interrupted request
    /// cannot be resumed safely in this harness runtime.
    RestoredUnavailable,
    /// The recipient id was known earlier but its agent has stopped.
    Stopped,
    /// The recipient id has never been observed by this harness.
    Unknown,
}

/// Classifies live activation without carrying or re-rendering message payload.
pub(crate) fn agent_message_activation_class(
    message: &tau_proto::AgentMessageReceived,
) -> Option<crate::agent::AgentMessageActivationClass> {
    use crate::agent::AgentMessageActivationClass::{
        IsolatedWatchNotification, OrdinaryAgentInput,
    };
    match message.kind {
        tau_proto::AgentMessageKind::Message
        | tau_proto::AgentMessageKind::RouteAssignment(_)
        | tau_proto::AgentMessageKind::WatchResponse
        | tau_proto::AgentMessageKind::WatchPrompt => Some(OrdinaryAgentInput),
        tau_proto::AgentMessageKind::WatchProviderStatus => message
            .watch_provider_status
            .as_ref()
            .is_some_and(|status| !status.initial)
            .then_some(IsolatedWatchNotification),
        tau_proto::AgentMessageKind::WatchWorkStatus => message
            .watch_work_status
            .as_ref()
            .is_some_and(|status| !status.initial)
            .then_some(IsolatedWatchNotification),
        tau_proto::AgentMessageKind::WatchLongWait => message
            .watch_long_wait
            .is_some()
            .then_some(IsolatedWatchNotification),
        tau_proto::AgentMessageKind::WatchLifecycle => message
            .watch_lifecycle
            .is_some()
            .then_some(IsolatedWatchNotification),
    }
}

impl Harness {
    /// Return only the local half for these exact endpoints. This read neither
    /// creates an agent nor grants authority to the probing socket.
    pub(super) fn peer_consent_snapshot(
        &mut self,
        probe: &tau_proto::peer_consent::PeerConsentProbe,
    ) -> tau_proto::peer_consent::PeerConsentSnapshot {
        use tau_proto::peer_consent::{PeerConsentSnapshot, PeerEndpoint};
        use tau_proto::peer_lane::PeerLaneOperation;
        let endpoint = self
            .main_agent_id()
            .and_then(|main| self.live_consent_owner(main))
            .map(|e| PeerEndpoint {
                session: self.session_runtime.current_session_id.clone(),
                main: e.member,
            });
        let consent = endpoint.as_ref().and_then(|local| {
            self.session_runtime
                .store
                .session(local.session.as_str())?
                .peer_consents()
                .iter()
                .find(|c| c.local.owner == *local && c.local.peer == probe.counterparty)
                .cloned()
        });
        let mut snapshot = PeerConsentSnapshot {
            request: probe.request,
            endpoint,
            consent,
            member: None,
            selection: None,
            worker_selection: None,
        };
        if let Some(op) = &probe.worker
            && snapshot.endpoint.is_some()
        {
            match op {
                PeerLaneOperation::RequestMember { .. } => {}
                PeerLaneOperation::Member(id) => {
                    snapshot.member = self.peer_member(id).map(|(m, _)| m)
                }
                PeerLaneOperation::Select(actor) => {
                    snapshot.worker_selection = self.worker_landing(&probe.counterparty, actor);
                }
            }
        }
        if let Some(query) = &probe.lane {
            self.answer_lane_query(&mut snapshot, query);
        }
        snapshot
    }

    /// Classify whether a message recipient can receive a hidden
    /// prompt.
    ///
    /// Historical membership restored on cold resume distinguishes an unloaded
    /// stopped recipient from an id that was never known to the session.
    pub(crate) fn agent_message_recipient_status(
        &self,
        recipient_id: &str,
    ) -> AgentMessageRecipientStatus {
        if self
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(recipient_id)
            .is_some_and(|cid| {
                self.agent_runtime
                    .agent_registry
                    .agents
                    .get(cid)
                    .is_some_and(|agent| !agent.dispatch.terminating)
            })
            || self
                .agent_runtime
                .agent_registry
                .start_coordinator
                .operations
                .values()
                .any(|operation| {
                    operation.phase != StartPhase::AwaitAcceptedCommit
                        && operation.pending.agent_id == recipient_id
                })
        {
            AgentMessageRecipientStatus::Live
        } else if self
            .agent_runtime
            .agent_registry
            .restored_unavailable
            .contains_key(recipient_id)
        {
            AgentMessageRecipientStatus::RestoredUnavailable
        } else if self
            .agent_runtime
            .agent_registry
            .stopped_ids
            .contains(recipient_id)
            || self
                .agent_runtime
                .agent_registry
                .session_ever_loaded
                .contains(recipient_id)
        {
            AgentMessageRecipientStatus::Stopped
        } else {
            AgentMessageRecipientStatus::Unknown
        }
    }

    pub(super) fn activate_received_agent_message(
        &mut self,
        message: &tau_proto::AgentMessageReceived,
        append_outcome: Option<&tau_core::AgentAppendOutcome>,
        received_at: Option<Instant>,
    ) {
        let Some(outcome) = append_outcome else {
            return;
        };
        if let Some(received_at) = received_at {
            self.session_runtime.agent_store.retain_peer_review_receipt(
                &message.recipient_id,
                outcome.seq,
                received_at,
            );
        }
        // Cold finite input retains the existing immediately-ready recovery.
        // MAX remains passive; recovery never restarts the original duration.
        let delivery_delay =
            if received_at.is_none() && message.delivery_delay != Some(Duration::MAX) {
                Some(Duration::ZERO)
            } else {
                message.delivery_delay
            };
        let live_receipt = received_at.is_some();
        let received_at = received_at.unwrap_or_else(Instant::now);
        let peer_admission_bytes = self
            .peer_messaging
            .pending_external_receive_acks
            .contains_key(&message.message_id)
            .then(|| super::subagents_tool::external_agent_message_admission_bytes(message));
        if let Some(cid) = self
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(message.recipient_id.as_str())
            .cloned()
        {
            if self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .is_none_or(|agent| agent.dispatch.terminating)
            {
                return;
            }
            if outcome.folded_node_id.is_some()
                && let Some(node_id) = outcome.selected_head_id
                && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
            {
                agent.identity.head = Some(node_id);
                agent.execution.result_dedup.note_head_advanced_to(node_id);
            }
            let Some(activation_class) = agent_message_activation_class(message) else {
                return;
            };
            if self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .is_some_and(|agent| {
                    agent.dispatch.pending_message_wakes.iter().any(|wake| {
                        matches!(
                            wake.source,
                            crate::agent::PendingMessageWakeSource::AgentMessageReceived {
                                durable_event_seq, ..
                            } if durable_event_seq == outcome.seq
                        )
                    })
                })
            {
                return;
            }
            let schedule = match self.agent_message_delivery_schedule(
                activation_class,
                received_at,
                delivery_delay,
            ) {
                Ok(schedule) => schedule,
                Err(error) => {
                    self.emit_harness_failure(&error);
                    return;
                }
            };
            let delayed = schedule.is_some();
            let activation = tau_proto::ObservationId::random();
            let wake_source = path_crate_agent::PendingMessageWakeSource::AgentMessageReceived {
                live_receipt,
                durable_event_seq: outcome.seq,
                activation_class,
                peer_admission_bytes,
            };
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
                agent
                    .dispatch
                    .pending_message_wakes
                    .push_back(crate::agent::PendingMessageWake {
                        ui_context_item: Some(tau_proto::QueuedContextItem::AgentMessage {
                            message_id: message.message_id.clone(),
                        }),
                        source: wake_source,
                        node_id: outcome.folded_node_id,
                        activation_observation: Some(activation),
                        source_observation: Some(outcome.observation_id),
                        delivery_schedule: schedule,
                    });
            }
            let kind = match activation_class {
                path_crate_agent::AgentMessageActivationClass::OrdinaryAgentInput => {
                    tau_proto::ActivationKind::AgentMessage
                }
                path_crate_agent::AgentMessageActivationClass::IsolatedWatchNotification => {
                    tau_proto::ActivationKind::WatchNotification
                }
            };
            self.append_activation_queued(
                &cid,
                activation,
                kind,
                Some(outcome.observation_id),
                None,
            );
            self.emit_agent_stats_updated(&cid);
            if delayed {
                self.process_new_notification_delivery(Instant::now());
            } else {
                self.activate_waits_for(&cid, activation);
                self.preempt_queued_tool_calls_for_message_received(&cid);
                if !self.terminalize_uncertain_marked_owner_for_live_activation(&cid) {
                    self.try_advance_queue();
                }
            }
            return;
        }
        let Some(activation_class) = agent_message_activation_class(message) else {
            return;
        };
        let schedule = match self.agent_message_delivery_schedule(
            activation_class,
            received_at,
            delivery_delay,
        ) {
            Ok(schedule) => schedule,
            Err(error) => {
                self.emit_harness_failure(&error);
                return;
            }
        };
        let wake_source = path_crate_agent::PendingMessageWakeSource::AgentMessageReceived {
            live_receipt,
            durable_event_seq: outcome.seq,
            activation_class,
            peer_admission_bytes,
        };
        let operation_id = self
            .agent_runtime
            .agent_registry
            .start_coordinator
            .operations
            .iter()
            .find_map(|(operation_id, operation)| {
                (operation.phase != StartPhase::AwaitAcceptedCommit
                    && operation.pending.agent_id == message.recipient_id.as_str()
                    && !operation
                        .pending
                        .pending_agent_message_wakes
                        .iter()
                        .any(|wake| {
                            matches!(
                                wake.source,
                                crate::agent::PendingMessageWakeSource::AgentMessageReceived {
                                    durable_event_seq,
                                    ..
                                } if durable_event_seq == outcome.seq
                            )
                        }))
                .then_some(*operation_id)
            });
        if let Some(operation_id) = operation_id {
            let operation = self
                .agent_runtime
                .agent_registry
                .start_coordinator
                .operations
                .get_mut(&operation_id)
                .expect("selected start operation remains");
            operation.pending.pending_agent_message_wakes.push_back(
                crate::agent::PendingMessageWake {
                    ui_context_item: Some(tau_proto::QueuedContextItem::AgentMessage {
                        message_id: message.message_id.clone(),
                    }),
                    source: wake_source.clone(),
                    node_id: outcome.folded_node_id,
                    activation_observation: Some(tau_proto::ObservationId::random()),
                    source_observation: Some(outcome.observation_id),
                    delivery_schedule: schedule,
                },
            );
        }
    }

    /// Resolve wakes and release output residency for input materialized
    /// after an inference attempt or foreground tool round.
    pub(super) fn resolve_materialized_message_wakes(&mut self, cid: &AgentId) {
        self.release_materialized_tool_output(cid);
        let Some(agent_id) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
        else {
            return;
        };
        let Some(tree) = self.session_runtime.agent_store.agent(agent_id) else {
            return;
        };
        let resolved_message_inputs: HashMap<_, _> = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .into_iter()
            .flat_map(|agent| &agent.dispatch.pending_message_wakes)
            .filter_map(|wake| {
                let seq = wake.source.durable_event_seq();
                tree.node_for_durable_event_seq(seq).map(|node| (seq, node))
            })
            .collect();
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            for wake in &mut agent.dispatch.pending_message_wakes {
                if wake.node_id.is_none() {
                    wake.node_id = resolved_message_inputs
                        .get(&wake.source.durable_event_seq())
                        .copied();
                }
            }
        }
    }

    /// Acknowledge only materialized wakes on the checkpointed branch through
    /// its head.
    pub(super) fn acknowledge_message_wakes_through(
        &mut self,
        cid: &AgentId,
        through: tau_proto::AgentHead,
    ) -> HashSet<(ToolCallId, tau_proto::ToolCallRef)> {
        self.acknowledge_checkpoint_wakes(cid, through, None)
    }

    /// Share exact branch membership between wake retirement and the live
    /// observer verdict for the checkpoint that consumed those occurrences.
    pub(super) fn acknowledge_checkpoint_wakes(
        &mut self,
        cid: &AgentId,
        through: tau_proto::AgentHead,
        checkpoint: Option<&AgentPromptId>,
    ) -> HashSet<(ToolCallId, tau_proto::ToolCallRef)> {
        self.resolve_materialized_message_wakes(cid);
        let branch: HashSet<_> = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
            .map(|tree| {
                tree.branch_node_ids_from(through.as_option())
                    .into_iter()
                    .collect()
            })
            .unwrap_or_default();
        let mut batches = HashSet::new();
        let mut incorporated_ordinary_receipt = false;
        let mut ui_queue_changed = false;
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            if let Some(tree) = agent
                .identity
                .agent_id
                .as_deref()
                .and_then(|id| self.session_runtime.agent_store.agent(id))
            {
                if let Some(prompt) = checkpoint {
                    self.peer_messaging
                        .arm_cli_reply_reminders(cid, agent, prompt, tree, &branch);
                }
                agent.dispatch.prompt_triggers.acknowledge(
                    tree,
                    &branch,
                    &agent.dispatch.pending_message_wakes,
                    checkpoint,
                );
            }
            agent.dispatch.pending_replay_activation = false;
            agent.dispatch.pending_message_wakes.retain(|wake| {
                let retained = wake
                    .node_id
                    .is_none_or(|node_id| !branch.contains(&node_id));
                if !retained
                    && let PendingMessageWakeSource::ToolOutput {
                        call_id,
                        call,
                        terminal: false,
                        ..
                    } = &wake.source
                {
                    batches.insert((call_id.clone(), *call));
                }
                incorporated_ordinary_receipt |= !retained
                    && matches!(
                        wake.source,
                        PendingMessageWakeSource::AgentMessageReceived {
                            activation_class:
                                path_crate_agent::AgentMessageActivationClass::OrdinaryAgentInput,
                            ..
                        }
                    );
                ui_queue_changed |= !retained && wake.ui_context_item.is_some();
                retained
            });
        }
        // An unseen receipt cannot change the notification turn that was
        // already running. A continuation can consume it even if pull-only.
        if checkpoint.is_some() && incorporated_ordinary_receipt {
            self.promote_lifecycle_notification_turn(cid);
        }
        if ui_queue_changed {
            self.emit_agent_stats_updated(cid);
        }
        batches
    }

    /// Returns whether at least one materialized wake belongs to the selected
    /// branch. Off-branch wakes remain dormant until navigation reselects them.
    pub(crate) fn has_ready_message_wake_on_selected_branch(&self, cid: &AgentId) -> bool {
        self.selected_branch_wake_probe(cid)
            .is_some_and(|probe| probe.ready)
    }

    /// Probes readiness and reports exact transient branch/wake work.
    pub(crate) fn selected_branch_wake_probe(
        &self,
        cid: &AgentId,
    ) -> Option<SelectedBranchWakeProbe> {
        self.selected_branch_wake_probe_for_kind(cid, self.notification_deadline_kind_for(cid))
    }

    /// Probe selected-branch readiness using a prospective wait classification.
    pub(crate) fn selected_branch_wake_probe_for_kind(
        &self,
        cid: &AgentId,
        deadline_kind: crate::agent::DeliveryDeadlineKind,
    ) -> Option<SelectedBranchWakeProbe> {
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        let tree = agent
            .identity
            .agent_id
            .as_deref()
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))?;
        Some(SelectedBranchWakeView::probe_ready(
            tree,
            agent.identity.head,
            &agent.dispatch.pending_message_wakes,
            deadline_kind,
        ))
    }

    /// Apply the prospective and installed wait filters to wake causes only.
    pub(super) fn wait_preempting_wake_at(
        &self,
        cid: &AgentId,
        deadline_kind: crate::agent::DeliveryDeadlineKind,
        complete_only: bool,
        now: Instant,
    ) -> Option<&crate::agent::PendingMessageWake> {
        let mut suppress_updates = None;
        let mut selected_nodes = None;
        self.agent_runtime
            .agent_registry
            .agents
            .get(cid)?
            .dispatch
            .pending_message_wakes
            .iter()
            .find(|wake| {
                !(matches!(
                    wake.source,
                    crate::agent::PendingMessageWakeSource::ToolOutput {
                        terminal: false,
                        ..
                    }
                ) && (complete_only
                    || *suppress_updates
                        .get_or_insert_with(|| self.suppresses_tool_update_wakes(cid))))
                    && wake.node_id.is_none_or(|node| {
                        selected_nodes
                            .get_or_insert_with(|| self.notification_selected_branch_nodes(cid))
                            .contains(&node)
                    })
                    && wake
                        .delivery_schedule
                        .as_ref()
                        .is_none_or(|schedule| schedule.is_ready_at(deadline_kind, now))
            })
    }

    /// Builds one immutable projection of pending wakes onto the selected
    /// branch.
    pub(crate) fn selected_branch_wake_view(
        &self,
        cid: &AgentId,
    ) -> Option<SelectedBranchWakeView> {
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        let tree = self
            .session_runtime
            .agent_store
            .agent(agent.identity.agent_id.as_deref()?)?;
        Some(SelectedBranchWakeView::new(
            tree,
            agent.identity.head,
            &agent.dispatch.pending_message_wakes,
        ))
    }

    pub(super) fn preempt_queued_tool_calls_for_message_received(&mut self, cid: &AgentId) {
        let Some(remaining_calls) =
            self.agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|conv| match &conv.turn.turn_state {
                    AgentTurnState::ToolsRunning { remaining_calls } => {
                        Some(remaining_calls.ordered_remaining())
                    }
                    _ => None,
                })
        else {
            return;
        };
        if self
            .tool_routing
            .tool_runtime
            .tool_turn
            .any_in_flight_for(cid)
            || self
                .tool_routing
                .tool_runtime
                .tool_turn
                .backgrounded_calls_for(cid)
                .is_empty()
        {
            return;
        }

        let remaining: std::collections::HashSet<ToolCallId> =
            remaining_calls.iter().cloned().collect();
        let cancelled = self
            .tool_routing
            .tool_runtime
            .tool_turn
            .cancel_queued_for(cid, &remaining);
        if cancelled.len() != remaining_calls.len() {
            return;
        }
        for (call_id, tool_name, tool_type) in cancelled {
            self.tool_routing
                .tool_runtime
                .tool_agents
                .entry(call_id.clone())
                .or_insert_with(|| cid.clone());
            self.publish_for_agent(
                cid,
                Event::ToolCancelled(ToolCancelled {
                    output: None,
                    captured_output: None,
                    presentation: Default::default(),
                    call_id,
                    tool_name,
                    tool_type,
                    display: None,
                }),
            );
        }
    }

    /// Only a receipt ready at the next idle boundary can prolong a delegate
    /// request. During terminal preparation the inference still owns its
    /// deferred tail; after commit use the actual occurrence placement.
    pub(super) fn has_ready_agent_receipt_after_terminal(
        &self,
        cid: &AgentId,
        prompt: &AgentPromptId,
    ) -> bool {
        self.selected_head_for_agent(cid)
            .is_some_and(|head| self.has_ready_agent_receipt_through(cid, head, Some(prompt)))
    }

    /// Check the exact watermark that will consume the receipt or take over
    /// its trigger. Only terminal preparation can include a deferred tail.
    pub(super) fn has_ready_agent_receipt_through(
        &self,
        cid: &AgentId,
        head: tau_proto::AgentHead,
        preparing: Option<&AgentPromptId>,
    ) -> bool {
        use crate::agent::DeliveryDeadlineKind;

        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        let Some(tree) = agent
            .identity
            .agent_id
            .as_deref()
            .and_then(|id| self.session_runtime.agent_store.agent(id))
        else {
            return false;
        };
        let now = Instant::now();
        let mut selected: Option<HashSet<_>> = None;
        agent.dispatch.pending_message_wakes.iter().any(|wake| {
            let PendingMessageWakeSource::AgentMessageReceived {
                durable_event_seq, ..
            } = wake.source
            else {
                return false;
            };
            if wake
                .delivery_schedule
                .as_ref()
                .is_some_and(|schedule| !schedule.is_ready_at(DeliveryDeadlineKind::Idle, now))
            {
                return false;
            }
            match wake
                .node_id
                .or_else(|| tree.node_for_durable_event_seq(durable_event_seq))
            {
                Some(node) => selected
                    .get_or_insert_with(|| {
                        tree.branch_node_ids_from(head.as_option())
                            .into_iter()
                            .collect()
                    })
                    .contains(&node),
                None => preparing
                    .is_some_and(|prompt| tree.marked_inference_through(prompt) == Some(head)),
            }
        })
    }
}
