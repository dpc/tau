//! Owns startup connection acceptance, configured extension spawning, and
//! startup commands.
//!
//! This boundary preserves the configured same-user extension trust model and
//! startup protocol.

use super::*;
use crate::debug_log::DebugEventSensitivity;
use crate::event::StartupFrameKind;

/// Startup deadline work can fail before the next transport receive.
#[derive(Debug)]
pub(super) enum StartupRecvError {
    Timeout,
    Disconnected,
    Fatal(HarnessError),
}

impl StartupRecvError {
    /// Preserve the waiter's existing timeout classification for transport
    /// failures.
    pub(super) fn or_timeout(self, timeout: HarnessError) -> HarnessError {
        match self {
            Self::Fatal(error) => error,
            Self::Timeout | Self::Disconnected => timeout,
        }
    }
}

impl Harness {
    /// Return whether this harness accepts bare inter-session messages.
    pub(crate) fn has_peer_entrypoint(&self) -> bool {
        self.main_agent_id().is_some()
            || self.config.accepted_harness_settings.main_role().is_some()
    }

    pub(super) fn accept_initial_client(
        &mut self,
        initial_client: Option<InitialClient>,
        initial_client_error_stream: &mut Option<InitialClientStartupErrorOutput>,
    ) -> Result<Option<ConnectionId>, HarnessError> {
        let Some(initial_client) = initial_client else {
            return Ok(None);
        };
        let client_id = match initial_client {
            InitialClient::Stdio { .. } => self.accept_stdio_client()?,
            #[cfg(test)]
            InitialClient::Stream(stream) => self.accept_client(stream)?,
        };
        *initial_client_error_stream = None;
        Ok(Some(client_id))
    }

    pub(super) fn spawn_configured_extensions(
        &mut self,
        config: &Config,
        sessions_dir: &Path,
        eager_session_id: &str,
        extension_secrets: &crate::secrets::ResolvedExtensionSecrets,
        startup_started_at: Instant,
    ) -> Result<(), HarnessError> {
        let mut next_iid = instance_id_factory();
        for ext_config in config.extensions.values() {
            if extension_secrets
                .skipped_extensions
                .contains(&ext_config.name)
            {
                continue;
            }
            let kind = match ext_config.role.as_deref() {
                Some("provider") => ClientKind::Provider,
                _ => ClientKind::Tool,
            };

            let log_path = if self.session_runtime.storage_mode.is_ephemeral() {
                None
            } else {
                Some(
                    extension_stderr_log_path(sessions_dir, eager_session_id, &ext_config.name)
                        .map_err(|error| HarnessError::Participant(error.to_string()))?,
                )
            };
            let spawned = match spawn_supervised(
                ext_config,
                kind.clone(),
                &self.session_runtime.current_session_id,
                log_path,
                &self.runtime_io.tx,
                &self.runtime_io.component_ingress_tx,
                &self.session_runtime.state_dir,
                self.session_runtime.storage_mode.is_memory_only(),
                self.config
                    .provider_settings_snapshots
                    .get(ext_config.name.as_str())
                    .unwrap_or(&BTreeMap::new()),
                self.extensions.stderr_mirror.as_ref(),
                0,
            ) {
                Ok(spawned) => spawned,
                Err(error) if !ext_config.require => {
                    tracing::warn!(
                        target: "tau_harness::startup",
                        error = %error,
                        "optional extension did not initialize during spawn"
                    );
                    self.emit_optional_extension_skipped(&error.to_string());
                    continue;
                }
                Err(error) => return Err(error),
            };
            let conn_id = spawned.connection_id.clone();
            self.extensions.startup_deadlines.insert(
                conn_id.clone(),
                StartupDeadline {
                    deadline: Instant::now() + ext_config.startup_timeout,
                    name: tau_proto::ExtensionName::parse(ext_config.name.clone())
                        .expect("validated extension config name must remain canonical"),
                    require: ext_config.require,
                },
            );
            tracing::info!(
                target: "tau_harness::startup",
                extension = %ext_config.name,
                pid = spawned.child_pid,
                elapsed_ms = startup_started_at.elapsed().as_millis(),
                "extension spawned",
            );

            self.extensions
                .staged_connects
                .push_back(ExtensionConnectCommand {
                    entry: ExtensionEntry {
                        name: tau_proto::ExtensionName::parse(ext_config.name.clone())
                            .expect("validated extension config name must remain canonical"),
                        instance_id: next_iid(),
                        connection_id: conn_id,
                        kind: kind.clone(),
                        peer_capabilities: Default::default(),
                        build_identity: None,
                        tool_prefix: ext_config.tool_prefix.clone(),
                        require: ext_config.require,
                        respawn_allowed: true,
                        pid: Some(spawned.child_pid),
                        in_process_thread: None,
                        supervised_config: Some(ext_config.clone()),
                        secrets: extension_secrets
                            .secrets
                            .get(&ext_config.name)
                            .cloned()
                            .unwrap_or_default(),
                        absent_optional_secrets: extension_secrets
                            .absent_optional_secrets
                            .get(&ext_config.name)
                            .cloned()
                            .unwrap_or_default(),
                        restart_attempt: 0,
                        state: ExtensionState::Spawning,
                        protocol_io: spawned.protocol_io,
                    },
                    origin: ConnectionOrigin::Supervised,
                    writer_tx: spawned.writer_tx,
                    initialized_ack: spawned.initialized_ack,
                    supervised_writer: Some(spawned.writer),
                    replaces: None,
                });
        }
        self.queue_staged_connects()
    }

    pub(super) fn wait_for_initial_ui_subscribe(&mut self) -> Result<(), HarnessError> {
        self.wait_for_initial_ui_subscribe_at(Instant::now())
    }

    /// Waits for the initial authenticated UI Subscribe using an exact deadline
    /// anchor supplied by production or deterministic tests.
    pub(super) fn wait_for_initial_ui_subscribe_at(
        &mut self,
        started_at: Instant,
    ) -> Result<(), HarnessError> {
        let deadline = started_at + STARTUP_TIMEOUT;
        loop {
            self.take_pending_publish_error()?;
            let harness_evt = self
                .recv_startup_event(started_at)
                .map_err(|error| error.or_timeout(HarnessError::StartupTimeout))?;
            self.log_event(&harness_evt);
            match harness_evt {
                HarnessEvent::FromConnection {
                    connection_id,
                    message,
                    frame_bytes,
                    decoded_at,
                } => {
                    if self.handle_startup_from_connection_with_frame_bytes(
                        &connection_id,
                        *message,
                        frame_bytes,
                        decoded_at,
                    )? {
                        if deadline < decoded_at {
                            return Err(HarnessError::StartupTimeout);
                        }
                        return Ok(());
                    }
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
                HarnessEvent::NewClient(stream) => {
                    self.accept_client(stream)?;
                }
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
        }
    }

    pub(super) fn recv_startup_event(
        &mut self,
        started_at: Instant,
    ) -> Result<HarnessEvent, StartupRecvError> {
        let deadline = started_at + STARTUP_TIMEOUT;
        if deadline > Instant::now() {
            match self.recv_event_until(deadline) {
                Ok(event) => return Ok(event),
                Err(StartupRecvError::Timeout)
                    if self.has_observed_on_time_initial_subscribe(deadline) => {}
                Err(error) => return Err(error),
            }
        }
        match self.runtime_io.rx.try_recv() {
            Ok(event) => Ok(self.expand_component_ingress_wake(event)),
            Err(mpsc::TryRecvError::Empty)
                if self.has_observed_on_time_initial_subscribe(deadline) =>
            {
                self.runtime_io
                    .rx
                    .recv()
                    .map(|event| self.expand_component_ingress_wake(event))
                    .map_err(|_| StartupRecvError::Disconnected)
            }
            Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => {
                Err(StartupRecvError::Timeout)
            }
        }
    }

    /// Reports whether bounded ingress already owns a Subscribe decoded within
    /// the initial UI's startup window.
    fn has_observed_on_time_initial_subscribe(&self, deadline: Instant) -> bool {
        self.runtime_io
            .component_ingress
            .startup_frame_observations()
            .iter()
            .any(|observation| {
                observation.kind == StartupFrameKind::Subscribe
                    && observation.decoded_at <= deadline
            })
    }

    /// Replaces a non-payload ingress wake with its bounded component payload.
    pub(super) fn expand_component_ingress_wake(&self, event: HarnessEvent) -> HarnessEvent {
        if matches!(event, HarnessEvent::ComponentIngressReady) {
            let started = Instant::now();
            let taken = self
                .runtime_io
                .component_ingress
                .take_ready_with_diagnostic()
                .expect("component ingress wake must own one payload");
            let handoff_us = started.elapsed().as_micros();
            ComponentIngress::trace_take_diagnostic(taken.diagnostic);
            if let Some(cut) = taken.turn_release {
                self.post_turn_floor_release(cut);
            }
            let event = taken.event;
            if let Some(traffic_class) = event.prompt_traffic_class() {
                tracing::trace!(
                    target: "tau_harness::prompt_ingress",
                    stage = "take_ready_to_runtime_handoff",
                    traffic_class,
                    take_ready_to_runtime_handoff_us = handoff_us,
                    "content-free component ingress stage"
                );
            }
            event
        } else {
            event
        }
    }

    /// Receive one harness event without crossing `deadline`, while continuing
    /// to service ordinary runtime deadlines.
    pub(super) fn recv_event_until(
        &mut self,
        deadline: Instant,
    ) -> Result<HarnessEvent, StartupRecvError> {
        loop {
            self.process_runtime_deadlines();
            self.take_pending_publish_error()
                .map_err(StartupRecvError::Fatal)?;
            // Runtime processing may have spawned a replacement with an
            // earlier deadline. Let the readiness loop classify decoded Ready
            // frames before expiring it.
            let deadline = self
                .extensions
                .startup_wait_deadline
                .and_then(|_| self.next_extension_startup_deadline())
                .map_or(deadline, |next| deadline.min(next));
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(StartupRecvError::Timeout);
            }
            let wait = self
                .next_runtime_deadline()
                .map(|deadline| {
                    deadline
                        .saturating_duration_since(Instant::now())
                        .min(remaining)
                })
                .unwrap_or(remaining);
            match self.runtime_io.rx.recv_timeout(wait) {
                Ok(event) => return Ok(self.expand_component_ingress_wake(event)),
                Err(mpsc::RecvTimeoutError::Timeout)
                    if Instant::now() < deadline && self.next_runtime_deadline().is_some() =>
                {
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => return Err(StartupRecvError::Timeout),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(StartupRecvError::Disconnected);
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn handle_startup_from_connection(
        &mut self,
        connection_id: &tau_proto::ConnectionId,
        message: HarnessInputMessage,
    ) -> Result<bool, HarnessError> {
        let frame_bytes = tau_proto::ProtocolMessageBytes::new(
            tau_proto::encode_message_to_vec(&message)
                .expect("synthetic startup message must encode")
                .len() as u64,
        )
        .expect("an encoded startup message is nonempty");
        self.handle_startup_from_connection_with_frame_bytes(
            connection_id,
            message,
            frame_bytes,
            Instant::now(),
        )
    }

    pub(super) fn handle_startup_from_connection_with_frame_bytes(
        &mut self,
        connection_id: &tau_proto::ConnectionId,
        message: HarnessInputMessage,
        frame_bytes: tau_proto::ProtocolMessageBytes,
        received_at: Instant,
    ) -> Result<bool, HarnessError> {
        if matches!(&message, HarnessInputMessage::UiDebugEventStatsRequest(_))
            && !self
                .ui_runtime
                .pending_socket_admission
                .contains(connection_id)
            && !self.extensions.entries.contains_key(connection_id)
        {
            let _disposition =
                self.handle_client_message_disposition_at(connection_id, message, received_at)?;
            self.take_pending_publish_error()?;
            return Ok(false);
        }
        let origin = self
            .runtime_io
            .bus
            .connection(connection_id)
            .map(|m| m.origin.clone());
        let subscribed = match origin {
            Some(ConnectionOrigin::Socket) => {
                let shutdown_requested =
                    self.is_authorized_ui_shutdown_request(connection_id, &message);
                let is_hello = matches!(&message, HarnessInputMessage::Hello(_));
                let subscribed = matches!(&message, HarnessInputMessage::Subscribe(_))
                    && self.is_attached_socket_ui(connection_id);
                if shutdown_requested {
                    self.ui_runtime.shutdown_requested = true;
                    self.publish_ui_quit_dispositions();
                }
                self.handle_ui_quit_request(connection_id, &message);
                let disposition =
                    self.handle_client_message_disposition_at(connection_id, message, received_at)?;
                if is_hello && matches!(disposition, ClientMessageDisposition::Continue) {
                    self.publish_ui_quit_dispositions();
                }
                let close = match disposition {
                    ClientMessageDisposition::Continue => false,
                    ClientMessageDisposition::Close => true,
                    ClientMessageDisposition::CloseAfterReply => {
                        self.close_rejected_client_writer(connection_id);
                        true
                    }
                };
                if close {
                    self.handle_disconnect(connection_id);
                    return Err(HarnessError::Participant(
                        "initial UI disconnected during startup handshake".to_owned(),
                    ));
                } else {
                    subscribed
                }
            }
            Some(_) => {
                self.handle_extension_message_with_frame_bytes(
                    connection_id,
                    message,
                    frame_bytes,
                    received_at,
                )?;
                false
            }
            None => false,
        };
        self.take_pending_publish_error()?;
        Ok(subscribed)
    }

    pub(super) fn handle_startup_disconnect(
        &mut self,
        connection_id: &tau_proto::ConnectionId,
    ) -> Result<(), HarnessError> {
        if self.is_retired_extension_connection(connection_id) {
            return Ok(());
        }
        let name = self
            .runtime_io
            .bus
            .connection(connection_id)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| {
                tau_proto::ExtensionName::parse(connection_id.to_string())
                    .expect("allocated connection id must satisfy the extension-name grammar")
            });
        let was_socket = self
            .runtime_io
            .bus
            .connection(connection_id)
            .is_some_and(|m| m.origin == ConnectionOrigin::Socket);
        let was_provider = self.is_provider_extension(connection_id);
        let optional_pre_ready_extension = !self.extensions.initial_tool_preflight_complete
            && self
                .extensions
                .entries
                .get(connection_id)
                .is_some_and(|entry| !entry.require && entry.state != ExtensionState::Ready);
        if optional_pre_ready_extension {
            tracing::warn!(
                target: "tau_harness::startup",
                extension = %name,
                "optional extension did not initialize: disconnected before becoming ready"
            );
            self.disable_optional_extension(
                connection_id,
                &format!(
                    "optional extension `{name}` was skipped: it disconnected before becoming ready. \
                     Check `extensions.{name}.command` and its startup logs"
                ),
            );
            self.maybe_finish_extension_activation(Some(connection_id))?;
            return Ok(());
        }
        let quit_acknowledged = self.ui_runtime.quitting_uis.contains(connection_id);
        self.handle_disconnect(connection_id);
        if was_socket && !quit_acknowledged {
            return Err(HarnessError::Participant(format!(
                "{name} disconnected during startup"
            )));
        }
        if was_provider {
            return Err(provider_disconnected_error());
        }
        self.maybe_finish_extension_activation(Some(connection_id))?;
        Ok(())
    }

    pub(super) fn handle_startup_read_failure(
        &mut self,
        connection_id: &tau_proto::ConnectionId,
        error: String,
    ) -> Result<(), HarnessError> {
        if self.is_retired_extension_connection(connection_id) {
            return Ok(());
        }
        if self.extensions.entries.contains_key(connection_id) {
            return self.handle_extension_protocol_failure(
                connection_id,
                format!("extension protocol decode failed: {error}"),
            );
        }
        self.handle_startup_disconnect(connection_id)
    }

    pub(super) fn log_event(&mut self, harness_event: &HarnessEvent) {
        if self.suppress_harness_event_debug(harness_event) {
            return;
        }
        let debug_sensitivity = match harness_event {
            HarnessEvent::FromConnection {
                connection_id,
                message,
                ..
            } => self
                .runtime_io
                .publication
                .pending_intercept
                .as_ref()
                .map(|pending| pending.reply_debug_sensitivity(connection_id, message))
                .unwrap_or_default(),
            _ => DebugEventSensitivity::Ordinary,
        };
        if let Some(log) = &mut self.runtime_io.debug_log {
            let result = log.log_harness_event_with_sensitivity(harness_event, debug_sensitivity);
            self.observe_debug_log_result(result);
        }
    }

    /// Reports a debug-log failure without changing semantic-event commit
    /// behavior.
    pub(super) fn observe_debug_log_result(
        &mut self,
        result: Result<(), crate::debug_log::DebugLogError>,
    ) {
        if let Err(error) = result {
            if error.disables_logging() {
                self.runtime_io.debug_log_poisoned = true;
                self.runtime_io.debug_log = None;
            }
            if error.should_report() {
                tracing::warn!(
                    target: "tau_harness",
                    error = %error.bounded_diagnostic(),
                    "debug event log append failed"
                );
            }
        }
    }

    fn suppress_harness_event_debug(&self, harness_event: &HarnessEvent) -> bool {
        let HarnessEvent::FromConnection {
            connection_id,
            message,
            frame_bytes: _,
            decoded_at: _,
        } = harness_event
        else {
            return false;
        };
        match message.as_ref() {
            tau_proto::HarnessInputMessage::Emit(emit) => {
                self.suppress_event_debug(&emit.event, None)
            }
            tau_proto::HarnessInputMessage::InterceptReply(reply) => {
                // A stale or unsolicited reply still carries its replacement.
                if let tau_proto::InterceptAction::Pass(Some(replacement)) = &reply.action
                    && self.suppress_event_debug(replacement, None)
                {
                    return true;
                }
                self.runtime_io
                    .publication
                    .pending_intercept
                    .as_ref()
                    .filter(|pending| pending.conn_id == *connection_id)
                    .is_some_and(|pending| {
                        pending.original_publication_suppresses_debug()
                            || self.suppress_event_debug(&pending.event, None)
                    })
            }
            _ => false,
        }
    }

    #[cfg(test)]
    pub(super) fn queue_extension_connect(
        &mut self,
        command: ExtensionConnectCommand,
    ) -> Result<(), HarnessError> {
        self.extensions.staged_connects.push_back(command);
        self.queue_staged_connects()
    }

    pub(super) fn queue_staged_connects(&mut self) -> Result<(), HarnessError> {
        while self.extensions.pending_connects < self.extensions.staged_connects.len() {
            self.runtime_io
                .tx
                .send(HarnessEvent::Command(HarnessCommand::ConnectExtension))
                .map_err(|_| {
                    HarnessError::Participant("harness command channel closed".to_owned())
                })?;
            self.extensions.pending_connects += 1;
        }
        Ok(())
    }

    pub(super) fn handle_harness_command(
        &mut self,
        command: HarnessCommand,
    ) -> Result<(), HarnessError> {
        match command {
            HarnessCommand::AdoptUserDiscovery => self.adopt_ready_user_checkpoints(),
            HarnessCommand::UserDiscoveryScanned(scan) => self.complete_user_scan(*scan),
            HarnessCommand::ExecCallback(cb) => self.exec_callback(*cb),
            HarnessCommand::ExecCompleted(done) => self.complete_exec(*done),
            HarnessCommand::RetryTrace(job) => {
                if job.request.owner.live_trace_call(self)
                    && let Err(completed) = job.resume(self.runtime_io.blobs.as_ref())
                {
                    self.handle_harness_command(HarnessCommand::TraceCompleted(completed))?;
                }
            }
            HarnessCommand::TraceCompleted(completed) => {
                let owner = &completed.owner;
                let cid = owner.conversation_id();
                let call = owner.call();
                if owner.live_trace_call(self) {
                    let mut host = crate::InternalToolHost::new(self);
                    match completed.result {
                        Ok((value, display)) => host.finish_tool_with_cbor_result(
                            cid,
                            call.id.clone(),
                            owner.visible_tool_name().clone(),
                            call.tool_type,
                            value,
                            Some(display),
                        ),
                        Err(_) => host.finish_tool_with_display_error(
                            cid,
                            call.id.clone(),
                            owner.visible_tool_name().clone(),
                            call.tool_type,
                            "Trace unavailable.".into(),
                            None,
                            Some(completed.args.display(tau_proto::ToolUseStatus::Error)),
                        ),
                    }
                }
            }
            HarnessCommand::RecallCompleted(completed) => {
                self.complete_compaction_recall(*completed);
            }
            HarnessCommand::SocketUpdate(update) => {
                self.runtime_io.sockets.update(*update);
                self.flush_sockets();
            }
            HarnessCommand::BlobCompleted(command) => {
                self.send_blob_result(&command.connection, command.result);
            }
            HarnessCommand::ImageVerificationCompleted(completed) => {
                self.complete_image_admission(*completed);
            }
            HarnessCommand::BlobCleanupCorruption(report) => {
                self.emit_notice(
                    tau_proto::notice_kind::HARNESS_INTERNAL_WARNING,
                    tau_proto::NoticeLevel::Warning,
                    tau_proto::NoticePurpose::Alert,
                    &report.to_string(),
                );
            }
            HarnessCommand::Shutdown(_) => {}
            HarnessCommand::ReleaseTurnFloors(cut) => self.release_turn_floors(cut),
            HarnessCommand::SemanticPersistenceProgress => {
                self.observe_semantic_persistence_progress();
            }
            HarnessCommand::MessageProbeProgress => self.observe_message_probe(),
            HarnessCommand::RetiredAgentStorageProgress => {
                self.observe_retired_storage();
            }
            HarnessCommand::HistoryReadCompleted(completed) => {
                self.complete_history_read(*completed);
            }
            HarnessCommand::SemanticPersistenceActivationRetry => {
                self.retry_capacity_rejected_activations();
            }
            HarnessCommand::RecheckReleasedCheckpoint {
                cid,
                incarnation,
                prompt_id,
            } => {
                self.recheck_released_checkpoint(&cid, incarnation, &prompt_id);
            }
            HarnessCommand::ResumeLocalCapacityRetreat {
                cid,
                incarnation,
                prompt_id,
            } => {
                self.resume_local_capacity_retreat(&cid, incarnation, &prompt_id);
            }
            HarnessCommand::ConnectExtension => {
                let command = self
                    .extensions
                    .staged_connects
                    .pop_front()
                    .expect("queued extension");
                self.extensions.pending_connects -= 1;
                self.connect_extension(command)?;
            }
            HarnessCommand::PeerConsentObserved(request, result) => {
                self.peer_consent_observed(request, *result)
            }
            HarnessCommand::PeerSendSelected(id, observed) => {
                self.peer_send_selected(id, *observed)
            }
            HarnessCommand::ExternalMessageToolCompleted(command) => {
                let current_attempt = self
                    .peer_messaging
                    .pending_external_message_auth
                    .get(&command.auth_message_id)
                    .is_some_and(|auth| auth.capability == command.auth_capability);
                if command.session_generation != self.session_runtime.current_session_generation
                    || self.live_message_call_owner(&command.call_id)
                        != Some(&command.conversation_id)
                    || !self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .contains_key(&command.conversation_id)
                {
                    if current_attempt
                        && command.session_generation
                            == self.session_runtime.current_session_generation
                    {
                        self.peer_messaging
                            .pending_external_message_auth
                            .remove(&command.auth_message_id);
                    }
                    tracing::debug!(
                        target: "tau_harness::external_agent_message",
                        conversation_id = %command.conversation_id,
                        call_id = %command.call_id,
                        completion_generation = %command.session_generation,
                        current_generation = %self.session_runtime.current_session_generation,
                        "dropping stale external message tool completion"
                    );
                    return Ok(());
                }
                if self.complete_reviewed_outbound(&command, current_attempt) {
                    return Ok(());
                }
                let auth = current_attempt
                    .then(|| {
                        self.peer_messaging
                            .pending_external_message_auth
                            .remove(&command.auth_message_id)
                    })
                    .flatten();
                let fallback = auth
                    .as_ref()
                    .and_then(|p| p.pin.as_ref()?.selection.worker_fallback().cloned());
                let mut display = crate::message_tool_display(&command.details);
                match command.result {
                    Ok(accepted) => {
                        let recipient_id = accepted.recipient_id;
                        if command.publish_sent {
                            self.publish_for_agent_from(
                                &command.conversation_id,
                                Some(crate::harness::harness_connection_id()),
                                Event::AgentMessageSent(tau_proto::AgentMessageSent {
                                    peer_address: auth
                                        .filter(|p| {
                                            p.kind == tau_proto::AgentMessageKind::Message
                                                && accepted.review_recipient.is_none()
                                        })
                                        .map(|p| p.recipient),
                                    review_recipient: accepted.review_recipient.clone(),
                                    message_id: command.auth_message_id.clone(),
                                    sender_id: command.sender_id,
                                    recipient: tau_proto::AgentMessageRecipient::ExternalAgent {
                                        session_id: command.recipient_session_id.clone(),
                                        agent_id: recipient_id.clone(),
                                    },
                                    kind: command.kind,
                                    sender_notice: command.sender_notice,
                                    message: command.message,
                                }),
                            );
                        }
                        if let Some(worker) = fallback {
                            let message = format!(
                                "@{worker} did not receive this. &{}/@{recipient_id} received it (msg_id {}) and can reply or forward it. Do not resend automatically.",
                                command.recipient_session_id, command.auth_message_id
                            );
                            display.status = tau_proto::ToolUseStatus::Error;
                            display.status_text = message.clone();
                            self.finish_harness_owned_tool_with_display_error(
                                &command.conversation_id,
                                command.call_id,
                                command.tool_name,
                                command.tool_type,
                                message,
                                Some(command.details),
                                Some(display),
                            );
                            return Ok(());
                        }
                        let mut receipt = vec![
                            ("msg_id", command.auth_message_id.to_string()),
                            (
                                "recipient",
                                format!("{}/{}", command.recipient_session_id, recipient_id),
                            ),
                        ];
                        if let Some(worker) = &accepted.review_recipient {
                            receipt.insert(0, ("status", "accepted_for_review".to_owned()));
                            receipt.push(("intended_recipient", worker.to_string()));
                            receipt
                                .push(("intended_recipient_status", "pending_review".to_owned()));
                        }
                        if let Some(warning) = command.protocol_warning {
                            receipt.push(("warning", warning));
                        }
                        self.finish_harness_owned_tool_with_cbor_result(
                            &command.conversation_id,
                            command.call_id,
                            command.tool_name,
                            command.tool_type,
                            tau_proto::CborValue::Map(
                                receipt
                                    .into_iter()
                                    .map(|(key, value)| {
                                        (
                                            tau_proto::CborValue::Text(key.to_owned()),
                                            tau_proto::CborValue::Text(value),
                                        )
                                    })
                                    .collect(),
                            ),
                            Some(display),
                        );
                    }
                    Err(error) => {
                        let message = match command.protocol_warning {
                            Some(warning) => format!("{warning}\n\n{}", error.tool_message()),
                            None => error.tool_message(),
                        };
                        display.status = tau_proto::ToolUseStatus::Error;
                        display.status_text = message
                            .lines()
                            .map(str::trim)
                            .find(|line| !line.is_empty())
                            .unwrap_or("")
                            .to_owned();
                        self.finish_harness_owned_tool_with_display_error(
                            &command.conversation_id,
                            command.call_id,
                            command.tool_name,
                            command.tool_type,
                            message,
                            Some(command.details),
                            Some(display),
                        );
                    }
                }
            }
            HarnessCommand::PeerProbeVerified(v) => self.finish_peer_probe(*v),
            HarnessCommand::ExternalMessageAuthCompleted(command) => {
                let client_id = command.client_id.clone();
                if command.session_generation != self.session_runtime.current_session_generation
                    || !self
                        .peer_messaging
                        .external_message_peers
                        .contains(&client_id)
                {
                    tracing::debug!(
                        target: "tau_harness::external_agent_message",
                        "dropping stale external message authentication completion"
                    );
                    return Ok(());
                }
                if let Some(result) = self.finish_connected_peer_auth(
                    client_id.clone(),
                    command.session_generation,
                    command.request,
                    command.pin,
                    command.result,
                    command.received_at,
                ) {
                    let _ = self.runtime_io.bus.send_to(
                        &client_id,
                        None,
                        HarnessOutputMessage::ExternalAgentMessageResult(result),
                    );
                }
            }
            HarnessCommand::SessionDiscoveryCompleted(command) => {
                // Started Python work settles even after unload: its route
                // remains charged until this terminal, with no VM to receive
                // it.
                let nested = self.live_exec_internal_owner(&command.call_id, "session_list")
                    == Some(&command.conversation_id);
                let direct = self
                    .tool_routing
                    .tool_runtime
                    .tool_agents
                    .get(&command.call_id)
                    == Some(&command.conversation_id)
                    && self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .contains_key(&command.conversation_id);
                if command.session_generation != self.session_runtime.current_session_generation
                    || !(nested || direct)
                {
                    tracing::debug!(
                        target: "tau_harness::session_discovery",
                        call_id = %command.call_id,
                        "dropping stale session discovery completion"
                    );
                    return Ok(());
                }
                let mut display =
                    crate::discovery_tool_display(&command.result, crate::DiscoveryKind::Sessions);
                display.args = command.filter;
                self.finish_harness_owned_tool_with_cbor_result(
                    &command.conversation_id,
                    command.call_id,
                    command.tool_name,
                    command.tool_type,
                    command.result,
                    Some(display),
                );
            }
        }
        Ok(())
    }

    pub(super) fn connect_extension(
        &mut self,
        command: ExtensionConnectCommand,
    ) -> Result<(), HarnessError> {
        let sink = match ChannelSink::new(
            &command.writer_tx,
            path_std_sync::Arc::clone(&self.runtime_io.event_log),
            self.runtime_io.tx.clone(),
            command.entry.connection_id.clone(),
        ) {
            Ok(sink) => sink,
            Err(error) => {
                // Keep the failed startup runner in the same cleanup batch as
                // its peers. Runtime replacements have separate supervision.
                if command.replaces.is_none() {
                    self.extensions.staged_connects.push_front(command);
                }
                return Err(HarnessError::Io(io::Error::other(error)));
            }
        };
        let ExtensionConnectCommand {
            entry,
            origin,
            writer_tx: _,
            initialized_ack,
            supervised_writer,
            replaces,
        } = command;
        let connection_id = entry.connection_id.clone();
        let name = entry.name.clone();
        let kind = entry.kind.clone();

        let connected_id = self.runtime_io.bus.connect(Connection::new(
            PendingConnectionMetadata {
                id: Some(connection_id.clone()),
                name: name.clone(),
                kind,
                origin,
            },
            Box::new(sink),
        ));
        debug_assert_eq!(connected_id, connection_id);

        if let Some(replaced) = replaces {
            assert!(
                !self.extensions.supervised_writers.contains_key(&replaced)
                    && !self.extensions.cleanup_deadlines.contains_key(&replaced)
                    && !self.extensions.restart_deadlines.contains_key(&replaced)
                    && !self.extensions.restart_budget_disabled.contains(&replaced),
                "replacement must follow complete cleanup and consume its deadline"
            );
            self.rebind_workdir_discovery_source(&replaced, &connection_id);
            self.extensions.entries.remove(&replaced);
            self.extensions.activation_staging.remove(&replaced);
            self.extensions.ready_received.remove(&replaced);
            if let Some(slot) = self.extensions.order.iter_mut().find(|id| **id == replaced) {
                *slot = connection_id.clone();
            } else if !self.extensions.order.iter().any(|id| id == &connection_id) {
                self.extensions.order.push(connection_id.clone());
            }
        } else if !self.extensions.order.iter().any(|id| id == &connection_id) {
            self.extensions.order.push(connection_id.clone());
        }
        self.extensions
            .activation_staging
            .insert(connection_id.clone(), ExtensionActivationStage::default());
        if let Some(supervised_writer) = supervised_writer {
            self.extensions
                .supervised_writers
                .insert(connection_id.clone(), supervised_writer);
        }
        self.extensions.entries.insert(connection_id.clone(), entry);
        self.emit_extension_starting(&name);
        let _ = initialized_ack.send(());
        if let Some(expired) = self
            .extensions
            .expired_startup_connects
            .remove(&connection_id)
        {
            // ast-grep-ignore: debug-assert-expression-must-not-mutate
            debug_assert!(!expired.require, "required startup timeout returned");
            tracing::warn!(
                target: "tau_harness::startup",
                extension = %expired.name,
                "optional extension did not initialize: timed out before connecting"
            );
            self.disable_optional_extension(
                &connection_id,
                &format!(
                    "optional extension `{}` was skipped: it did not connect before the startup \
                     timeout. Check `extensions.{}.command` and its startup logs",
                    expired.name, expired.name
                ),
            );
        }
        Ok(())
    }
}
