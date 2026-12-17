//! Two independent shells with real CBOR, harness socket FIFOs and Iroh.
//! Drive tool starts directly and intercept their reports, not the socket RPCs.
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;

use super::*;
use crate::blob_store::BlobStore;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Side {
    /// Serial tool driver; socket frames use the same wire.
    wire: Arc<Mutex<HarnessOutputWriter<UnixStream>>>,
    /// Only tool terminals, separated by the pump.
    results: mpsc::Receiver<Option<CborValue>>,
    /// Unique call numbers for this shell.
    next: u32,
}

impl Side {
    fn start(name: &'static str, tx: mpsc::Sender<Input>, config: CborValue) -> Result<Self> {
        let (client, server) = UnixStream::pair()?;
        let reader = client.try_clone()?;
        thread::spawn(move || {
            let cwd = tempfile::tempdir().expect("fixture directory");
            tau_ext_shell::run_for_test_harness(reader, client, cwd.path().into()).expect("shell")
        });
        let mut wire = HarnessOutputWriter::new(server.try_clone()?);
        wire.write_message(&HarnessOutputMessage::Configure(tau_proto::Configure {
            purpose: tau_proto::ConfigurePurpose::Runtime,
            instance_name: crate::test_extension_name(name),
            config,
            tool_prefix: None,
            state_dir: None,
            harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
            blob_limits: Default::default(),
            secrets: Default::default(),
            absent_optional_secrets: Default::default(),
            settings_files: Default::default(),
        }))?;
        let (report, results) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = HarnessInputReader::new(server);
            while let Ok(Some(msg)) = reader.read_message() {
                match msg {
                    HarnessInputMessage::Socket(_) | HarnessInputMessage::BlobRequest(_) => {
                        if tx.send(Some((name, msg))).is_err() {
                            break;
                        }
                    }
                    HarnessInputMessage::Emit(m) => match *m.event {
                        Event::ToolResultReported(r) => {
                            let _ = report.send(Some(r.result));
                        }
                        Event::ToolErrorReported(_) => {
                            let _ = report.send(None);
                        }
                        Event::ToolRegistrationDeclared(d)
                            if d.tool.name.as_str().starts_with("socket_") =>
                        {
                            assert!(!d.tool.enabled_by_default);
                            assert_eq!(d.tool_group.expect("group").name.as_str(), "sockets");
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        });
        let mut side = Self {
            wire: Arc::new(Mutex::new(wire)),
            results,
            next: 0,
        };
        side.event(Event::SessionStarted(tau_proto::SessionStarted {
            session_id: "s1".parse()?,
            reason: tau_proto::SessionStartReason::Initial,
        }))?;
        for id in ["owner", "other"] {
            let agent_id = AgentId::parse(id)?;
            side.event(Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                agent_id: agent_id.clone(),
                session_id: "s1".parse()?,
                main: false,
                ephemeral: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse(id)?,
            }))?;
            side.event(Event::AgentReplayComplete(tau_proto::AgentReplayComplete {
                agent_id,
                session_id: Some("s1".parse()?),
                error: None,
                timer_presets_pending: false,
            }))?;
        }
        Ok(side)
    }

    fn event(&mut self, e: Event) -> Result<()> {
        self.wire
            .lock()
            .expect("wire")
            .write_message(&HarnessOutputMessage::deliver(e))?;
        Ok(())
    }

    fn call(
        &mut self,
        agent: &str,
        name: &str,
        key: &str,
        value: &str,
    ) -> Result<Option<CborValue>> {
        self.next += 1;
        self.event(Event::ToolStarted(tau_proto::ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: Default::default(),
            call_id: ToolCallId::new(format!("call-{}", self.next)),
            tool_name: ToolName::new(name),
            arguments: CborValue::Map(vec![(key.into(), value.into())]),
            agent_id: AgentId::parse(agent)?,
            originator: tau_proto::PromptOriginator::User,
        }))?;
        Ok(self.results.recv_timeout(Duration::from_secs(10))?)
    }
}

fn field(result: &CborValue, key: &str) -> String {
    tau_proto::cbor_text_field(result, key).expect("tool field")
}

fn exercise_shells(
    mut a: Side,
    mut b: Side,
    tcp: TcpListener,
    unix: UnixListener,
    target: String,
    blob: tau_proto::BlobDescriptor,
) -> std::io::Result<()> {
    let call = |side: &mut Side, agent: &str, name: &str, key: &str, value: &str| {
        side.call(agent, name, key, value).expect("call")
    };
    assert!(call(&mut b, "owner", "socket_expose", "target", &target).is_none());
    let result = call(&mut a, "owner", "socket_expose", "target", &target).expect("expose");
    let token = field(&result, "socket");
    let handle = field(&result, "handle");
    assert!(call(&mut a, "owner", "socket_forward", "socket", &token).is_none());
    assert!(call(&mut a, "other", "socket_close", "handle", &handle).is_none());
    let forward = call(&mut b, "owner", "socket_forward", "socket", &token).expect("forward");
    // The existing shell projection inherits remote known-key reads, even
    // while this same shell holds a socket control on the link.
    let env = call(
        &mut b,
        "owner",
        "shell",
        "command",
        r#"printf '%s' "$TAU_FORWARDED_BLOB_SOCKET""#,
    )
    .expect("projection");
    let output = field(&env, "body");
    let projected =
        UnixStream::connect(output.strip_prefix("out(no_nl) ").expect("projection path"))?;
    assert_eq!(
        tau_client::blob_socket::Stream::new(&projected).call(&tau_proto::BlobOp::Stat {
            key: blob.key.clone()
        })?,
        Ok(tau_proto::BlobValue::Descriptor(blob))
    );

    let path = PathBuf::from(field(&forward, "path"));
    assert_eq!(
        path.parent()
            .expect("parent")
            .metadata()?
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    unix.set_nonblocking(true)?;
    assert_eq!(
        unix.accept().expect_err("no probe").kind(),
        ErrorKind::WouldBlock
    );
    unix.set_nonblocking(false)?;
    // Revocation only needs the owner handle, even if the remembered
    // cwd has become unusable. Other shell tools still fail closed.
    a.event(Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
        agent_id: AgentId::parse("owner").expect("owner"),
        key: tau_proto::AgentMetadataKey::new("ext_publisher_cwd"),
        value: CborValue::Bool(false),
        mutation_id: None,
        inheritable: true,
    }))
    .expect("invalidate");
    assert!(call(&mut a, "owner", "shell", "command", "true").is_none());
    let mut client = UnixStream::connect(&path)?;
    client.write_all(b"\0request\xff")?;
    client.shutdown(Shutdown::Write)?;
    let (mut backend, _) = unix.accept()?;
    let mut got = vec![];
    backend.read_to_end(&mut got)?;
    assert_eq!(got, b"\0request\xff");
    let reply = vec![0xfe; CHUNK * 4 + 1];
    backend.write_all(&reply)?;
    backend.shutdown(Shutdown::Write)?;
    got.clear();
    client.read_to_end(&mut got)?;
    // Close immediately after a successful round trip. Don't wait for
    // any arbitrary quiet period before withdrawal.
    assert!(call(&mut a, "owner", "socket_close", "handle", &handle).is_some());
    assert_eq!(got, reply);
    crate::sharing::eventually(|| !path.exists());
    unix.set_nonblocking(true)?;
    assert_eq!(
        unix.accept().expect_err("one dial").kind(),
        ErrorKind::WouldBlock
    );

    a.event(Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
        agent_id: AgentId::parse("owner").expect("owner"),
        key: tau_proto::AgentMetadataKey::new("ext_publisher_cwd"),
        value: "/tmp".into(),
        mutation_id: None,
        inheritable: true,
    }))
    .expect("repair");
    let result = call(
        &mut a,
        "owner",
        "socket_expose",
        "target",
        &format!("localhost:{}", tcp.local_addr()?.port()),
    )
    .expect("tcp");
    let token = field(&result, "socket");
    let forward = call(&mut b, "owner", "socket_forward", "socket", &token).expect("attach");
    let path = field(&forward, "path");
    let mut client = UnixStream::connect(&path)?;
    client.set_read_timeout(Some(Duration::from_secs(5)))?;
    let (mut backend, _) = tcp.accept()?;
    backend.set_read_timeout(Some(Duration::from_secs(5)))?;
    backend.write_all(b"via localhost")?;
    let mut reply = [0; 13];
    client.read_exact(&mut reply)?;
    assert_eq!(&reply, b"via localhost");
    assert!(
        call(
            &mut b,
            "owner",
            "socket_close",
            "handle",
            &field(&forward, "handle")
        )
        .is_some()
    );
    assert!(!Path::new(&path).exists());
    assert_eq!(backend.read(&mut [0])?, 0);
    let forward = call(&mut b, "owner", "socket_forward", "socket", &token).expect("reattach");
    let path = field(&forward, "path");
    a.event(Event::SessionAgentUnloaded(
        tau_proto::SessionAgentUnloaded {
            agent_id: AgentId::parse("owner").expect("owner"),
            session_id: "s1".parse().expect("session"),
        },
    ))
    .expect("unload");
    crate::sharing::eventually(|| !Path::new(&path).exists());
    Ok(())
}

#[test]
fn shared_socket_shell_two_roots() -> Result<()> {
    let dir = tempfile::tempdir_in("/tmp")?;
    let (mut a, mut b) =
        crate::sharing::loopback_pair(&dir.path().join("a"), &dir.path().join("b"))?;
    a.publishers.insert(crate::test_extension_name("publisher"));
    b.connectors.insert(crate::test_extension_name("consumer"));
    let (tx, rx) = mpsc::channel();
    let tcp = TcpListener::bind("127.0.0.1:0")?;
    let target = dir.path().join("backend with spaces").display().to_string();
    let unix = UnixListener::bind(&target)?;
    let publisher = Side::start(
        "publisher",
        tx.clone(),
        CborValue::Map(vec![("socket_publish".into(), true.into())]),
    )?;
    let consumer = Side::start(
        "consumer",
        tx,
        CborValue::Map(vec![
            ("socket_forward".into(), true.into()),
            ("forward_blobs".into(), true.into()),
        ]),
    )?;
    let data = b"projected original";
    let blob = tau_proto::BlobDescriptor::from_bytes(data, tau_proto::BlobIdentity::LegacyPayload)
        .expect("descriptor");
    BlobStore::new(&dir.path().join("a"))
        .ingest(&blob, data, || true)
        .expect("blob");
    let mut peers = vec![];
    for (side, name, lease) in [(&publisher, "publisher", a), (&consumer, "consumer", b)] {
        let mut h =
            quiet_provider_harness(dir.path().join(if name == "publisher" { "a" } else { "b" }))?;
        h.runtime_io.sharing = Some(lease);
        let sink =
            connect_ready_configured_extension(&mut h, name, name, tau_proto::ClientKind::Tool);
        let wire = side.wire.clone();
        peers.push((h, sink, wire));
    }
    let worker =
        thread::spawn(move || exercise_shells(publisher, consumer, tcp, unix, target, blob));
    let deadline = Instant::now() + Duration::from_secs(25);
    while !worker.is_finished() {
        assert!(Instant::now() < deadline, "shell socket progress");
        if let Ok(Some((source, msg))) = rx.recv_timeout(Duration::from_millis(1)) {
            peers[usize::from(source == "consumer")]
                .0
                .handle_extension_message(&crate::test_connection_id(source), msg)?;
        }
        for (h, sink, wire) in &mut peers {
            while let Ok(event) = h.runtime_io.rx.try_recv() {
                if let HarnessEvent::Command(cmd) = event {
                    h.handle_harness_command(cmd)?
                }
            }
            for frame in sink.lock().expect("sink").drain(..) {
                wire.lock().expect("wire").write_message(&frame.frame)?;
            }
        }
    }
    worker.join().expect("exercise")?;
    Ok(())
}
