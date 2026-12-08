use tau_proto::channel_route::{
    PinnedMessageAcceptance, ReconciliationPin, RouteEndpoint, RouteMember,
};
use tau_proto::{
    MessageAcceptanceRequest, MessageAgentTarget, MessageDelivered, MessageFactId, MessageParty,
    ObservationId, RawMessagePublisherId,
};

use super::*;

fn pin(id: &str) -> PinnedMessageAcceptance {
    let report = MessageDelivered::new(
        RawMessagePublisherId::new("bridge"),
        MessageAgentTarget::new("agent"),
        MessageFactId::new(id),
        MessageParty {
            stable_id: "sender".into(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "body",
    );
    PinnedMessageAcceptance {
        reconciliation: None,
        request: MessageAcceptanceRequest {
            request_id: id.into(),
            session_id: "session".parse().expect("valid identifier"),
            mode: Default::default(),
            report,
        },
        endpoint: RouteEndpoint {
            binding: ObservationId::from_bytes([1; 16]),
            member: RouteMember {
                agent: "agent".parse().expect("valid identifier"),
                creation: ObservationId::from_bytes([2; 16]),
            },
            loaded_generation: 1,
        },
        connection: tau_proto::ConnectionId::parse("bridge").expect("valid connection"),
    }
}

/// Fault applied to the frame immediately following the gated prefix flush.
#[derive(Clone, Copy)]
enum NextFrame {
    Normal,
    PartialWrite,
    FailFlush,
}

/// With the writer held in flush, only closing admission can wake this
/// producer.
struct ReleaseOnClose(mpsc::Sender<NextFrame>);

impl std::task::Wake for ReleaseOnClose {
    fn wake(self: Arc<Self>) {
        self.0
            .send(NextFrame::Normal)
            .expect("release shutdown drain");
    }
}

struct GateWriter {
    /// Actual outbound bytes, including any partial frame.
    capture: SharedWriter,
    /// Start counting test frames after runner startup.
    armed: Arc<AtomicBool>,
    /// Gate the checked frame following the ordinary detached prefix.
    prefix_seen: bool,
    /// Tell the test the checked frame reached flush.
    entered: mpsc::Sender<()>,
    /// Release the gate and select a fault.
    release: mpsc::Receiver<NextFrame>,
    /// Transport fault for the next frame.
    next: NextFrame,
    /// One byte of the faulted write has made it into the transport.
    partial: bool,
}

impl Write for GateWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if matches!(self.next, NextFrame::PartialWrite) && !bytes.is_empty() {
            if self.partial {
                return Err(io::Error::other("partial frame"));
            }
            self.partial = true;
            return self.capture.write(&bytes[..1]);
        }
        self.capture.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        if matches!(self.next, NextFrame::FailFlush) {
            return Err(io::Error::other("flush failure"));
        }
        if self.armed.load(Ordering::SeqCst) && !self.prefix_seen {
            self.prefix_seen = true;
        } else if self.armed.swap(false, Ordering::SeqCst) {
            self.entered.send(()).expect("signal gate");
            self.next = self.release.recv().expect("gate released");
        }
        Ok(())
    }
}

fn encoded(frames: &[HarnessInputMessage]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut writer = tau_proto::HarnessInputWriter::new(&mut bytes);
    for frame in frames {
        writer.write_message(frame).expect("encode expected frame");
    }
    bytes
}

fn exercise(next: NextFrame) {
    let (reader, input) = UnixStream::pair().expect("input stream");
    write_initial_configure(&input);
    let (entered, at_flush) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let capture = SharedWriter::default();
    let armed = Arc::new(AtomicBool::new(false));
    let writer = GateWriter {
        capture: capture.clone(),
        armed: armed.clone(),
        prefix_seen: false,
        entered,
        release: gate,
        next: NextFrame::Normal,
        partial: false,
    };
    let mut runtime = TauExtensionRunner::new(ReplayExtension)
        .start_manual_loop(reader, writer, Counts::default())
        .expect("start runner");
    let startup = capture.bytes().len();
    let handle = runtime.handle();
    let client = ChannelRouteClient::new(handle.clone());
    let version = Some(tau_proto::PROTOCOL_VERSION);
    assert!(client.try_accept_pinned(pin("old"), None).is_err());
    let prefix = HarnessInputMessage::emit(outbound_event("prefix"));
    armed.store(true, Ordering::SeqCst);
    handle.send_detached(prefix.clone()).expect("admit prefix");
    let first = pin("gated");
    let mut first_ticket = Some(
        client
            .try_accept_pinned(first.clone(), version)
            .expect("admit gated pin"),
    );
    at_flush
        .recv_timeout(Duration::from_secs(5))
        .expect("entered flush");
    let mut tickets = Vec::new();
    let mut frames = vec![
        prefix,
        HarnessInputMessage::PinnedMessageAcceptance(Box::new(first)),
    ];
    for index in 0..crate::detached_output::MAX_FRAMES - 1 {
        let id = format!("request-{index}");
        let request = pin(&id);
        let ticket = client
            .try_accept_pinned(request.clone(), version)
            .expect("admit pin");
        assert_eq!(ticket.request_id(), id);
        tickets.push(ticket);
        frames.push(HarnessInputMessage::PinnedMessageAcceptance(Box::new(
            request,
        )));
    }
    // The checked frame being flushed and 63 queued frames own all slots.
    // Even after abandoning the in-flight ticket the remaining FIFO slot can
    // accept only an ordinary frame.
    if matches!(next, NextFrame::Normal) {
        drop(first_ticket.take());
    }
    assert!(matches!(
        client.try_accept_pinned(pin("no-ticket-slot"), version),
        Err(ClientError::Overloaded)
    ));
    let suffix = HarnessInputMessage::emit(outbound_event("suffix"));
    handle.send_detached(suffix.clone()).expect("admit suffix");
    frames.push(suffix);
    assert!(matches!(
        handle.send_detached(HarnessInputMessage::emit(outbound_event("queue-overflow"))),
        Err(ClientError::Overloaded)
    ));
    let mut input = HarnessOutputWriter::new(input);
    input
        .write_message(&disconnect("while blocked"))
        .expect("write disconnect");
    input.flush().expect("flush disconnect");
    assert!(matches!(
        runtime
            .recv_timeout(Duration::from_secs(5))
            .expect("read while flush is blocked"),
        ManualRuntimeInput::Message(HarnessOutputMessage::Disconnect(_))
    ));
    if matches!(next, NextFrame::Normal) {
        let capacity = handle
            .reserve_detached_capacity()
            .expect("reserve close notification");
        capacity.set_waker(Arc::new(ReleaseOnClose(release)).into());
        assert!(matches!(
            handle.send_detached_or_arm(
                HarnessInputMessage::emit(outbound_event("arm-close")),
                &capacity
            ),
            Err(ClientError::Overloaded)
        ));
        runtime
            .finish()
            .expect("drain pins after closing admission");
    } else {
        release.send(next).expect("release gate");
        first_ticket
            .expect("retained gated ticket")
            .wait()
            .expect("preceding checked flush succeeded");
        // The writer must resolve failed and pending tickets even while handles
        // live.
        for ticket in tickets.drain(..) {
            assert_eq!(ticket.wait(), Err(PinnedWriteUnknown));
        }
        assert!(runtime.finish().is_err());
    }
    for ticket in tickets {
        ticket.wait().expect("graceful shutdown flushed frame");
    }
    assert!(matches!(
        client.try_accept_pinned(pin("closed"), version),
        Err(ClientError::WriterClosed)
    ));
    let expected = match next {
        NextFrame::Normal => encoded(&frames),
        NextFrame::FailFlush => encoded(&frames[..3]),
        NextFrame::PartialWrite => {
            let mut bytes = encoded(&frames[..2]);
            bytes.push(encoded(&frames[2..3])[0]);
            bytes
        }
    };
    assert_eq!(&capture.bytes()[startup..], expected);
}

#[test]
fn checked_pin_real_writer_preserves_order_and_reader_progress() {
    exercise(NextFrame::Normal);
}
#[test]
fn checked_pin_partial_frame_and_pending_tickets_are_unknown() {
    exercise(NextFrame::PartialWrite);
}
#[test]
fn checked_pin_complete_unflushed_frame_and_pending_tickets_are_unknown() {
    exercise(NextFrame::FailFlush);
}

#[test]
fn checked_pin_unread_completions_retire_only_after_consumption() {
    let runtime = TauExtensionRunner::new(ReplayExtension)
        .start_manual_loop(
            Cursor::new(encode_output_messages(&[])),
            SharedWriter::default(),
            Counts::default(),
        )
        .expect("start runner");
    let handle = runtime.handle();
    let client = ChannelRouteClient::new(handle.clone());
    let send = |id: &str| client.try_accept_pinned(pin(id), Some(tau_proto::PROTOCOL_VERSION));
    let mut tickets = Vec::new();
    for i in 0..crate::detached_output::MAX_FRAMES {
        tickets.push(send(&format!("request-{i}")).expect("admit ticket"));
    }
    handle
        .send_after_detached(HarnessInputMessage::emit(outbound_event("barrier")))
        .expect("flush all pins");
    assert!(matches!(send("full"), Err(ClientError::Overloaded)));
    tickets.pop().expect("last ticket").wait().expect("flushed");
    send("reclaimed")
        .expect("reused slot")
        .wait()
        .expect("flushed");
    runtime.finish().expect("shutdown");
}

#[test]
fn checked_pin_preflight_refusals_emit_nothing() {
    let capture = SharedWriter::default();
    let runtime = TauExtensionRunner::new(ReplayExtension)
        .start_manual_loop(
            Cursor::new(encode_output_messages(&[])),
            capture.clone(),
            Counts::default(),
        )
        .expect("startup");
    let startup = capture.bytes();
    let client = ChannelRouteClient::new(runtime.handle());
    let version = Some(tau_proto::PROTOCOL_VERSION);
    let mut request = pin("invalid");
    request.request.request_id.clear();
    assert!(client.try_accept_pinned(request, version).is_err());
    let mut request = pin("large");
    request.request.report.text = "x".repeat(MAX_OUTBOUND_FRAME_BYTES as usize);
    assert!(matches!(
        client.try_accept_pinned(request, version),
        Err(ClientError::Overloaded)
    ));
    let mut request = pin("reply");
    request.request.report.reply_handle = Some(ObservationId::from_bytes([3; 16]));
    assert!(
        client
            .try_accept_pinned(request, Some(tau_proto::ProtocolVersion::new(29, 13)))
            .is_err()
    );
    let mut request = pin("selection");
    request.reconciliation = Some(ReconciliationPin::Selected {
        selection: ObservationId::from_bytes([4; 16]),
    });
    assert!(
        client
            .try_accept_pinned(request, Some(tau_proto::ProtocolVersion::new(29, 14)))
            .is_err()
    );
    runtime.finish().expect("shutdown");
    assert_eq!(capture.bytes(), startup);
}

#[test]
fn requestable_offer_refuses_old_configure_before_writing() {
    use tau_proto::channel_route::*;
    let capture = SharedWriter::default();
    let runtime = TauExtensionRunner::new(ReplayExtension)
        .start_manual_loop(
            Cursor::new(encode_output_messages(&[])),
            capture.clone(),
            Counts::default(),
        )
        .expect("startup");
    let startup = capture.bytes();
    let destination = OutboundDestination {
        resource: RouteResource {
            locator: "bridge/#reports".parse().expect("valid fixture"),
            scope: NativeScope::new(
                vec!["team".into()],
                vec!["reports".into()],
                RouteLifetime::Stable,
            )
            .expect("valid fixture"),
            ordinary: "main".parse().expect("valid fixture"),
        },
        key: ObservationId::random(),
        reply: None,
        requestable: true,
        actions: vec![RouteAction {
            name: "message".into(),
            backing: tau_proto::ToolName::new("post"),
            options: serde_json::json!({"type":"object","additionalProperties":false}),
            modes: vec![],
            attachments_only: false,
        }],
    };
    let operation = ChannelRouteOperation::Outbound {
        request: OutboundRequest::Offer {
            destination: Box::new(destination),
        },
    };
    let client = ChannelRouteClient::new(runtime.handle());
    assert!(
        client
            .start(
                "session".parse().expect("valid fixture"),
                operation,
                Some(tau_proto::ProtocolVersion::new(29, 22))
            )
            .is_err()
    );
    runtime.finish().expect("shutdown");
    assert_eq!(capture.bytes(), startup);
}
