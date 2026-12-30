//! Exercises the Tool peer, real subprocess, and both directions of blob RPC.

use std::fs::File;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use tau_proto::{
    BlobDescriptor, BlobIdentity, BlobOp, BlobResult, BlobValue, CborValue, Configure, Event,
    HarnessInputMessage as In, HarnessInputReader, HarnessOutputMessage as Out,
    HarnessOutputWriter,
};

use crate::image_resolution::tests::png;
use crate::image_tools::tests::{call, started, with_transport};

fn send(writer: &mut HarnessOutputWriter<UnixStream>, message: Out) {
    writer.write_message(&message).expect("write harness frame");
    writer.flush().expect("flush harness frame");
}
fn cbor(value: serde_json::Value) -> CborValue {
    CborValue::serialized(&value).expect("encode fixture")
}
fn descriptor(bytes: &[u8]) -> BlobDescriptor {
    BlobDescriptor::from_bytes(
        bytes,
        BlobIdentity::metadata(None, Some("image/png".into())).expect("PNG metadata"),
    )
    .expect("PNG descriptor")
}

/// A default-off generic alias, a real edit (including original metadata), a
/// no-input generation, and a failing command all use the production peer.
#[test]
fn image_command_peer_generates_edits_and_terminalizes_failure() {
    let dir = tempfile::tempdir().expect("fixture directory");
    let mut first = png();
    let seed = dir.path().join("seed.png");
    std::fs::write(&seed, &first).expect("write PNG fixture");
    first.extend_from_slice(b"private metadata");
    let mut second = first.clone();
    second.extend_from_slice(b" second");
    let script = dir.path().join("adapter.sh");
    let bin = |name: &str| {
        std::env::split_paths(&std::env::var_os("PATH").expect("test PATH"))
            .map(|p| p.join(name))
            .find(|p| p.is_file())
            .expect("fixture executable available")
    };
    std::fs::write(&script, r#"set -eu
[ -z "${HOME+x}" ]
IFS= read -r prompt || :
case "$prompt" in
  'edit $1') [ "$#" = 6 ] && [ "$4" = output.png ] && [ "$5" = input-1.png ] && [ "$6" = input-2.png ] || exit 2; "$2" "$6" "$4" ;;
  gen) [ "$#" = 4 ] || exit 3; "$2" "$3" "$4" ;;
  fail) printf X >> "$1"; echo private-diagnostic >&2; exit 4 ;;
  *) exit 5 ;;
esac
"#).expect("write adapter script");
    let count = dir.path().join("count");
    let (host, peer) = UnixStream::pair().expect("socket pair");
    host.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set test deadline");
    let reader = peer.try_clone().expect("clone peer socket");
    let job = std::thread::spawn(move || super::serve(reader, peer).expect("run command peer"));
    let mut w = HarnessOutputWriter::new(host.try_clone().expect("clone host socket"));
    let mut r = HarnessInputReader::new(BufReader::new(host));
    assert!(
        matches!(r.read_message().expect("read Hello").expect("expected Hello"), In::Hello(h) if h.client_kind == tau_proto::ClientKind::Tool)
    );
    send(
        &mut w,
        Out::Configure(Configure {
            config: cbor(serde_json::json!({"command":[bin("sh"),script,count,bin("cp"),seed]})),
            instance_name: "local-image".parse().expect("extension instance name"),
            purpose: Default::default(),
            blob_limits: Default::default(),
            harness_protocol_version: None,
            tool_prefix: None,
            state_dir: None,
            secrets: Default::default(),
            absent_optional_secrets: Default::default(),
            settings_files: Default::default(),
        }),
    );
    let mut declared = false;
    loop {
        match r
            .read_message()
            .expect("read declaration or Ready")
            .expect("peer connected")
        {
            In::Ready(_) => break,
            In::Emit(e) => {
                if let Event::ToolRegistrationDeclared(reg) = *e.event {
                    assert_eq!(
                        reg.tool.model_visible_name.expect("public alias").as_str(),
                        "generate_image"
                    );
                    assert!(reg.tool.provider_scope.is_none());
                    assert!(!reg.tool.enabled_by_default);
                    declared = true;
                }
            }
            _ => (),
        }
    }
    assert!(declared);
    send(
        &mut w,
        Out::deliver(Event::SessionStarted(tau_proto::SessionStarted {
            session_id: "session".parse().expect("session id"),
            reason: tau_proto::SessionStartReason::Initial,
        })),
    );
    for (id, prompt, inputs) in [
        ("edit", "edit $1", vec![&first, &second]),
        ("gen", "gen", vec![]),
        ("fail", "fail", vec![]),
    ] {
        let mut call = started();
        call.call_id = id.into();
        call.tool_name = tau_proto::ToolName::new(super::INTERNAL);
        call.arguments = cbor(
            serde_json::json!({"prompt":prompt,"attachments":inputs.iter().map(|b|descriptor(b).key.to_string()).collect::<Vec<_>>()}),
        );
        send(&mut w, Out::deliver(Event::ToolStarted(call)));
        let mut reading = 0;
        let mut opens = 0;
        let mut written = Vec::new();
        loop {
            match r
                .read_message()
                .expect("read peer frame")
                .expect("peer remained connected")
            {
                In::BlobRequest(req) => {
                    let reply = match req.op {
                        BlobOp::Available | BlobOp::Close { .. } => BlobValue::Done,
                        BlobOp::Open { key } => {
                            reading = opens;
                            opens += 1;
                            let descriptor = descriptor(inputs[reading]);
                            assert_eq!(key, descriptor.key);
                            BlobValue::Opened {
                                read: "r".parse().expect("read id"),
                                descriptor,
                            }
                        }
                        BlobOp::Read { .. } => BlobValue::Chunk {
                            offset: 0,
                            bytes: inputs[reading].clone(),
                            eof: true,
                        },
                        BlobOp::Begin { .. } => BlobValue::Upload {
                            upload: "u".parse().expect("upload id"),
                        },
                        BlobOp::Write { bytes, .. } => {
                            written.extend(bytes);
                            BlobValue::Written {
                                next_offset: written.len() as u64,
                            }
                        }
                        BlobOp::Finalize { .. } => BlobValue::Descriptor(descriptor(&written)),
                        _ => panic!("unexpected blob request"),
                    };
                    send(
                        &mut w,
                        Out::BlobResult(Box::new(BlobResult {
                            request_id: req.request_id,
                            result: Ok(reply),
                        })),
                    );
                }
                In::Emit(e) => match *e.event {
                    Event::ToolResultReported(result) => {
                        assert_ne!(id, "fail");
                        assert_eq!(written, if id == "edit" { second.clone() } else { png() });
                        let fields = result
                            .result
                            .deserialized::<serde_json::Value>()
                            .expect("result metadata");
                        assert_eq!(
                            fields,
                            serde_json::json!({"blob":descriptor(&written).key.to_string(),"size":written.len(),"mime_type":"image/png"})
                        );
                        break;
                    }
                    Event::ToolErrorReported(error) => {
                        assert_eq!(id, "fail");
                        assert_eq!(error.message, "image-generation-failed");
                        assert!(written.is_empty());
                        break;
                    }
                    _ => (),
                },
                _ => panic!("unexpected frame"),
            }
        }
    }
    assert_eq!(std::fs::read(count).expect("read invocation count"), b"X");
    drop(r);
    drop(w);
    job.join().expect("peer exited");
}

/// A refused worker start terminates one call without disturbing another
/// call's generation and publication.
#[test]
fn worker_start_refusal_does_not_reserve_capacity_or_interrupt_another_call() {
    use std::io::{Error as IoError, ErrorKind};
    use std::sync::{Arc, mpsc};

    use super::super::{ImageRuntime as _, ImageTools, Phase};

    let dir = tempfile::tempdir().expect("fixture directory");
    let bytes = png();
    let seed = dir.path().join("seed.png");
    std::fs::write(&seed, &bytes).expect("write PNG fixture");
    let cp = std::env::split_paths(&std::env::var_os("PATH").expect("test PATH"))
        .map(|path| path.join("cp"))
        .find(|path| path.is_file())
        .expect("fixture executable available");
    let frames = with_transport(|handle, wake| {
        let (tx, completions) = mpsc::channel();
        let mut state = super::Runtime {
            tools: ImageTools::default(),
            command: Arc::new(vec![cp.display().to_string(), seed.display().to_string()]),
            tx,
            wake,
            jobs: Default::default(),
        };
        let mut live = call(Phase::Availability);
        live.started.call_id = "live".into();
        state
            .start_available_image(live, Vec::new(), handle)
            .expect("dispatch unrelated call");

        let mut refused = call(Phase::Availability);
        refused.started.call_id = "refused".into();
        let refused_id = refused.started.call_id.clone();
        state
            .start_available_image_with(refused, Vec::new(), handle, |_, _| {
                Err(IoError::from(ErrorKind::WouldBlock))
            })
            .expect("report spawn refusal");
        assert!(!state.tools.calls.contains_key(&refused_id));
        assert!(!state.tools.workers.contains(&refused_id));
        assert!(!state.jobs.contains_key(&refused_id));

        let super::Completion::Generated(id, result) = completions
            .recv_timeout(Duration::from_secs(5))
            .expect("unrelated worker completion")
        else {
            panic!("unexpected completion");
        };
        assert_eq!(id.as_str(), "live");
        assert_eq!(result.as_deref(), Ok(bytes.as_slice()));
        state
            .tools
            .generated_result(id, result.map_err(str::to_owned), handle)
            .expect("begin unrelated upload");
        for value in [
            BlobValue::Upload {
                upload: "u".parse().expect("upload id"),
            },
            BlobValue::Written {
                next_offset: bytes.len() as u64,
            },
            BlobValue::Descriptor(descriptor(&bytes)),
        ] {
            let request_id = state.tools.requests.keys().next().expect("request").clone();
            state
                .handle_image_blob_result(
                    BlobResult {
                        request_id,
                        result: Ok(value),
                    },
                    handle,
                )
                .expect("finish unrelated upload");
        }
    });
    let terminals = frames
        .iter()
        .filter_map(|frame| match frame {
            In::Emit(emit) => match emit.event.as_ref() {
                Event::ToolErrorReported(error) => {
                    assert_eq!(
                        error.details,
                        Some(
                            tau_proto::ToolOutput::new()
                                .body("image command setup failed")
                                .into_cbor()
                                .expect("fixed setup diagnostic")
                        )
                    );
                    Some((error.call_id.as_str(), Some(error.message.as_str())))
                }
                Event::ToolResultReported(result) => Some((result.call_id.as_str(), None)),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        terminals,
        [("refused", Some("image-generation-failed")), ("live", None)]
    );
}

/// The child and its descendant hold the readiness pipe open. EOF after
/// cancellation proves both were stopped, not just the immediate wrapper.
#[test]
fn cancellation_stops_the_running_image_command_group() {
    use std::io::{BufRead as _, Read as _};
    use std::sync::{Arc, mpsc};
    let dir = tempfile::tempdir().expect("readiness directory");
    let pipe = dir.path().join("ready");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .expect("mkfifo")
            .success()
    );
    let path = |name: &str| {
        std::env::split_paths(&std::env::var_os("PATH").expect("test PATH"))
            .map(|p| p.join(name))
            .find(|p| p.is_file())
            .expect("test executable")
            .to_string_lossy()
            .into_owned()
    };
    let command = vec![
        path("sh"),
        "-c".into(),
        "exec 3>\"$1\"; \"$2\" 60 >&3 & printf 'ready\\n' >&3; wait".into(),
        "image-adapter".into(),
        pipe.display().to_string(),
        path("sleep"),
    ];
    let (events, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut r = BufReader::new(File::open(pipe).expect("open readiness pipe"));
        let mut line = String::new();
        r.read_line(&mut line).expect("read readiness");
        assert_eq!(line, "ready\n");
        events.send(()).expect("ready");
        assert_eq!(r.read_to_end(&mut Vec::new()).expect("read EOF"), 0);
        events.send(()).expect("closed");
    });
    let frames = with_transport(|handle, wake| {
        use super::super::{ImageRuntime as _, ImageTools, Phase};
        let (tx, completions) = mpsc::channel();
        let mut state = super::Runtime {
            tools: ImageTools::default(),
            command: Arc::new(command),
            tx,
            wake,
            jobs: Default::default(),
        };
        let call = call(Phase::Availability);
        let id = call.started.call_id.clone();
        state
            .start_available_image(call, Vec::new(), handle)
            .expect("dispatch");
        rx.recv_timeout(Duration::from_secs(5))
            .expect("command started");
        state.tools.cancel(&id, handle).expect("cancel");
        rx.recv_timeout(Duration::from_secs(5))
            .expect("command group exited");
        let super::Completion::Generated(id, result) = completions
            .recv_timeout(Duration::from_secs(5))
            .expect("worker completion")
        else {
            panic!("unexpected completion")
        };
        assert_eq!(result, Err("image command cancelled"));
        state
            .tools
            .generated_result(id, result.map_err(str::to_owned), handle)
            .expect("ignore late completion");
    });
    assert_eq!(frames.iter().filter(|frame| matches!(frame, In::Emit(e) if matches!(*e.event, Event::ToolCancelledReported(_)))).count(), 1);
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame, In::BlobRequest(_)))
    );
}
