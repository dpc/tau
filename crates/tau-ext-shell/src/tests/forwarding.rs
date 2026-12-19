//! Drive the real shell extension over its wire, including a live Unix client.
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

use serde_json::{Value, json};
use tau_proto::socket::{Change, Delivery, Failure, Frame, Notice, Op, Registration, Request};

use super::*;

fn request(reader: &mut TestExtensionReader) -> Request {
    loop {
        if let HarnessInputMessage::Socket(req) =
            reader.read_message().expect("read").expect("frame")
            && req.op != Op::Close
        {
            return *req;
        }
    }
}

fn send(writer: &mut TestExtensionWriter, endpoint: u64, notice: Notice) {
    writer
        .write_frame(&HarnessOutputMessage::Socket(Box::new(Delivery {
            endpoint,
            notice,
        })))
        .expect("write");
    writer.flush().expect("delivery");
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < deadline, "endpoint did not converge");
        thread::sleep(Duration::from_millis(5));
    }
}

fn config(exports: &[&str]) -> CborValue {
    cbor_map(vec![
        (
            "forwarded_providers",
            CborValue::Array(
                exports
                    .iter()
                    .map(|s| CborValue::Text((*s).into()))
                    .collect(),
            ),
        ),
        (
            "shell",
            cbor_map(vec![(
                "extra_env",
                cbor_text_map(vec![
                    ("TAU_FORWARDED_CONFIG_DIR", "stale"),
                    (tau_client::blob_socket::ENV, "stale"),
                ]),
            )]),
        ),
    ])
}

#[test]
fn forwarded_providers_reject_ambiguous_names_and_old_peers() {
    for (version, exports) in [
        (
            Some(tau_proto::PROTOCOL_VERSION),
            vec!["one/dev", "two/dev"],
        ),
        (Some(tau_proto::PROTOCOL_VERSION), vec!["one/../dev"]),
        (
            Some(tau_proto::PROTOCOL_VERSION),
            vec!["one/Dev", "two/dev"],
        ),
        (None, vec!["one/dev"]),
    ] {
        let (_reader, _writer, done) = spawn_configured(None, version, config(&exports));
        assert!(
            done.recv_timeout(Duration::from_secs(5))
                .expect("shutdown")
                .is_err()
        );
    }
}

fn shell_root(reader: &mut TestExtensionReader, writer: &mut TestExtensionWriter) -> PathBuf {
    writer
        .write_event(&tool_started(
            "find-root",
            SHELL_TOOL_NAME,
            cbor_text_map(vec![(
                "command",
                r#"printf '%s' "${TAU_FORWARDED_BLOB_SOCKET-}${TAU_FORWARDED_CONFIG_DIR-unset}""#,
            )]),
            "agent-1",
        ))
        .expect("command");
    writer.flush().expect("flush");
    loop {
        if let Event::ToolResult(result) = reader.read_event().expect("read").expect("result") {
            return cbor_map_text(&result.result, "output")
                .expect("output")
                .strip_prefix("out(no_nl) ")
                .expect("stdout")
                .into();
        }
    }
}

fn user_root(reader: &mut TestExtensionReader, writer: &mut TestExtensionWriter) -> PathBuf {
    user_env(
        reader,
        writer,
        r#"printf '%s' "${TAU_FORWARDED_BLOB_SOCKET-}${TAU_FORWARDED_CONFIG_DIR-unset}""#,
    )
}

fn user_env(
    reader: &mut TestExtensionReader,
    writer: &mut TestExtensionWriter,
    command: &str,
) -> PathBuf {
    let target = discover_shell_endpoint(reader, writer);
    let Event::UiShellCommand(command) = ui_shell_command("check-env", command) else {
        unreachable!()
    };
    write_shell_execution(writer, target, command);
    wait_for_user_shell_finished(reader, "check-env")
        .output
        .into()
}

/// Deliver an admitted upload after the downstream caller disappears. Its
/// handle must be released through the original shell session.
#[test]
fn forwarded_blob_disconnect_before_grant_releases_upload() {
    use tau_client::blob_socket::Stream;
    use tau_proto::{BlobOp, BlobRequest, BlobResult, BlobValue};
    fn next(reader: &mut TestExtensionReader) -> BlobRequest {
        loop {
            if let HarnessInputMessage::BlobRequest(request) =
                reader.read_message().expect("read").expect("request")
            {
                return request;
            }
        }
    }
    let (mut reader, mut writer, _done) = spawn_configured(
        None,
        Some(tau_proto::PROTOCOL_VERSION),
        cbor_map(vec![("forward_blobs", CborValue::Bool(true))]),
    );
    drain_startup(&mut reader);
    let path = user_env(
        &mut reader,
        &mut writer,
        r#"printf '%s' "$TAU_FORWARDED_BLOB_SOCKET""#,
    );
    let _deadline = reader.arm_deadline(Instant::now() + Duration::from_secs(10));
    let socket = UnixStream::connect(path).expect("user projection");
    let client = socket.try_clone().expect("clone");
    let waiting = thread::spawn(move || {
        Stream::new(&client).call(&BlobOp::Begin {
            size: tau_proto::BlobSize::new(0).expect("size"),
            identity: tau_proto::BlobIdentity::metadata(None, None).expect("identity"),
        })
    });
    let admitted = next(&mut reader);
    assert!(matches!(admitted.op, BlobOp::Begin { .. }));
    assert_eq!(admitted.expected_session_id.as_str(), "session-1");
    socket.shutdown(Shutdown::Both).expect("cancel");
    assert!(waiting.join().expect("join").is_err());
    let upload: tau_proto::BlobUploadId = "orphan".parse().expect("handle");
    writer
        .write_frame(&HarnessOutputMessage::BlobResult(Box::new(BlobResult {
            request_id: admitted.request_id,
            result: Ok(BlobValue::Upload {
                upload: upload.clone(),
            }),
        })))
        .expect("reply");
    writer.flush().expect("deliver");
    let cleanup = next(&mut reader);
    assert_eq!(cleanup.expected_session_id, admitted.expected_session_id);
    assert_eq!(cleanup.op, BlobOp::Abort { upload });
}

#[test]
fn forwarded_providers_clear_stale_environment_by_default() {
    let (mut reader, mut writer, _done) = spawn_configured(None, None, config(&[]));
    drain_startup(&mut reader);
    assert_eq!(shell_root(&mut reader, &mut writer), Path::new("unset"));
    assert_eq!(user_root(&mut reader, &mut writer), Path::new("unset"));
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("file")).expect("complete JSON")
}

#[test]
fn forwarded_providers_follow_exact_watches_and_revoke_old_clients() {
    let (mut reader, mut writer, done) = spawn_configured(
        None,
        Some(tau_proto::PROTOCOL_VERSION),
        config(&["one/dev", "two/other"]),
    );
    let deadline = reader.arm_deadline(Instant::now() + Duration::from_secs(15));
    drain_startup(&mut reader);
    assert_eq!(request(&mut reader).op, Op::Activate);
    send(&mut writer, 0, Notice::Active);
    let mut dev = 0;
    let mut other = 0;
    for _ in 0..2 {
        let req = request(&mut reader);
        let Op::Watch { publisher, name } = req.op else {
            panic!("expected watch")
        };
        match name.as_str() {
            "tau-provider-dev" => {
                assert_eq!(publisher.as_str(), "one");
                dev = req.endpoint;
            }
            "tau-provider-other" => {
                assert_eq!(publisher.as_str(), "two");
                other = req.endpoint;
            }
            _ => panic!("unexpected service"),
        }
    }
    send(&mut writer, dev, Notice::Discovery(Change::Snapshot(None)));
    send(
        &mut writer,
        other,
        Notice::Discovery(Change::Snapshot(Some(Registration {
            id: 12,
            descriptor: json!({"version":1,"protocol":"binary"})
                .to_string()
                .into_bytes(),
        }))),
    );
    let attach = request(&mut reader);
    assert_eq!(
        attach.op,
        Op::Attach {
            watch: other,
            registration: 12
        }
    );
    // A transient quota failure must not require restarting the publisher.
    send(&mut writer, attach.endpoint, Notice::Closed(Failure::Limit));
    let renewed = request(&mut reader);
    assert_eq!(
        renewed.op,
        Op::Watch {
            publisher: test_extension_name("two"),
            name: "tau-provider-other".to_owned()
        }
    );
    send(
        &mut writer,
        renewed.endpoint,
        Notice::Discovery(Change::Snapshot(Some(Registration {
            id: 12,
            descriptor: json!({"version":1,"protocol":"binary"})
                .to_string()
                .into_bytes(),
        }))),
    );
    let retry = request(&mut reader);
    assert_eq!(
        retry.op,
        Op::Attach {
            watch: renewed.endpoint,
            registration: 12
        }
    );
    send(&mut writer, retry.endpoint, Notice::Ready(52));
    let root = shell_root(&mut reader, &mut writer);
    assert!(root.is_absolute());
    deadline.finish();
    assert_eq!(user_root(&mut reader, &mut writer), root);
    let _deadline = reader.arm_deadline(Instant::now() + Duration::from_secs(15));
    assert_eq!(
        fs::metadata(&root).expect("root").permissions().mode() & 0o777,
        0o700
    );
    let endpoints = root.join("endpoints.json");
    let profiles = root.join("providers/provider-builtin");
    wait_until(|| read(&endpoints)["other"]["protocol"] == "binary");
    assert!(!profiles.join("other.json").exists());
    let profile = profiles.join("dev.json");
    assert!(!profile.exists());
    let descriptor = json!({"version":1,"protocol":"chat_completions","max_output_tokens":512,"models":[{"id":"public","context_window":16384,"max_output_tokens":200,"supported_tool_types":[],"supports_parallel_tool_calls":false,"compat":{}}]});
    let mut last = None;
    for (id, descriptor) in [
        (13, descriptor),
        (
            14,
            json!({"version":1,"protocol":"chatgpt","models":["gpt-5.6-sol"]}),
        ),
    ] {
        send(
            &mut writer,
            dev,
            Notice::Discovery(Change::Available(Registration {
                id,
                descriptor: descriptor.to_string().into_bytes(),
            })),
        );
        let attach = request(&mut reader);
        assert_eq!(
            attach.op,
            Op::Attach {
                watch: dev,
                registration: id
            }
        );
        assert!(!profile.exists());
        send(&mut writer, attach.endpoint, Notice::Ready(id + 40));
        wait_until(|| read(&endpoints)["dev"].is_object());
        let public = read(&profile);
        assert_eq!(public["credential"], json!({"kind":"none"}));
        assert_eq!(public["models"], descriptor["models"]);
        if id == 13 {
            assert_eq!(public["max_output_tokens"], 512);
        } else {
            assert_eq!(public["kind"], "forwarded_chatgpt");
            assert!(public.get("max_output_tokens").is_none());
        }
        assert_eq!(public["base_url"], "http://localhost/v1");
        assert_eq!(
            public["unix_socket"],
            read(&endpoints)["dev"]["unix_socket"]
        );
        let path = PathBuf::from(public["unix_socket"].as_str().expect("path"));
        if let Some(old) = last {
            assert_ne!(path, old);
            assert!(UnixStream::connect(old).is_err());
            break;
        }
        let mut local = UnixStream::connect(&path).expect("connect");
        local
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let open = request(&mut reader);
        assert_eq!(
            open.op,
            Op::Open {
                attachment: id + 40
            }
        );
        send(&mut writer, open.endpoint, Notice::Ready(71));
        local
            .write_all(b"GET /v1/models HTTP/1.0\r\n\r\n")
            .expect("write request");
        local.shutdown(Shutdown::Write).expect("half close");
        let mut bytes = vec![];
        loop {
            match request(&mut reader).op {
                Op::Stream(Frame::Data(mut data)) => {
                    bytes.append(&mut data);
                    send(&mut writer, open.endpoint, Notice::Stream(Frame::Consumed));
                }
                Op::Stream(Frame::Fin) => break,
                _ => panic!("unexpected frame"),
            }
        }
        assert_eq!(bytes, b"GET /v1/models HTTP/1.0\r\n\r\n");
        send(
            &mut writer,
            open.endpoint,
            Notice::Stream(Frame::Data(b"response".to_vec())),
        );
        assert_eq!(request(&mut reader).op, Op::Stream(Frame::Consumed));
        send(&mut writer, open.endpoint, Notice::Stream(Frame::Fin));
        let mut response = vec![];
        local.read_to_end(&mut response).expect("read response");
        assert_eq!(response, b"response");
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let client = UnixStream::connect(&path).expect("cancel stream");
            let cancel = request(&mut reader);
            send(&mut writer, cancel.endpoint, Notice::Ready(73));
            client.shutdown(Shutdown::Write).expect("half-close");
            assert_eq!(request(&mut reader).op, Op::Stream(Frame::Fin));
            drop(client);
            loop {
                if let HarnessInputMessage::Socket(req) =
                    reader.read_message().expect("read reset").expect("frame")
                    && req.endpoint == cancel.endpoint
                {
                    assert_eq!(req.op, Op::Close);
                    break;
                }
            }
        }
        let mut idle = UnixStream::connect(&path).expect("second stream");
        idle.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let pending = request(&mut reader);
        send(&mut writer, pending.endpoint, Notice::Ready(72));
        // Observe one upload to ensure open has completed before we
        // withdraw the registration under the blocked relay workers.
        idle.write_all(b"x").expect("upload");
        let uploaded = request(&mut reader);
        assert_eq!(uploaded.endpoint, pending.endpoint);
        assert_eq!(uploaded.op, Op::Stream(Frame::Data(vec![b'x'])));
        send(&mut writer, dev, Notice::Discovery(Change::Withdrawn(id)));
        wait_until(|| read(&endpoints)["dev"].is_null());
        assert_eq!(idle.read(&mut [0]).expect("closed"), 0);
        assert!(!profile.exists() && !path.exists());
        assert!(read(&endpoints)["other"].is_object());
        last = Some(path);
    }
    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
    done.recv_timeout(Duration::from_secs(5))
        .expect("shutdown")
        .expect("clean exit");
    assert!(!root.exists());
}

#[test]
fn shared_socket_policy_requires_supported_protocol_and_explicit_opt_in() {
    for (version, config) in [
        (None, cbor_map(vec![("socket_publish", true.into())])),
        (
            Some(tau_proto::PROTOCOL_VERSION),
            cbor_map(vec![(
                "socket_targets",
                CborValue::Array(vec!["/tmp/test".into()]),
            )]),
        ),
    ] {
        let (_reader, _writer, done) = spawn_configured(None, version, config);
        assert!(
            done.recv_timeout(Duration::from_secs(5))
                .expect("shutdown")
                .is_err()
        );
    }
}

#[test]
fn shared_socket_rejects_malformed_targets_before_contacting_broker() {
    let (mut reader, mut writer, _done) = spawn_configured(
        None,
        Some(tau_proto::PROTOCOL_VERSION),
        cbor_map(vec![("socket_publish", true.into())]),
    );
    drain_startup(&mut reader);
    load_socket_owner(&mut writer, "first");
    for target in [
        "relative.sock",
        "/tmp/malformed\0sock",
        "http://host:1234",
        "user@host:1234",
        "bad..host:1234",
        "host:65536",
        "host:+1234",
        "host:0",
        "192.0.2.1:0",
        "192.0.2.256:1234",
        "[2001:db8::1]:0",
        "2001:db8::1:1234",
        "[::1:1234",
        "[localhost]:1234",
    ] {
        writer
            .write_event(&tool_started(
                "malformed",
                "socket_expose",
                cbor_text_map(vec![("target", target)]),
                "owner",
            ))
            .expect("start");
        writer.flush().expect("flush");
        loop {
            match reader.read_raw_message().expect("read").expect("frame") {
                HarnessInputMessage::Socket(_) => panic!("broker contacted for {target:?}"),
                HarnessInputMessage::Emit(m) if matches!(*m.event, Event::ToolErrorReported(_)) => {
                    break;
                }
                _ => {}
            }
        }
    }
}

fn load_socket_owner(writer: &mut TestExtensionWriter, init: &str) {
    let agent_id = tau_proto::AgentId::parse("owner").expect("agent");
    let session_id = tau_proto::SessionId::parse("s1").expect("session");
    writer
        .write_event(&Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
            main: false,
            ephemeral: false,
            agent_id: agent_id.clone(),
            session_id: session_id.clone(),
            agent_initialization_id: tau_proto::AgentInitializationId::parse(init).expect("init"),
        }))
        .expect("load");
    writer
        .write_event(&Event::AgentReplayComplete(
            tau_proto::AgentReplayComplete {
                agent_id,
                session_id: Some(session_id),
                timer_presets_pending: false,
                error: None,
            },
        ))
        .expect("replay");
}

/// Await a checked terminal on the same policy loop before returning the
/// delayed setup response. Socket delivery itself bypasses that loop.
#[test]
fn shared_socket_cancel_and_reload_reject_late_publications() {
    let (mut reader, mut writer, _done) = spawn_configured(
        None,
        Some(tau_proto::PROTOCOL_VERSION),
        cbor_map(vec![("socket_publish", true.into())]),
    );
    drain_startup(&mut reader);
    load_socket_owner(&mut writer, "first");
    for (id, target) in [
        ("cancel", "[fe80::1234%2]:1234"),
        ("reload", "192.0.2.1:1234"),
    ] {
        writer
            .write_event(&tool_started(
                id,
                "socket_expose",
                cbor_text_map(vec![("target", target)]),
                "owner",
            ))
            .expect("start");
        writer.flush().expect("flush");
        if id == "cancel" {
            assert_eq!(request(&mut reader).op, Op::Activate);
            send(&mut writer, 0, Notice::Active);
        }
        let setup = request(&mut reader);
        assert_eq!(setup.op, Op::ListenCapability);
        if id == "cancel" {
            writer
                .write_event(&Event::ToolCancelRequest(ToolCancelRequest {
                    target_call_id: tau_proto::ToolCallId::new(id),
                }))
                .expect("cancel");
        } else {
            writer
                .write_event(&Event::SessionAgentUnloaded(
                    tau_proto::SessionAgentUnloaded {
                        agent_id: tau_proto::AgentId::parse("owner").expect("agent"),
                        session_id: "s1".parse().expect("session"),
                    },
                ))
                .expect("unload");
            load_socket_owner(&mut writer, "second");
        }
        let barrier = format!("barrier-{id}");
        writer
            .write_event(&tool_started(
                &barrier,
                "socket_close",
                cbor_text_map(vec![("handle", "absent")]),
                "owner",
            ))
            .expect("barrier");
        writer.flush().expect("flush");
        loop {
            if let Event::ToolError(error) = reader.read_event().expect("read").expect("event") {
                assert_eq!(error.call_id.as_str(), barrier);
                break;
            }
        }
        send(
            &mut writer,
            setup.endpoint,
            Notice::Published(tau_proto::socket::Capability([7; 32])),
        );
        let mut closed = false;
        let mut terminal = false;
        while !(closed && terminal) {
            match reader.read_raw_message().expect("read").expect("frame") {
                HarnessInputMessage::Socket(req) => {
                    assert_eq!((req.endpoint, req.op), (setup.endpoint, Op::Close));
                    closed = true;
                }
                HarnessInputMessage::Emit(m) => match *m.event {
                    Event::ToolResultReported(_) => panic!("late success"),
                    Event::ToolCancelledReported(r) if id == "cancel" => {
                        assert_eq!(r.call_id.as_str(), id);
                        assert_eq!(r.display.expect("socket class").args, "TCP");
                        terminal = true;
                    }
                    Event::ToolErrorReported(r) if id == "reload" => {
                        assert_eq!(r.call_id.as_str(), id);
                        assert_eq!(r.display.expect("socket class").args, "TCP");
                        terminal = true;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
}

#[test]
fn shared_socket_default_and_replay_attempt_no_setup() {
    let (mut reader, mut writer, _done) =
        spawn_configured(None, Some(tau_proto::PROTOCOL_VERSION), cbor_map(vec![]));
    drain_startup(&mut reader);
    load_socket_owner(&mut writer, "first");
    let expose = |id| {
        tool_started(
            id,
            "socket_expose",
            cbor_text_map(vec![("target", "/tmp/test")]),
            "owner",
        )
    };
    writer
        .write_frame(&HarnessOutputMessage::deliver_replay(
            tau_proto::UnixMicros::now(),
            expose("past"),
        ))
        .expect("replay start");
    writer.write_event(&expose("disabled")).expect("start");
    writer.flush().expect("flush");
    loop {
        match reader.read_raw_message().expect("read").expect("frame") {
            HarnessInputMessage::Socket(_) => panic!("unexpected socket request"),
            HarnessInputMessage::Emit(m) => {
                if let Event::ToolErrorReported(r) = *m.event {
                    assert_eq!(r.call_id.as_str(), "disabled");
                    break;
                }
            }
            _ => {}
        }
    }
}

#[test]
fn shared_socket_dispatch_error_interrupts_setup_before_join() {
    for activate in [false, true] {
        let (mut reader, mut writer, done) = spawn_configured(
            None,
            Some(tau_proto::PROTOCOL_VERSION),
            cbor_map(vec![("socket_publish", true.into())]),
        );
        drain_startup(&mut reader);
        load_socket_owner(&mut writer, "first");
        writer
            .write_event(&tool_started(
                "pending",
                "socket_expose",
                cbor_text_map(vec![("target", "/tmp/test")]),
                "owner",
            ))
            .expect("start");
        writer.flush().expect("flush");
        assert_eq!(request(&mut reader).op, Op::Activate);
        if activate {
            send(&mut writer, 0, Notice::Active);
            assert_eq!(request(&mut reader).op, Op::ListenCapability);
        }

        // Leave both directions open: EOF would independently wake the worker.
        writer
            .write_event(&Event::SessionShutdown(tau_proto::SessionShutdown {
                session_id: "wrong".parse().expect("session"),
            }))
            .expect("shutdown");
        writer.flush().expect("flush");
        let error = done
            .recv_timeout(Duration::from_secs(5))
            .expect("joined pending setup")
            .expect_err("dispatch failure");
        assert!(
            error.contains("session shutdown does not match immutable binding"),
            "{error}"
        );
    }
}
