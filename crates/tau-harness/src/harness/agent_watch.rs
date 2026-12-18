//! Owns watch status classification and user/assistant notification fanout.
//!
//! Registry membership and publication commit authority remain separate.

use super::*;
use crate::agent::WorkWaitCut;

/// Content of a new prompt notice. The watched input never enters fanout.
pub(super) const DIRECT_USER_NOTICE: &str = "The user is communicating directly with this agent.";

/// Watch topology, delivery deduplication, and endpoint-retirement state.
#[derive(Default)]
pub(crate) struct AgentWatchState {
    /// Watched agent ids keyed by watcher public agent id.
    pub(crate) forward: HashMap<String, BTreeSet<String>>,
    /// Watcher agent ids keyed by watched public agent id.
    pub(crate) reverse: HashMap<String, BTreeSet<String>>,
    /// Subscription identity for every directed watch relation.
    pub(crate) subscriptions: HashMap<(String, String), String>,
    /// Current sanitized provider-work snapshot by watched agent id.
    pub(crate) provider_status: HashMap<String, tau_proto::AgentWatchProviderStatusNotification>,
    /// Bounded provider-status delivery state by subscription.
    pub(crate) provider_deliveries: HashMap<String, AgentWatchProviderDeliveries>,
    /// Long-wait crossings awaiting bounded durable materialization.
    pub(super) pending_long_wait_notifications:
        VecDeque<subagents_tool::PendingLongWaitNotifications>,
    /// Remaining long-wait materialization budget in the active scheduler call.
    pub(super) long_wait_materialization_budget: Option<usize>,
    /// Logical time and tie policy inherited by synchronous delivery callbacks.
    pub(super) work_wait_cut: Option<WorkWaitCut>,
    /// Selected reason for an unexpected watched endpoint unload.
    pub(super) pending_unload_reasons: HashMap<String, tau_proto::AgentWatchLifecycleReason>,
    /// Endpoint ids whose pending unload is expected completion or cleanup.
    pub(super) expected_unloads: HashSet<String>,
    /// Unexpected retirements awaiting watcher lifecycle appends.
    pub(super) pending_retirements: HashMap<String, subagents_tool::PendingWatchRetirement>,
}

/// Dedupe projection for one provider status notification.
///
/// Attempts and retry delays intentionally do not participate: repeated
/// same-category retries update the snapshot without prompting again.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum AgentWatchProviderDeliveryKind {
    /// Retrying with the enclosed sanitized category.
    Retrying(tau_proto::AgentWatchProviderCategory),
    /// Recovering from a context-window rejection.
    RecoveringContext,
    /// Blocked with the enclosed sanitized category.
    Blocked(tau_proto::AgentWatchProviderCategory),
    /// Dispatch is uncertain for the enclosed sanitized category.
    DispatchUncertain(tau_proto::AgentWatchProviderCategory),
    /// Terminal with the enclosed sanitized failure kind.
    TerminalError(tau_proto::ProviderFailureKind),
    /// Terminal incomplete output with the enclosed sanitized category.
    TerminalIncomplete(tau_proto::AgentWatchProviderCategory),
}

impl From<&tau_proto::AgentWatchProviderState> for AgentWatchProviderDeliveryKind {
    fn from(state: &tau_proto::AgentWatchProviderState) -> Self {
        match state {
            tau_proto::AgentWatchProviderState::Retrying { category, .. } => {
                Self::Retrying(*category)
            }
            tau_proto::AgentWatchProviderState::RecoveringContext { .. } => Self::RecoveringContext,
            tau_proto::AgentWatchProviderState::Blocked { category } => Self::Blocked(*category),
            tau_proto::AgentWatchProviderState::DispatchUncertain { category } => {
                Self::DispatchUncertain(*category)
            }
            tau_proto::AgentWatchProviderState::TerminalError { failure_kind, .. } => {
                Self::TerminalError(*failure_kind)
            }
            tau_proto::AgentWatchProviderState::TerminalIncomplete { category, .. } => {
                Self::TerminalIncomplete(*category)
            }
        }
    }
}

pub(super) fn watch_category_for_retry(
    category: tau_proto::ProviderRetryCategory,
) -> tau_proto::AgentWatchProviderCategory {
    match category {
        tau_proto::ProviderRetryCategory::Transport => {
            tau_proto::AgentWatchProviderCategory::Transport
        }
        tau_proto::ProviderRetryCategory::Overload => {
            tau_proto::AgentWatchProviderCategory::Overload
        }
        tau_proto::ProviderRetryCategory::Throttle => {
            tau_proto::AgentWatchProviderCategory::Throttle
        }
        tau_proto::ProviderRetryCategory::UsageWindow => {
            tau_proto::AgentWatchProviderCategory::UsageWindow
        }
        tau_proto::ProviderRetryCategory::Account => tau_proto::AgentWatchProviderCategory::Account,
        tau_proto::ProviderRetryCategory::Auth => tau_proto::AgentWatchProviderCategory::Auth,
        tau_proto::ProviderRetryCategory::Unknown => tau_proto::AgentWatchProviderCategory::Unknown,
    }
}

impl Harness {
    /// Remember the watchers at direct-input commit. An initial submission
    /// precedes the checkpoint that names its turn; a steer can already name
    /// it.
    pub(super) fn watch_direct_input_committed(
        &mut self,
        agent_id: &AgentId,
        seq: tau_core::PersistedAgentEventSeq,
        steer: bool,
    ) {
        let watchers = self.watchers_for_agent(agent_id.as_str());
        if watchers.is_empty() {
            return;
        }
        let Some(cid) = self.runtime_agent_id_for_target_agent(Some(agent_id.as_str())) else {
            return;
        };
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) else {
            return;
        };
        if steer && let Some(turn) = agent.turn.outer_turn.active_id().cloned() {
            self.deliver_direct_input_notices(&cid, agent_id, &turn, watchers);
        } else {
            agent.turn.pending_prompt_watchers.push((seq, watchers));
        }
    }

    /// An input accepted before inference belongs only to a request that
    /// actually includes its transcript occurrence, not to the next branch
    /// the user happens to select.
    pub(super) fn materialize_direct_input_notices(
        &mut self,
        start: &tau_proto::AgentPromptStarted,
        turn: &tau_proto::AgentOuterTurnId,
    ) {
        let agent_id = &start.agent_id;
        let Some(cid) = self.runtime_agent_id_for_target_agent(Some(agent_id.as_str())) else {
            return;
        };
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid) else {
            return;
        };
        if agent.turn.pending_prompt_watchers.is_empty() {
            return;
        }
        let Some(tree) = self.session_runtime.agent_store.agent(agent_id.as_str()) else {
            return;
        };
        let Some(through) = tree.unresolved_inference_through(&start.agent_prompt_id) else {
            return;
        };
        let mut watchers = BTreeSet::new();
        agent
            .turn
            .pending_prompt_watchers
            .retain_mut(|(seq, recipients)| {
                let Some(node) = tree.node_for_durable_event_seq(*seq) else {
                    return true;
                };
                let node = tau_proto::AgentHead::Node(node);
                if tree.is_ancestor_head(node, through) {
                    watchers.extend(recipients.drain(..));
                    return false;
                }
                // A committed input can follow an already-frozen checkpoint.
                // Keep that descendant for its own request, drop sibling
                // branches.
                tree.is_ancestor_head(through, node)
            });
        self.deliver_direct_input_notices(&cid, agent_id, turn, watchers);
    }

    /// Publish pull-only context once per watcher of the actual outer turn.
    /// Stable receive identity also recognizes a prior receipt when a watcher
    /// resubscribes after the watched turn resumes in another runtime.
    fn deliver_direct_input_notices(
        &mut self,
        cid: &AgentId,
        agent_id: &AgentId,
        turn: &tau_proto::AgentOuterTurnId,
        pending: impl IntoIterator<Item = String>,
    ) {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) else {
            return;
        };
        let cache = &mut agent.turn.prompt_watch_deliveries;
        if cache.as_ref().is_none_or(|state| &state.id != turn) {
            *cache = Some(path_crate_agent::PromptWatchTurn {
                id: turn.clone(),
                resumed: true,
                offered: BTreeSet::new(),
            });
        }
        let state = cache.as_mut().expect("installed turn");
        let resumed = state.resumed;
        let subscribers = self
            .agent_runtime
            .agent_watch
            .reverse
            .get(agent_id.as_str());
        let recipients: Vec<_> = pending
            .into_iter()
            .filter(|id| {
                subscribers.is_some_and(|set| set.contains(id)) && state.offered.insert(id.clone())
            })
            .collect();
        for watcher in recipients {
            let id = direct_input_message_id(agent_id, turn, &watcher);
            if resumed
                && self
                    .session_runtime
                    .agent_store
                    .agent(&watcher)
                    .is_some_and(|tree| tree.has_watch_prompt_receipt(agent_id, &id))
            {
                continue;
            }
            if self
                .publish_agent_delivery_with_identity(
                    cid,
                    watcher.clone(),
                    DIRECT_USER_NOTICE.into(),
                    tau_proto::AgentMessageKind::WatchPrompt,
                    Some(Duration::MAX),
                    Some(id),
                )
                .is_err()
            {
                self.prune_agent_watch(&watcher, agent_id.as_str());
            }
        }
    }

    /// Publish one accepted ordinary final to each current watcher after the
    /// provider response itself has committed.
    pub(super) fn notify_agent_watchers_about_response(&mut self, cid: &AgentId, message: String) {
        let Some(agent_id) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.clone())
        else {
            return;
        };
        for watcher_id in self.watchers_for_agent(&agent_id) {
            if self
                .publish_agent_watch_response_from_agent(cid, watcher_id.clone(), message.clone())
                .is_err()
            {
                self.prune_agent_watch(&watcher_id, &agent_id);
            }
        }
    }
}

/// Make the receiver's existing durable message id the replay evidence.
fn direct_input_message_id(
    agent: &AgentId,
    turn: &tau_proto::AgentOuterTurnId,
    watcher: &str,
) -> tau_proto::AgentMessageId {
    let mut hash = blake3::Hasher::new();
    ciborium::into_writer(&(agent, turn, watcher), &mut hash).expect("typed ids encode");
    tau_proto::AgentMessageId::parse(format!("watch-prompt-{}", hash.finalize().to_hex()))
        .expect("valid watch message id")
}
