use std::io;
use std::io::Write;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use crate::detached_output::{DetachedOutput, QueuedFrame};
use crate::output_cost::AdmissionObservation;
use crate::socket::Hub;
use crate::{ClientError, ClientResult, PeerOutput};

/// Number of commands allowed to wait outside the active transport write.
pub(crate) const WRITER_QUEUE_ITEMS: usize = 1;

/// Creates the deliberately small, backpressured writer command lane.
pub(crate) fn writer_channel() -> (WriterSender, WriterReceiver) {
    let (sender, receiver) = mpsc::sync_channel(WRITER_QUEUE_ITEMS);
    let detached = Arc::new(DetachedOutput::new());
    let sender = Arc::new(sender);
    let sockets = Arc::new(Hub::new(&sender));
    (
        WriterSender {
            sockets: sockets.clone(),
            commands: sender,
            tickets: Default::default(),
            detached: Arc::clone(&detached),
            #[cfg(test)]
            ordered_enqueue_probe: Default::default(),
        },
        WriterReceiver {
            sockets,
            commands: receiver,
            detached,
        },
    )
}

/// Sending half of the writer transport and its shared detached FIFO.
#[derive(Clone)]
pub(crate) struct WriterSender {
    /// Independent socket output lane.
    pub(crate) sockets: Arc<crate::socket::Hub>,
    /// Completion debt shared by all handles for this writer.
    tickets: Arc<std::sync::Mutex<usize>>,
    /// One-slot command transport.
    commands: Arc<mpsc::SyncSender<WriterCommand>>,
    /// Shared detached-output FIFO.
    detached: Arc<DetachedOutput>,
    /// One-shot test signal just before an ordered command enters the
    /// transport.
    #[cfg(test)]
    ordered_enqueue_probe: Arc<std::sync::Mutex<Option<mpsc::Sender<()>>>>,
}

impl WriterSender {
    /// Reserve a bounded payload-free producer wake slot.
    pub(crate) fn reserve_detached_capacity(&self) -> ClientResult<crate::DetachedCapacityToken> {
        self.detached.reserve_capacity()
    }

    /// Admit or arm a producer atomically with detached capacity changes.
    pub(crate) fn admit_detached_or_arm(
        &self,
        frame: QueuedFrame,
        observation: Option<AdmissionObservation>,
        token: &crate::DetachedCapacityToken,
    ) -> ClientResult<()> {
        self.detached
            .admit_or_arm(frame, observation, Some(token))?;
        self.wake_detached()
    }

    /// Sends one synchronous writer command with transport backpressure.
    pub(crate) fn send(&self, command: WriterCommand) -> ClientResult<()> {
        self.send_observed(command, None)
    }

    /// Sends one command and publishes its exact producer admission result.
    pub(crate) fn send_observed(
        &self,
        command: WriterCommand,
        observation: Option<AdmissionObservation>,
    ) -> ClientResult<()> {
        #[cfg(test)]
        if matches!(
            command,
            WriterCommand::SendReady(..) | WriterCommand::SendAfterDetached(..)
        ) && let Some(probe) = self
            .ordered_enqueue_probe
            .lock()
            .expect("lock probe")
            .take()
        {
            let _ = probe.send(());
        }
        match self.commands.send(command) {
            Ok(()) => {
                if let Some(observation) = observation {
                    observation.admitted();
                }
                Ok(())
            }
            Err(error) => {
                if let Some(observation) = observation {
                    observation.rejected("writer_closed");
                }
                drop(error);
                Err(ClientError::WriterClosed)
            }
        }
    }

    /// Admits one detached frame and wakes the writer when necessary.
    pub(crate) fn admit_detached(
        &self,
        frame: QueuedFrame,
        observation: Option<AdmissionObservation>,
    ) -> ClientResult<()> {
        self.detached.admit(frame, observation)?;
        self.wake_detached()
    }

    /// Admit first, then wake: a lost wake after enqueue is an unknown write.
    pub(crate) fn admit_checked_pin(
        &self,
        request_id: String,
        mut frame: QueuedFrame,
        observation: Option<AdmissionObservation>,
    ) -> ClientResult<crate::PinnedWriteTicket> {
        let (ticket, witness) = crate::PinnedWriteTicket::reserve(request_id, &self.tickets)
            .inspect_err(|_| {
                if let Some(obs) = &observation {
                    obs.rejected("detached_overloaded");
                }
            })?;
        frame.completion = Some(witness);
        self.detached.admit(frame, observation)?;
        let _ = self.wake_detached();
        Ok(ticket)
    }

    /// Enables FIFO draining and wakes the writer.
    pub(crate) fn activate_detached(&self) -> ClientResult<()> {
        self.detached.activate()?;
        self.wake_detached()
    }

    /// Wakes the writer without coupling admission to command-lane capacity.
    fn wake_detached(&self) -> ClientResult<()> {
        match self.commands.try_send(WriterCommand::DetachedReady) {
            Ok(()) | Err(mpsc::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.detached.close();
                Err(ClientError::WriterClosed)
            }
        }
    }

    /// Closes further detached admission before shutdown.
    pub(crate) fn close_detached(&self) {
        self.detached.close();
    }

    /// Signal just before the next Ready or ordered send attempts enqueue.
    #[cfg(test)]
    pub(crate) fn watch_ordered_enqueue(&self) -> mpsc::Receiver<()> {
        let (probe, started) = mpsc::channel();
        *self.ordered_enqueue_probe.lock().expect("lock probe") = Some(probe);
        started
    }
}

/// Receiving half of the writer transport and its shared detached FIFO.
pub(crate) struct WriterReceiver {
    /// Independent socket output lane.
    pub(crate) sockets: Arc<crate::socket::Hub>,
    /// One-slot command transport.
    commands: mpsc::Receiver<WriterCommand>,
    /// Shared detached-output FIFO.
    detached: Arc<DetachedOutput>,
}

impl Drop for WriterReceiver {
    fn drop(&mut self) {
        self.sockets.shutdown();
        self.detached.discard_after_writer_exit();
    }
}

/// Command sent from [`crate::ClientHandle`] clones to the writer thread.
pub(crate) enum WriterCommand {
    /// Write and flush a protocol frame, then acknowledge the result.
    Send(PeerOutput, mpsc::Sender<ClientResult<()>>),
    /// Write Ready only if the startup gate commits after command admission.
    SendReady(
        PeerOutput,
        mpsc::Sender<ClientResult<()>>,
        mpsc::Receiver<()>,
    ),
    /// Wake the writer to drain accepted detached frames.
    DetachedReady,
    /// Drain accepted detached frames before this acknowledged write.
    SendAfterDetached(PeerOutput, mpsc::Sender<ClientResult<()>>),
    /// Flush any pending writer state and terminate the writer thread.
    Shutdown(mpsc::Sender<ClientResult<()>>),
}

/// Runs the blocking writer loop for one protocol peer.
pub(crate) fn run_writer<W>(writer: W, receiver: WriterReceiver) -> ClientResult<()>
where
    W: Write,
{
    let mut writer = tau_proto::PeerOutputWriter::new(writer);
    loop {
        // One socket chunk per ordinary writer turn. An idle command lane
        // never parks while sockets still have work.
        let command = if let Some(request) = receiver.sockets.pop() {
            writer.write_message(&tau_proto::HarnessInputMessage::Socket(Box::new(request)))?;
            writer.flush()?;
            match receiver.commands.try_recv() {
                Ok(command) => command,
                Err(mpsc::TryRecvError::Empty) => continue,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        } else if let Ok(command) = receiver.commands.recv() {
            command
        } else {
            break;
        };
        let shutdown = matches!(&command, WriterCommand::Shutdown(_));
        let result = match command {
            WriterCommand::Send(mut output, ack) => {
                acknowledge(write_output(&mut writer, &mut output), ack, || Ok(()))
                    .and_then(|()| drain_detached_batch(&mut writer, &receiver.detached))
            }
            WriterCommand::SendReady(mut output, ack, commit) => {
                // The caller does not wait for writer progress after enqueue
                // and before resolving this handoff.
                let result = if commit.recv().is_ok() {
                    // Runtime commands can already be queued behind Ready.
                    // Activate before acknowledging, without waiting to drain.
                    acknowledge(write_output(&mut writer, &mut output), ack, || {
                        receiver.detached.activate()
                    })
                } else {
                    // A detached wake may have coalesced with the cancelled
                    // Ready.
                    Ok(())
                };
                // Shutdown can close admission during Ready flush. Activation
                // then fails for the runner, but the closed FIFO still drains.
                result.and_then(|()| drain_detached_batch(&mut writer, &receiver.detached))
            }
            WriterCommand::DetachedReady => drain_detached_batch(&mut writer, &receiver.detached),
            WriterCommand::SendAfterDetached(mut output, ack) => {
                let result = drain_detached_batch(&mut writer, &receiver.detached)
                    .and_then(|()| write_output(&mut writer, &mut output));
                acknowledge(result, ack, || Ok(()))
            }
            WriterCommand::Shutdown(ack) => {
                receiver.detached.close();
                let result = drain_detached_all(&mut writer, &receiver.detached)
                    .and_then(|()| writer.flush().map_err(WriteFailure::Flush));
                acknowledge(result, ack, || Ok(()))
            }
        };
        if let Err(error) = result {
            receiver.detached.close();
            return Err(error.into());
        }
        if shutdown {
            return Ok(());
        }
    }
    receiver.detached.close();
    drain_detached_all(&mut writer, &receiver.detached).map_err(Into::into)
}

/// Failures produced by writing to the protocol transport.
enum WriteFailure {
    Encode(tau_proto::EncodeError),
    Flush(std::io::Error),
}

impl From<WriteFailure> for ClientError {
    fn from(error: WriteFailure) -> Self {
        match error {
            WriteFailure::Encode(error) => Self::Encode(error),
            WriteFailure::Flush(error) => Self::Io(error),
        }
    }
}

/// Give the caller the original failure, retaining a typed report for the
/// writer exit. A successful write can still have a separate Ready gate result.
fn acknowledge(
    result: Result<(), WriteFailure>,
    ack: mpsc::Sender<ClientResult<()>>,
    on_written: impl FnOnce() -> ClientResult<()>,
) -> Result<(), WriteFailure> {
    match result {
        Ok(()) => {
            let _ = ack.send(on_written());
            Ok(())
        }
        Err(error) => {
            use tau_proto::EncodeError;

            let report = match &error {
                WriteFailure::Encode(EncodeError::Io(error)) => {
                    WriteFailure::Encode(EncodeError::Io(copy_io_report(error)))
                }
                WriteFailure::Encode(EncodeError::Value(message)) => {
                    WriteFailure::Encode(EncodeError::Value(message.clone()))
                }
                WriteFailure::Flush(error) => WriteFailure::Flush(copy_io_report(error)),
            };
            match ack.send(Err(error.into())) {
                Ok(()) => Err(report),
                // The caller is gone, so no copy is needed. Keep the original
                // source for whoever joins the writer.
                Err(mpsc::SendError(Err(ClientError::Encode(error)))) => {
                    Err(WriteFailure::Encode(error))
                }
                Err(mpsc::SendError(Err(ClientError::Io(error)))) => {
                    Err(WriteFailure::Flush(error))
                }
                Err(_) => Err(report),
            }
        }
    }
}

fn copy_io_report(error: &std::io::Error) -> std::io::Error {
    match error.raw_os_error() {
        Some(code) => io::Error::from_raw_os_error(code),
        None => io::Error::new(error.kind(), error.to_string()),
    }
}

/// Drains one captured FIFO batch so command handling cannot starve under
/// refill.
fn drain_detached_batch<W>(
    writer: &mut tau_proto::PeerOutputWriter<W>,
    detached: &DetachedOutput,
) -> Result<(), WriteFailure>
where
    W: Write,
{
    for _ in 0..detached.active_batch_len() {
        let Some(mut frame) = detached.pop() else {
            break;
        };
        write_output(writer, &mut frame.output)?;
        if let Some(witness) = frame.completion {
            witness.flushed();
        }
    }
    Ok(())
}

/// Drains every accepted frame after admission has closed.
fn drain_detached_all<W>(
    writer: &mut tau_proto::PeerOutputWriter<W>,
    detached: &DetachedOutput,
) -> Result<(), WriteFailure>
where
    W: Write,
{
    while detached.active_batch_len() != 0 {
        drain_detached_batch(writer, detached)?;
    }
    Ok(())
}

/// Encode and flush one output while measuring only enabled diagnostic phases.
fn write_output<W>(
    writer: &mut tau_proto::PeerOutputWriter<W>,
    output: &mut PeerOutput,
) -> Result<(), WriteFailure>
where
    W: Write,
{
    output.mark_writer_started();
    let encode_started = output.phase_start();
    let encode_result = writer
        .write_message(output.message())
        .map_err(WriteFailure::Encode);
    let encode_elapsed = encode_started.map_or(Duration::ZERO, |started| started.elapsed());
    if let Err(error) = encode_result {
        output.finish_output_cost(encode_elapsed, Duration::ZERO, "encode_failed");
        return Err(error);
    }
    let flush_started = output.phase_start();
    let flush_result = writer.flush().map_err(WriteFailure::Flush);
    let flush_elapsed = flush_started.map_or(Duration::ZERO, |started| started.elapsed());
    output.finish_output_cost(
        encode_elapsed,
        flush_elapsed,
        if flush_result.is_ok() {
            "written"
        } else {
            "flush_failed"
        },
    );
    flush_result
}
