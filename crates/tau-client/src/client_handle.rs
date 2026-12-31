use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

use crate::detached_output::{EncodedBytes, QueuedFrame};
use crate::output_cost::{AdmissionObservation, OutputLane};
use crate::writer_thread::{WriterCommand, WriterSender};
use crate::{ClientError, ClientResult, PeerOutput};

/// Cloneable outbound handle for sending peer-to-harness protocol frames.
#[derive(Clone)]
pub struct ClientHandle {
    /// Private duplex lane shared with the writer.
    pub(crate) sockets: Arc<crate::socket::Hub>,
    /// Channel to the serialized writer thread.
    sender: Arc<Mutex<Option<WriterSender>>>,
    /// Immutable tool-name scope shared by every clone.
    tool_name_scope: Arc<OnceLock<crate::ToolNameScope>>,
    /// Public/background output remains gated until the runner writes `Ready`.
    startup_complete: Arc<AtomicBool>,
    /// Serializes synchronous startup decisions through command enqueue.
    startup_sync: Arc<Mutex<()>>,
    /// Commits startup decisions without blocking detached admission on I/O.
    startup_gate: Arc<Mutex<StartupGate>>,
    /// Initial Configure admission state and its accepted declarations.
    configure_outputs: Arc<Mutex<ConfigureOutputs>>,
}

/// Initial Configure declaration admission and its finite accepted buffer.
#[derive(Default)]
struct ConfigureOutputs {
    /// Only the initial Configure callback thread may send before Ready.
    dispatch_thread: Option<std::thread::ThreadId>,
    /// Configuration-derived declarations replayed after static declarations.
    pending: Vec<tau_proto::HarnessInputMessage>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StartupGate {
    /// Startup remains eligible to enqueue its runner-owned `Ready` frame.
    PreReady,
    /// A pre-Ready `ConfigError` permanently prevents the terminal `Ready`.
    Rejected,
    /// The terminal `Ready` frame is enqueued, but may not yet be published.
    Ready,
}

impl StartupGate {
    /// Return whether startup remains eligible for its terminal `Ready`.
    const fn is_pre_ready(self) -> bool {
        matches!(self, Self::PreReady)
    }

    /// Record one admitted pre-Ready `ConfigError` as a terminal rejection.
    ///
    /// Returns whether this error changed startup eligibility. Runtime
    /// `ConfigError` frames remain valid after `Ready`.
    fn reject_for_config_error(&mut self) -> bool {
        if !self.is_pre_ready() {
            return false;
        }
        *self = Self::Rejected;
        true
    }

    /// Return whether a configuration error has terminally rejected startup.
    const fn is_rejected(self) -> bool {
        matches!(self, Self::Rejected)
    }

    /// Confirm that the runner retains authority to enqueue its terminal
    /// `Ready`.
    fn check_ready_authority(self) -> ClientResult<()> {
        match self {
            Self::PreReady => Ok(()),
            Self::Rejected => Err(ClientError::handler(
                "startup cannot send Ready after ConfigError",
            )),
            Self::Ready => Err(ClientError::handler("startup Ready has already been sent")),
        }
    }

    /// Record that the runner has enqueued its one terminal `Ready` frame.
    ///
    /// Call this only after the frame enters the writer lane, preserving the
    /// Ready-enqueued before startup-published phase.
    fn mark_ready_enqueued(&mut self) {
        // ast-grep-ignore: debug-assert-expression-must-not-mutate
        debug_assert!(self.is_pre_ready());
        *self = Self::Ready;
    }
}

impl ClientHandle {
    /// Creates a handle around a writer command channel.
    #[must_use]
    pub(crate) fn new(sender: WriterSender) -> Self {
        Self {
            sockets: sender.sockets.clone(),
            sender: Arc::new(Mutex::new(Some(sender))),
            tool_name_scope: Arc::new(OnceLock::new()),
            startup_complete: Arc::new(AtomicBool::new(false)),
            startup_sync: Arc::new(Mutex::new(())),
            startup_gate: Arc::new(Mutex::new(StartupGate::PreReady)),
            configure_outputs: Arc::new(Mutex::new(ConfigureOutputs::default())),
        }
    }

    /// Install the immutable scope established by the initial `Configure`.
    pub(crate) fn install_tool_name_scope(&self, scope: crate::ToolNameScope) -> ClientResult<()> {
        if let Some(current) = self.tool_name_scope.get() {
            if current == &scope {
                return Ok(());
            }
            return Err(ClientError::handler(
                "tool_prefix changed after initial Configure; restart the extension to change tool identity",
            ));
        }
        self.tool_name_scope
            .set(scope)
            .map_err(|_| ClientError::handler("failed to establish tool-name scope"))
    }

    /// Return the immutable tool-name scope after initial configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when called before the first `Configure`.
    pub fn tool_name_scope(&self) -> ClientResult<&crate::ToolNameScope> {
        self.tool_name_scope.get().ok_or_else(|| {
            ClientError::handler("tool-name scope is unavailable before initial Configure")
        })
    }

    /// Publish a transient registration declaration for one logical/local tool.
    ///
    /// Success means only that the declaration was buffered or flushed locally;
    /// it does not acknowledge harness commit or acceptance. Interception may
    /// drop or replace it, and accepted state appears later as a
    /// harness-authored `tool.register` event (or a rejection diagnostic).
    ///
    /// # Errors
    ///
    /// Returns an error when scope installation, composition, or output fails.
    pub fn register_local_tool(
        &self,
        registration: tau_proto::ToolRegistrationDeclared,
    ) -> ClientResult<()> {
        let registration = self.tool_name_scope()?.scope_registration(registration)?;
        self.emit_transient(tau_proto::Event::ToolRegistrationDeclared(registration))
    }

    /// Publishes a transient logical/local tool declaration without waiting for
    /// protocol flush.
    ///
    /// Queue admission is not a harness acceptance acknowledgement; accepted
    /// state appears later as canonical `tool.register` or a rejection
    /// diagnostic.
    ///
    /// # Errors
    ///
    /// Returns an error when scope composition or frame encoding fails, the
    /// frame exceeds 8 MiB, the detached FIFO exhausts its 64-frame or
    /// 8-MiB aggregate budget, or the writer has stopped.
    pub fn register_local_tool_detached(
        &self,
        registration: tau_proto::ToolRegistrationDeclared,
    ) -> ClientResult<()> {
        let registration = self.tool_name_scope()?.scope_registration(registration)?;
        self.emit_transient_detached(tau_proto::Event::ToolRegistrationDeclared(registration))
    }

    /// Publish a transient unregistration declaration for one logical/local
    /// tool.
    ///
    /// Success means only that the declaration was buffered or flushed locally;
    /// accepted withdrawal appears later as harness-authored `tool.unregister`,
    /// while an unknown or non-owned tool produces a rejection diagnostic.
    ///
    /// # Errors
    ///
    /// Returns an error when scope installation, composition, or output fails.
    pub fn unregister_local_tool(&self, local: tau_proto::ToolName) -> ClientResult<()> {
        let tool_name = self.tool_name_scope()?.wire_tool_name(&local)?;
        self.emit_transient(tau_proto::Event::ToolUnregistrationDeclared(
            tau_proto::ToolUnregistrationDeclared { tool_name },
        ))
    }

    /// Submit a transient tool progress observation for downstream routed-call
    /// validation.
    ///
    /// Success acknowledges only local protocol output. The harness commits the
    /// report through ordinary interception before it may publish a separate
    /// canonical `tool.progress` fact. The helper does not apply logical
    /// tool-name scoping; callers must preserve the routed wire name from
    /// [`tau_proto::ToolStarted::tool_name`].
    ///
    /// See the [tool status line
    /// guidelines](tau_proto::ToolUseState#tool-status-line-guidelines).
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn report_tool_progress(&self, progress: tau_proto::ToolProgress) -> ClientResult<()> {
        self.emit_transient(tau_proto::Event::ToolProgressReported(progress))
    }

    /// Enqueue a transient tool progress observation without waiting for flush.
    ///
    /// Queue admission does not acknowledge report commit or canonical
    /// progress. The helper does not apply logical tool-name scoping; callers
    /// must preserve the routed wire name from
    /// [`tau_proto::ToolStarted::tool_name`].
    ///
    /// # Errors
    ///
    /// Returns an error when frame encoding fails, the frame exceeds 8 MiB, the
    /// detached FIFO exhausts its 64-frame or 8-MiB aggregate budget, or the
    /// writer has stopped.
    pub fn report_tool_progress_detached(
        &self,
        progress: tau_proto::ToolProgress,
    ) -> ClientResult<()> {
        self.emit_transient_detached(tau_proto::Event::ToolProgressReported(progress))
    }

    /// Submit a transient successful tool completion for downstream validation.
    ///
    /// Success acknowledges only local protocol output. The harness commits the
    /// mutable report through ordinary interception, validates the captured
    /// routed-call owner, and may then publish protected canonical
    /// `tool.result` and `provider.tool_result` facts.
    ///
    /// This wire-level helper performs no routed-call correlation or logical
    /// tool-name scoping. Callers must preserve the exact call id, final wire
    /// name, and originator from the routed [`tau_proto::ToolStarted`].
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn report_tool_result(&self, result: tau_proto::ToolResult) -> ClientResult<()> {
        self.report_tool_terminal(result.into())
    }

    /// Enqueue a transient successful tool completion without waiting for
    /// flush.
    ///
    /// Queue admission does not acknowledge report commit or canonical
    /// completion. This wire-level helper performs no routed-call correlation
    /// or logical tool-name scoping; callers must preserve the exact routed
    /// [`tau_proto::ToolStarted`] fields.
    ///
    /// # Errors
    ///
    /// Returns an error when frame encoding fails, the frame exceeds 8 MiB, the
    /// detached FIFO exhausts its 64-frame or 8-MiB aggregate budget, or the
    /// writer has stopped.
    pub fn report_tool_result_detached(&self, result: tau_proto::ToolResult) -> ClientResult<()> {
        self.report_tool_terminal_detached(result.into())
    }

    /// Submit a transient failed tool completion for downstream validation.
    ///
    /// Success acknowledges only local protocol output. The harness may publish
    /// protected canonical `tool.error` and `provider.tool_error` facts after
    /// the report commits and its routed-call ownership validates.
    ///
    /// This wire-level helper performs no routed-call correlation or logical
    /// tool-name scoping. Callers must preserve the exact call id, final wire
    /// name, and originator from the routed [`tau_proto::ToolStarted`].
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn report_tool_error(&self, error: tau_proto::ToolError) -> ClientResult<()> {
        self.report_tool_terminal(error.into())
    }

    /// Enqueue a transient failed tool completion without waiting for flush.
    ///
    /// Queue admission does not acknowledge report commit or canonical
    /// completion. This wire-level helper performs no routed-call correlation
    /// or logical tool-name scoping; callers must preserve the exact routed
    /// [`tau_proto::ToolStarted`] fields.
    ///
    /// # Errors
    ///
    /// Returns an error when frame encoding fails, the frame exceeds 8 MiB, the
    /// detached FIFO exhausts its 64-frame or 8-MiB aggregate budget, or the
    /// writer has stopped.
    pub fn report_tool_error_detached(&self, error: tau_proto::ToolError) -> ClientResult<()> {
        self.report_tool_terminal_detached(error.into())
    }

    /// Submit a transient tool cancellation for downstream validation.
    ///
    /// The harness publishes canonical `tool.cancelled` for an accepted
    /// foreground cancellation, or preserves the existing background completion
    /// behavior when the call already runs in the background.
    ///
    /// This wire-level helper performs no routed-call correlation or logical
    /// tool-name scoping. Callers must preserve the exact call id and final
    /// wire name from the routed [`tau_proto::ToolStarted`].
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn report_tool_cancelled(&self, cancelled: tau_proto::ToolCancelled) -> ClientResult<()> {
        self.report_tool_terminal(cancelled.into())
    }

    /// Enqueue a transient tool cancellation without waiting for flush.
    ///
    /// Queue admission does not acknowledge report commit or canonical
    /// completion. This wire-level helper performs no routed-call correlation
    /// or logical tool-name scoping; callers must preserve the exact routed
    /// [`tau_proto::ToolStarted`] fields.
    ///
    /// # Errors
    ///
    /// Returns an error when frame encoding fails, the frame exceeds 8 MiB, the
    /// detached FIFO exhausts its 64-frame or 8-MiB aggregate budget, or the
    /// writer has stopped.
    pub fn report_tool_cancelled_detached(
        &self,
        cancelled: tau_proto::ToolCancelled,
    ) -> ClientResult<()> {
        self.report_tool_terminal_detached(cancelled.into())
    }

    /// Submit one typed terminal outcome as a transient peer report.
    ///
    /// This wire-level helper performs no routed-call correlation or logical
    /// tool-name scoping. Callers must preserve the exact routed
    /// [`tau_proto::ToolStarted`] fields.
    ///
    /// See the [tool status line
    /// guidelines](tau_proto::ToolUseState#tool-status-line-guidelines).
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn report_tool_terminal(&self, outcome: crate::ToolTerminalOutcome) -> ClientResult<()> {
        self.emit_transient(outcome.into_reported_event())
    }

    /// Enqueue one typed terminal outcome as a transient peer report.
    ///
    /// Queue admission does not acknowledge report commit or canonical
    /// completion. This wire-level helper performs no routed-call correlation
    /// or logical tool-name scoping; callers must preserve the exact routed
    /// [`tau_proto::ToolStarted`] fields.
    ///
    /// # Errors
    ///
    /// Returns an error when frame encoding fails, the frame exceeds 8 MiB, the
    /// detached FIFO exhausts its 64-frame or 8-MiB aggregate budget, or the
    /// writer has stopped.
    pub fn report_tool_terminal_detached(
        &self,
        outcome: crate::ToolTerminalOutcome,
    ) -> ClientResult<()> {
        self.emit_transient_detached(outcome.into_reported_event())
    }

    /// Sends one raw peer-to-harness message and normally waits until it is
    /// flushed.
    ///
    /// This wire-level API performs no logical-to-final tool-name mapping.
    /// During the initial Configure callback, capability declarations are
    /// buffered so static declarations can be written first; success then means
    /// accepted into that startup buffer, and a later startup call reports any
    /// encode/flush failure. `Ready` is always runner-owned and is rejected by
    /// this raw API.
    ///
    /// # Errors
    ///
    /// Returns an error when raw `Ready` is attempted, ordinary output is sent
    /// before startup Ready outside the initial Configure callback, the writer
    /// thread has stopped, the encoded frame exceeds 8 MiB, the frame cannot be
    /// encoded or flushed, or the writer reports an I/O failure. A synchronous
    /// `ConfigError` waits for accepted pre-Ready detached output to drain
    /// before writing the diagnostic.
    pub fn send(&self, message: tau_proto::HarnessInputMessage) -> ClientResult<()> {
        if matches!(&message, tau_proto::HarnessInputMessage::Ready(_)) {
            return Err(ClientError::handler(
                "startup Ready is runner-owned and cannot be sent through the raw handle",
            ));
        }
        if matches!(&message, tau_proto::HarnessInputMessage::ConfigError(_)) {
            return self.send_config_error(message);
        }
        let configure_derived_declaration = matches!(
            &message,
            tau_proto::HarnessInputMessage::Subscribe(_)
                | tau_proto::HarnessInputMessage::Intercept(_)
        ) || matches!(
            &message,
            tau_proto::HarnessInputMessage::Emit(emit)
                if matches!(
                    emit.event.as_ref(),
                    tau_proto::Event::ActionSchemaDeclared(_)
                        | tau_proto::Event::ToolRegistrationDeclared(_)
                        | tau_proto::Event::ToolUnregistrationDeclared(_)
                        | tau_proto::Event::ExtensionSessionDiscoverySnapshotDeclared(_)
                        | tau_proto::Event::ExtensionAgentDiscoverySnapshotDeclared(_)
                        | tau_proto::Event::ProviderModelsDeclared(_)
                        | tau_proto::Event::ExtensionContextProviderRegister(_)
                        | tau_proto::Event::ExtensionSessionContextProviderRegister(_)
                        | tau_proto::Event::ExtAgentContextPublish(_)
                        | tau_proto::Event::ExtPromptFragmentPublish(_)
                )
        );
        let configuring = {
            let mut configure_outputs = self
                .configure_outputs
                .lock()
                .expect("lock pending Configure output");
            let dispatching =
                configure_outputs.dispatch_thread == Some(std::thread::current().id());
            if dispatching && configure_derived_declaration {
                configure_outputs.pending.push(message);
                return Ok(());
            }
            dispatching
        };
        if !self.startup_complete.load(Ordering::Acquire) && !configuring {
            return Err(ClientError::handler(
                "client output is unavailable before startup Ready",
            ));
        }
        self.send_immediate(message)
    }

    /// Send one previously prepared typed output and wait for transport flush.
    ///
    /// This preserves the ordinary post-startup admission and writer authority
    /// while allowing an in-process producer to carry one exact size
    /// measurement across its own cancellation or scheduling checks.
    ///
    /// # Errors
    ///
    /// Returns an error when startup is incomplete, the frame exceeds 8 MiB,
    /// the writer has stopped, or transport encoding or flushing fails.
    pub fn send_prepared(&self, output: PeerOutput) -> ClientResult<()> {
        if matches!(output.message(), tau_proto::HarnessInputMessage::Ready(_)) {
            return Err(ClientError::handler(
                "startup Ready is runner-owned and cannot be sent through the raw handle",
            ));
        }
        if !self.startup_complete.load(Ordering::Acquire) {
            return Err(ClientError::handler(
                "client output is unavailable before startup Ready",
            ));
        }
        if matches!(
            output.message(),
            tau_proto::HarnessInputMessage::ConfigError(_)
        ) {
            let ack = self.enqueue_prepared_after_detached(output)?;
            return Self::wait_for_ack(ack);
        }
        let ack = self.enqueue_prepared(output)?;
        Self::wait_for_ack(ack)
    }

    /// Sends one runner-owned startup frame before the public handle is
    /// released.
    pub(crate) fn send_startup(&self, message: tau_proto::HarnessInputMessage) -> ClientResult<()> {
        if matches!(&message, tau_proto::HarnessInputMessage::Ready(_)) {
            return Err(ClientError::handler(
                "startup Ready must use the synchronized startup gate",
            ));
        }
        if matches!(&message, tau_proto::HarnessInputMessage::ConfigError(_)) {
            return self.send_config_error(message);
        }
        self.send_immediate(message)
    }

    fn send_config_error(&self, message: tau_proto::HarnessInputMessage) -> ClientResult<()> {
        let output = PeerOutput::prepare(message)?;
        // Validate before activation releases any held frames.
        let observation = begin_synchronous_admission(&output)?;
        let sync = self.startup_sync.lock().expect("serialize startup enqueue");
        let pre_ready = self
            .startup_gate
            .lock()
            .expect("lock startup gate")
            .is_pre_ready();
        let ack = if pre_ready {
            self.activate_detached()?;
            let ack = self.enqueue_checked_after_detached(output, observation)?;
            self.startup_gate
                .lock()
                .expect("lock startup gate")
                .reject_for_config_error();
            drop(sync);
            ack
        } else {
            drop(sync);
            self.enqueue_checked_after_detached(output, observation)?
        };
        Self::wait_for_ack(ack)
    }

    fn send_immediate(&self, message: tau_proto::HarnessInputMessage) -> ClientResult<()> {
        let ack = self.enqueue_immediate(message)?;
        Self::wait_for_ack(ack)
    }

    fn enqueue_immediate(
        &self,
        message: tau_proto::HarnessInputMessage,
    ) -> ClientResult<mpsc::Receiver<ClientResult<()>>> {
        let output = PeerOutput::prepare(message)?;
        self.enqueue_prepared(output)
    }

    /// Admit one measured output and enqueue its acknowledged transport write.
    fn enqueue_prepared(
        &self,
        output: PeerOutput,
    ) -> ClientResult<mpsc::Receiver<ClientResult<()>>> {
        let observation = begin_synchronous_admission(&output)?;
        let (ack_sender, ack_receiver) = mpsc::channel();
        self.enqueue_blocking_observed(WriterCommand::Send(output, ack_sender), observation)?;
        Ok(ack_receiver)
    }

    /// Enqueues one acknowledged frame behind all earlier detached output.
    fn enqueue_after_detached(
        &self,
        message: tau_proto::HarnessInputMessage,
    ) -> ClientResult<mpsc::Receiver<ClientResult<()>>> {
        let output = PeerOutput::prepare(message)?;
        self.enqueue_prepared_after_detached(output)
    }

    /// Enqueue one measured acknowledged frame behind detached output.
    fn enqueue_prepared_after_detached(
        &self,
        output: PeerOutput,
    ) -> ClientResult<mpsc::Receiver<ClientResult<()>>> {
        let observation = begin_synchronous_admission(&output)?;
        self.enqueue_checked_after_detached(output, observation)
    }

    /// Enqueue an ordered frame after synchronous admission checks.
    fn enqueue_checked_after_detached(
        &self,
        output: PeerOutput,
        observation: Option<AdmissionObservation>,
    ) -> ClientResult<mpsc::Receiver<ClientResult<()>>> {
        let (ack_sender, ack_receiver) = mpsc::channel();
        self.enqueue_blocking_observed(
            WriterCommand::SendAfterDetached(output, ack_sender),
            observation,
        )?;
        Ok(ack_receiver)
    }

    fn wait_for_ack(ack: mpsc::Receiver<ClientResult<()>>) -> ClientResult<()> {
        ack.recv().map_err(|_| ClientError::WriterClosed)?
    }

    /// Flush a runtime frame after every earlier accepted detached frame.
    ///
    /// Unlike [`Self::send`], this is an ordering barrier for detached output.
    /// It blocks on transport progress and must not run in a pipe-drain loop.
    ///
    /// # Errors
    ///
    /// Returns an error before startup completes, for raw `Ready`, or when
    /// frame admission, encoding, or transport flushing fails.
    pub fn send_after_detached(&self, message: tau_proto::HarnessInputMessage) -> ClientResult<()> {
        if !self.startup_complete.load(Ordering::Acquire)
            || matches!(message, tau_proto::HarnessInputMessage::Ready(_))
        {
            return Err(ClientError::handler(
                "ordered runtime send requires completed startup and cannot send Ready",
            ));
        }
        Self::wait_for_ack(self.enqueue_after_detached(message)?)
    }

    /// Reserve one of 64 payload-free capacity notification slots.
    ///
    /// Reserve before command effects and install a nonblocking waker before
    /// calling [`Self::send_detached_or_arm`]. Dropping the token releases it.
    ///
    /// # Errors
    ///
    /// Returns `Overloaded` when all slots are reserved, or `WriterClosed`.
    pub fn reserve_detached_capacity(&self) -> ClientResult<crate::DetachedCapacityToken> {
        self.sender
            .lock()
            .expect("lock client handle sender")
            .as_ref()
            .ok_or(ClientError::WriterClosed)?
            .reserve_detached_capacity()
    }

    /// Admit a runtime frame or atomically arm a capacity wake on exhaustion.
    ///
    /// No report is retained on failure. Capacity wakes are advisory and
    /// coalesced; retry can lose a race and arm again. The token must belong
    /// to this writer.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Overloaded`] when FIFO capacity is exhausted
    /// and the wake is armed, or [`ClientError::FrameTooLarge`] when the
    /// encoded frame exceeds 8 MiB and cannot be retried unchanged. The
    /// latter does not arm a wake. Other failures include `WriterClosed`,
    /// encoding errors, or a handler error for an invalid token, missing
    /// waker, pre-Ready use, or raw `Ready`.
    pub fn send_detached_or_arm(
        &self,
        message: tau_proto::HarnessInputMessage,
        token: &crate::DetachedCapacityToken,
    ) -> ClientResult<()> {
        if !self.startup_complete.load(Ordering::Acquire)
            || matches!(message, tau_proto::HarnessInputMessage::Ready(_))
        {
            return Err(ClientError::handler(
                "armed runtime send requires completed startup and cannot send Ready",
            ));
        }
        let output = PeerOutput::prepare(message)?;
        let observation = output.begin_admission(OutputLane::Detached);
        let Some(frame) = QueuedFrame::admit(output) else {
            if let Some(observation) = observation {
                observation.rejected("frame_overloaded");
            }
            return Err(ClientError::FrameTooLarge);
        };
        self.sender
            .lock()
            .expect("lock client handle sender")
            .as_ref()
            .ok_or(ClientError::WriterClosed)?
            .admit_detached_or_arm(frame, observation, token)
    }

    /// Enqueues one peer-to-harness message without waiting for it to flush.
    ///
    /// This is intended for detached background workers whose result should not
    /// block the protocol reader. Use [`Self::send`] when the caller must know
    /// whether the frame was encoded and flushed before it continues. Detached
    /// `Ready` is rejected; a detached `ConfigError` immediately rejects
    /// pending startup rather than waiting behind the Ready boundary.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Overloaded`] when the shared 64-frame or 8-MiB
    /// detached FIFO is exhausted or the encoded frame exceeds 8 MiB. Raw
    /// `Ready`, encoding failures, and a stopped writer also return errors.
    pub fn send_detached(&self, message: tau_proto::HarnessInputMessage) -> ClientResult<()> {
        if matches!(&message, tau_proto::HarnessInputMessage::Ready(_)) {
            return Err(ClientError::handler(
                "startup Ready is runner-owned and cannot be sent through the raw handle",
            ));
        }
        if matches!(&message, tau_proto::HarnessInputMessage::ConfigError(_)) {
            let (sender, frame, observation) = self.prepare_detached_admission(message)?;
            let mut gate = self.startup_gate.lock().expect("lock startup gate");
            if gate.is_pre_ready() {
                sender.admit_detached(frame, observation)?;
                gate.reject_for_config_error();
                return sender.activate_detached();
            }
            drop(gate);
            return sender.admit_detached(frame, observation);
        }
        self.admit_detached(message)
    }

    /// Simulates completed startup in handle-only tests without writing
    /// `Ready`.
    ///
    /// Direct handle tests have no runner to own the terminal startup frame;
    /// this fixture transition lets them isolate runtime admission and
    /// writer behavior.
    #[cfg(test)]
    pub(crate) fn finish_startup(&self) -> ClientResult<()> {
        self.startup_complete.store(true, Ordering::Release);
        self.sockets.activate();
        self.activate_detached()
    }

    /// Enables detached FIFO draining.
    fn activate_detached(&self) -> ClientResult<()> {
        let sender = self
            .sender
            .lock()
            .expect("lock client handle sender")
            .as_ref()
            .cloned()
            .ok_or(ClientError::WriterClosed)?;
        sender.activate_detached()
    }

    /// Admits one detached frame to the shared bounded FIFO.
    fn admit_detached(&self, message: tau_proto::HarnessInputMessage) -> ClientResult<()> {
        let (sender, frame, observation) = self.prepare_detached_admission(message)?;
        sender.admit_detached(frame, observation)
    }

    fn prepare_detached_admission(
        &self,
        message: tau_proto::HarnessInputMessage,
    ) -> ClientResult<(WriterSender, QueuedFrame, Option<AdmissionObservation>)> {
        let output = PeerOutput::prepare(message)?;
        let observation = output.begin_admission(OutputLane::Detached);
        let Some(frame) = QueuedFrame::admit(output) else {
            if let Some(observation) = observation {
                observation.rejected("frame_overloaded");
            }
            return Err(ClientError::Overloaded);
        };
        let sender = self.sender.lock().expect("lock client handle sender");
        let sender = sender
            .as_ref()
            .ok_or_else(|| {
                if let Some(observation) = &observation {
                    observation.rejected("writer_closed");
                }
                ClientError::WriterClosed
            })?
            .clone();
        Ok((sender, frame, observation))
    }

    /// Submit a measured pin without waiting for the command lane or transport.
    pub(crate) fn admit_checked_pin(
        &self,
        request: tau_proto::channel_route::PinnedMessageAcceptance,
    ) -> ClientResult<crate::PinnedWriteTicket> {
        if request.request.request_id.is_empty() || request.request.request_id.len() > 128 {
            return Err(ClientError::handler(
                "pinned request ID must contain 1 through 128 bytes",
            ));
        }
        let request_id = request.request.request_id.clone();
        let (sender, frame, observation) = self.prepare_detached_admission(
            tau_proto::HarnessInputMessage::PinnedMessageAcceptance(Box::new(request)),
        )?;
        sender.admit_checked_pin(request_id, frame, observation)
    }

    /// Emits a durable event through the harness.
    ///
    /// This wire-level API performs no logical-to-final tool-name mapping. Use
    /// [`Self::register_local_tool`] for a logical registration.
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn emit(&self, event: tau_proto::Event) -> ClientResult<()> {
        self.send(tau_proto::HarnessInputMessage::emit(event))
    }

    /// Enqueues a durable event through the harness without waiting for flush.
    ///
    /// # Errors
    ///
    /// Returns an error when frame encoding fails, the frame exceeds 8 MiB, the
    /// detached FIFO exhausts its 64-frame or 8-MiB aggregate budget, or the
    /// writer has stopped.
    pub fn emit_detached(&self, event: tau_proto::Event) -> ClientResult<()> {
        self.send_detached(tau_proto::HarnessInputMessage::emit(event))
    }

    /// Emits an event with transient delivery metadata through the harness.
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn emit_transient(&self, event: tau_proto::Event) -> ClientResult<()> {
        self.send(tau_proto::HarnessInputMessage::emit_with_persist(
            event, false,
        ))
    }

    /// Enqueues a transient event through the harness without waiting for
    /// flush.
    ///
    /// # Errors
    ///
    /// Returns an error when frame encoding fails, the frame exceeds 8 MiB, the
    /// detached FIFO exhausts its 64-frame or 8-MiB aggregate budget, or the
    /// writer has stopped.
    pub fn emit_transient_detached(&self, event: tau_proto::Event) -> ClientResult<()> {
        self.send_detached(tau_proto::HarnessInputMessage::emit_with_persist(
            event, false,
        ))
    }

    /// Requests one routine user-visible notice from the harness.
    ///
    /// The harness owns the resulting notice kind, visibility, publication
    /// source, and live-only delivery policy. It caps
    /// [`tau_proto::NoticeLevel::Critical`] to
    /// [`tau_proto::NoticeLevel::Warning`]. The resulting event is live-only
    /// and is never replayed.
    ///
    /// Success confirms only that the request reached the local protocol writer
    /// and was flushed. It does not acknowledge harness commit or UI delivery;
    /// an interceptor may rewrite the message or drop the resulting notice.
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn request_notice(
        &self,
        message: impl Into<String>,
        level: tau_proto::NoticeLevel,
    ) -> ClientResult<()> {
        self.send(tau_proto::HarnessInputMessage::ExtensionNoticeRequest(
            tau_proto::ExtensionNoticeRequest {
                message: message.into(),
                level,
            },
        ))
    }

    /// Enqueues a routine notice request without waiting for writer flush.
    ///
    /// This has the same notice semantics as [`Self::request_notice`], but
    /// success confirms only local writer-queue admission.
    ///
    /// # Errors
    ///
    /// Returns an error when frame encoding fails, the frame exceeds 8 MiB, the
    /// detached FIFO exhausts its 64-frame or 8-MiB aggregate budget, or the
    /// writer has stopped.
    pub fn request_notice_detached(
        &self,
        message: impl Into<String>,
        level: tau_proto::NoticeLevel,
    ) -> ClientResult<()> {
        self.send_detached(tau_proto::HarnessInputMessage::ExtensionNoticeRequest(
            tau_proto::ExtensionNoticeRequest {
                message: message.into(),
                level,
            },
        ))
    }

    /// Emits `extension.context_ready` for one agent after extension-owned
    /// per-agent context work is complete.
    ///
    /// This is only a protocol convenience paired with
    /// [`crate::ExtensionBuilder::register_context_provider`]. Callers still
    /// own any state folding, context publication, and readiness policy. The
    /// acknowledgement uses `persist=false` wire metadata.
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn emit_context_ready(
        &self,
        session_id: tau_proto::SessionId,
        agent_id: tau_proto::AgentId,
        agent_initialization_id: tau_proto::AgentInitializationId,
    ) -> ClientResult<()> {
        self.emit_transient(tau_proto::Event::ExtensionContextReady(
            tau_proto::ExtensionContextReady {
                session_id,
                agent_id,
                agent_initialization_id,
            },
        ))
    }

    /// Emits `extension.session_context_ready` after extension-owned
    /// session-wide context work is complete.
    ///
    /// This is only a protocol convenience paired with
    /// [`crate::ExtensionBuilder::register_session_context_provider`]. Callers
    /// still own session lifecycle handling, context publication, and readiness
    /// policy. The acknowledgement uses `persist=false` wire metadata.
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn emit_session_context_ready(&self, session_id: tau_proto::SessionId) -> ClientResult<()> {
        self.emit_transient(tau_proto::Event::ExtensionSessionContextReady(
            tau_proto::ExtensionSessionContextReady { session_id },
        ))
    }

    /// Publishes one complete transient session discovery source snapshot.
    ///
    /// Empty lists represent an explicit empty source. Success confirms only
    /// local protocol writer admission and flush; interception and harness
    /// validation determine whether the snapshot becomes canonical state.
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn declare_session_discovery_snapshot(
        &self,
        snapshot: tau_proto::ExtensionSessionDiscoverySnapshotDeclared,
    ) -> ClientResult<()> {
        self.emit_transient(tau_proto::Event::ExtensionSessionDiscoverySnapshotDeclared(
            snapshot,
        ))
    }

    /// Publishes one complete transient source snapshot for an agent
    /// initialization.
    ///
    /// Empty lists represent an explicit empty source. Success confirms only
    /// local protocol writer admission and flush; interception, correlation,
    /// and harness validation determine whether the snapshot becomes
    /// canonical state.
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn declare_agent_discovery_snapshot(
        &self,
        snapshot: tau_proto::ExtensionAgentDiscoverySnapshotDeclared,
    ) -> ClientResult<()> {
        self.emit_transient(tau_proto::Event::ExtensionAgentDiscoverySnapshotDeclared(
            snapshot,
        ))
    }

    /// Reports an extension configuration failure to the harness.
    ///
    /// # Errors
    ///
    /// Waits while accepted pre-Ready detached output drains. Encoding,
    /// admission, writer, and flush failures are returned.
    pub fn config_error(&self, message: impl Into<String>) -> ClientResult<()> {
        self.send(tau_proto::HarnessInputMessage::ConfigError(
            tau_proto::ConfigError {
                message: message.into(),
            },
        ))
    }

    /// Return whether startup has emitted a configuration rejection.
    pub(crate) fn startup_rejected(&self) -> bool {
        let _sync = self.startup_sync.lock().expect("serialize startup enqueue");
        self.startup_gate
            .lock()
            .expect("lock startup gate")
            .is_rejected()
    }

    /// Grant the dispatch thread synchronous startup output until callbacks
    /// exit.
    pub(crate) fn configure_scope(&self) -> impl Drop + '_ {
        struct ConfigureScope<'a>(&'a Mutex<ConfigureOutputs>);

        impl Drop for ConfigureScope<'_> {
            fn drop(&mut self) {
                self.0
                    .lock()
                    .expect("lock pending Configure output")
                    .dispatch_thread = None;
            }
        }

        self.configure_outputs
            .lock()
            .expect("lock pending Configure output")
            .dispatch_thread = Some(std::thread::current().id());
        ConfigureScope(&self.configure_outputs)
    }

    /// Atomically reject or publish the one terminal startup Ready frame.
    pub(crate) fn send_ready(&self, message: Option<String>) -> ClientResult<()> {
        let ack = self.enqueue_ready(message)?;
        Self::wait_for_ack(ack)?;
        self.startup_complete.store(true, Ordering::Release);
        self.sockets.activate();
        Ok(())
    }

    /// Commit Ready only after enqueue, without holding the detached gate while
    /// waiting for command-lane capacity.
    fn enqueue_ready(
        &self,
        message: Option<String>,
    ) -> ClientResult<mpsc::Receiver<ClientResult<()>>> {
        let _sync = self.startup_sync.lock().expect("serialize startup enqueue");
        self.startup_gate
            .lock()
            .expect("lock startup gate")
            .check_ready_authority()?;
        let output =
            PeerOutput::prepare(tau_proto::HarnessInputMessage::Ready(tau_proto::Ready {
                message,
            }))?;
        let observation = begin_synchronous_admission(&output)?;
        let (ack, result) = mpsc::channel();
        let (commit, decision) = mpsc::channel();
        self.enqueue_blocking_observed(
            WriterCommand::SendReady(output, ack, decision),
            observation,
        )?;
        let mut gate = self.startup_gate.lock().expect("lock startup gate");
        // Detached ConfigError may have won while the command lane was full.
        gate.check_ready_authority()?;
        commit.send(()).map_err(|_| ClientError::WriterClosed)?;
        gate.mark_ready_enqueued();
        Ok(result)
    }

    /// Replays accepted configuration-derived output after static declarations.
    pub(crate) fn flush_configure_outputs(&self) -> ClientResult<()> {
        let pending = std::mem::take(
            &mut self
                .configure_outputs
                .lock()
                .expect("lock pending Configure output")
                .pending,
        );
        for message in pending {
            self.send_startup(message)?;
        }
        Ok(())
    }

    /// Drops output derived from a rejected initial configuration.
    pub(crate) fn discard_configure_outputs(&self) {
        self.configure_outputs
            .lock()
            .expect("lock pending Configure output")
            .pending
            .clear();
    }

    /// Requests a clean peer disconnect with a reason string.
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn disconnect(&self, reason: impl Into<String>) -> ClientResult<()> {
        self.send(tau_proto::HarnessInputMessage::Disconnect(
            tau_proto::Disconnect {
                reason: Some(reason.into()),
            },
        ))
    }

    /// Sends one prompt-interception reply to the harness.
    ///
    /// This is a protocol convenience for custom-loop extensions that own
    /// dynamic interception policy. The caller is still responsible for sending
    /// exactly one reply for each received `InterceptRequest`.
    ///
    /// # Errors
    ///
    /// Returns an error when sending the underlying protocol frame fails.
    pub fn intercept_reply(&self, action: tau_proto::InterceptAction) -> ClientResult<()> {
        self.send(tau_proto::HarnessInputMessage::InterceptReply(
            tau_proto::InterceptReply { action },
        ))
    }

    /// Stops the writer thread after flushing any pending state.
    pub(crate) fn shutdown(&self) -> ClientResult<()> {
        self.sockets.shutdown();
        let (ack_sender, ack_receiver) = mpsc::channel();
        let sender = self
            .sender
            .lock()
            .expect("lock client handle sender")
            .take()
            .ok_or(ClientError::WriterClosed)?;
        sender.close_detached();
        sender.send(WriterCommand::Shutdown(ack_sender))?;
        ack_receiver.recv().map_err(|_| ClientError::WriterClosed)?
    }

    fn enqueue_blocking_observed(
        &self,
        command: WriterCommand,
        observation: Option<AdmissionObservation>,
    ) -> ClientResult<()> {
        let sender = self
            .sender
            .lock()
            .expect("lock client handle sender")
            .as_ref()
            .cloned()
            .ok_or_else(|| {
                if let Some(observation) = &observation {
                    observation.rejected("writer_closed");
                }
                ClientError::WriterClosed
            })?;
        sender.send_observed(command, observation)
    }
}

/// Observe and validate synchronous admission before any startup side effects.
fn begin_synchronous_admission(output: &PeerOutput) -> ClientResult<Option<AdmissionObservation>> {
    let observation = output.begin_admission(OutputLane::Synchronous);
    if let Err(error) = ensure_admissible_frame(output) {
        if let Some(observation) = observation {
            observation.rejected("frame_overloaded");
        }
        return Err(error);
    }
    Ok(observation)
}

/// Reject a frame that exceeds the local output-admission byte budget.
fn ensure_admissible_frame(output: &PeerOutput) -> ClientResult<()> {
    if EncodedBytes::from_output(output).exceeds_frame_limit() {
        return Err(ClientError::Overloaded);
    }
    Ok(())
}

#[cfg(test)]
mod client_handle_tests;
