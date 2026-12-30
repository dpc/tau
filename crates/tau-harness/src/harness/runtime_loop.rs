//! Owns runtime waits, deadlines, event dispatch, and client writer closure.
//!
//! Extension lifecycle and cache owners supply deadlines; this loop only
//! invokes them in order.

use super::connection_startup::StartupRecvError;
use super::*;
use crate::agent::WorkWaitCut;
use crate::event::{ShutdownCause, StartupFrameKind, StartupFrameObservation};

/// Result of waiting for the next runtime-loop event.
pub(super) enum RuntimeEventWait {
    /// A harness event is ready to be logged and dispatched.
    Event(HarnessEvent),
    /// A runtime deadline elapsed and was processed; the loop should poll
    /// again.
    DeadlineElapsed,
    /// All senders for the harness event channel have disconnected.
    Disconnected,
}

impl Harness {
    /// Requests main without a prompt and dispatches ordinary lifecycle
    /// events until its committed membership can receive authenticated peers.
    /// This runs before serve publishes its claim or starts socket admission.
    pub(crate) fn prepare_serve_main(&mut self) -> Result<(), HarnessError> {
        if let Some(reason) = &self.session_runtime.current_session_state.restore_failure {
            return Err(HarnessError::Participant(reason.clone()));
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        let Some(main) = self
            .ensure_main_agent()
            .map_err(HarnessError::Participant)?
        else {
            return Ok(());
        };
        self.wait_for_serve_main(&main, deadline)
    }

    /// Drive main membership publication to a terminal startup outcome.
    pub(super) fn wait_for_serve_main(
        &mut self,
        main: &AgentId,
        deadline: Instant,
    ) -> Result<(), HarnessError> {
        let mut served_clients = 0;
        loop {
            // Deadline work can synchronously resolve an intercepted
            // membership. Recheck readiness before receiving again or declaring
            // timeout.
            self.process_runtime_deadlines();
            self.take_pending_publish_error()?;
            if self.ui_runtime.shutdown_requested || self.session_runtime.shutdown_published {
                break;
            }
            if self.live_consent_owner(main).is_some() {
                return Ok(());
            }
            if !self.agent_runtime.agent_registry.roster_valid
                || !self.main_agent_is_eligible(main)
                || (self.main_agent_id() == Some(main) && !self.history_load_is_pending(main))
            {
                return Err(HarnessError::Participant(format!(
                    "session main agent {main} is unavailable"
                )));
            }
            let now = Instant::now();
            if deadline <= now {
                return Err(HarnessError::Participant(format!(
                    "timed out waiting for session main agent {main}"
                )));
            }
            let next_deadline = self
                .next_runtime_deadline()
                .unwrap_or(deadline)
                .min(deadline);
            let event = match self
                .runtime_io
                .rx
                .recv_timeout(next_deadline.saturating_duration_since(now))
            {
                Ok(event) => self.expand_component_ingress_wake(event),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(HarnessError::Participant(format!(
                        "runtime disconnected before session main agent {main} became ready"
                    )));
                }
            };
            if let HarnessEvent::Command(HarnessCommand::Shutdown(cause)) = event {
                self.ui_runtime.shutdown_cause = Some(cause);
                break;
            }
            self.log_event(&event);
            self.handle_runtime_event(event, &mut served_clients)?;
        }
        Err(HarnessError::Participant(
            "shutdown before session main became ready".to_owned(),
        ))
    }

    /// Drives the event loop until the in-flight session initialization
    /// completes (turn state returns to `Idle`).
    ///
    /// Exact readiness or disconnect from every outstanding provider completes
    /// the wait before its non-renewable thirty-second cap. Final readiness
    /// completes synchronous harness finalization before deadline
    /// classification, so success cannot become
    /// [`HarnessError::SessionInitTimeout`] retroactively. See
    /// `SPEC-session-discovery-declarations-and-readiness`.
    pub(super) fn wait_for_session_init(&mut self) -> Result<(), HarnessError> {
        let deadline = SessionInitDeadline::new(Instant::now());
        self.wait_for_session_init_with_deadline(deadline)
    }

    /// Drives the production session-init waiter with an explicit deadline.
    ///
    /// Tests inject already-expired boundaries without sleeping; production
    /// uses [`SessionInitDeadline::new`] through
    /// [`Self::wait_for_session_init`].
    pub(super) fn wait_for_session_init_with_deadline(
        &mut self,
        deadline: SessionInitDeadline,
    ) -> Result<(), HarnessError> {
        self.take_pending_publish_error()?;
        while !self.session_runtime.turn_state.is_idle() {
            self.process_runtime_deadlines();
            self.check_session_init_progress()?;
            if self.session_runtime.turn_state.is_idle() {
                return Ok(());
            }
            let Some(harness_evt) = self.recv_session_init_event(&deadline)? else {
                continue;
            };
            self.log_event(&harness_evt);
            match harness_evt {
                HarnessEvent::FromConnection {
                    connection_id,
                    message,
                    frame_bytes,
                    decoded_at,
                } => {
                    let _ = self.handle_startup_from_connection_with_frame_bytes(
                        &connection_id,
                        *message,
                        frame_bytes,
                        decoded_at,
                    )?;
                }
                HarnessEvent::Disconnected { connection_id } => {
                    self.handle_startup_disconnect(&connection_id)?;
                }
                HarnessEvent::ReadFailed {
                    connection_id,
                    error,
                } => {
                    self.handle_startup_read_failure(&connection_id, error)?;
                }
                HarnessEvent::NewClient(_) => {}
                HarnessEvent::SupervisedWriterCleanupComplete { connection_id } => {
                    self.handle_supervised_writer_cleanup_complete_at(
                        &connection_id,
                        Instant::now(),
                    )?;
                }
                HarnessEvent::ComponentIngressReady => {
                    unreachable!("component ingress wakes expand before dispatch")
                }
                HarnessEvent::Command(HarnessCommand::Shutdown(cause)) => {
                    self.ui_runtime.shutdown_cause = Some(cause);
                    return Err(HarnessError::Participant(
                        "shutdown during session initialization".into(),
                    ));
                }
                HarnessEvent::Command(command) => self.handle_harness_command(command)?,
            }
            // A disconnect can pass an intercepted final acknowledgement
            // and fail synchronous role validation inside publication.
            self.check_session_init_progress()?;
            if self.has_outstanding_session_init_providers() && deadline.expired(Instant::now()) {
                return Err(HarnessError::SessionInitTimeout);
            }
        }
        Ok(())
    }

    /// Interceptors hold the startup barrier, but only outstanding providers
    /// own the absolute readiness deadline. A zero-duration receive still
    /// gives one already queued final settlement priority.
    fn recv_session_init_event(
        &mut self,
        deadline: &SessionInitDeadline,
    ) -> Result<Option<HarnessEvent>, HarnessError> {
        let provider_deadline = self
            .has_outstanding_session_init_providers()
            .then(|| deadline.next_deadline());
        let next = self
            .next_runtime_deadline()
            .into_iter()
            .chain(provider_deadline)
            .min();
        let rx = &self.runtime_io.rx;
        let received = match next {
            Some(at) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(mpsc::RecvTimeoutError::from),
        };
        match received {
            Ok(event) => Ok(Some(self.expand_component_ingress_wake(event))),
            Err(mpsc::RecvTimeoutError::Timeout)
                if provider_deadline.is_some() && deadline.expired(Instant::now()) =>
            {
                Err(HarnessError::SessionInitTimeout)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(HarnessError::Participant(
                "runtime disconnected during session initialization".into(),
            )),
        }
    }

    fn has_outstanding_session_init_providers(&self) -> bool {
        matches!(&self.session_runtime.turn_state, TurnState::InitializingSession { waiting_on, .. } if !waiting_on.is_empty())
    }

    fn check_session_init_progress(&mut self) -> Result<(), HarnessError> {
        self.take_pending_publish_error()?;
        if self.ui_runtime.shutdown_requested || self.session_runtime.shutdown_published {
            return Err(HarnessError::Participant(
                "shutdown during session initialization".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn ensure_selected_role_available_after_required_skill_validation(
        &self,
    ) -> Result<(), HarnessError> {
        if self.startup_ordinary_role_is_unused() {
            return Ok(());
        }
        if self
            .config
            .available_roles
            .contains_key(&self.config.selected_role)
        {
            return Ok(());
        }
        if let Some(reason) = self
            .config
            .disabled_role_reasons
            .get(&self.config.selected_role)
        {
            return Err(HarnessError::Participant(format!(
                "{}; selected/default role is unavailable",
                reason.message
            )));
        }
        Err(HarnessError::Participant(format!(
            "selected/default role `{}` is unavailable",
            self.config.selected_role
        )))
    }

    /// Drives the event loop until every configured extension reaches
    /// `ExtensionState::Ready`. Replaces the old `wait_for_startup(n)`:
    /// state transitions are tracked per-extension so the same predicate
    /// can also gate runtime dispatch in `dispatch_blocked_for`.
    pub(super) fn wait_for_extensions_ready(&mut self) -> Result<(), HarnessError> {
        self.wait_for_extensions_ready_at(Instant::now())
    }

    /// Drive initial extension activation from one deadline anchor.
    ///
    /// Production records this anchor immediately before it begins waiting.
    /// Tests supply an exact instant to exercise ordering at a deadline without
    /// sleeping.
    pub(super) fn wait_for_extensions_ready_at(
        &mut self,
        wait_started_at: Instant,
    ) -> Result<(), HarnessError> {
        self.take_pending_publish_error()?;
        self.maybe_finish_extension_activation(None)?;
        self.take_pending_publish_error()?;
        if self.extensions.pending_connects == 0 && self.extensions_all_ready() {
            return Ok(());
        }
        self.extensions.startup_wait_deadline = Some(wait_started_at + STARTUP_TIMEOUT);
        self.ensure_extension_startup_deadlines(wait_started_at);
        while self.extensions.pending_connects != 0 || !self.extensions_all_ready() {
            let deadline = self
                .next_extension_startup_deadline()
                .unwrap_or_else(|| Instant::now() + STARTUP_TIMEOUT);
            let harness_evt = if deadline <= Instant::now() {
                let protected = self.protected_extension_startup_connections();
                match self.runtime_io.rx.try_recv() {
                    Ok(event) => self.expand_component_ingress_wake(event),
                    Err(mpsc::TryRecvError::Empty) if !protected.is_empty() => {
                        self.handle_expired_extension_startup_deadlines_except(
                            Instant::now(),
                            &protected,
                        )?;
                        let event = self
                            .runtime_io
                            .rx
                            .recv()
                            .map_err(|_| HarnessError::StartupTimeout)?;
                        self.expand_component_ingress_wake(event)
                    }
                    Err(mpsc::TryRecvError::Empty) if self.extensions.pending_connects == 0 => {
                        self.handle_expired_extension_startup_deadlines(Instant::now())?;
                        continue;
                    }
                    Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => {
                        return self.handle_extensions_startup_timeout();
                    }
                }
            } else {
                match self.recv_event_until(deadline) {
                    Ok(event) => event,
                    Err(StartupRecvError::Timeout) => {
                        let protected = self.protected_extension_startup_connections();
                        self.handle_expired_extension_startup_deadlines_except(
                            Instant::now(),
                            &protected,
                        )?;
                        continue;
                    }
                    Err(StartupRecvError::Fatal(error)) => return Err(error),
                    Err(StartupRecvError::Disconnected) => {
                        return self.handle_extensions_startup_timeout();
                    }
                }
            };
            self.log_event(&harness_evt);
            let on_time_ready = matches!(
                &harness_evt,
                HarnessEvent::FromConnection {
                    connection_id,
                    message,
                    decoded_at,
                    ..
                } if matches!(message.as_ref(), HarnessInputMessage::Ready(_))
                    && self.extensions.startup_deadlines.get(connection_id)
                        .is_some_and(|startup| *decoded_at <= startup.deadline)
                    && self.extensions.entries.get(connection_id)
                        .is_some_and(|entry| entry.state == ExtensionState::Handshaking)
            );
            let authenticating_observed_ready = matches!(
                &harness_evt,
                HarnessEvent::FromConnection {
                    connection_id,
                    message,
                    ..
                } if matches!(message.as_ref(), HarnessInputMessage::Hello(_))
                    && self.extensions.entries.get(connection_id)
                        .is_some_and(|entry| entry.state == ExtensionState::Spawning)
                    && self.has_observed_on_time_extension_ready_for(connection_id)
            );
            let mut protected = self.protected_extension_startup_connections();
            if on_time_ready || authenticating_observed_ready {
                let HarnessEvent::FromConnection { connection_id, .. } = &harness_evt else {
                    unreachable!("startup observation candidates are connection events");
                };
                protected.insert(connection_id.clone());
            }
            self.handle_expired_extension_startup_deadlines_except(Instant::now(), &protected)?;
            match harness_evt {
                HarnessEvent::FromConnection {
                    connection_id,
                    message,
                    frame_bytes,
                    decoded_at,
                } => {
                    let _ = self.handle_startup_from_connection_with_frame_bytes(
                        &connection_id,
                        *message,
                        frame_bytes,
                        decoded_at,
                    )?;
                }
                HarnessEvent::Disconnected { connection_id } => {
                    self.handle_startup_disconnect(&connection_id)?;
                }
                HarnessEvent::ReadFailed {
                    connection_id,
                    error,
                } => {
                    self.handle_startup_read_failure(&connection_id, error)?;
                }
                HarnessEvent::NewClient(_) => {}
                HarnessEvent::SupervisedWriterCleanupComplete { connection_id } => {
                    self.handle_supervised_writer_cleanup_complete_at(
                        &connection_id,
                        Instant::now(),
                    )?;
                }
                HarnessEvent::ComponentIngressReady => {
                    unreachable!("component ingress wakes expand before dispatch")
                }
                HarnessEvent::Command(command) => self.handle_harness_command(command)?,
            }
            self.take_pending_publish_error()?;
            if on_time_ready {
                let protected = self.protected_extension_startup_connections();
                self.handle_expired_extension_startup_deadlines_except(Instant::now(), &protected)?;
            }
            self.ensure_extension_startup_deadlines(wait_started_at);
        }
        self.extensions.startup_wait_deadline = None;
        Ok(())
    }

    /// Returns exact startup connections whose already-decoded Ready must
    /// settle before their own deadline can expire.
    fn protected_extension_startup_connections(&self) -> BTreeSet<tau_proto::ConnectionId> {
        let observations = self
            .runtime_io
            .component_ingress
            .startup_frame_observations();
        self.extensions
            .startup_deadlines
            .iter()
            .filter(|(id, startup)| self.ready_awaits_dispatch(id, startup.deadline, &observations))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Protect a decoded Ready only if authenticated or queued behind Hello.
    fn ready_awaits_dispatch(
        &self,
        id: &tau_proto::ConnectionId,
        deadline: Instant,
        observations: &[StartupFrameObservation],
    ) -> bool {
        let ready = observations.iter().any(|frame| {
            frame.kind == StartupFrameKind::Ready
                && frame.connection_id == *id
                && frame.decoded_at <= deadline
        });
        ready
            && self.extensions.entries.get(id).is_some_and(|entry| {
                entry.state == ExtensionState::Handshaking
                    || (entry.state == ExtensionState::Spawning
                        && observations.iter().any(|frame| {
                            frame.kind == StartupFrameKind::Hello && frame.connection_id == *id
                        }))
            })
    }

    /// Reports whether bounded ingress owns an on-time Ready for one exact
    /// startup connection, before phase authentication is considered.
    fn has_observed_on_time_extension_ready_for(
        &self,
        connection_id: &tau_proto::ConnectionId,
    ) -> bool {
        self.runtime_io
            .component_ingress
            .startup_frame_observations()
            .iter()
            .any(|observation| {
                observation.kind == StartupFrameKind::Ready
                    && observation.connection_id == *connection_id
                    && self
                        .extensions
                        .startup_deadlines
                        .get(&observation.connection_id)
                        .is_some_and(|startup| observation.decoded_at <= startup.deadline)
            })
    }

    /// Assign the general startup deadline only to entries that an external
    /// caller installed without a successful supervised spawn record.
    pub(super) fn ensure_extension_startup_deadlines(&mut self, now: Instant) {
        let wait_deadline = self
            .extensions
            .startup_wait_deadline
            .unwrap_or(now + STARTUP_TIMEOUT);
        for connection_id in &self.extensions.order {
            let Some(entry) = self.extensions.entries.get(connection_id) else {
                continue;
            };
            if matches!(
                entry.state,
                ExtensionState::Ready | ExtensionState::Disconnected
            ) || self.extensions.ready_received.contains(connection_id)
            {
                continue;
            }
            self.extensions
                .startup_deadlines
                .entry(connection_id.clone())
                .or_insert(StartupDeadline {
                    deadline: wait_deadline,
                    name: entry.name.clone(),
                    require: entry.require,
                });
        }
    }

    /// Return the next configured initial-readiness deadline.
    pub(super) fn next_extension_startup_deadline(&self) -> Option<Instant> {
        self.extensions
            .startup_deadlines
            .values()
            .map(|deadline| deadline.deadline)
            .chain(
                (self.extensions.pending_connects != 0)
                    .then_some(self.extensions.startup_wait_deadline)
                    .flatten(),
            )
            .min()
    }

    /// Apply every expired per-extension startup deadline.
    pub(super) fn handle_expired_extension_startup_deadlines(
        &mut self,
        now: Instant,
    ) -> Result<(), HarnessError> {
        self.handle_expired_extension_startup_deadlines_except(now, &BTreeSet::new())
    }

    /// Applies expired per-extension deadlines except exact connections whose
    /// already-decoded startup terminals still own classification.
    fn handle_expired_extension_startup_deadlines_except(
        &mut self,
        now: Instant,
        protected: &BTreeSet<tau_proto::ConnectionId>,
    ) -> Result<(), HarnessError> {
        let mut expired = self
            .extensions
            .startup_deadlines
            .iter()
            .filter_map(|(connection_id, deadline)| {
                (deadline.deadline <= now && !protected.contains(connection_id))
                    .then_some((connection_id.clone(), deadline.clone()))
            })
            .collect::<Vec<_>>();
        expired.sort_by(|(_, left), (_, right)| left.name.cmp(&right.name));
        if expired.is_empty() {
            return Ok(());
        }
        let required = expired
            .iter()
            .filter_map(|(_, deadline)| deadline.require.then_some(deadline.name.as_str()))
            .collect::<Vec<_>>();
        if !required.is_empty() {
            self.emit_info_important(&format!(
                "startup timed out waiting for required extension(s): {}",
                required.join(", ")
            ));
            return Err(HarnessError::StartupTimeout);
        }
        for (connection_id, deadline) in expired {
            self.extensions.startup_deadlines.remove(&connection_id);
            if self.extensions.entries.contains_key(&connection_id) {
                tracing::warn!(
                    target: "tau_harness::startup",
                    extension = %deadline.name,
                    "optional extension did not initialize: timed out before becoming ready"
                );
                self.disable_optional_extension(
                    &connection_id,
                    &format!(
                        "optional extension `{}` was skipped: it did not become ready before \
                         `extensions.{}.startup_timeout_seconds`. Check its command and startup \
                         logs; increase the timeout only if slow startup is expected",
                        deadline.name, deadline.name
                    ),
                );
            } else {
                self.extensions
                    .expired_startup_connects
                    .insert(connection_id, deadline);
            }
        }
        self.maybe_finish_extension_activation(None)?;
        self.take_pending_publish_error()
    }

    pub(super) fn handle_extensions_startup_timeout(&mut self) -> Result<(), HarnessError> {
        let blockers = self
            .extensions
            .entries
            .iter()
            .filter(|(connection_id, entry)| {
                !matches!(
                    entry.state,
                    ExtensionState::Ready | ExtensionState::Disconnected
                ) && !self.extensions.ready_received.contains(*connection_id)
            })
            .map(|(connection_id, _)| connection_id.clone())
            .collect();
        self.handle_extensions_startup_timeout_for(blockers)
    }

    /// Apply startup timeout policy to the supplied non-ready connections.
    pub(super) fn handle_extensions_startup_timeout_for(
        &mut self,
        timed_out: Vec<tau_proto::ConnectionId>,
    ) -> Result<(), HarnessError> {
        let blockers: Vec<_> = timed_out
            .into_iter()
            .filter_map(|connection_id| {
                self.extensions
                    .entries
                    .get(&connection_id)
                    .and_then(|entry| {
                        (!matches!(
                            entry.state,
                            ExtensionState::Ready | ExtensionState::Disconnected
                        ) && !self.extensions.ready_received.contains(&connection_id))
                        .then_some((connection_id, entry.name.clone(), entry.require))
                    })
            })
            .collect();
        let required_blockers: Vec<_> = blockers
            .iter()
            .filter_map(|(_, name, require)| require.then_some(name.as_str()))
            .collect();
        if !required_blockers.is_empty() {
            self.emit_info_important(&format!(
                "startup timed out waiting for required extension(s): {}",
                required_blockers.join(", ")
            ));
            return Err(HarnessError::StartupTimeout);
        }

        for (connection_id, name, require) in blockers {
            if require {
                continue;
            }
            tracing::warn!(
                target: "tau_harness::startup",
                extension = %name,
                "optional extension did not initialize: timed out before becoming ready"
            );
            self.disable_optional_extension(
                &connection_id,
                &format!(
                    "optional extension `{name}` was skipped: it did not become ready before \
                     `extensions.{name}.startup_timeout_seconds`. Check its command and startup \
                     logs; increase the timeout only if slow startup is expected"
                ),
            );
        }
        self.maybe_finish_extension_activation(None)?;
        self.take_pending_publish_error()?;

        if self.extensions.pending_connects == 0 && self.extensions_all_ready() {
            Ok(())
        } else {
            Err(HarnessError::StartupTimeout)
        }
    }

    // -----------------------------------------------------------------------
    // Main event loop (daemon mode)
    // -----------------------------------------------------------------------

    pub(crate) fn run_event_loop(
        &mut self,
        max_clients: Option<usize>,
    ) -> Result<(), HarnessError> {
        let mut served_clients = 0_usize;
        loop {
            self.update_ui_disconnect_policy();
            if self.ui_runtime.shutdown_requested {
                break;
            }
            if Self::should_stop_run_loop(max_clients, served_clients) {
                break;
            }
            self.checkpoint_idle_session(Instant::now(), false);
            if self
                .runtime_io
                .idle_session
                .deadline()
                .is_some_and(|deadline| deadline <= Instant::now())
                && self.runtime_io.pending_runtime_event.is_none()
            {
                // A queued input wins over an idle timeout, including one that
                // arrived while a preceding runtime deadline was processed.
                match self.runtime_io.rx.try_recv() {
                    Ok(event) => {
                        self.runtime_io.pending_runtime_event =
                            Some(self.expand_component_ingress_wake(event));
                    }
                    Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => {
                        tracing::info!(target: "tau_harness", "shutting down idle session");
                        break;
                    }
                }
            }
            let harness_evt = match self.next_runtime_event() {
                RuntimeEventWait::Event(event) => event,
                RuntimeEventWait::DeadlineElapsed => continue,
                RuntimeEventWait::Disconnected => break,
            };
            if let HarnessEvent::Command(HarnessCommand::Shutdown(cause)) = harness_evt {
                self.ui_runtime.shutdown_cause = Some(cause);
                break;
            }
            let activity = Self::is_idle_session_activity(&harness_evt);
            self.log_event(&harness_evt);
            self.handle_runtime_event(harness_evt, &mut served_clients)?;
            self.checkpoint_idle_session(Instant::now(), activity);
        }
        Ok(())
    }

    /// Keep active work alive without treating recoverable completed output as
    /// ongoing activity. Agent unload retains its stricter no-discard check.
    pub(super) fn checkpoint_idle_session(&mut self, now: Instant, activity: bool) {
        if self
            .config
            .accepted_harness_settings
            .session_idle_shutdown()
            .is_none()
        {
            return;
        }
        let busy = self
            .agent_runtime
            .agent_registry
            .agents
            .iter()
            .any(|(cid, agent)| {
                agent.identity.agent_id.as_ref().map_or_else(
                    || {
                        !matches!(agent.turn.turn_state, AgentTurnState::Idle)
                            || agent.dispatch.in_flight_prompt.is_some()
                            || !agent.dispatch.pending_prompts.is_empty()
                            || agent.execution.tools_in_flight != 0
                    },
                    |agent_id| self.agent_has_idle_preventing_work(cid, agent_id),
                )
            })
            // A coordinated start can own work before its child runtime exists.
            || !self
                .agent_runtime
                .agent_registry
                .start_coordinator
                .operations
                .is_empty()
            || !self.ui_runtime.pending_action_invocations.is_empty()
            || !self.ui_runtime.pending_retry_prompts.is_empty()
            || !self.ui_runtime.pending_bootstrap_creates.is_empty()
            || self.ui_runtime.pending_main_bootstrap.is_some()
            || self
                .extensions
                .activity_leases
                .values()
                .any(|leases| leases.is_busy());
        self.runtime_io.idle_session.checkpoint(now, busy, activity);
    }

    /// Ignore polling, diagnostics, admission, and extension housekeeping.
    fn is_idle_session_activity(event: &HarnessEvent) -> bool {
        match event {
            HarnessEvent::FromConnection { message, .. } => match message.as_ref() {
                HarnessInputMessage::Emit(emit) => matches!(
                    emit.event.as_ref(),
                    Event::UiPromptSubmitted(_)
                        | Event::UiCreateAgent(_)
                        | Event::UiCompactRequest(_)
                        | Event::UiRetryPrompt(_)
                        | Event::UiCancelPrompt(_)
                        | Event::UiRoleSelect(_)
                        | Event::AgentMessageSent(_)
                        | Event::AgentPromptSubmitted(_)
                        | Event::ExtInternalPromptSubmitRequest(_)
                        | Event::StartAgentRequest(_)
                ),
                HarnessInputMessage::ConnectedPeerMessage(_)
                | HarnessInputMessage::DirectPeerMessage(_)
                | HarnessInputMessage::LoadSessionAgent(_)
                | HarnessInputMessage::UnloadSessionAgent(_) => true,
                _ => false,
            },
            _ => false,
        }
    }

    pub(super) fn should_stop_run_loop(max_clients: Option<usize>, served_clients: usize) -> bool {
        max_clients.is_some_and(|max| max <= served_clients)
    }

    pub(super) fn next_runtime_event(&mut self) -> RuntimeEventWait {
        self.process_runtime_deadlines();
        if self
            .next_runtime_deadline()
            .is_some_and(|deadline| deadline <= Instant::now())
        {
            return RuntimeEventWait::DeadlineElapsed;
        }
        if let Some(event) = self.runtime_io.pending_runtime_event.take() {
            return RuntimeEventWait::Event(event);
        }
        if self.has_pending_long_wait_notifications() {
            return match self.runtime_io.rx.try_recv() {
                Ok(event) => RuntimeEventWait::Event(self.expand_component_ingress_wake(event)),
                Err(mpsc::TryRecvError::Empty) => RuntimeEventWait::DeadlineElapsed,
                Err(mpsc::TryRecvError::Disconnected) => RuntimeEventWait::Disconnected,
            };
        }
        // A due runtime deadline can finish the last busy work before we wait.
        // Rearm idle shutdown here so the receive wakes without another event.
        self.checkpoint_idle_session(Instant::now(), false);
        let next_work = [
            self.next_runtime_deadline(),
            self.runtime_io.idle_session.deadline(),
        ]
        .into_iter()
        .flatten()
        .min();
        let sweep = self.runtime_io.transcripts.next;
        let retirement = self.runtime_io.delegates.next();
        let deadline = next_work
            .into_iter()
            .chain(retirement)
            .fold(sweep, Instant::min);
        let timeout = deadline.saturating_duration_since(Instant::now());
        match self.runtime_io.rx.recv_timeout(timeout) {
            Ok(event) => {
                let event = self.expand_component_ingress_wake(event);
                self.runtime_io.pending_runtime_event = Some(event);
                #[cfg(test)]
                let now = self
                    .runtime_io
                    .runtime_event_receive_cut
                    .take()
                    .unwrap_or_else(Instant::now);
                #[cfg(not(test))]
                let now = Instant::now();
                self.process_runtime_deadlines_at(now);
                if self
                    .next_runtime_deadline()
                    .is_some_and(|deadline| deadline <= now)
                {
                    RuntimeEventWait::DeadlineElapsed
                } else {
                    RuntimeEventWait::Event(
                        self.runtime_io
                            .pending_runtime_event
                            .take()
                            .expect("received event remains held"),
                    )
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Only maintain between publications, after an empty receive
                // and when neither runtime deadlines nor shutdown are due.
                let now = Instant::now();
                if next_work.is_none_or(|work| now < work) {
                    if sweep <= now {
                        self.maintain_idle_transcripts(now);
                    } else if retirement.is_some_and(|due| due <= now) {
                        self.maintain_idle_delegates(now);
                    }
                }
                self.process_runtime_deadlines();
                RuntimeEventWait::DeadlineElapsed
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => RuntimeEventWait::Disconnected,
        }
    }

    pub(super) fn process_runtime_deadlines(&mut self) {
        self.process_runtime_deadlines_at(Instant::now());
    }

    pub(super) fn process_runtime_deadlines_at(&mut self, now: Instant) {
        let max_lag = self.runtime_io.event_log.max_consumer_lag();
        let lag = max_lag.map_or(0, |(_, lag)| lag);
        if self.runtime_io.live_egress_lag_warning_active && lag < LIVE_EGRESS_LAG_WARNING_POSITIONS
        {
            self.runtime_io.live_egress_lag_warning_active = false;
            self.emit_notice(
                tau_proto::notice_kind::HARNESS_NOTICE,
                tau_proto::NoticeLevel::Info,
                tau_proto::NoticePurpose::Alert,
                &format!(
                    "egress lag: status=cleared max_cursor_lag={lag} threshold={LIVE_EGRESS_LAG_WARNING_POSITIONS} positions"
                ),
            );
        }
        if let Some((target, lag)) = max_lag
            && LIVE_EGRESS_LAG_WARNING_POSITIONS <= lag
            && self
                .runtime_io
                .last_live_egress_lag_warning
                .is_none_or(|last| {
                    LIVE_EGRESS_LAG_WARNING_INTERVAL <= now.saturating_duration_since(last)
                })
        {
            self.runtime_io.last_live_egress_lag_warning = Some(now);
            self.runtime_io.live_egress_lag_warning_active = true;
            let source = self
                .runtime_io
                .bus
                .connection_for_delivery_target(target)
                .map(|connection| {
                    format!("component={} connection={}", connection.name, connection.id)
                })
                .unwrap_or_else(|| format!("consumer={:?}", target.consumer()));
            self.emit_info_important(&format!(
                "egress lag: status=active {source} max_cursor_lag={lag} threshold={LIVE_EGRESS_LAG_WARNING_POSITIONS} positions"
            ));
        }
        // ast-grep-ignore: debug-assert-expression-must-not-mutate
        debug_assert!(
            self.agent_runtime
                .agent_watch
                .long_wait_materialization_budget
                .is_none()
        );
        self.agent_runtime
            .agent_watch
            .long_wait_materialization_budget =
            Some(subagents_tool::MAX_WORK_WAIT_THRESHOLDS_PER_RUNTIME_CYCLE);
        if self.has_pending_long_wait_notifications() {
            // Publishing the backlog can itself settle waits. Do not let
            // callbacks overtake the first deadline still awaiting dispatch.
            let first = self.next_runtime_deadline().unwrap_or(now).min(now);
            self.agent_runtime.agent_watch.work_wait_cut = Some(WorkWaitCut::Before(first));
            self.drain_pending_long_wait_notifications_for_scheduler();
        }
        loop {
            // Drain one earliest deadline cohort at a time. Supplying that
            // cohort's deadline, rather than `now`, preserves deterministic
            // ordering when the event loop wakes after several classes are due.
            let background = self.next_provisional_background_deadline();
            let reminder = self.next_tool_runtime_reminder_deadline();
            let cancellation = self.next_tool_cancellation_deadline();
            let input = self.next_input_wait_deadline();
            let notification = self.next_notification_delivery_deadline();
            let work_wait = self.next_work_wait_threshold_deadline();
            let extension = self.next_extension_deadline();
            let cache = self.next_cache_refresh_deadline();
            let discovery = self.next_discovery_refresh_deadline();
            let recall = self.next_compaction_recall_deadline();
            let turn_release = self.next_turn_release_deadline();
            let start = self.retained_start_deadline();
            let provider_retry = self.next_provider_retry_deadline();
            let preview = self
                .prompt_coordination
                .context_discovery
                .pending_rendered_prompts
                .values()
                .map(|pending| pending.deadline)
                .min();
            let next_non_work = [
                notification,
                turn_release,
                input,
                background,
                reminder,
                cancellation,
                extension,
                cache,
                preview,
                discovery,
                recall,
                provider_retry,
                start,
            ]
            .into_iter()
            .flatten()
            .min();
            let next = next_non_work.into_iter().chain(work_wait).min();
            let Some(deadline) = next.filter(|deadline| *deadline <= now) else {
                break;
            };
            // Batch only crossings that would win individual dispatch.
            // Delivery during any cohort can re-enter wait synchronization,
            // so callbacks must inherit the same endpoint and tie policy.
            let end = next_non_work.unwrap_or(now).min(now);
            let cut = if notification == Some(end) || turn_release == Some(end) {
                WorkWaitCut::Before(end)
            } else {
                WorkWaitCut::Through(end)
            };
            self.agent_runtime.agent_watch.work_wait_cut = Some(cut);
            if notification == Some(deadline) {
                self.process_notification_cohort_at(deadline);
                // The notification processor owns a bounded cohort budget.
                // Return to the central loop before admitting
                // another due cohort.
                break;
            } else if turn_release == Some(deadline) {
                self.queue_turn_floor_release(deadline);
            } else if work_wait == Some(deadline) {
                let budget = self
                    .agent_runtime
                    .agent_watch
                    .long_wait_materialization_budget
                    .unwrap_or_default();
                self.process_work_wait_threshold_deadlines(cut, budget);
            } else if input == Some(deadline) {
                self.process_input_wait_deadlines(deadline);
            } else if background == Some(deadline) {
                self.process_background_deadlines_at(deadline);
            } else if reminder == Some(deadline) {
                self.process_tool_runtime_reminders_at(deadline);
            } else if cancellation == Some(deadline) {
                self.process_tool_cancellation_deadlines(deadline);
            } else if cache == Some(deadline) {
                self.process_cache_refresh_deadline();
            } else if preview == Some(deadline) {
                self.process_rendered_preview_deadlines(deadline);
            } else if discovery == Some(deadline) {
                self.process_discovery_refresh_deadlines(deadline);
            } else if recall == Some(deadline) {
                self.expire_compaction_recall(deadline);
            } else if start == Some(deadline) {
                self.resolve_retained_start(now);
            } else if provider_retry == Some(deadline) {
                self.process_provider_retry_deadlines(deadline);
                break;
            } else {
                self.process_extension_deadlines_at(deadline, now);
            }
        }
        self.agent_runtime
            .agent_watch
            .long_wait_materialization_budget = None;
        self.agent_runtime.agent_watch.work_wait_cut = None;
    }

    pub(super) fn next_runtime_deadline(&self) -> Option<Instant> {
        [
            self.next_provisional_background_deadline(),
            self.next_tool_runtime_reminder_deadline(),
            self.next_tool_cancellation_deadline(),
            self.next_input_wait_deadline(),
            self.next_notification_delivery_deadline(),
            self.next_turn_release_deadline(),
            self.next_work_wait_threshold_deadline(),
            self.next_extension_deadline(),
            self.next_cache_refresh_deadline(),
            self.next_discovery_refresh_deadline(),
            self.next_compaction_recall_deadline(),
            self.retained_start_deadline(),
            self.next_provider_retry_deadline(),
            self.prompt_coordination
                .context_discovery
                .pending_rendered_prompts
                .values()
                .map(|pending| pending.deadline)
                .min(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(super) fn next_cache_refresh_deadline(&self) -> Option<Instant> {
        self.provider_runtime.cache_residency.next_deadline()
    }

    pub(super) fn process_cache_refresh_deadline(&mut self) {
        let cancellations = self.provider_runtime.cache_residency.expire_deadlines();
        self.send_cache_refresh_cancellations(cancellations);
        for refresh in self.provider_runtime.cache_residency.admit() {
            if self.provider_profile_is_cooling(&refresh.connection_id, &refresh.provider) {
                self.provider_runtime
                    .cache_residency
                    .finish(&refresh.connection_id, &refresh.request.refresh_id);
                continue;
            }
            tracing::debug!(
                target: "tau_harness",
                provider = %refresh.provider,
                agent_id = %refresh.request.prompt.agent_id,
                "dispatching bounded Provider cache refresh",
            );
            let refresh_id = refresh.request.refresh_id.clone();
            let message =
                HarnessOutputMessage::deliver(Event::AgentCacheRefreshRequested(refresh.request));
            // The refresh wraps a previously admitted prompt with different
            // metadata, so its complete frame needs independent admission too.
            let delivered = protocol_message_fits(&message)
                && self
                    .runtime_io
                    .bus
                    .send_to(
                        &refresh.connection_id,
                        Some(crate::harness::harness_connection_id()),
                        message,
                    )
                    .is_ok_and(|report| !report.delivered_to.is_empty());
            if !delivered {
                self.provider_runtime
                    .cache_residency
                    .finish(&refresh.connection_id, &refresh_id);
            }
        }
    }

    pub(super) fn send_cache_refresh_cancellations(
        &mut self,
        cancellations: Vec<crate::provider_cache_residency::CacheRefreshCancel>,
    ) {
        for cancellation in cancellations {
            let _ = self.runtime_io.bus.send_to(
                &cancellation.connection_id,
                Some(crate::harness::harness_connection_id()),
                HarnessOutputMessage::deliver(Event::AgentCacheRefreshCancelRequested(
                    cancellation.request,
                )),
            );
        }
    }

    pub(super) fn preempt_cache_refresh_for_prompt(&mut self, prompt: &AgentPromptCreated) {
        let cancellations = self
            .provider_runtime
            .cache_residency
            .cancel_real(&prompt.model.provider, &prompt.agent_id);
        self.send_cache_refresh_cancellations(cancellations);
    }

    /// End refresh eligibility independently of durable tool terminal
    /// ownership.
    pub(super) fn leave_cache_refresh_tool_window(&mut self, call_id: &str) {
        let cancellations = self
            .provider_runtime
            .cache_residency
            .leave_tool_window(call_id);
        self.send_cache_refresh_cancellations(cancellations);
    }

    pub(super) fn clear_cache_refreshes(
        &mut self,
        reason: tau_proto::ProviderCacheRefreshCancelReason,
    ) {
        #[cfg(test)]
        {
            self.provider_runtime.cache_refresh_clear_count += 1;
        }
        let cancellations = self.provider_runtime.cache_residency.clear(reason);
        self.send_cache_refresh_cancellations(cancellations);
    }

    /// Exclude already decoded handshakes from both wake selection and
    /// expiry. Otherwise a due timer can starve the very frame it protects.
    fn pending_replacement_deadlines(
        &self,
    ) -> impl Iterator<Item = (&tau_proto::ConnectionId, Instant)> {
        let deadlines = &self.extensions.replacement_ready_deadlines;
        let mut observations = Vec::new();
        if !deadlines.is_empty() {
            observations = self
                .runtime_io
                .component_ingress
                .startup_frame_observations();
            observations.extend(
                self.runtime_io
                    .pending_runtime_event
                    .as_ref()
                    .and_then(HarnessEvent::startup_frame_observation),
            );
        }
        deadlines.iter().filter_map(move |(id, &deadline)| {
            (!self.ready_awaits_dispatch(id, deadline, &observations)).then_some((id, deadline))
        })
    }

    /// Runtime failures isolate the generation and retain its ordinary restart
    /// budget.
    pub(super) fn timeout_replacement(&mut self, id: &tau_proto::ConnectionId, now: Instant) {
        let name = &self.extensions.entries[id].name;
        self.emit_notice(
            tau_proto::notice_kind::HARNESS_INTERNAL_WARNING,
            tau_proto::NoticeLevel::Critical,
            tau_proto::NoticePurpose::Alert,
            &format!("extension `{name}` disconnected: replacement did not become ready within `extensions.{name}.startup_timeout_seconds`"),
        );
        self.handle_disconnect_at(id, now);
    }

    pub(super) fn next_extension_deadline(&self) -> Option<Instant> {
        self.extensions
            .cleanup_deadlines
            .values()
            .chain(self.extensions.restart_deadlines.values())
            .copied()
            .chain(
                self.pending_replacement_deadlines()
                    .map(|(_, deadline)| deadline),
            )
            .chain(self.next_handoff_deadline())
            .chain(self.runtime_io.sockets.deadline())
            .min()
    }

    pub(super) fn process_extension_deadlines_at(&mut self, deadline: Instant, now: Instant) {
        self.expire_handoffs(deadline);
        self.expire_sockets(deadline);
        let mut expired = self
            .pending_replacement_deadlines()
            .filter(|(_, due)| *due == deadline)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        expired.sort();
        for id in expired {
            if self
                .extensions
                .replacement_ready_deadlines
                .contains_key(&id)
            {
                self.timeout_replacement(&id, now);
            }
        }
        let cleanup = self
            .extensions
            .order
            .iter()
            .filter(|connection_id| {
                self.extensions.cleanup_deadlines.get(*connection_id) == Some(&deadline)
            })
            .cloned()
            .collect::<Vec<_>>();
        for connection_id in cleanup {
            self.extensions.cleanup_deadlines.remove(&connection_id);
            if let Some(writer) = self.extensions.supervised_writers.get(&connection_id) {
                writer.fire_watchdog();
            }
        }

        let restarts = self
            .extensions
            .order
            .iter()
            .filter(|connection_id| {
                self.extensions.restart_deadlines.get(*connection_id) == Some(&deadline)
            })
            .cloned()
            .collect::<Vec<_>>();
        for connection_id in restarts {
            self.extensions.restart_deadlines.remove(&connection_id);
            if let Err(error) = self.try_respawn_supervised_extension(&connection_id) {
                tracing::warn!(
                    target: "tau_harness::startup",
                    connection_id = %connection_id,
                    error = %error,
                    "automatic extension restart failed"
                );
                self.schedule_extension_restart_at(&connection_id, now.max(Instant::now()));
            }
        }
    }

    pub(super) fn handle_runtime_event(
        &mut self,
        harness_evt: HarnessEvent,
        served_clients: &mut usize,
    ) -> Result<(), HarnessError> {
        match harness_evt {
            HarnessEvent::FromConnection {
                connection_id,
                message,
                frame_bytes,
                decoded_at,
            } => self.handle_runtime_connection_message(
                connection_id,
                message,
                frame_bytes,
                decoded_at,
                served_clients,
            )?,
            HarnessEvent::Disconnected { connection_id } => {
                self.handle_runtime_disconnect(connection_id, served_clients)?;
            }
            HarnessEvent::ReadFailed {
                ref connection_id, ..
            } if self.is_retired_extension_connection(connection_id) => {}
            HarnessEvent::ReadFailed {
                connection_id,
                error,
            } => {
                if self.extensions.entries.contains_key(&connection_id) {
                    self.handle_extension_protocol_failure(
                        &connection_id,
                        format!("extension protocol decode failed: {error}"),
                    )?;
                } else {
                    self.handle_runtime_disconnect(connection_id, served_clients)?;
                }
            }
            HarnessEvent::NewClient(stream) => {
                self.accept_client(stream)?;
            }
            HarnessEvent::SupervisedWriterCleanupComplete { connection_id } => {
                self.handle_supervised_writer_cleanup_complete_at(&connection_id, Instant::now())?;
            }
            HarnessEvent::ComponentIngressReady => {
                unreachable!("component ingress wakes expand before dispatch")
            }
            HarnessEvent::Command(command) => self.handle_harness_command(command)?,
        }
        self.take_pending_publish_error()
    }

    pub(super) fn handle_runtime_connection_message(
        &mut self,
        connection_id: ConnectionId,
        message: Box<HarnessInputMessage>,
        frame_bytes: tau_proto::ProtocolMessageBytes,
        received_at: Instant,
        served_clients: &mut usize,
    ) -> Result<(), HarnessError> {
        if matches!(
            message.as_ref(),
            HarnessInputMessage::UiDebugEventStatsRequest(_)
        ) && !self
            .ui_runtime
            .pending_socket_admission
            .contains(&connection_id)
            && !self.extensions.entries.contains_key(&connection_id)
        {
            let _disposition =
                self.handle_client_message_disposition_at(&connection_id, *message, received_at)?;
            return Ok(());
        }
        let origin = self
            .runtime_io
            .bus
            .connection(&connection_id)
            .map(|m| m.origin.clone());
        match origin {
            Some(ConnectionOrigin::Socket) => {
                if self.is_authorized_ui_shutdown_request(&connection_id, &message) {
                    self.request_canonical_shutdown(ShutdownCause::RemoteKillRequest);
                }
                let is_hello = matches!(message.as_ref(), HarnessInputMessage::Hello(_));
                self.handle_ui_quit_request(&connection_id, &message);
                let disposition = self.handle_client_message_disposition_at(
                    &connection_id,
                    *message,
                    received_at,
                )?;
                if is_hello && matches!(disposition, ClientMessageDisposition::Continue) {
                    self.publish_ui_quit_dispositions();
                }
                let close = match disposition {
                    ClientMessageDisposition::Continue => false,
                    ClientMessageDisposition::Close => true,
                    ClientMessageDisposition::CloseAfterReply => {
                        self.close_rejected_client_writer(&connection_id);
                        true
                    }
                };
                if close {
                    let was_runtime_probe =
                        self.ui_runtime.runtime_probe_peers.remove(&connection_id);
                    self.handle_disconnect(&connection_id);
                    if !was_runtime_probe {
                        *served_clients += 1;
                    }
                }
            }
            Some(_) => {
                self.handle_extension_message_with_frame_bytes(
                    &connection_id,
                    *message,
                    frame_bytes,
                    received_at,
                )?;
            }
            None => {}
        }
        Ok(())
    }

    pub(super) fn is_authorized_ui_shutdown_request(
        &self,
        connection_id: &tau_proto::ConnectionId,
        message: &HarnessInputMessage,
    ) -> bool {
        matches!(message, HarnessInputMessage::UiShutdownRequest(_))
            && self.is_attached_socket_ui(connection_id)
    }

    /// Stop serving and report the decision before canonical teardown.
    pub(super) fn request_canonical_shutdown(&mut self, cause: ShutdownCause) {
        self.ui_runtime.shutdown_requested = true;
        self.ui_runtime.shutdown_cause = Some(cause);
        self.publish_ui_quit_dispositions();
    }

    /// Apply the last-authenticated-UI rule without letting probes or pending
    /// connections acquire session-lifetime authority.
    pub(super) fn update_ui_disconnect_policy(&mut self) {
        let any_ui = self.has_participating_ui_except(None);
        self.ui_runtime.ever_attached |= any_ui;
        if self.ui_runtime.exit_on_disconnect && self.ui_runtime.ever_attached && !any_ui {
            self.ui_runtime.shutdown_requested = true;
        }
    }

    /// Count only admitted UI participants, never probes or acknowledged exits.
    fn has_participating_ui_except(&self, excluded: Option<&ConnectionId>) -> bool {
        self.ui_runtime.client_writers.keys().any(|id| {
            self.is_attached_socket_ui(id)
                && Some(id) != excluded
                && !self.ui_runtime.pending_socket_admission.contains(id)
                && !self.ui_runtime.quitting_uis.contains(id)
        })
    }

    /// Authoritative ordinary-quit classification for an admitted UI, shared by
    /// execution and any read-only presentation of the current policy.
    pub(super) fn ui_quit_disposition(
        &self,
        connection_id: &ConnectionId,
    ) -> tau_proto::UiQuitDisposition {
        if self.ui_runtime.shutdown_requested
            || (self.ui_runtime.exit_on_disconnect
                && !self.has_participating_ui_except(Some(connection_id)))
        {
            tau_proto::UiQuitDisposition::Terminating
        } else {
            tau_proto::UiQuitDisposition::Detached
        }
    }

    /// Publish each participating UI's current ordinary-quit presentation
    /// state.
    ///
    /// Every recipient receives its own classification because another UI's
    /// presence changes whether this UI would be the last participant.
    pub(super) fn publish_ui_quit_dispositions(&mut self) {
        let participants = self
            .ui_runtime
            .client_writers
            .keys()
            .filter(|id| {
                self.is_attached_socket_ui(id)
                    && !self.ui_runtime.pending_socket_admission.contains(*id)
                    && !self.ui_runtime.quitting_uis.contains(*id)
            })
            .cloned()
            .collect::<Vec<_>>();
        for connection_id in participants {
            let _ = self.runtime_io.bus.send_to(
                &connection_id,
                None,
                HarnessOutputMessage::UiQuitDispositionChanged(
                    tau_proto::UiQuitDispositionChanged {
                        disposition: self.ui_quit_disposition(&connection_id),
                    },
                ),
            );
        }
    }

    /// Atomically release one UI's participation and return the harness's
    /// disposition. Explicit detach clears policy before any acknowledgment.
    pub(super) fn handle_ui_quit_request(
        &mut self,
        connection_id: &ConnectionId,
        message: &HarnessInputMessage,
    ) {
        let HarnessInputMessage::UiQuitRequest(request) = message else {
            return;
        };
        if !self.is_attached_socket_ui(connection_id)
            || self
                .ui_runtime
                .pending_socket_admission
                .contains(connection_id)
        {
            return;
        }
        self.ui_runtime.ever_attached = true;
        if request.detach {
            self.ui_runtime.exit_on_disconnect = false;
        }
        let disposition = self.ui_quit_disposition(connection_id);
        self.ui_runtime.quitting_uis.insert(connection_id.clone());
        self.ui_runtime.shutdown_requested |=
            disposition == tau_proto::UiQuitDisposition::Terminating;
        let _ = self.runtime_io.bus.send_to(
            connection_id,
            None,
            HarnessOutputMessage::UiQuitResult(tau_proto::UiQuitResult {
                request_id: request.request_id.clone(),
                disposition,
            }),
        );
        self.publish_ui_quit_dispositions();
    }

    pub(super) fn handle_runtime_disconnect(
        &mut self,
        connection_id: ConnectionId,
        served_clients: &mut usize,
    ) -> Result<(), HarnessError> {
        if self.is_retired_extension_connection(&connection_id) {
            return Ok(());
        }
        let was_provider = self.is_provider_extension(&connection_id);
        // Remember participation before removing the final UI; startup and
        // runtime EOF can arrive before the next policy checkpoint.
        self.ui_runtime.ever_attached |= self.is_attached_socket_ui(&connection_id)
            && !self
                .ui_runtime
                .pending_socket_admission
                .contains(&connection_id);
        let was_runtime_probe = self.ui_runtime.runtime_probe_peers.remove(&connection_id);
        let was_socket = self
            .runtime_io
            .bus
            .connection(&connection_id)
            .is_some_and(|m| m.origin == ConnectionOrigin::Socket);
        self.handle_disconnect(&connection_id);
        self.update_ui_disconnect_policy();
        self.publish_ui_quit_dispositions();
        if was_socket && !was_runtime_probe {
            *served_clients += 1;
        }
        if was_provider {
            return Err(provider_disconnected_error());
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Client acceptance
    // -----------------------------------------------------------------------

    pub(crate) fn accept_client(
        &mut self,
        stream: UnixStream,
    ) -> Result<ConnectionId, HarnessError> {
        let write_stream = stream.try_clone()?;
        let shutdown_stream = stream.try_clone()?;
        self.accept_client_io(
            stream,
            write_stream,
            Some(shutdown_stream),
            ConnectionOrigin::Socket,
            ClientWriterFailure::Report,
        )
    }

    pub(crate) fn accept_stdio_client(&mut self) -> Result<ConnectionId, HarnessError> {
        self.accept_initial_ui_io(io::stdin(), io::stdout())
    }

    /// Admits the owned initial UI through the same authenticated UI route as
    /// an attached socket, while retaining its original writer-failure policy.
    pub(super) fn accept_initial_ui_io<R, W>(
        &mut self,
        read: R,
        write: W,
    ) -> Result<ConnectionId, HarnessError>
    where
        R: io::Read + Send + 'static,
        W: io::Write + Send + 'static,
    {
        self.accept_client_io(
            read,
            write,
            None,
            ConnectionOrigin::Socket,
            ClientWriterFailure::AwaitIngress,
        )
    }

    pub(super) fn accept_client_io<R, W>(
        &mut self,
        read: R,
        write: W,
        socket_shutdown: Option<UnixStream>,
        origin: ConnectionOrigin,
        writer_failure: ClientWriterFailure,
    ) -> Result<ConnectionId, HarnessError>
    where
        R: io::Read + Send + 'static,
        W: io::Write + Send + 'static,
    {
        let writer_tx = match writer_failure {
            ClientWriterFailure::Report => crate::event::spawn_writer_thread(write, None),
            ClientWriterFailure::AwaitIngress => {
                crate::event::spawn_initial_stdio_writer_thread(write, None)
            }
        };
        let conn_id = self.runtime_io.bus.reserve_connection_id();
        let sink = ChannelSink::new(
            &writer_tx,
            path_std_sync::Arc::clone(&self.runtime_io.event_log),
            self.runtime_io.tx.clone(),
            conn_id.clone(),
        )
        .map_err(|error| HarnessError::Io(io::Error::other(error)))?;
        let consumer = sink.handle();
        let socket_origin = origin == ConnectionOrigin::Socket;
        let connected_id = self.runtime_io.bus.connect(Connection::new(
            PendingConnectionMetadata {
                id: Some(conn_id.clone()),
                name: tau_proto::ExtensionName::parse("socket-ui")
                    .expect("socket UI name must satisfy the extension identifier grammar"),
                kind: if socket_origin {
                    ClientKind::External
                } else {
                    ClientKind::Ui
                },
                origin,
            },
            Box::new(sink),
        ));
        debug_assert_eq!(connected_id, conn_id);
        let lifecycle = match socket_shutdown {
            Some(stream) => ClientWriterLifecycle::socket(consumer, stream),
            None => ClientWriterLifecycle::generic(consumer),
        };
        self.ui_runtime
            .client_writers
            .insert(conn_id.clone(), lifecycle);
        if socket_origin {
            self.ui_runtime
                .pending_socket_admission
                .insert(conn_id.clone());
        }
        spawn_reader_thread(
            conn_id.clone(),
            read,
            self.runtime_io.component_ingress_tx.clone(),
        );
        Ok(conn_id)
    }

    /// Queues a reason-bearing terminal after canonical shutdown publications.
    ///
    /// Directed control frames reach every attached UI regardless of event
    /// subscriptions, without interception or persistence. The existing bounded
    /// writer drain owns delivery and closure even when a UI stops reading.
    pub(super) fn send_requested_shutdown_disconnects(&mut self) {
        let reason = match self.ui_runtime.shutdown_cause {
            Some(ShutdownCause::RemoteKillRequest) => {
                "session is shutting down: remote kill request"
            }
            Some(ShutdownCause::AgentToolRequest) => "session is shutting down: agent tool request",
            _ => return,
        };
        for client_id in self.ui_runtime.client_writers.keys() {
            if self.is_attached_socket_ui(client_id) {
                let _ = self.runtime_io.bus.send_to(
                    client_id,
                    None,
                    HarnessOutputMessage::Disconnect(Disconnect {
                        reason: Some(reason.to_owned()),
                    }),
                );
            }
        }
    }

    pub(crate) fn send_startup_disconnect_to_initial_client(
        &mut self,
        client_id: Option<&ConnectionId>,
        error: &dyn std::fmt::Display,
    ) {
        let Some(client_id) = client_id else {
            return;
        };
        let _ = self.runtime_io.bus.send_to(
            client_id,
            None,
            HarnessOutputMessage::Disconnect(Disconnect {
                reason: Some(format!("harness startup failed: {error}")),
            }),
        );
        let Some(writer) = self.ui_runtime.client_writers.remove(client_id) else {
            return;
        };
        writer.close_after_current_for_startup(STARTUP_DISCONNECT_GRACE);
    }

    /// Transfers a rejected writer to terminal-delivery ownership.
    ///
    /// Actual Unix sockets close asynchronously after a bounded grace. Generic
    /// stdio keeps the pre-existing synchronous drain contract.
    pub(super) fn close_rejected_client_writer(&mut self, client_id: &ConnectionId) {
        let Some(writer) = self.ui_runtime.client_writers.remove(client_id) else {
            return;
        };
        writer.close_after_current_for_rejection(REJECTED_SOCKET_DISCONNECT_GRACE);
    }

    // -----------------------------------------------------------------------
    // Event handlers
    // -----------------------------------------------------------------------
}
