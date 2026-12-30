//! Real process locks with synthetic paths; no credentials or network access.

use std::io::Cursor;
use std::os::unix::fs::symlink;
use std::process::{Child, Command, Stdio};

use super::*;
use crate::tests::SharedTraceWriter;

/// Always reap a fixture child, including assertion unwinds.
struct ChildGuard {
    /// Test binary retaining the advisory lock.
    child: Child,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Child-only lock holder; normal test-suite execution does nothing.
#[test]
fn lock_child() {
    let Some(root) = std::env::var_os("TAU_CHATGPT_LOCK_TEST_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let _guard = lock(
        &root,
        &tau_proto::ExtensionDataPath::new("providers/fixture/chatgpt-plan.json"),
        &mut || false,
    )
    .expect("child lock");
    std::fs::write(root.join("ready"), []).expect("signal readiness");
    std::thread::sleep(Duration::from_secs(60));
}

/// Two processes sharing a Secret identity cannot refresh simultaneously, and
/// process death releases ownership without a durable quarantine marker.
#[test]
fn cross_process_lock_contention_and_crash_release() {
    let directory = tempfile::tempdir().expect("fixture root");
    let mut child = ChildGuard {
        child: Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "chatgpt_plan::runtime::tests::lock_child",
                "--nocapture",
            ])
            .env("TAU_CHATGPT_LOCK_TEST_ROOT", directory.path())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn lock holder"),
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !directory.path().join("ready").exists() {
        assert!(Instant::now() < deadline, "child did not acquire lock");
        assert!(child.child.try_wait().expect("child status").is_none());
        std::thread::sleep(Duration::from_millis(10));
    }
    let path = tau_proto::ExtensionDataPath::new("providers/fixture/chatgpt-plan.json");
    let mut checks = 0;
    assert!(
        lock(directory.path(), &path, &mut || {
            checks += 1;
            checks > 2
        })
        .is_err()
    );
    assert!(checks > 2, "contender never tried the held lock");
    // Another credential in the same instance remains independent.
    let sibling = lock(
        directory.path(),
        &tau_proto::ExtensionDataPath::new("providers/other/chatgpt-plan.json"),
        &mut || false,
    )
    .expect("independent credential");
    drop(sibling);
    child.child.kill().expect("crash holder");
    child.child.wait().expect("reap holder");
    let _recovered = lock(directory.path(), &path, &mut || false).expect("crash-released lock");
}

/// A path substitution cannot turn a credential lock into an unrelated file.
#[test]
fn lock_rejects_symlink_and_cancellation() {
    let directory = tempfile::tempdir().expect("fixture root");
    let path = tau_proto::ExtensionDataPath::new("providers/fixture/chatgpt-plan.json");
    assert!(lock(directory.path(), &path, &mut || true).is_err());
    let key = blake3::hash(path.as_str().as_bytes()).to_hex();
    let lock_path = directory.path().join(format!("chatgpt-plan-{key}.lock"));
    std::fs::remove_file(&lock_path).expect("remove fixture lock");
    symlink(directory.path().join("target"), &lock_path).expect("symlink");
    assert!(lock(directory.path(), &path, &mut || false).is_err());
    assert!(!directory.path().join("target").exists());
}

/// Synthetic protected records exercise production storage logic without OAuth.
fn credential(subject: &str, token: &str, expires_at_ms: u64) -> Credential {
    Credential::decode(
        &tau_provider::credential_codec::encode(&serde_json::json!({
            "version":0, "client_id":"oaiapp_fixture", "subject":subject,
            "email":null, "scopes":[tau_provider_chatgpt::PLAN_SCOPE],
            "access_token":token, "refresh_token":format!("refresh-{token}"),
            "id_token":null, "expires_at_ms":expires_at_ms
        }))
        .expect("fixture CBOR"),
    )
    .expect("fixture credential")
}

/// Minimal SDK runtime supplies the same non-Send main-loop authority and waker
/// as production; only the token endpoint exchange is replaced.
struct TestExtension;

impl tau_client::TauExtension for TestExtension {
    type State =
        crate::ProviderRuntime<fn(Option<&crate::ProviderName>) -> crate::BuiltinProviderProfiles>;

    fn name(&self) -> &'static str {
        "chatgpt-renewal-test"
    }

    fn register(self, _: &mut tau_client::ExtensionBuilder<Self::State>) {}
}

/// Start a configured main loop with an observable Secret output stream.
fn test_runtime(
    output: SharedTraceWriter,
) -> tau_client::ManualExtensionRuntime<<TestExtension as tau_client::TauExtension>::State> {
    use tau_client::TauExtensionRunner;
    use tau_proto::{Configure, HarnessOutputMessage, HarnessOutputWriter};
    let mut input = Vec::new();
    let mut writer = HarnessOutputWriter::new(&mut input);
    writer
        .write_message(&HarnessOutputMessage::Configure(Configure {
            blob_limits: Default::default(),
            purpose: Default::default(),
            harness_protocol_version: None,
            config: tau_proto::CborValue::Map(Vec::new()),
            instance_name: "chatgpt-renewal-test".parse().expect("instance"),
            tool_prefix: None,
            state_dir: None,
            secrets: Default::default(),
            absent_optional_secrets: Default::default(),
            settings_files: Default::default(),
        }))
        .expect("configure");
    writer.flush().expect("flush");
    TauExtensionRunner::new(TestExtension)
        .start_manual_loop_with_extension_data_state(Cursor::new(input), output, |_, client| {
            let mut state = crate::tests::observation_test_runtime();
            state.extension_data_client = Some(client);
            state
        })
        .expect("runtime")
}

fn context() -> crate::SharedRetryContext {
    crate::SharedRetryContext {
        current_apid: tau_proto::AgentPromptId::parse("ap-refresh").expect("apid"),
        cancel_generation: 0,
        cancellation: Arc::default(),
    }
}

/// Shutdown disconnects pending and late requests, but still flushes a
/// replacement from an exchange that consumed the original refresh token.
#[test]
fn shutdown_releases_secret_waiters_and_flushes_only_publication() {
    let output = SharedTraceWriter::default();
    let mut runtime = test_runtime(output.clone());
    let session = session(&runtime, Path::new(""));
    let worker = std::thread::spawn(move || {
        assert_eq!(
            session.read(None).expect_err("pending read"),
            "credential owner unavailable"
        );
        assert_eq!(
            session.read(None).expect_err("late read"),
            "credential owner unavailable"
        );
        let next = credential("selected", "rotated", crate::now_ms() + 60_000);
        assert_eq!(
            session
                .publish(
                    &Arc::new(tempfile::tempfile().expect("guard")),
                    b"previous",
                    &next
                )
                .expect_err("unconfirmed publication"),
            "credential owner unavailable"
        );
    });
    for index in 0..3 {
        let crate::WorkerMessage::ChatGptPlanSecret(rpc) = runtime
            .state()
            .worker_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker request")
        else {
            panic!("unexpected worker message");
        };
        runtime.state_mut().start_chatgpt_plan_secret(rpc);
        if index == 0 {
            runtime.state_mut().begin_input_shutdown();
        }
        assert!(
            runtime
                .state()
                .credential_admission
                .chatgpt_plan
                .replies
                .is_empty()
        );
    }
    worker.join().expect("worker");
    runtime.finish().expect("flush");
    let mut reader = tau_proto::HarnessInputReader::new(Cursor::new(output.bytes()));
    let mut operations = Vec::new();
    while let Some(message) = reader.read_message().expect("decode frame") {
        if let tau_proto::HarnessInputMessage::ExtensionDataRequest(request) = message {
            operations.push(request.op);
        }
    }
    assert!(matches!(
        operations.as_slice(),
        [
            ExtensionDataRequestOp::ReadFile { .. },
            ExtensionDataRequestOp::CompareAndSwapFile { .. }
        ]
    ));
}

/// Authoritative reads reject account changes, adopt newer generations, publish
/// rotation despite cancellation, and never resurrect a removed credential.
#[test]
fn renewal_uses_authoritative_storage_and_fences_races() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tau_proto::ExtensionDataResult;

    for scenario in 0..7 {
        let mut runtime = test_runtime(SharedTraceWriter::default());
        let directory = tempfile::tempdir().expect("lock root");
        let session = session(&runtime, directory.path());
        let selected = credential("selected", "stale", 0);
        let future = crate::now_ms() + 3_600_000;
        let current = credential(
            if scenario == 0 { "changed" } else { "selected" },
            "authoritative",
            if scenario == 1 { future } else { 0 },
        );
        let mut stored = current.encode().expect("stored bytes");
        let initial = stored.clone();
        let mut abort = context();
        let canceled = abort.cancellation.clone();
        let exchanges = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&exchanges);
        let cancel = Arc::clone(&canceled);
        let worker = std::thread::spawn(move || {
            let result = session.credential_with_exchange(&selected, &mut abort, |current| {
                count.fetch_add(1, Ordering::SeqCst);
                assert_eq!(current.access_token().expect("bearer"), "authoritative");
                if scenario == 4 {
                    return Err(tau_provider_chatgpt::Error::Transport);
                }
                if scenario == 5 {
                    return Err(tau_provider_chatgpt::Error::InvalidGrant);
                }
                // Publication is required after a successful rotation even
                // if the original prompt no longer wants inference.
                cancel.cancel_all();
                let expires = if scenario == 6 {
                    crate::now_ms() + 10_000
                } else {
                    future
                };
                Ok(credential("selected", "rotated", expires))
            });
            if scenario == 4 {
                assert!(result.is_err());
                // A later request in this process cannot re-exchange the same
                // ambiguous generation even though it remains on disk.
                assert!(
                    session
                        .credential_with_exchange(&selected, &mut context(), |_| {
                            panic!("ambiguous generation exchanged twice")
                        })
                        .is_err()
                );
            }
            result
        });
        while !worker.is_finished() {
            let message = match runtime
                .state()
                .worker_rx
                .recv_timeout(Duration::from_millis(50))
            {
                Ok(message) => message,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(error) => panic!("worker mailbox: {error}"),
            };
            let crate::WorkerMessage::ChatGptPlanSecret(rpc) = message else {
                panic!("unexpected worker message");
            };
            let payload = match &rpc.op {
                ExtensionDataRequestOp::ReadFile { .. } => ExtensionDataResultPayload::Ok {
                    value: ExtensionDataValue::ReadFile {
                        contents: stored.clone(),
                    },
                },
                ExtensionDataRequestOp::CompareAndSwapFile {
                    expected_generation,
                    contents,
                    ..
                } => {
                    assert_eq!(
                        expected_generation,
                        &blake3::hash(&initial).to_hex().to_string()
                    );
                    if scenario == 3 {
                        // A removal won before CAS. Report a failed publication
                        // without installing any of the rotated bytes.
                        stored.clear();
                        ExtensionDataResultPayload::Error {
                            kind: tau_proto::ExtensionDataErrorKind::GenerationMismatch,
                            message: "fixture credential removed".into(),
                        }
                    } else {
                        stored = contents.clone();
                        ExtensionDataResultPayload::Ok {
                            value: ExtensionDataValue::CompareAndSwapFile,
                        }
                    }
                }
                _ => panic!("unexpected storage operation"),
            };
            runtime.state_mut().start_chatgpt_plan_secret(rpc);
            let ids = runtime
                .state()
                .credential_admission
                .chatgpt_plan
                .replies
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            assert_eq!(ids.len(), 1);
            runtime
                .state_mut()
                .handle_extension_data_result(ExtensionDataResult {
                    request_id: ids[0].clone(),
                    result: payload,
                })
                .expect("main-loop reply");
        }
        let result = worker.join().expect("worker");
        assert_eq!(exchanges.load(Ordering::SeqCst), usize::from(scenario >= 2));
        match scenario {
            1 => assert_eq!(
                result
                    .expect("adopt winner")
                    .access_token()
                    .expect("bearer"),
                "authoritative"
            ),
            2 => {
                assert_eq!(canceled.retry_generation(), 1);
                assert_eq!(
                    result.expect("rotation").access_token().expect("bearer"),
                    "rotated"
                );
                assert_eq!(
                    Credential::decode(&stored)
                        .expect("saved")
                        .access_token()
                        .expect("saved bearer"),
                    "rotated"
                );
            }
            3 => {
                assert!(result.is_err());
                assert!(stored.is_empty());
            }
            5 => {
                assert!(result.is_err());
                assert!(
                    Credential::decode(&stored)
                        .expect("retained registration")
                        .access_token()
                        .is_err()
                );
            }
            6 => {
                assert_eq!(
                    result.err(),
                    Some("ChatGPT renewed access token expires too soon for inference")
                );
                let saved = Credential::decode(&stored).expect("published rotation");
                assert_eq!(saved.access_token().expect("saved bearer"), "rotated");
                assert!(
                    !runtime
                        .state()
                        .credential_admission
                        .chatgpt_plan
                        .failed
                        .lock()
                        .expect("failed generations")
                        .contains(&blake3::hash(&stored))
                );
            }
            _ => {
                assert!(result.is_err());
                assert_eq!(stored, initial);
            }
        }
    }
}

type Runtime =
    tau_client::ManualExtensionRuntime<<TestExtension as tau_client::TauExtension>::State>;

fn session(runtime: &Runtime, root: &Path) -> Session {
    Session {
        root: root.to_owned(),
        timeout: Duration::from_secs(30),
        path: tau_proto::ExtensionDataPath::new("providers/fixture/chatgpt-plan.json"),
        tx: runtime.state().worker_tx.clone(),
        waker: runtime.waker(),
        failed: Arc::clone(&runtime.state().credential_admission.chatgpt_plan.failed),
    }
}

fn submit(runtime: &mut Runtime) -> String {
    let crate::WorkerMessage::ChatGptPlanSecret(rpc) = runtime
        .state()
        .worker_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("Secret request")
    else {
        panic!("unexpected message")
    };
    runtime.state_mut().start_chatgpt_plan_secret(rpc);
    let replies = &runtime.state().credential_admission.chatgpt_plan.replies;
    assert_eq!(replies.len(), 1);
    replies.keys().next().expect("id").clone()
}

fn respond(runtime: &mut Runtime, request_id: String, value: ExtensionDataValue) {
    runtime
        .state_mut()
        .handle_extension_data_result(tau_proto::ExtensionDataResult {
            request_id,
            result: ExtensionDataResultPayload::Ok { value },
        })
        .expect("reply");
}

#[test]
fn abandoned_read_releases_lock_and_retires_late_reply() {
    for cancel in [true, false] {
        let mut runtime = test_runtime(SharedTraceWriter::default());
        let root = tempfile::tempdir().expect("root");
        let mut reader = session(&runtime, root.path());
        let path = reader.path.clone();
        let mut abort = context();
        let cancellation = abort.cancellation.clone();
        if !cancel {
            reader.timeout = Duration::ZERO;
        }
        let worker = std::thread::spawn(move || {
            reader.credential_with_exchange(&credential("selected", "old", 0), &mut abort, |_| {
                panic!("unexpected exchange")
            })
        });
        let id = submit(&mut runtime);
        if cancel {
            cancellation.cancel_all();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while !worker.is_finished() {
            assert!(Instant::now() < deadline, "reader still blocked");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            worker.join().expect("reader").expect_err("abandoned read"),
            if cancel {
                "ChatGPT credential read canceled"
            } else {
                "credential storage response timed out"
            }
        );
        let _claim = lock(root.path(), &path, &mut || false).expect("released");
        let handle = runtime.handle();
        runtime
            .state_mut()
            .drain_worker_messages(&handle)
            .expect("retire");
        assert!(
            runtime
                .state()
                .credential_admission
                .chatgpt_plan
                .replies
                .is_empty()
        );
        respond(
            &mut runtime,
            id,
            ExtensionDataValue::ReadFile {
                contents: credential("selected", "late", 0).encode().expect("record"),
            },
        );
        assert!(runtime.state().worker_rx.try_recv().is_err());
    }
}

#[test]
fn timed_out_publication_fences_claimants_through_reply_or_shutdown() {
    for shutdown in [false, true] {
        let mut runtime = test_runtime(SharedTraceWriter::default());
        let root = tempfile::tempdir().expect("root");
        let mut writer = session(&runtime, root.path());
        writer.timeout = Duration::ZERO;
        let guard = Arc::new(lock(root.path(), &writer.path, &mut || false).expect("first claim"));
        let replacement = credential("selected", "saved", crate::now_ms() + 300_000);
        assert_eq!(
            writer.publish(&guard, b"old", &replacement),
            Err("credential storage response timed out")
        );
        drop(guard);
        let assert_busy = || {
            let mut attempted = false;
            assert!(
                lock(root.path(), &writer.path, &mut || std::mem::replace(
                    &mut attempted,
                    true
                ))
                .is_err()
            );
        };
        assert_busy();
        let id = submit(&mut runtime);
        assert_busy();
        if shutdown {
            runtime.state_mut().begin_input_shutdown();
            let _claim = lock(root.path(), &writer.path, &mut || false).expect("shutdown release");
        } else {
            respond(&mut runtime, id, ExtensionDataValue::CompareAndSwapFile);
            let reader = session(&runtime, root.path());
            let worker = std::thread::spawn(move || {
                reader.credential_with_exchange(
                    &credential("selected", "old", 0),
                    &mut context(),
                    |_| panic!("duplicate exchange"),
                )
            });
            let id = submit(&mut runtime);
            respond(
                &mut runtime,
                id,
                ExtensionDataValue::ReadFile {
                    contents: replacement.encode().expect("record"),
                },
            );
            assert_eq!(
                worker
                    .join()
                    .expect("worker")
                    .expect("reload")
                    .access_token(),
                Ok("saved")
            );
        }
    }
}

#[test]
fn deferred_and_nonrenewable_grants_neither_exchange_nor_suppress_the_generation() {
    let mut runtime = test_runtime(SharedTraceWriter::default());
    let root = tempfile::tempdir().expect("root");
    for (renewable, expired) in [(true, true), (true, false), (false, true), (false, false)] {
        let reader = session(&runtime, root.path());
        let expiry = if expired { 0 } else { crate::now_ms() + 25_000 };
        let mut record =
            serde_json::to_value(credential("selected", "current", expiry)).expect("record");
        // Exercise the unexpired nonrenewable grant without a refresh bound:
        // only the absence of a refresh token should stop early renewal.
        if renewable || expired {
            record["earliest_refresh_at_ms"] = (crate::now_ms() + 60_000).into();
        }
        if !renewable {
            record["refresh_token"] = serde_json::Value::Null;
        }
        let worker = std::thread::spawn(move || {
            reader.credential_with_exchange(
                &credential("selected", "old", 0),
                &mut context(),
                |_| panic!("premature exchange"),
            )
        });
        let id = submit(&mut runtime);
        respond(
            &mut runtime,
            id,
            ExtensionDataValue::ReadFile {
                contents: tau_provider::credential_codec::encode(&record).expect("CBOR"),
            },
        );
        let result = worker.join().expect("worker");
        if expired {
            assert_eq!(
                result.expect_err("expired"),
                if renewable { DEFERRED } else { SIGN_IN_AGAIN }
            );
        } else {
            assert_eq!(result.expect("still usable").access_token(), Ok("current"));
        }
        assert!(
            runtime
                .state()
                .credential_admission
                .chatgpt_plan
                .failed
                .lock()
                .expect("generations")
                .is_empty()
        );
    }
}

#[test]
fn queued_read_cannot_authorize_exchange_past_deadline() {
    let runtime = test_runtime(SharedTraceWriter::default());
    let reader = session(&runtime, Path::new(""));
    let (tx, rx) = mpsc::channel();
    let sender = Arc::new(tx);
    let deadline = Instant::now();
    sender
        .send(Some(ExtensionDataResultPayload::Ok {
            value: ExtensionDataValue::ReadFile {
                contents: credential("selected", "old", 0).encode().expect("record"),
            },
        }))
        .expect("late reply");
    assert_eq!(
        reader
            .await_reply(rx, deadline, Some(Arc::downgrade(&sender)))
            .expect_err("late"),
        "credential storage response timed out"
    );
}
