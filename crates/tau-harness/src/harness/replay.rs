//! Late-subscriber replay.
//!
//! Every peer — UI client or extension — that subscribes after the harness
//! has already emitted events is caught up through the same
//! [`Harness::complete_subscription`] path. There is a second catch-up
//! moment: when a session finishes initializing,
//! [`Harness::catch_up_subscribers_after_session_init`] replays the durable
//! session history to every peer that subscribed *before* init — on resume,
//! that history predates the process and is never published live, so without
//! this pass a startup extension would know less than one that joined a
//! second later. Catch-up combines subscriber-selected durable history with
//! reconstructed current state:
//!
//! - [`Harness::replay_session_events`] announces the current loaded-agent
//!   snapshot, then replays each loaded agent's selected durable facts from the
//!   global agent store. Subscribers own event selection; the harness does not
//!   restrict agent history to events useful to the transcript UI.
//! - [`Harness::replay_harness_notice`] reconstructs current harness status
//!   from live state snapshots, so a subscriber that just joined sees the same
//!   indicators as one that was here from the start without retaining old
//!   runtime events.
//!
//! Selected historical facts and current snapshots are delivered as
//! replay-marked frames ([`tau_proto::EventDelivery::is_replay`]);
//! side-effecting consumers (sound notifications, tool execution) must skip
//! those frames and react only to live deliveries.

use std::{cmp as path_std_cmp, collections as path_std_collections};

#[cfg(test)]
mod tests;
use tau_core::RouteError;
use tau_proto::{
    ActionSchemaPublished, AgentPromptQueued, Event, EventSelector, HarnessContextUsageChanged,
    HarnessModelsAvailable, HarnessOutputMessage, HarnessRoleSelected, HarnessRolesAvailable,
};

use super::agent_runtime_state_for_turn;
use crate::extension::ExtensionState;
use crate::harness::{Harness, selector_matches_event};
use crate::model::{
    baseline_params_for_selection, context_window_for_model, efforts_for_model, role_infos,
    thinking_summaries_for_model, verbosities_for_model,
};

/// Errors accumulated while replaying catch-up state for one subscriber.
#[derive(Default)]
struct ReplayOutcome {
    /// Session-scoped replay errors, such as membership or restore-log
    /// failures.
    session_errors: Vec<String>,
    /// Per-agent replay errors keyed by the agent whose transcript failed.
    agent_errors: std::collections::BTreeMap<tau_proto::AgentId, Vec<String>>,
}

impl ReplayOutcome {
    fn add_session_error(&mut self, message: String) {
        self.session_errors.push(message);
    }

    fn add_agent_error(&mut self, agent_id: tau_proto::AgentId, message: String) {
        self.agent_errors.entry(agent_id).or_default().push(message);
    }

    fn agent_error(&self, agent_id: &tau_proto::AgentId) -> Option<String> {
        self.agent_errors
            .get(agent_id)
            .map(|errors| errors.join("; "))
    }

    fn session_error(&self) -> Option<String> {
        let mut errors = self.session_errors.clone();
        for (agent_id, agent_errors) in &self.agent_errors {
            for error in agent_errors {
                errors.push(format!("agent `{agent_id}` replay failed: {error}"));
            }
        }
        (!errors.is_empty()).then(|| errors.join("; "))
    }
}

impl Harness {
    /// Completes a `Subscribe` from any peer: installs live routing, then
    /// catches the subscriber up to current state.
    ///
    /// UI clients and extensions share this path on purpose — subscribe
    /// semantics must not drift between peer kinds. During initialization
    /// the selected session binding arrives at commit or subscription,
    /// whichever is later. [`Self::catch_up_subscribers_after_session_init`]
    /// delivers history and the replay boundary once init completes.
    pub(crate) fn complete_subscription(
        &mut self,
        connection_id: &tau_proto::ConnectionId,
        historical_selectors: Vec<EventSelector>,
        live_selectors: Vec<EventSelector>,
    ) -> Result<(), RouteError> {
        if self.session_initialized(&self.session_runtime.current_session_id) {
            let agents = if historical_selectors.is_empty() {
                Vec::new()
            } else {
                match self.history_replay_agents() {
                    Ok(agents) => agents,
                    Err(error) => {
                        self.send_replay_error(connection_id, &error.to_string());
                        self.emit_session_replay_complete(connection_id, Some(error.to_string()));
                        self.runtime_io
                            .publication
                            .pending_error
                            .get_or_insert(crate::HarnessError::SessionStore(error));
                        return Ok(());
                    }
                }
            };
            if self.defer_history_subscription(
                connection_id,
                agents,
                historical_selectors.clone(),
                live_selectors.clone(),
            )? {
                return Ok(());
            }
        }
        self.complete_subscription_resident(connection_id, historical_selectors, live_selectors)
    }

    /// Performs the replay/live handoff only after prefetch has made all
    /// required histories resident; this path never schedules another read.
    pub(super) fn complete_subscription_resident(
        &mut self,
        connection_id: &tau_proto::ConnectionId,
        historical_selectors: Vec<EventSelector>,
        live_selectors: Vec<EventSelector>,
    ) -> Result<(), RouteError> {
        let result =
            self.install_subscription_resident(connection_id, historical_selectors, live_selectors);
        match &result {
            Ok(None) => self.finish_late_extension_subscription(connection_id),
            Ok(Some(error)) => self.fail_late_extension_subscription(connection_id, error),
            Err(error) => self.fail_late_extension_subscription(connection_id, &error.to_string()),
        }
        result.map(|_| ())
    }

    /// Retains the actual replay outcome separately from route admission so
    /// configured activation never mistakes an error completion for success.
    fn install_subscription_resident(
        &mut self,
        connection_id: &tau_proto::ConnectionId,
        historical_selectors: Vec<EventSelector>,
        live_selectors: Vec<EventSelector>,
    ) -> Result<Option<String>, RouteError> {
        self.runtime_io.bus.set_subscriptions(
            connection_id,
            historical_selectors.clone(),
            live_selectors,
        )?;
        // A held UI already has live routes, even though its history and
        // replay boundary wait for main membership.
        self.bind_startup_subscriber(connection_id);
        if let Some(held) = self.ui_runtime.main_demand_clients.get_mut(connection_id) {
            *held = true;
            return Ok(None);
        }
        if self.session_initialized(&self.session_runtime.current_session_id) {
            if !historical_selectors.is_empty() {
                self.runtime_io.bus.begin_catch_up(connection_id)?;
            }
            let replay = self.replay_session_events(connection_id, &historical_selectors);
            self.replay_harness_notice(connection_id, &historical_selectors);
            let error = replay.session_error();
            self.emit_session_replay_complete(connection_id, error.clone());
            self.runtime_io.bus.finish_catch_up(connection_id)?;
            return Ok(error);
        }
        Ok(None)
    }

    /// Complete the live fanout with historical-only bindings before
    /// startup can publish membership or directly replay a resumed roster.
    pub(super) fn bind_startup_subscribers(
        &mut self,
        started: &tau_proto::SessionStarted,
        live: Vec<tau_proto::ConnectionId>,
    ) {
        let super::TurnState::InitializingSession {
            session_id, reason, ..
        } = &self.session_runtime.turn_state
        else {
            return;
        };
        if session_id != &started.session_id
            || reason != &started.reason
            || self.session_runtime.session_started_delivered.is_some()
            || self.session_initialized(session_id)
        {
            return;
        }
        self.session_runtime.session_started_delivered = Some(live.into_iter().collect());
        for peer in self.runtime_io.bus.connections() {
            self.bind_startup_subscriber(&peer.id);
        }
        self.finish_committed_session_start();
    }

    fn bind_startup_subscriber(&mut self, id: &tau_proto::ConnectionId) {
        let Some(delivered) = &self.session_runtime.session_started_delivered else {
            return;
        };
        if delivered.contains(id) {
            return;
        }
        let event = self.session_start_snapshot();
        if self
            .runtime_io
            .bus
            .historical_subscriptions(id)
            .is_some_and(|selectors| selector_matches_event(selectors, &event))
            && let Ok(report) = self.runtime_io.bus.send_to(
                id,
                None,
                HarnessOutputMessage::deliver_replay(tau_proto::UnixMicros::now(), event),
            )
            && let Some(delivered) = &mut self.session_runtime.session_started_delivered
        {
            delivered.extend(report.delivered_to);
        }
    }

    /// Reconstruct the immutable daemon binding for selector checks and replay.
    pub(super) fn session_start_snapshot(&self) -> Event {
        Event::SessionStarted(tau_proto::SessionStarted {
            session_id: self.session_runtime.current_session_id.clone(),
            reason: self.session_runtime.current_session_start_reason,
        })
    }

    fn replay_session_events(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        selectors: &[EventSelector],
    ) -> ReplayOutcome {
        let session_started = self.session_start_snapshot();
        if selector_matches_event(selectors, &session_started) {
            self.runtime_io
                .send_catch_up_event(client_id, None, session_started);
        }
        self.replay_session_history(client_id, selectors)
    }

    /// Catches one subscriber up on the bound session's content: the
    /// loaded-agent roster, each agent's selected durable facts, the bounded
    /// currently queued prompts.
    ///
    /// Called from two places: subscribe-time catch-up (after the
    /// `SessionStarted` snapshot above) and session-init completion, where
    /// peers already received any selected `SessionStarted` binding
    /// and only need the history.
    fn replay_session_history(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        selectors: &[EventSelector],
    ) -> ReplayOutcome {
        let mut outcome = ReplayOutcome::default();
        let is_ui = self
            .runtime_io
            .bus
            .connections()
            .iter()
            .any(|meta| meta.id == *client_id && meta.kind == tau_proto::ClientKind::Ui);
        let (loaded_agents, session_events) = match self
            .session_runtime
            .store
            .session_events(self.session_runtime.current_session_id.as_str())
        {
            Ok(events) => {
                // Derive membership and every delivery from this one fully
                // validated snapshot so a stale cached fold cannot authorize
                // partial replay after later journal corruption. Only after
                // that succeeds, merge the store's strictly filtered
                // process-local overlay for ephemeral agents.
                let mut membership = tau_core::SessionMembership::from_events(
                    self.session_runtime.current_session_id.clone(),
                    &events,
                );
                match self
                    .session_runtime
                    .store
                    .ephemeral_membership_events(self.session_runtime.current_session_id.as_str())
                {
                    Ok(overlay) => match membership.apply_ephemeral_membership_overlay(&overlay) {
                        Ok(()) => (
                            membership.loaded_agents().into_iter().cloned().collect(),
                            events,
                        ),
                        Err(error) => {
                            let message =
                                format!("failed to apply ephemeral membership for replay: {error}");
                            self.send_replay_error(client_id, &message);
                            outcome.add_session_error(message);
                            (Vec::new(), Vec::new())
                        }
                    },
                    Err(error) => {
                        let message =
                            format!("failed to load ephemeral membership for replay: {error}");
                        self.send_replay_error(client_id, &message);
                        outcome.add_session_error(message);
                        (Vec::new(), Vec::new())
                    }
                }
            }
            Err(error) => {
                let message = format!("failed to load session events for replay: {error}");
                self.send_replay_error(client_id, &message);
                outcome.add_session_error(message);
                (Vec::new(), Vec::new())
            }
        };
        for entry in session_events {
            if entry.event.name().category() != &tau_proto::EventCategory::Message
                || !selector_matches_event(selectors, &entry.event)
            {
                continue;
            }
            let frame = HarnessOutputMessage::deliver_replay(entry.recorded_at, entry.event);
            let source = entry
                .source
                .as_ref()
                .and_then(tau_core::PersistedEventSource::connection_id);
            let _ = self.runtime_io.bus.send_to(client_id, source, frame);
        }

        match self
            .session_runtime
            .store
            .session_restore_events(self.session_runtime.current_session_id.as_str())
        {
            Ok(events) => {
                for entry in events {
                    if selector_matches_event(selectors, &entry.event) {
                        let frame =
                            HarnessOutputMessage::deliver_replay(entry.recorded_at, entry.event);
                        let source = entry
                            .source
                            .as_ref()
                            .and_then(tau_core::PersistedEventSource::connection_id);
                        let _ = self.runtime_io.bus.send_to(client_id, source, frame);
                    }
                }
            }
            Err(error) => {
                let message = format!("failed to load session restore events for replay: {error}");
                self.send_replay_error(client_id, &message);
                outcome.add_session_error(message);
            }
        }

        // Live-only subscriptions have no history consumer. Preserve their
        // completion markers without reading cold caches merely to filter every
        // fact and current-state snapshot out again.
        if selectors.is_empty() {
            for agent_id in loaded_agents {
                self.emit_agent_replay_complete(client_id, agent_id, None);
            }
            return outcome;
        }
        // Keep one validated snapshot through both passes. Resident journals
        // stay borrowed until all metadata and load snapshots have been sent.
        let mut validated_agent_events = Vec::new();
        for agent_id in &loaded_agents {
            match self
                .session_runtime
                .agent_store
                .agent_event_history(agent_id.as_str())
            {
                Ok(events) => {
                    let tree = tau_core::AgentTree::from_events(agent_id.clone(), events.iter());
                    let metadata_events = tree
                        .metadata()
                        .iter()
                        .map(|(key, entry)| {
                            Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
                                agent_id: agent_id.clone(),
                                key: key.clone(),
                                value: entry.value.clone(),
                                mutation_id: None,
                                inheritable: entry.inheritable,
                            })
                        })
                        .collect::<Vec<_>>();
                    for event in metadata_events {
                        if selector_matches_event(selectors, &event) {
                            self.runtime_io.send_catch_up_event(client_id, None, event);
                        }
                    }
                    validated_agent_events.push(events);
                }
                Err(error) => {
                    let message = format!("failed to load agent `{agent_id}` for replay: {error}");
                    self.runtime_io.send_replay_error(client_id, &message);
                    outcome.add_agent_error(agent_id.clone(), message);
                }
            }
            let Some(agent_initialization_id) = self
                .prompt_coordination
                .context_discovery
                .pending_agents
                .get(agent_id)
                .map(|pending| pending.initialization_id.clone())
                .or_else(|| {
                    self.prompt_coordination
                        .context_discovery
                        .frozen_agents
                        .get(agent_id)
                        .map(|frozen| frozen.initialization_id.clone())
                })
            else {
                continue;
            };
            let event = Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                main: self.main_agent_id() == Some(agent_id),
                session_id: self.session_runtime.current_session_id.clone(),
                agent_id: agent_id.clone(),
                agent_initialization_id,
                ephemeral: self.agent_is_ephemeral(agent_id),
            });
            if selector_matches_event(selectors, &event) {
                self.runtime_io.send_catch_up_event(client_id, None, event);
            }
        }

        for events in validated_agent_events {
            for entry in events.iter() {
                let event = project_agent_replay_event(entry.event.clone(), is_ui);
                if !selector_matches_event(selectors, &event) {
                    continue;
                }
                let mut delivery = tau_proto::EventDelivery::replay(entry.recorded_at, event);
                delivery.agent_observation = Some(entry.observation_id);
                let frame = HarnessOutputMessage::Deliver(delivery);
                let source = entry
                    .source
                    .as_ref()
                    .and_then(tau_core::PersistedEventSource::connection_id);
                let _ = self.runtime_io.bus.send_to(client_id, source, frame);
            }
        }
        let stats_events = loaded_agents
            .iter()
            .filter_map(|agent_id| {
                self.agent_runtime
                    .agent_registry
                    .agent_routes
                    .get(agent_id.as_str())
            })
            .filter_map(|cid| self.agent_stats_snapshot(cid))
            .map(Event::AgentStatsUpdated)
            .collect::<Vec<_>>();
        for event in stats_events {
            if selector_matches_event(selectors, &event) {
                self.runtime_io.send_catch_up_event(client_id, None, event);
            }
        }
        self.replay_active_queued_prompts(client_id, selectors);
        for agent_id in loaded_agents {
            let error = outcome.agent_error(&agent_id);
            self.emit_agent_replay_complete(client_id, agent_id, error);
        }
        outcome
    }

    /// Catches up every already-subscribed peer when session init completes.
    ///
    /// Peers that subscribed before init were skipped by
    /// [`Self::complete_subscription`] — correct for a fresh session, where
    /// everything arrives live. A resumed session's durable history predates
    /// the process and is never published live, so it is replayed here;
    /// otherwise a peer's view would depend on whether it subscribed before
    /// or after init. The `SessionStarted` snapshot is not resent: these
    /// peers were bound at commit or subscription time. Current harness
    /// snapshots such as `harness.session_dir` are also replayed here because
    /// configured extensions can subscribe after the live startup notice but
    /// before the session is marked initialized. For fresh sessions the durable
    /// history pass is a no-op (no agents loaded yet), but harness
    /// current-state catch-up is still needed for non-UI peers. UI clients that
    /// are present during startup have already seen the live startup snapshots;
    /// replaying those current-state notices again would duplicate the visible
    /// `harness.session_dir` and `extension.ready` status block.
    pub(crate) fn catch_up_subscribers_after_session_init(&mut self) {
        let released = self.fulfill_ui_main_demands();
        let subscribers: Vec<(
            tau_proto::ConnectionId,
            tau_proto::ClientKind,
            Vec<EventSelector>,
        )> = self
            .runtime_io
            .bus
            .connections()
            .into_iter()
            .filter_map(|meta| {
                let selectors = self.runtime_io.bus.historical_subscriptions(&meta.id)?;
                if selectors.is_empty() && !released.contains(&meta.id) {
                    return None;
                }
                Some((meta.id, meta.kind, selectors.to_vec()))
            })
            .collect();
        for (client_id, kind, selectors) in subscribers {
            if self.ui_runtime.main_demand_clients.contains_key(&client_id) {
                continue;
            }
            let _ = self.runtime_io.bus.begin_catch_up(&client_id);
            let replay = self.replay_session_history(&client_id, &selectors);
            if kind != tau_proto::ClientKind::Ui {
                self.replay_harness_notice(&client_id, &selectors);
            }
            self.emit_session_replay_complete(&client_id, replay.session_error());
            let _ = self.runtime_io.bus.finish_catch_up(&client_id);
        }
    }

    fn emit_agent_replay_complete(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        agent_id: tau_proto::AgentId,
        error: Option<String>,
    ) {
        let _ = self.runtime_io.bus.send_to(
            client_id,
            None,
            HarnessOutputMessage::deliver(Event::AgentReplayComplete(
                tau_proto::AgentReplayComplete {
                    timer_presets_pending: self.main_agent_id() == Some(&agent_id)
                        && !self.session_runtime.pending_timer_presets.is_empty(),
                    agent_id,
                    session_id: Some(self.session_runtime.current_session_id.clone()),
                    error,
                },
            )),
        );
    }

    pub(super) fn emit_session_replay_complete(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        error: Option<String>,
    ) {
        if self.is_ui_client(client_id) {
            for agent_id in self
                .agent_runtime
                .agent_registry
                .restored_unavailable
                .keys()
            {
                let _ = self.runtime_io.bus.send_to(
                    client_id,
                    None,
                    HarnessOutputMessage::deliver(Event::AgentRuntimeUnavailable(
                        tau_proto::AgentRuntimeUnavailable {
                            session_id: self.session_runtime.current_session_id.clone(),
                            agent_id: agent_id.clone(),
                        },
                    )),
                );
            }
        }
        let main_agent_id = self.retained_main_agent_id().cloned();
        if let Some(main) = &main_agent_id
            && (self.main_agent_id() != Some(main) || !self.main_agent_is_eligible(main))
        {
            let _ = self.runtime_io.bus.send_to(
                client_id,
                None,
                HarnessOutputMessage::deliver(Event::AgentRuntimeUnavailable(
                    tau_proto::AgentRuntimeUnavailable {
                        session_id: self.session_runtime.current_session_id.clone(),
                        agent_id: main.clone(),
                    },
                )),
            );
        }
        let _ = self.runtime_io.bus.send_to(
            client_id,
            None,
            HarnessOutputMessage::deliver(Event::SessionReplayComplete(
                tau_proto::SessionReplayComplete {
                    main_agent_id,
                    session_id: self.session_runtime.current_session_id.clone(),
                    error,
                },
            )),
        );
    }

    /// Pins and replays loaded history before a startup successor can publish
    /// new live facts that would otherwise also appear in this replay.
    pub(super) fn replay_committed_agent_load(&mut self, event: &Event, persist: bool) {
        if let Event::SessionAgentLoaded(loaded) = event {
            self.pin_history_roster_agent(&loaded.agent_id);
            if persist {
                self.replay_loaded_agent_history_to_subscribers(&loaded.agent_id);
            }
        }
    }

    /// Replays one newly loaded agent to already-live subscribers.
    fn replay_loaded_agent_history_to_subscribers(&mut self, agent_id: &tau_proto::AgentId) {
        let subscribers: Vec<(
            tau_proto::ConnectionId,
            tau_proto::ClientKind,
            Vec<EventSelector>,
        )> = self
            .runtime_io
            .bus
            .connections()
            .into_iter()
            .filter_map(|meta| {
                let selectors = self.runtime_io.bus.historical_subscriptions(&meta.id)?;
                if selectors.is_empty() {
                    return None;
                }
                Some((meta.id, meta.kind, selectors.to_vec()))
            })
            .collect();
        let snapshot = self
            .session_runtime
            .agent_store
            .agent_events(agent_id.as_str())
            .map(|events| {
                let tree = tau_core::AgentTree::from_events(agent_id.clone(), events.iter());
                (tree, events)
            })
            .map_err(|error| format!("failed to load agent `{agent_id}` for replay: {error}"));
        for (client_id, kind, selectors) in subscribers {
            let _ = self.runtime_io.bus.begin_catch_up(&client_id);
            let mut errors = Vec::new();
            match &snapshot {
                Ok((tree, events)) => {
                    let metadata_events = tree
                        .metadata()
                        .iter()
                        .map(|(key, entry)| {
                            Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
                                agent_id: agent_id.clone(),
                                key: key.clone(),
                                value: entry.value.clone(),
                                mutation_id: None,
                                inheritable: entry.inheritable,
                            })
                        })
                        .collect::<Vec<_>>();
                    for event in metadata_events {
                        if selector_matches_event(&selectors, &event) {
                            self.runtime_io.send_catch_up_event(&client_id, None, event);
                        }
                    }
                    for entry in events {
                        let event = project_agent_replay_event(
                            entry.event.clone(),
                            kind == tau_proto::ClientKind::Ui,
                        );
                        if !selector_matches_event(&selectors, &event) {
                            continue;
                        }
                        let mut delivery =
                            tau_proto::EventDelivery::replay(entry.recorded_at, event);
                        delivery.agent_observation = Some(entry.observation_id);
                        let frame = HarnessOutputMessage::Deliver(delivery);
                        let source = entry
                            .source
                            .as_ref()
                            .and_then(tau_core::PersistedEventSource::connection_id);
                        let _ = self.runtime_io.bus.send_to(&client_id, source, frame);
                    }
                }
                Err(message) => {
                    self.send_replay_error(&client_id, message);
                    errors.push(message.clone());
                }
            }
            if let Some(cid) = self
                .agent_runtime
                .agent_registry
                .agent_routes
                .get(agent_id.as_str())
                && let Some(stats) = self.agent_stats_snapshot(cid)
            {
                let event = Event::AgentStatsUpdated(stats);
                if selector_matches_event(&selectors, &event) {
                    self.runtime_io.send_catch_up_event(&client_id, None, event);
                }
            }
            self.emit_agent_replay_complete(
                &client_id,
                agent_id.clone(),
                (!errors.is_empty()).then(|| errors.join("; ")),
            );
            let _ = self.runtime_io.bus.finish_catch_up(&client_id);
        }
    }

    pub(super) fn send_replay_error(&mut self, client_id: &tau_proto::ConnectionId, message: &str) {
        self.runtime_io.send_replay_error(client_id, message);
    }

    fn replay_active_queued_prompts(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        selectors: &[EventSelector],
    ) {
        let mut agent_by_conversation = path_std_collections::HashMap::new();
        for (agent_id, conversation_id) in &self.agent_runtime.agent_registry.agent_routes {
            agent_by_conversation.insert(conversation_id.clone(), agent_id.clone());
        }

        let queued_prompt_events = self
            .agent_runtime
            .agent_registry
            .agents
            .iter()
            .flat_map(|(conversation_id, conversation)| {
                if conversation.identity.session_id != self.session_runtime.current_session_id {
                    return Vec::new();
                }
                let Some(agent_id) = agent_by_conversation.get(conversation_id).cloned() else {
                    return Vec::new();
                };
                conversation
                    .dispatch
                    .pending_prompts
                    .iter()
                    .map(|prompt| {
                        Event::AgentPromptQueued(AgentPromptQueued {
                            agent_id: agent_id.clone(),
                            text: prompt.text.clone(),
                            message_class: prompt.message_class,
                            retain_on_user_cancel: prompt.is_output_length_continuation(),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();

        for event in queued_prompt_events {
            if selector_matches_event(selectors, &event) {
                self.runtime_io.send_catch_up_event(client_id, None, event);
            }
        }
    }

    /// Replays current harness and extension state to a late-joining client.
    ///
    /// mandatory `harness.notice` diagnostics are replayed here too. In
    /// particular, extension `ConfigError` messages can arrive during daemon
    /// startup before the terminal UI subscribes; replaying them is the
    /// contract that keeps extension config parse failures from becoming
    /// silent fallback behavior.
    ///
    /// Runtime-only historical events are intentionally not replayed here. The
    /// transcript catch-up path above comes from durable agent logs, while this
    /// method reconstructs current harness status snapshots.
    pub(crate) fn replay_harness_notice(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        selectors: &[EventSelector],
    ) {
        let session_dir_event = self.current_session_dir_event();
        if selector_matches_event(selectors, &session_dir_event) {
            self.runtime_io
                .send_catch_up_event(client_id, None, session_dir_event);
        }

        let mut agent_state_events = self
            .agent_runtime
            .agent_registry
            .agents
            .values()
            .filter(|agent| agent.identity.session_id == self.session_runtime.current_session_id)
            .filter_map(|agent| {
                let agent_id = agent.identity.agent_id.as_ref()?;
                Some(Event::AgentState(tau_proto::AgentStateChanged {
                    agent_id: agent_id.clone(),
                    state: agent_runtime_state_for_turn(&agent.turn.turn_state),
                }))
            })
            .collect::<Vec<_>>();
        agent_state_events.sort_by(|left, right| match (left, right) {
            (Event::AgentState(left), Event::AgentState(right)) => {
                left.agent_id.as_str().cmp(right.agent_id.as_str())
            }
            _ => path_std_cmp::Ordering::Equal,
        });
        for event in agent_state_events {
            if selector_matches_event(selectors, &event) {
                self.runtime_io.send_catch_up_event(
                    client_id,
                    Some(crate::harness::harness_connection_id()),
                    event,
                );
            }
        }

        let replayable_harness_notices = self.runtime_io.replayable_harness_notices.clone();
        for info in replayable_harness_notices {
            let event = Event::HarnessNotice(info);
            if selector_matches_event(selectors, &event) {
                self.runtime_io.send_catch_up_event(
                    client_id,
                    Some(crate::harness::harness_connection_id()),
                    event,
                );
            }
        }

        let extension_events: Vec<_> = self
            .extensions
            .order
            .iter()
            .filter_map(|connection_id| self.extensions.entries.get(connection_id))
            .map(|entry| match entry.state {
                ExtensionState::Spawning | ExtensionState::Handshaking => {
                    Event::ExtensionStarting(tau_proto::ExtensionStarting {
                        instance_id: entry.instance_id,
                        extension_name: entry.name.clone(),
                        pid: entry.pid,
                    })
                }
                ExtensionState::Ready => Event::ExtensionReady(tau_proto::ExtensionReady {
                    instance_id: entry.instance_id,
                    extension_name: entry.name.clone(),
                    pid: entry.pid,
                }),
                ExtensionState::Disconnected => {
                    Event::ExtensionExited(tau_proto::ExtensionExited {
                        instance_id: entry.instance_id,
                        extension_name: entry.name.clone(),
                        pid: entry.pid,
                        exit_code: None,
                        signal: None,
                    })
                }
            })
            .collect();
        for event in extension_events {
            if selector_matches_event(selectors, &event) {
                self.runtime_io.send_catch_up_event(
                    client_id,
                    Some(crate::harness::harness_connection_id()),
                    event,
                );
            }
        }

        let mut provider_sources: Vec<_> = self
            .provider_runtime
            .models_by_extension
            .keys()
            .cloned()
            .collect();
        provider_sources.sort();
        for source_id in provider_sources {
            let Some(models) = self
                .provider_runtime
                .models_by_extension
                .get(&source_id)
                .cloned()
            else {
                continue;
            };
            let Some(entry) = self.extensions.entries.get(&source_id) else {
                continue;
            };
            let provider_event = Event::ProviderModelsUpdated(tau_proto::ProviderModelsUpdated {
                publisher_extension_id: entry.name.clone(),
                models,
            });
            if selector_matches_event(selectors, &provider_event) {
                self.runtime_io.send_catch_up_event(
                    client_id,
                    Some(crate::harness::harness_connection_id()),
                    provider_event,
                );
            }
        }
        let session_skills = Event::HarnessSessionSkillsAvailable(
            self.prompt_coordination
                .context_discovery
                .session_skills
                .clone(),
        );
        if selector_matches_event(selectors, &session_skills) {
            self.runtime_io.send_catch_up_event(
                client_id,
                Some(crate::harness::harness_connection_id()),
                session_skills,
            );
        }
        let mut initialized = self
            .prompt_coordination
            .context_discovery
            .initialized_agent_context
            .values()
            .cloned()
            .collect::<Vec<_>>();
        initialized.sort_by(|left, right| left.agent_id.cmp(&right.agent_id));
        for projection in initialized {
            let event = Event::HarnessAgentContextInitialized(projection);
            if selector_matches_event(selectors, &event) {
                self.runtime_io.send_catch_up_event(
                    client_id,
                    Some(crate::harness::harness_connection_id()),
                    event,
                );
            }
        }
        let mut quota_snapshots = self
            .provider_runtime
            .quota
            .values()
            .map(|current| current.snapshot.clone())
            .chain(self.provider_runtime.quota_capabilities.values().cloned())
            .collect::<Vec<_>>();
        quota_snapshots.sort_by(|left, right| left.provider.cmp(&right.provider));
        for snapshot in quota_snapshots {
            let event = Event::HarnessProviderQuotaChanged(snapshot);
            if selector_matches_event(selectors, &event) {
                self.runtime_io.send_catch_up_event(
                    client_id,
                    Some(crate::harness::harness_connection_id()),
                    event,
                );
            }
        }

        for published in self.tool_routing.action_registry.published_schemas() {
            let action_event = Event::ActionSchemaPublished(ActionSchemaPublished {
                extension_name: published.extension_name,
                instance_id: published.instance_id,
                schema: published.schema,
            });
            if selector_matches_event(selectors, &action_event) {
                self.runtime_io.send_catch_up_event(
                    client_id,
                    Some(crate::harness::harness_connection_id()),
                    action_event,
                );
            }
        }

        // Send current model state to the new client.
        let models_event = Event::HarnessModelsAvailable(HarnessModelsAvailable {
            models: self
                .config
                .accepted_harness_settings
                .provider_aliases
                .model_choices(&self.provider_runtime.available_models),
        });
        if selector_matches_event(selectors, &models_event) {
            self.runtime_io
                .send_catch_up_event(client_id, None, models_event);
        }
        let roles_event = Event::HarnessRolesAvailable(HarnessRolesAvailable {
            roles: role_infos(
                &self.config.accepted_harness_settings.provider_aliases,
                &self.provider_runtime.model_info,
                &self.config.available_roles,
                &self.provider_runtime.available_models,
            ),
            groups: self.current_role_groups(),
            custom_prompts: self.config.custom_prompts.clone(),
        });
        if selector_matches_event(selectors, &roles_event) {
            self.runtime_io
                .send_catch_up_event(client_id, None, roles_event);
        }
        let harness_settings = &self.config.accepted_harness_settings;
        let selected_event = Event::HarnessRoleSelected(HarnessRoleSelected {
            baseline_params: self.config.selected_model.as_ref().map(|model| {
                baseline_params_for_selection(
                    harness_settings,
                    &self.provider_runtime.model_info,
                    &self.config.selected_role,
                    model,
                )
            }),
            model_params: self.selected_model_params(),
            model: self.config.selected_model.clone(),
            context_window: self
                .config
                .selected_model
                .as_ref()
                .and_then(|m| context_window_for_model(&self.provider_runtime.model_info, m))
                .map(tau_proto::TokenCount::get),
            role: self.config.selected_role.clone(),
        });
        if selector_matches_event(selectors, &selected_event) {
            self.runtime_io
                .send_catch_up_event(client_id, None, selected_event);
        }
        let context_event = Event::HarnessContextUsageChanged(HarnessContextUsageChanged {
            input_tokens: self
                .session_runtime
                .current_session_state
                .context_input_tokens
                .map(tau_proto::TokenCount::get),
            cached_tokens: self
                .session_runtime
                .current_session_state
                .context_cached_tokens
                .map(tau_proto::TokenCount::get),
            percent_used: self
                .session_runtime
                .current_session_state
                .context_percent_used,
        });
        if selector_matches_event(selectors, &context_event) {
            self.runtime_io
                .send_catch_up_event(client_id, None, context_event);
        }
        let mut watch_entries = self
            .agent_runtime
            .agent_watch
            .forward
            .iter()
            .collect::<Vec<_>>();
        watch_entries.sort_by_key(|(watcher, _)| *watcher);
        let watch_events: Vec<_> = watch_entries
            .into_iter()
            .filter(|(_, watched)| !watched.is_empty())
            .map(|(watcher, watched)| {
                Event::AgentWatchesUpdated(tau_proto::AgentWatchesUpdated {
                    session_id: self.session_runtime.current_session_id.clone(),
                    watcher_id: crate::parse_agent_id(watcher),
                    watched_agent_ids: watched.iter().map(crate::parse_agent_id).collect(),
                    changed_agent_id: None,
                    cause: tau_proto::AgentWatchUpdateCause::SessionSnapshot,
                })
            })
            .collect();
        for event in watch_events {
            if selector_matches_event(selectors, &event) {
                self.runtime_io.send_catch_up_event(client_id, None, event);
            }
        }
        let effort_levels = self
            .config
            .selected_model
            .as_ref()
            .map(|m| efforts_for_model(&self.provider_runtime.model_info, m))
            .unwrap_or_default();
        let effort_levels_event =
            Event::HarnessEffortsAvailable(tau_proto::HarnessEffortsAvailable {
                capability: effort_levels,
            });
        if selector_matches_event(selectors, &effort_levels_event) {
            self.runtime_io
                .send_catch_up_event(client_id, None, effort_levels_event);
        }
        let verbosity_levels = self
            .config
            .selected_model
            .as_ref()
            .map(|m| verbosities_for_model(&self.provider_runtime.model_info, m))
            .unwrap_or_default();
        let verbosity_levels_event =
            Event::HarnessVerbositiesAvailable(tau_proto::HarnessVerbositiesAvailable {
                levels: verbosity_levels,
            });
        if selector_matches_event(selectors, &verbosity_levels_event) {
            self.runtime_io
                .send_catch_up_event(client_id, None, verbosity_levels_event);
        }
        let thinking_levels = self
            .config
            .selected_model
            .as_ref()
            .map(|m| thinking_summaries_for_model(&self.provider_runtime.model_info, m))
            .unwrap_or_default();
        let thinking_levels_event = Event::HarnessThinkingSummariesAvailable(
            tau_proto::HarnessThinkingSummariesAvailable {
                levels: thinking_levels,
            },
        );
        if selector_matches_event(selectors, &thinking_levels_event) {
            self.runtime_io
                .send_catch_up_event(client_id, None, thinking_levels_event);
        }
    }
}

impl super::RuntimeIoState {
    fn send_replay_error(&mut self, client_id: &tau_proto::ConnectionId, message: &str) {
        self.send_catch_up_event(
            client_id,
            None,
            Event::HarnessNotice(tau_proto::HarnessNotice {
                kind: tau_proto::notice_kind::HARNESS_REPLAY_ERROR.to_owned(),
                message: message.to_owned(),
                level: tau_proto::NoticeLevel::Warning,
                purpose: tau_proto::NoticePurpose::Alert,
            }),
        );
    }

    fn send_catch_up_event(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        source: Option<&tau_proto::ConnectionId>,
        event: Event,
    ) {
        let _ = self.bus.send_to(
            client_id,
            source,
            HarnessOutputMessage::deliver_replay(tau_proto::UnixMicros::now(), event),
        );
    }
}

/// Converts one durable event into its replay-visible projection.
///
/// Runtime observation events pass through unchanged and remain fold no-ops;
/// this function never recreates their original runtime side effects.
pub(super) fn project_agent_replay_event(mut event: Event, is_ui: bool) -> Event {
    event.clear_prompt_audio();
    match event {
        Event::ProviderToolResult(mut result) => {
            result.provider_content.clear();
            if is_ui {
                Event::ToolResultDisplay(tau_proto::ToolResultDisplay::from(&result))
            } else {
                Event::ProviderToolResult(result)
            }
        }
        Event::ToolBackgroundResult(result) if is_ui => Event::ToolBackgroundResultDisplay(
            tau_proto::ToolBackgroundResultDisplay::from(&result),
        ),
        Event::ToolBackgroundResult(mut result) => {
            result.provider_content.clear();
            Event::ToolBackgroundResult(result)
        }
        Event::AgentStandaloneCompactionFailed(mut failed) => {
            if let Some(partial) = &mut failed.incomplete_response {
                tau_proto::clear_context_items_provider_image_bytes(&mut partial.output_items);
            }
            Event::AgentStandaloneCompactionFailed(failed)
        }
        Event::AgentCompacted(mut compacted) => {
            tau_proto::clear_context_items_provider_image_bytes(&mut compacted.replacement_window);
            Event::AgentCompacted(compacted)
        }
        Event::ProviderResponseFinished(mut finished) => {
            tau_proto::clear_context_items_provider_image_bytes(&mut finished.output_items);
            Event::ProviderResponseFinished(finished)
        }
        other => other,
    }
}
