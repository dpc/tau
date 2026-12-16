//! End-to-end socket traffic through both client runtimes and a memory-only
//! harness.
use std::net::Shutdown;

use tau_client::socket::{Attachment, Listener, Sockets, Stream};
use tau_client::{ClientHandle, ManualRuntimeInput, TauExtensionRunner};
use tau_proto::socket::*;
use tau_proto::{HarnessInputReader, HarnessOutputWriter};

use super::*;
use crate::extension::ExtensionState;

struct Fixture;
impl tau_client::TauExtension for Fixture {
    type State = ();
    fn name(&self) -> &'static str {
        "fixture"
    }
    fn register(self, builder: &mut tau_client::ExtensionBuilder<()>) {
        builder.on_output_message(|msg, _, _| {
            assert!(!matches!(msg, HarnessOutputMessage::Socket(_)));
            Ok(())
        });
    }
}

/// Relay real CBOR frames, retaining the harness's normal activation checks.
struct Peer {
    sink: Arc<Mutex<Vec<RoutedFrame>>>,
    writer: HarnessOutputWriter<UnixStream>,
    handle: ClientHandle,
}

type Input = Option<(&'static str, HarnessInputMessage)>;
fn peer(
    h: &mut Harness,
    name: &'static str,
    manual: bool,
    tx: mpsc::Sender<Input>,
    legacy: Option<u32>,
) -> Peer {
    let source = crate::test_connection_id(name);
    let sink = connect_ready_configured_extension(h, name, name, tau_proto::ClientKind::Tool);
    h.extensions
        .entries
        .get_mut(&source)
        .expect("get mut")
        .state = ExtensionState::Spawning;
    let (client, server) = UnixStream::pair().expect("pair");
    let (handles, rx) = mpsc::channel();
    thread::spawn(move || {
        let runner = TauExtensionRunner::new(Fixture);
        let reader = client.try_clone().expect("try clone");
        if manual {
            let mut runtime = runner
                .start_manual_loop(reader, client, ())
                .expect("start manual loop");
            handles.send(runtime.handle()).expect("handle");
            while let ManualRuntimeInput::Message(msg) = runtime.recv().expect("recv") {
                assert!(!matches!(msg, HarnessOutputMessage::Socket(_)));
            }
            runtime.finish().expect("finish");
        } else {
            runner
                .run_detached_writer_with_state(reader, client, |handle| {
                    handles.send(handle).expect("send")
                })
                .expect("fixture");
        }
    });
    let mut reader = HarnessInputReader::new(server.try_clone().expect("try clone"));
    let mut writer = HarnessOutputWriter::new(server);
    h.handle_extension_message(
        &source,
        reader
            .read_message()
            .expect("read message")
            .expect("read message"),
    )
    .expect("fixture");
    let mut config = sink
        .lock()
        .expect("fixture")
        .drain(..)
        .find_map(|f| match f.frame {
            HarnessOutputMessage::Configure(c) => Some(c),
            _ => None,
        })
        .expect("fixture");
    if let Some(minor) = legacy {
        config.harness_protocol_version = Some(tau_proto::ProtocolVersion::new(29, minor));
    }
    writer
        .write_message(&HarnessOutputMessage::Configure(config))
        .expect("fixture");
    loop {
        let msg = reader
            .read_message()
            .expect("read message")
            .expect("read message");
        let ready = matches!(msg, HarnessInputMessage::Ready(_));
        h.handle_extension_message(&source, msg)
            .expect("handle extension message");
        if ready {
            break;
        }
    }
    thread::spawn(move || {
        while let Some(msg) = reader.read_message().expect("read message") {
            if tx.send(Some((name, msg))).is_err() {
                break;
            }
        }
    });
    Peer {
        sink,
        writer,
        handle: rx.recv_timeout(Duration::from_secs(5)).expect("from secs"),
    }
}

fn pair(listener: &Listener, attachment: &Attachment) -> (Stream, Stream) {
    thread::scope(|scope| {
        let open = scope.spawn(|| attachment.open().expect("open"));
        let accepted = listener.accept().expect("accept");
        (open.join().expect("join"), accepted)
    })
}

fn exercise(publisher: Sockets, consumer: Sockets) {
    let selector = crate::test_extension_name("publisher");
    let early = consumer.watch(selector.clone(), "echo").expect("clone");
    assert_eq!(early.recv().expect("recv"), Change::Snapshot(None));
    let other = consumer
        .listen_named("echo", b"other")
        .expect("listen named");
    let listener = publisher
        .listen_named("echo", b"public")
        .expect("listen named");
    assert!(matches!(publisher.listen_named("echo",b""),Err(e) if e.kind()==ErrorKind::AddrInUse));
    let Change::Available(first) = early.recv().expect("recv") else {
        panic!("missing early delivery")
    };
    assert_eq!(first.descriptor, b"public");
    let late = consumer.watch(selector, "echo").expect("watch");
    assert_eq!(
        late.recv().expect("recv"),
        Change::Snapshot(Some(first.clone()))
    );
    let a = early.attach(first.id).expect("attach");
    let b = late.attach(first.id).expect("attach");
    let (mut stalled, mut unread) = pair(&listener, &a);
    stalled.write_all(&vec![9; CHUNK]).expect("write all");
    let mut prefix = [0; 4];
    unread.read_exact(&mut prefix).expect("read exact");
    assert_eq!(prefix, [9; 4]);
    // No fresh credit after a partial read. The second stream and both
    // directions continue, including FIN followed by a reply.
    let blocked = thread::spawn(move || stalled.write(b"blocked"));
    let (mut caller, mut server) = pair(&listener, &b);
    let transfer = thread::spawn(move || {
        caller
            .write_all(&vec![42; CHUNK * 5 + 3])
            .expect("write all");
        caller.shutdown_write().expect("shutdown write");
        let mut reply = Vec::new();
        caller.read_to_end(&mut reply).expect("read to end");
        assert_eq!(reply, b"reply");
    });
    let mut body = Vec::new();
    server.read_to_end(&mut body).expect("read to end");
    assert_eq!(body, vec![42; CHUNK * 5 + 3]);
    assert!(!blocked.is_finished());
    a.close();
    assert!(blocked.join().expect("join").is_err());
    // The other connection can still have bytes buffered until it sees reset.
    let _barrier = publisher
        .watch(crate::test_extension_name("publisher"), "echo")
        .expect("publisher barrier");
    assert!(unread.read(&mut prefix).is_err());
    server.write_all(b"reply").expect("write all");
    server.shutdown_write().expect("shutdown write");
    transfer.join().expect("join");
    let (mut left, mut right) = pair(&listener, &b);
    for end in [&mut left, &mut right] {
        end.write_all(b"duplex").expect("queue bytes");
        end.flush().expect("flush");
        end.shutdown_write().expect("send FIN");
    }
    for end in [&mut left, &mut right] {
        let mut bytes = Vec::new();
        end.read_to_end(&mut bytes).expect("read FIN");
        assert_eq!(bytes, b"duplex");
    }
    let (mut caller, _accepted) = pair(&listener, &b);
    listener.close();
    assert_eq!(early.recv().expect("recv"), Change::Withdrawn(first.id));
    assert!(caller.read(&mut prefix).is_err());
    let _replacement = publisher
        .listen_named("echo", b"next")
        .expect("listen named");
    let Change::Available(next) = early.recv().expect("recv") else {
        panic!("replacement")
    };
    assert_ne!(next.id, first.id);
    assert!(early.attach(first.id).is_err());
    assert!(early.attach(next.id).is_ok());
    // Leave this watch unread across more than a full notice queue, then
    // recover from a fresh snapshot while retaining the failed handle.
    let owner = crate::test_extension_name("publisher");
    let lost = consumer.watch(owner.clone(), "churn").expect("watch churn");
    for _ in 0..33 {
        let churn = publisher.listen_named("churn", b"").expect("publish churn");
        churn.close();
    }
    let _live = publisher
        .listen_named("churn", b"last")
        .expect("publish after overflow");
    let fresh = consumer.watch(owner, "churn").expect("recover");
    let Change::Snapshot(Some(current)) = fresh.recv().expect("snapshot") else {
        panic!("missing last registration")
    };
    assert!(matches!(lost.recv(),Err(e) if e.kind()==ErrorKind::WouldBlock));
    assert!(matches!(lost.attach(current.id),Err(e) if e.kind()==ErrorKind::WouldBlock));
    assert!(fresh.attach(current.id).is_ok());
    drop(other);
}

#[test]
fn named_socket_duplex_discovery_saturation_and_replacement() {
    let root = TempDir::new().expect("new");
    let mut h = echo_harness_memory_only(root.path()).expect("path");
    let (tx, rx) = mpsc::channel();
    // A fourth configured extension has not connected yet. Each SDK sends
    // its Ready independently; the first socket worker probes activation.
    h.extensions.initial_tool_preflight_complete = false;
    h.extensions.pending_connects = 1;
    let mut peers = [
        peer(&mut h, "publisher", true, tx.clone(), None),
        peer(&mut h, "consumer", false, tx.clone(), None),
        peer(&mut h, "legacy", true, tx.clone(), Some(31)),
        peer(&mut h, "named-only", true, tx.clone(), Some(56)),
    ];
    assert!(matches!(peers[2].handle.sockets(),Err(e) if e.kind()==ErrorKind::Unsupported));
    assert!(
        matches!(peers[3].handle.sockets().expect("named").listen_capability(),Err(e) if e.kind()==ErrorKind::Unsupported)
    );
    let publisher = peers[0].handle.sockets().expect("sockets");
    let consumer = peers[1].handle.sockets().expect("sockets");
    let mut seq = None;
    let worker = thread::spawn(move || {
        let result = std::panic::catch_unwind(|| {
            assert!(
                matches!(publisher.listen_capability(),Err(e) if e.kind()==ErrorKind::PermissionDenied)
            );
            exercise(publisher, consumer)
        });
        let _ = tx.send(None);
        if let Err(e) = result {
            std::panic::resume_unwind(e);
        }
    });
    while let Some((source, msg)) = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("socket progress")
    {
        if seq.is_none() {
            assert!(matches!(&msg,HarnessInputMessage::Socket(r) if r.op==Op::Activate));
        }
        h.handle_extension_message(&crate::test_connection_id(source), msg)
            .expect("fixture");
        if seq.is_none() {
            assert!(!h.extensions.initial_tool_preflight_complete);
            assert!(
                !peers[1]
                    .sink
                    .lock()
                    .expect("activation sink")
                    .iter()
                    .any(|f| matches!(f.frame, HarnessOutputMessage::Socket(_)))
            );
            h.extensions.pending_connects = 0;
            h.maybe_finish_extension_activation(None)
                .expect("release held peer");
            seq = Some(h.runtime_io.event_log.next_seq());
        }
        for peer in &mut peers {
            for frame in peer.sink.lock().expect("lock").drain(..) {
                peer.writer
                    .write_message(&frame.frame)
                    .expect("write message");
            }
        }
    }
    worker.join().expect("join");
    assert_eq!(seq, Some(h.runtime_io.event_log.next_seq()));
    for peer in peers {
        peer.writer
            .get_ref()
            .shutdown(Shutdown::Write)
            .expect("end peer input");
    }
}

/// Wire-level tests can deliberately present another consumer's IDs or a late
/// acceptance, neither of which an SDK handle can construct.
#[test]
fn named_socket_generation_authority_timeout_and_disconnect() {
    let root = TempDir::new().expect("private state");
    let mut h = echo_harness_memory_only(root.path()).expect("harness");
    let connect = |h: &mut Harness, id: &str, name: &str| {
        connect_ready_configured_extension(h, id, name, tau_proto::ClientKind::Tool)
    };
    let publisher = connect(&mut h, "p1", "owner");
    let consumer = connect(&mut h, "c1", "reader");
    let unrelated = connect(&mut h, "c2", "other");
    let send = |h: &mut Harness, id: &str, endpoint, op| {
        h.handle_extension_message(
            &crate::test_connection_id(id),
            HarnessInputMessage::Socket(Box::new(Request { endpoint, op })),
        )
        .expect("submit")
    };
    let take = |sink: &Arc<Mutex<Vec<RoutedFrame>>>| {
        sink.lock()
            .expect("sink")
            .drain(..)
            .filter_map(|f| match f.frame {
                HarnessOutputMessage::Socket(d) => Some(d.notice),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let listen = || Op::Listen {
        name: "svc".into(),
        descriptor: vec![],
    };
    send(&mut h, "p1", 1, listen());
    let [Notice::Ready(registration)] = take(&publisher)[..] else {
        panic!("listen")
    };
    send(
        &mut h,
        "c1",
        1,
        Op::Watch {
            publisher: crate::test_extension_name("owner"),
            name: "svc".into(),
        },
    );
    assert!(matches!(
        take(&consumer)[..],
        [Notice::Discovery(Change::Snapshot(Some(_)))]
    ));
    assert!(take(&unrelated).is_empty());
    let attach = Op::Attach {
        watch: 1,
        registration,
    };
    send(&mut h, "c2", 2, attach.clone());
    assert_eq!(take(&unrelated), [Notice::Closed(Failure::Stale)]);
    send(&mut h, "c1", 2, attach.clone());
    let [Notice::Ready(attachment)] = take(&consumer)[..] else {
        panic!("attach")
    };
    send(&mut h, "c2", 3, Op::Open { attachment });
    assert_eq!(take(&unrelated), [Notice::Closed(Failure::Stale)]);
    send(&mut h, "c1", 3, Op::Open { attachment });
    let [Notice::Offer(offer)] = take(&publisher)[..] else {
        panic!("offer")
    };
    let deadline = h
        .runtime_io
        .sockets
        .deadline()
        .expect("pending offer deadline");
    h.process_extension_deadlines_at(deadline, deadline);
    assert_eq!(take(&consumer), [Notice::Closed(Failure::Timeout)]);
    send(&mut h, "p1", 2, Op::Accept { offer });
    assert_eq!(
        take(&publisher),
        [Notice::Canceled(offer), Notice::Closed(Failure::Stale)]
    );
    // Establish a full shell's 96 streams in bursts. The pending-offer
    // ceiling applies independently of already accepted streams.
    for start in [4, 36, 68] {
        for endpoint in start..start + 32 {
            send(&mut h, "c1", endpoint, Op::Open { attachment });
        }
        send(&mut h, "c1", 200, Op::Open { attachment });
        assert_eq!(take(&consumer), [Notice::Closed(Failure::Limit)]);
        let offers = take(&publisher);
        assert_eq!(offers.len(), 32);
        for (endpoint, notice) in (start..).zip(offers) {
            let Notice::Offer(offer) = notice else {
                panic!("expected pending offer")
            };
            send(&mut h, "p1", endpoint, Op::Accept { offer });
        }
        for sink in [&consumer, &publisher] {
            let replies = take(sink);
            assert_eq!(replies.len(), 32);
            assert!(replies.iter().all(|n| matches!(n, Notice::Ready(_))));
        }
    }
    send(&mut h, "c1", 100, Op::Open { attachment });
    h.handle_disconnect(&crate::test_connection_id("p1"));
    let events = take(&consumer);
    assert!(events.contains(&Notice::Discovery(Change::Withdrawn(registration))));
    assert_eq!(
        events
            .iter()
            .filter(|n| **n == Notice::Closed(Failure::Reset))
            .count(),
        96 + 2 // accepted streams, pending open, and attachment
    );
    let replacement = connect(&mut h, "p2", "owner");
    send(&mut h, "p2", 1, listen());
    assert!(matches!(take(&replacement)[..],[Notice::Ready(id)] if id!=registration));
    assert!(matches!(
        take(&consumer)[..],
        [Notice::Discovery(Change::Available(_))]
    ));
    send(&mut h, "c1", 5, attach);
    assert_eq!(take(&consumer), [Notice::Closed(Failure::Stale)]);
    h.runtime_io.bus.set_protocol_version(
        &crate::test_connection_id("c2"),
        tau_proto::ProtocolVersion::new(29, 31),
    );
    send(&mut h, "c2", 4, listen());
    assert!(take(&unrelated).is_empty());
}

#[test]
fn named_socket_aggregate_pressure_retires_a_lagging_writer() {
    use crate::event::{ChannelSink, WriterCommand};
    let root = TempDir::new().expect("state");
    let mut h = echo_harness_memory_only(root.path()).expect("harness");
    let log = h.runtime_io.event_log.clone();
    let (tx, rx) = mpsc::channel();
    let mut lagging = Vec::new();
    for i in 0..=16 {
        let name = format!("writer-{i}");
        let id = crate::test_connection_id(&name);
        let sink = ChannelSink::new(&tx, log.clone(), h.runtime_io.tx.clone(), id.clone())
            .expect("channel");
        h.runtime_io.bus.connect(Connection::new(
            PendingConnectionMetadata {
                id: Some(id.clone()),
                name: crate::test_extension_name(&name),
                kind: tau_proto::ClientKind::Tool,
                origin: ConnectionOrigin::InMemory,
            },
            Box::new(sink),
        ));
        mark_connected_test_extension_configured(&mut h, &name, &name, tau_proto::ClientKind::Tool);
        let WriterCommand::Follow { consumer, .. } = rx.recv().expect("writer command");
        if i < 16 {
            for endpoint in 1..=512 {
                h.socket_request(
                    &id,
                    Request {
                        endpoint,
                        op: Op::Activate,
                    },
                );
            }
            lagging.push(id);
        } else {
            h.socket_request(
                &id,
                Request {
                    endpoint: 0,
                    op: Op::Activate,
                },
            );
            assert!(h.runtime_io.bus.connection(&id).is_some());
            let frame = log.next_egress(consumer).expect("healthy writer");
            assert!(
                matches!(frame.frame(),HarnessOutputMessage::Socket(d) if d.notice==Notice::Active)
            );
        }
    }
    assert_eq!(
        lagging
            .iter()
            .filter(|id| h.runtime_io.bus.connection(id).is_none())
            .count(),
        1
    );
}

#[cfg(target_os = "linux")]
fn exercise_shared(publisher: Sockets, consumer: Sockets) -> std::io::Result<()> {
    assert!(matches!(consumer.listen_capability(),Err(e) if e.kind()==ErrorKind::PermissionDenied));
    let (token, listener) = publisher.listen_capability()?;
    assert!(
        matches!(publisher.attach_capability(&token),Err(e) if e.kind()==ErrorKind::PermissionDenied)
    );
    assert!(
        matches!(consumer.attach_capability(&token.to_uppercase()),Err(e) if e.kind()==ErrorKind::InvalidInput)
    );
    assert!(
        consumer
            .attach_capability(&format!("tau-socket:{}", "00".repeat(32)))
            .is_err()
    );
    let attachment = consumer.attach_capability(&token)?;
    let other = consumer.attach_capability(&token)?;

    // Cancel one dial and reject another, keeping the listener reusable.
    thread::scope(|scope| -> std::io::Result<()> {
        let opening = scope.spawn(|| other.open());
        let offer = listener.offer()?;
        other.close();
        crate::sharing::eventually(|| offer.is_cancelled());
        assert!(offer.accept().is_err());
        assert!(opening.join().expect("open").is_err());
        let opening = scope.spawn(|| attachment.open());
        drop(listener.offer()?);
        assert!(opening.join().expect("rejected").is_err());
        Ok(())
    })?;

    let pair = || {
        thread::scope(|scope| -> std::io::Result<_> {
            let opening = scope.spawn(|| attachment.open());
            let backend = listener.offer()?.accept()?;
            Ok((opening.join().expect("open")?, backend))
        })
    };
    let (mut stalled, backend) = pair()?;
    stalled.write_all(b"unread")?;
    let (mut client, mut server) = pair()?;
    let binary = (0..(CHUNK * 9 + 1)).map(|n| n as u8).collect::<Vec<_>>();
    client.write_all(&binary)?;
    client.shutdown_write()?;
    let mut got = Vec::new();
    server.read_to_end(&mut got)?;
    assert_eq!(got, binary);
    server.write_all(b"after FIN")?;
    server.shutdown_write()?;
    // No application consumption yet. A successful drain must fence
    // immediate withdrawal, even across separate IPC and WAN streams.
    server.wait_closed()?;
    listener.close();
    drop(server);
    crate::sharing::eventually(|| attachment.is_closed());
    got.clear();
    client.read_to_end(&mut got)?;
    assert_eq!(got, b"after FIN");
    assert!(backend.wait_closed().is_err());
    assert!(stalled.wait_closed().is_err());
    assert!(consumer.attach_capability(&token).is_err());
    Ok(())
}

/// Real CBOR through both SDK runtimes, two FIFOs and two loopback-only
/// workers.
#[test]
#[cfg(target_os = "linux")]
fn shared_socket_capabilities() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir_in("/tmp")?;
    let (mut a, mut b) =
        crate::sharing::loopback_pair(&dir.path().join("a"), &dir.path().join("b"))?;
    a.publishers.insert(crate::test_extension_name("publisher"));
    b.connectors.insert(crate::test_extension_name("consumer"));
    let mut left = echo_harness_memory_only(dir.path())?;
    let mut right = echo_harness_memory_only(dir.path())?;
    left.runtime_io.sharing = Some(a);
    right.runtime_io.sharing = Some(b);
    let (tx, rx) = mpsc::channel();
    let mut publisher = peer(&mut left, "publisher", true, tx.clone(), None);
    let mut consumer = peer(&mut right, "consumer", false, tx, None);
    let p = publisher.handle.sockets()?;
    let c = consumer.handle.sockets()?;
    let worker = thread::spawn(move || exercise_shared(p, c));
    let cut = || {
        (
            left.runtime_io.event_log.next_seq(),
            right.runtime_io.event_log.next_seq(),
        )
    };
    let before = cut();
    let deadline = Instant::now() + Duration::from_secs(25);
    while !worker.is_finished() {
        assert!(Instant::now() < deadline, "socket progress");
        if let Ok(Some((source, msg))) = rx.recv_timeout(Duration::from_millis(1)) {
            let h = if source == "publisher" {
                &mut left
            } else {
                &mut right
            };
            h.handle_extension_message(&crate::test_connection_id(source), msg)?;
        }
        for (h, peer) in [(&mut left, &mut publisher), (&mut right, &mut consumer)] {
            while let Ok(event) = h.runtime_io.rx.try_recv() {
                if let HarnessEvent::Command(cmd) = event {
                    h.handle_harness_command(cmd)?
                }
            }
            for frame in peer.sink.lock().expect("lock").drain(..) {
                peer.writer.write_message(&frame.frame)?;
            }
        }
    }
    worker.join().expect("socket worker")?;
    assert_eq!(
        before,
        (
            left.runtime_io.event_log.next_seq(),
            right.runtime_io.event_log.next_seq()
        )
    );
    for peer in [publisher, consumer] {
        peer.writer.get_ref().shutdown(Shutdown::Write)?;
    }
    Ok(())
}

/// Deliver an already queued publication after its publisher disconnects.
#[cfg(target_os = "linux")]
#[test]
fn shared_socket_capabilities_retire_late_publication() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir_in("/tmp")?;
    let (mut lease, _peer) =
        crate::sharing::loopback_pair(&dir.path().join("a"), &dir.path().join("b"))?;
    lease.publishers.insert(crate::test_extension_name("owner"));
    let mut h = echo_harness_memory_only(dir.path())?;
    h.runtime_io.sharing = Some(lease);
    let sink =
        connect_ready_configured_extension(&mut h, "old", "owner", tau_proto::ClientKind::Tool);
    let source = crate::test_connection_id("old");
    let request = || Request {
        endpoint: 1,
        op: Op::ListenCapability,
    };
    h.runtime_io
        .bus
        .set_protocol_version(&source, tau_proto::ProtocolVersion::new(29, 56));
    h.socket_request(&source, request());
    assert!(sink.lock().expect("sink").drain(..).any(|f|matches!(f.frame,HarnessOutputMessage::Socket(d) if d.notice==Notice::Closed(Failure::Invalid))));
    h.runtime_io
        .bus
        .set_protocol_version(&source, tau_proto::PROTOCOL_VERSION);
    h.socket_request(&source, request());
    let late = loop {
        if let HarnessEvent::Command(cmd) = h.runtime_io.rx.recv_timeout(Duration::from_secs(5))? {
            if matches!(cmd, crate::event::HarnessCommand::SocketUpdate(_)) {
                break cmd;
            }
            h.handle_harness_command(cmd)?;
        }
    };
    h.handle_disconnect(&source);
    let replacement =
        connect_ready_configured_extension(&mut h, "new", "owner", tau_proto::ClientKind::Tool);
    h.handle_harness_command(late)?;
    for target in [sink, replacement] {
        assert!(
            !target
                .lock()
                .expect("sink")
                .iter()
                .any(|f| matches!(f.frame, HarnessOutputMessage::Socket(_)))
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod shell;
