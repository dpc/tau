mod grants;

use std::os::unix as path_std_os_unix;
use std::{
    fs as path_std_fs, process as path_std_process, sync as path_std_sync, time as path_std_time,
};

use super::fs::{
    liveness_cap_consumes_backoff_for_test, registry_generation, registry_waiter_count,
    set_fail_reap_for_test, wait_after_observed_wake_for_test, wait_backoff_delays_for_test,
};
use super::*;
use crate::argument::optional_argument_bool;
use crate::display::ErrorExplanation;
use crate::tool_lifecycle::ToolLifecycleRegistry;

fn path(value: &str) -> PathBuf {
    PathBuf::from(value)
}

fn agent_id(value: &str) -> AgentId {
    AgentId::parse(value).expect("valid test agent id")
}

/// Path abbreviations stay bounded after control escaping, retain the owner,
/// and explicitly distinguish omitted path bytes from a usable complete path.
#[test]
fn blocker_source_bounds_and_escapes_path_headers() {
    let directory = path(&format!("/{}\nstatus: injected", "界\u{1b}".repeat(8192)));
    let blocker = WaitBlocker::new(&agent_id("holder"), BlockerKind::Manual, &directory);
    let text = blocker.render();
    assert!(text.len() <= tau_proto::MAX_TOOL_OUTPUT_CHUNK_BYTES);
    assert!(text.contains("blocker_agent: holder\n"));
    assert!(text.contains("blocker_directory_omitted_bytes: "));
    assert!(text.contains("...\n"));
    assert!(!text.contains('\u{1b}'));
    assert!(!text.contains("\nstatus: injected"));
    let short = WaitBlocker::new(
        &agent_id("holder"),
        BlockerKind::Manual,
        Path::new("/a\nb\u{1b}"),
    );
    let text = short.render();
    assert!(!text.contains("omitted_bytes"));
    assert!(
        !text
            .lines()
            .any(|line| line.starts_with("b\\") || line == "b")
    );
    assert!(!text.contains('\u{1b}'));
}

/// An unscoped unlock starts after backend insertion but before receipt
/// publication. Replay must see only a subsequent, still-held replacement.
#[test]
fn overlapping_unlock_retires_only_the_publishing_grant() {
    use tau_proto::{ExtensionContextReady, HarnessInputMessage};

    use crate::lock_receipts::LockReceipts;

    for filesystem in [false, true] {
        for queued in [false, true] {
            let temp = tempfile::tempdir().expect("registry");
            let manager = if filesystem {
                filesystem_lock_manager(temp.path())
            } else {
                DirLockManager::default()
            };
            let dir = path("/project");
            let owner = UnlockOwner {
                agent_id: agent_id("owner"),
                scope: UnlockOwnerScope::CurrentInstance,
            };
            let ready = ExtensionContextReady {
                session_id: "session".parse().expect("session"),
                agent_id: owner.agent_id.clone(),
                agent_initialization_id: "init".parse().expect("initialization"),
            };
            let instance = "shell".parse().expect("instance");
            let (out, rx) = path_std_sync::mpsc::channel();
            let mut tx = Output::channel(out);
            let mut receipts = LockReceipts::default();
            let writer = receipts.writer(&instance, &ready.session_id, &owner.agent_id);
            tx.grant_writer = Some(writer.clone());
            if queued {
                manager
                    .acquire_manual(
                        "block".into(),
                        agent_id("other"),
                        dir.clone(),
                        || unreachable!(),
                    )
                    .expect("blocker");
            }
            let (start, wait) = path_std_sync::mpsc::channel();
            let (observe, unlocking) = path_std_sync::mpsc::channel();
            let (reached, removed) = path_std_sync::mpsc::channel();
            let (admitting, resume) = path_std_sync::mpsc::channel();
            std::thread::scope(|scope| {
                let release = scope.spawn(|| {
                    wait.into_iter().next().expect("start unlock");
                    manager
                        .unlock_and_retire(&tx, &owner.agent_id, &owner, &dir)
                        .expect("ordinary unlock");
                });
                manager
                    .acquire_manual_snapshot(
                        "first".into(),
                        owner.agent_id.clone(),
                        dir.clone(),
                        |_| {
                            manager
                                .unlock_and_retire(
                                    &tx,
                                    &owner.agent_id,
                                    &UnlockOwner {
                                        agent_id: agent_id("other"),
                                        scope: UnlockOwnerScope::CurrentInstance,
                                    },
                                    &dir,
                                )
                                .expect("release blocker")
                        },
                        || {
                            *manager.inner.observe_unlock.lock().expect("observer") = Some(observe);
                            *manager.inner.before_retirement.lock().expect("pause") =
                                Some(LockPauseForTest { reached, resume });
                            start.send(()).expect("signal unlock");
                            unlocking
                                .recv_timeout(Duration::from_secs(5))
                                .expect("overlapping unlock");
                            writer.acquired(&tx, &dir);
                        },
                        (LockWaitPolicy::default(), None),
                    )
                    .expect("first grant");
                removed
                    .recv_timeout(Duration::from_secs(5))
                    .expect("backend removed");
                *manager.inner.observe_admission.lock().expect("observer") = Some(admitting);
                manager
                    .acquire_manual_snapshot(
                        "replacement".into(),
                        owner.agent_id.clone(),
                        dir.clone(),
                        |_| unreachable!(),
                        || writer.acquired(&tx, &dir),
                        (LockWaitPolicy::default(), None),
                    )
                    .expect("replacement");
                release.join().expect("join unlock");
            });
            let next = || match rx.try_recv().expect("outbound frame") {
                HarnessInputMessage::Emit(emit) => *emit.event,
                _ => panic!("expected event"),
            };
            let Event::AgentMetadataSetRequest(first) = next() else {
                panic!("missing receipt")
            };
            let Event::AgentMetadataUnsetRequest(unset) = next() else {
                panic!("missing retirement")
            };
            let Event::AgentMetadataSetRequest(second) = next() else {
                panic!("missing replacement")
            };
            assert_eq!(first.key, unset.key);
            let mut replay = LockReceipts::default();
            replay.restore(&instance, &first);
            replay.unset(&unset);
            replay
                .ready(&tx, &instance, ready.clone())
                .expect("resume after unlock");
            assert!(matches!(next(), Event::ExtensionContextReady(_)));

            replay.restore(&instance, &second);
            replay
                .ready(&tx, &instance, ready)
                .expect("resume with replacement");
            let Event::ExtPassiveContextAppendRequest(loss) = next() else {
                panic!("missing loss")
            };
            assert!(
                second.key.as_str().ends_with(
                    loss.operation_id
                        .strip_prefix("lock-loss:")
                        .expect("loss operation")
                )
            );
            assert!(rx.try_iter().next().is_none());
        }
    }
}

/// Admission captures the actual ancestor/descendant blocker before a callback
/// can release it; both backends preserve cancellation and holder identity.
#[test]
fn manual_admission_snapshot_survives_holder_release() {
    for filesystem in [false, true] {
        for automatic in [false, true] {
            for descendant in [false, true] {
                let tempdir = tempfile::TempDir::new().expect("tempdir");
                let manager = if filesystem {
                    filesystem_lock_manager(tempdir.path())
                } else {
                    DirLockManager::default()
                };
                let holder = if filesystem {
                    filesystem_lock_manager(tempdir.path())
                } else {
                    manager.clone()
                };
                let parent = path("/snapshot/parent");
                let child = parent.join("child\nstatus: fake");
                let (held, requested) = if descendant {
                    (child, parent)
                } else {
                    (parent, child)
                };
                let owner = agent_id("holder");
                let guard = if automatic {
                    Some(
                        holder
                            .acquire_auto("holder".into(), owner.clone(), vec![held.clone()], || {})
                            .expect("automatic holder"),
                    )
                } else {
                    holder
                        .acquire_manual("holder".into(), owner.clone(), held.clone(), || {})
                        .expect("manual holder");
                    None
                };
                let result = manager.acquire_manual_snapshot(
                    "waiter".into(),
                    agent_id("waiter"),
                    requested,
                    |snapshot| {
                        drop(guard);
                        if !automatic {
                            holder.unlock_manual(&owner, &held).expect("release holder");
                        }
                        let text = snapshot.expect("admission blocker").render();
                        assert!(text.contains("blocker_agent: holder"));
                        assert!(text.contains(if automatic {
                            "blocker_kind: automatic_lock"
                        } else {
                            "blocker_kind: manual_lock"
                        }));
                        assert!(!text.contains("\nstatus: fake"));
                        assert!(text.contains(if descendant {
                            "/snapshot/parent/child"
                        } else {
                            "blocker_directory: /snapshot/parent"
                        }));
                        assert!(manager.cancel_waiting_call(&"waiter".into()));
                    },
                    || {},
                    (LockWaitPolicy::default(), None),
                );
                assert!(matches!(result, Err(ManualLockAcquireError::Cancelled)));
            }
        }
    }
}

/// Explicit dispatch publishes exactly one source before acquisition, while
/// cancellation still removes the waiter and publishes exactly one terminal.
#[test]
fn explicit_wait_stream_precedes_acquisition_or_cancellation() {
    for cancel in [false, true] {
        let manager = DirLockManager::default();
        let held = path("/stream/root");
        let owner = agent_id("holder");
        manager
            .acquire_manual("holder".into(), owner.clone(), held.clone(), || {})
            .expect("holder");
        let (tx, rx) = path_std_sync::mpsc::channel();
        let output = Output::channel(tx);
        let invoke = ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: Default::default(),
            call_id: "stream-waiter".into(),
            tool_name: tau_proto::ToolName::new(DIR_LOCK_TOOL_NAME),
            arguments: CborValue::Null,
            agent_id: agent_id("waiter"),
            originator: tau_proto::PromptOriginator::User,
        };
        let registry = ToolLifecycleRegistry::default();
        let lifecycle = registry.admit(
            invoke.call_id.clone(),
            invoke.tool_name.clone(),
            invoke.agent_id.clone(),
            output.clone(),
        );
        let worker_manager = manager.clone();
        let worker = std::thread::spawn(move || {
            dispatch_dir_lock_update(
                invoke,
                &worker_manager,
                &output,
                DirLockToolRequest {
                    command: DirLockCommand::Update,
                    dir: path("/stream/root/child"),
                    input_directory: "/stream/root/child".to_owned(),
                },
                lifecycle,
            )
        });
        loop {
            let frame = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("waiting source");
            let tau_proto::HarnessInputMessage::Emit(emit) = frame else {
                continue;
            };
            match *emit.event {
                Event::ToolOutputReported(report) => {
                    assert_eq!(report.sequence, 0);
                    assert!(report.text.ends_with("blocker_directory: /stream/root"));
                    break;
                }
                Event::ToolProgressReported(_) => {}
                event => panic!("terminal before release: {event:?}"),
            }
        }
        assert!(!worker.is_finished());
        if cancel {
            assert!(manager.cancel_waiting_call(&"stream-waiter".into()));
        } else {
            manager.unlock_manual(&owner, &held).expect("release");
        }
        worker.join().expect("dispatch");
        let events: Vec<_> = rx
            .try_iter()
            .filter_map(|message| match message {
                tau_proto::HarnessInputMessage::Emit(emit) => Some(*emit.event),
                _ => None,
            })
            .collect();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    Event::ToolResultReported(_) | Event::ToolCancelledReported(_)
                ))
                .count(),
            1
        );
        if cancel {
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, Event::ToolCancelledReported(_)))
            );
        } else {
            let result = events
                .iter()
                .find_map(|event| match event {
                    Event::ToolResultReported(result) => Some(result),
                    _ => None,
                })
                .expect("successful acquisition");
            assert_eq!(
                optional_argument_bool(&result.result, "locked").expect("locked flag"),
                None
            );
        }
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::ToolOutputReported(_)))
        );
    }
}

/// Wait diagnostics identify parent/child holders in both backends without
/// changing cancellation or retaining command payloads in the snapshot.
#[test]
fn wait_diagnostics_identify_holders_and_preserve_cancellation() {
    for filesystem in [false, true] {
        for automatic in [false, true] {
            let tempdir = tempfile::TempDir::new().expect("tempdir");
            let manager = if filesystem {
                filesystem_lock_manager(tempdir.path())
            } else {
                DirLockManager::default()
            };
            let holder = if filesystem {
                filesystem_lock_manager(tempdir.path())
            } else {
                manager.clone()
            };
            let held = path("/diagnostic/parent");
            let requested = held.join("child");
            let owner = agent_id("holder");
            let guard = if automatic {
                Some(
                    holder
                        .acquire_auto(
                            ToolCallId::new("holder"),
                            owner.clone(),
                            vec![held.clone()],
                            || {},
                        )
                        .expect("hold automatic"),
                )
            } else {
                holder
                    .acquire_manual(
                        ToolCallId::new("holder"),
                        owner.clone(),
                        held.clone(),
                        || {},
                    )
                    .expect("hold manual");
                None
            };
            for manual_request in [false, true] {
                let invoke = ToolStarted {
                    model_visible_name: None,
                    parent_call_id: None,
                    invocation_policy: Default::default(),
                    call_id: ToolCallId::new("diagnostic-waiter"),
                    tool_name: tau_proto::ToolName::new(DIR_LOCK_TOOL_NAME),
                    arguments: CborValue::Null,
                    agent_id: agent_id("waiter"),
                    originator: tau_proto::PromptOriginator::User,
                };
                let (mut progress, dirs) =
                    waiting_progress(&invoke, std::slice::from_ref(&requested), None);
                let on_wait = || {
                    manager.annotate_wait_progress(&mut progress, &dirs);
                    let message = progress.message.as_deref().expect("message");
                    assert!(message.contains("agent holder"));
                    assert!(message.contains(if automatic {
                        "automatic lock"
                    } else {
                        "manual lock"
                    }));
                    assert!(message.contains("/diagnostic/parent"));
                    assert!(message.contains("/diagnostic/parent/child"));
                    assert!(message.len() <= 4096);
                    assert!(manager.cancel_waiting_call(&invoke.call_id));
                };
                if manual_request {
                    assert!(matches!(
                        manager.acquire_manual(
                            invoke.call_id.clone(),
                            invoke.agent_id.clone(),
                            requested.clone(),
                            on_wait
                        ),
                        Err(ManualLockAcquireError::Cancelled)
                    ));
                } else {
                    assert!(matches!(
                        manager.acquire_auto(
                            invoke.call_id.clone(),
                            invoke.agent_id.clone(),
                            vec![requested.clone()],
                            on_wait
                        ),
                        Err(LockAcquireError::Cancelled)
                    ));
                }
            }
            drop(guard);
            holder.release_agent(&owner);
        }
    }
}

/// Prefer the automatic child guard, then the manual parent lock, then the
/// earlier queued parent request once both holders leave.
#[test]
fn wait_diagnostics_identify_earlier_overlapping_request() {
    for filesystem in [false, true] {
        let tempdir = tempfile::TempDir::new().expect("tempdir");
        let manager = if filesystem {
            filesystem_lock_manager(tempdir.path())
        } else {
            DirLockManager::default()
        };
        // The same visible agent in a different FS instance is still an
        // outsider.
        let (holder, owner) = if filesystem {
            (filesystem_lock_manager(tempdir.path()), agent_id("later"))
        } else {
            (manager.clone(), agent_id("holder"))
        };
        holder
            .acquire_manual(
                "parent".into(),
                owner.clone(),
                path("/diagnostic/parent"),
                || {},
            )
            .expect("manual");
        let guard = holder
            .acquire_auto(
                ToolCallId::new("holder"),
                owner.clone(),
                vec![path("/diagnostic/parent/child")],
                || {},
            )
            .expect("holder");
        let (ready_tx, ready_rx) = path_std_sync::mpsc::channel();
        let (resume_tx, resume_rx) = path_std_sync::mpsc::channel();
        let first = std::thread::spawn({
            let manager = manager.clone();
            move || {
                manager.acquire_manual(
                    ToolCallId::new("earlier"),
                    agent_id("earlier"),
                    path("/diagnostic/parent"),
                    || {
                        ready_tx.send(()).expect("ready");
                        resume_rx.recv().expect("resume");
                    },
                )
            }
        });
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("queued");
        let invoke = ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: Default::default(),
            call_id: ToolCallId::new("later"),
            tool_name: tau_proto::ToolName::new(DIR_LOCK_TOOL_NAME),
            arguments: CborValue::Null,
            agent_id: agent_id("later"),
            originator: tau_proto::PromptOriginator::User,
        };
        let child = path("/diagnostic/parent/child/deeper");
        let (mut progress, dirs) = waiting_progress(&invoke, std::slice::from_ref(&child), None);
        let probe = manager.acquire_auto(
            invoke.call_id.clone(),
            invoke.agent_id.clone(),
            vec![child],
            || {
                manager.annotate_wait_progress(&mut progress, &dirs);
                assert!(
                    progress
                        .message
                        .as_deref()
                        .expect("auto blocker")
                        .contains("automatic lock, directory /diagnostic/parent/child;")
                );
                drop(guard);
                manager.annotate_wait_progress(&mut progress, &dirs);
                assert!(
                    progress
                        .message
                        .as_deref()
                        .expect("manual blocker")
                        .contains("manual lock, directory /diagnostic/parent;")
                );
                assert!(manager.cancel_waiting_call(&invoke.call_id));
            },
        );
        assert!(matches!(probe, Err(LockAcquireError::Cancelled)));
        holder
            .unlock_manual(&owner, Path::new("/diagnostic/parent"))
            .expect("unlock");
        let requested = path("/diagnostic/parent/other");
        let (mut progress, dirs) =
            waiting_progress(&invoke, std::slice::from_ref(&requested), None);
        let result = manager.acquire_manual_snapshot(
            invoke.call_id.clone(),
            invoke.agent_id.clone(),
            requested,
            |blocker| {
                let blocker = blocker.expect("queued admission blocker");
                let text = blocker.render();
                assert!(text.contains("blocker_kind: earlier_queued_request"));
                assert!(text.contains("blocker_agent: earlier"));
                assert!(text.ends_with("blocker_directory: /diagnostic/parent"));
                DirLockManager::annotate_blocker(&mut progress, &dirs, Some(&blocker));
                assert!(manager.cancel_waiting_call(&invoke.call_id));
            },
            || {},
            (LockWaitPolicy::default(), None),
        );
        // Always unblock the helper before asserting its diagnostic.
        resume_tx.send(()).expect("resume");
        first.join().expect("join").expect("first acquired");
        assert!(matches!(result, Err(ManualLockAcquireError::Cancelled)));
        let message = progress.message.expect("message");
        assert!(message.contains("agent earlier, earlier queued request"));
        assert!(message.contains("directory /diagnostic/parent"));
        manager.release_agent(&agent_id("earlier"));
    }
}

/// Large Unicode paths must not hide the contactable owner or exceed the wait
/// message budget; a cancelled waiter must retain the ordinary fallback.
#[test]
fn wait_diagnostics_bound_unicode_and_tolerate_disappearing_waiter() {
    let manager = DirLockManager::default();
    let held = path(&format!("/{}", "界".repeat(10_000)));
    let requested = held.join("child");
    manager
        .acquire_manual(ToolCallId::new("holder"), agent_id("holder"), held, || {})
        .expect("hold");
    let invoke = ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: Default::default(),
        call_id: ToolCallId::new("waiter"),
        tool_name: tau_proto::ToolName::new(DIR_LOCK_TOOL_NAME),
        arguments: CborValue::Null,
        agent_id: agent_id("waiter"),
        originator: tau_proto::PromptOriginator::User,
    };
    let (mut progress, dirs) = waiting_progress(&invoke, std::slice::from_ref(&requested), None);
    let mut fallback = progress.clone();
    let result = manager.acquire_manual(
        invoke.call_id.clone(),
        invoke.agent_id.clone(),
        requested,
        || {
            manager.annotate_wait_progress(&mut progress, &dirs);
            assert!(manager.cancel_waiting_call(&invoke.call_id));
            manager.annotate_wait_progress(&mut fallback, &dirs);
        },
    );
    assert!(matches!(result, Err(ManualLockAcquireError::Cancelled)));
    let message = progress.message.expect("message");
    assert!(message.contains("agent holder, manual lock"));
    assert!(message.len() <= 4096);
    assert!(
        !fallback
            .message
            .expect("fallback")
            .contains("blocker snapshot")
    );
}

/// Preserve exact command conversion and parser error precedence while making
/// every successfully parsed directory-lock request hold a valid command.
#[test]
fn dir_lock_request_retains_only_valid_commands_after_existing_directory_checks() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let canonical_dir = tempdir.path().canonicalize().expect("canonical tempdir");
    let file = tempdir.path().join("file");
    path_std_fs::write(&file, b"file").expect("write regular file");
    let missing = tempdir.path().join("missing");

    for (raw, expected) in [
        ("update", Some(DirLockCommand::Update)),
        ("unlock", Some(DirLockCommand::Unlock)),
        ("", None),
        ("Update", None),
        ("unlock ", None),
        ("other", None),
    ] {
        let parsed = raw.parse::<DirLockCommand>().ok();
        assert_eq!(parsed, expected, "raw command {raw:?}");
        if let Some(command) = parsed {
            assert_eq!(command.as_str(), raw);
        }
    }

    let text = |value: &str| CborValue::Text(value.to_owned());
    let map = |entries: Vec<(&str, CborValue)>| {
        CborValue::Map(
            entries
                .into_iter()
                .map(|(key, value)| (text(key), value))
                .collect(),
        )
    };
    let invoke = |arguments| ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: Default::default(),
        call_id: ToolCallId::new("dir-lock-request"),
        tool_name: tau_proto::ToolName::new(DIR_LOCK_TOOL_NAME),
        arguments,
        agent_id: agent_id("agent-a"),
        originator: tau_proto::PromptOriginator::User,
    };

    for (raw, expected) in [
        ("update", DirLockCommand::Update),
        ("unlock", DirLockCommand::Unlock),
    ] {
        let request = DirLockToolRequest::parse(&invoke(map(vec![
            ("command", text(raw)),
            (
                "directory",
                text(tempdir.path().to_str().expect("UTF-8 tempdir")),
            ),
        ])))
        .expect("valid directory-lock request");
        assert_eq!(request.command, expected);
        assert_eq!(request.command.as_str(), raw);
        assert_eq!(request.dir, canonical_dir);
    }

    let missing_error = missing
        .canonicalize()
        .expect_err("test path must remain absent");
    let cases = [
        (
            CborValue::Map(Vec::new()),
            "missing string argument: command".to_owned(),
            None,
        ),
        (
            map(vec![("command", CborValue::Integer(1.into()))]),
            "argument `command` must be a string".to_owned(),
            None,
        ),
        (
            map(vec![("command", text("invalid"))]),
            "missing string argument: directory".to_owned(),
            None,
        ),
        (
            map(vec![
                ("command", text("invalid")),
                ("directory", CborValue::Integer(1.into())),
            ]),
            "argument `directory` must be a string".to_owned(),
            None,
        ),
        (
            map(vec![
                ("command", text("invalid")),
                (
                    "directory",
                    text(missing.to_str().expect("UTF-8 missing path")),
                ),
            ]),
            format!(
                "directory {} does not exist: {missing_error}",
                missing.display()
            ),
            Some(missing.display().to_string()),
        ),
        (
            map(vec![
                ("command", text("invalid")),
                ("directory", text(file.to_str().expect("UTF-8 file path"))),
            ]),
            format!(
                "{} is not a directory",
                file.canonicalize().expect("canonical file").display()
            ),
            Some(file.display().to_string()),
        ),
        (
            map(vec![
                ("command", text("invalid")),
                (
                    "directory",
                    text(tempdir.path().to_str().expect("UTF-8 tempdir")),
                ),
            ]),
            "argument `command` must be `update` or `unlock`".to_owned(),
            Some(dir_lock_display_args("invalid", &canonical_dir)),
        ),
    ];

    for (arguments, expected_message, expected_args) in cases {
        let invoke = invoke(arguments.clone());
        let error = match DirLockToolRequest::parse(&invoke) {
            Ok(_) => panic!("request must fail"),
            Err(error) => error,
        };
        let Event::ToolError(error) = *error else {
            panic!("expected tool error");
        };
        assert_eq!(error.message, "shell-tool-failed");
        assert_eq!(error.explanation(), expected_message);
        assert!(
            tau_proto::ToolOutput::from_cbor(error.details.as_ref().expect("diagnostic"))
                .expect("explicit diagnostic")
                .headers()
                .is_empty()
        );
        let display = error.display.expect("error display");
        assert_eq!(display.args, expected_args.unwrap_or_default());
        assert_eq!(display.status, ToolUseStatus::Error);
        assert_eq!(
            display.status_text,
            crate::tools::compact_label(&expected_message)
        );
    }
}

fn cbor_text_field<'a>(value: &'a CborValue, key: &str) -> Option<&'a str> {
    crate::test_output::text(value, key)
}

fn cbor_int_field(value: &CborValue, key: &str) -> Option<i128> {
    crate::test_output::int(value, key)
}

fn cbor_bool_field(value: &CborValue, key: &str) -> Option<bool> {
    crate::test_output::boolean(value, key)
}

#[test]
fn dir_lock_result_omits_echoed_arguments() {
    let unchanged = dir_lock_result_value("/repo/a", Path::new("/repo/a"));
    assert!(cbor_text_field(&unchanged, "command").is_none());
    assert!(cbor_text_field(&unchanged, "directory").is_none());
    assert!(cbor_text_field(&unchanged, "canonical_directory").is_none());
    assert_eq!(cbor_bool_field(&unchanged, "locked"), None);

    let canonicalized = dir_lock_result_value("repo/../repo/a", Path::new("/tmp/repo/a"));
    assert!(cbor_text_field(&canonicalized, "command").is_none());
    assert!(cbor_text_field(&canonicalized, "directory").is_none());
    assert_eq!(
        cbor_text_field(&canonicalized, "canonical_directory"),
        Some("/tmp/repo/a")
    );
    assert_eq!(cbor_bool_field(&canonicalized, "locked"), None);
}

#[test]
fn path_conflicts_include_ancestors_and_children() {
    assert!(paths_overlap(Path::new("/tmp/a"), Path::new("/tmp/a")));
    assert!(paths_overlap(Path::new("/tmp/a"), Path::new("/tmp/a/b")));
    assert!(paths_overlap(Path::new("/tmp/a/b"), Path::new("/tmp/a")));
    assert!(!paths_overlap(Path::new("/tmp/a"), Path::new("/tmp/b")));
}

#[test]
fn shell_auto_lock_requires_current_manual_coverage() {
    let manager = DirLockManager::default();
    let owner = agent_id("agent-a");
    assert!(matches!(
        manager.acquire_auto_if_manual_covers(
            "auto-without-manual".into(),
            owner.clone(),
            vec![path("/repo")],
            || {},
        ),
        Err(LockAcquireError::NotCovered)
    ));

    manager
        .acquire_manual("manual".into(), owner.clone(), path("/repo"), || {})
        .expect("manual lock");
    let guard = manager
        .acquire_auto_if_manual_covers(
            "auto-with-manual".into(),
            owner,
            vec![path("/repo/src")],
            || {},
        )
        .expect("auto lock with manual coverage");
    drop(guard);
}

/// Ensures unrelated waiters are not blocked behind a queued request for a
/// different subtree while fairness is still preserved for overlapping paths.
#[test]
fn blocked_waiter_does_not_block_later_independent_request() {
    let manager = DirLockManager::default();
    manager
        .acquire_manual(
            "manual-a".into(),
            agent_id("agent-a"),
            path("/repo/a"),
            || {},
        )
        .expect("manual lock");

    let first = std::thread::spawn({
        let manager = manager.clone();
        move || {
            manager.acquire_manual(
                "manual-a-child".into(),
                agent_id("agent-b"),
                path("/repo/a/child"),
                || {},
            )
        }
    });
    wait_until(|| manager.inner.state.lock().expect("state").waiters.len() == 1);

    let second = std::thread::spawn({
        let manager = manager.clone();
        move || {
            manager.acquire_auto(
                "auto-b".into(),
                agent_id("agent-c"),
                vec![path("/other")],
                || {},
            )
        }
    });
    let guard = second.join().expect("second").expect("second acquired");
    assert_eq!(
        manager.inner.state.lock().expect("state").waiters.len(),
        1,
        "later independent auto lock must not stay blocked behind an unrelated waiter"
    );
    drop(guard);

    manager
        .unlock_manual(&agent_id("agent-a"), Path::new("/repo/a"))
        .expect("unlock");
    first.join().expect("first").expect("first acquired");
    manager
        .unlock_manual(&agent_id("agent-b"), Path::new("/repo/a/child"))
        .expect("unlock child");
}

/// Ensures a later waiter that overlaps an earlier queued waiter cannot jump
/// ahead just because it does not overlap the currently active lock.
#[test]
fn overlapping_waiter_stays_behind_earlier_overlapping_waiter() {
    let manager = DirLockManager::default();
    manager
        .acquire_manual(
            "manual-a".into(),
            agent_id("agent-a"),
            path("/repo/a"),
            || {},
        )
        .expect("manual lock");

    let (first_tx, first_rx) = path_std_sync::mpsc::channel();
    let first = std::thread::spawn({
        let manager = manager.clone();
        move || {
            let result = manager.acquire_manual(
                "manual-root".into(),
                agent_id("agent-b"),
                path("/repo"),
                || {},
            );
            first_tx.send(result).expect("send first waiter result");
        }
    });
    wait_until(|| manager.inner.state.lock().expect("state").waiters.len() == 1);

    let (second_tx, second_rx) = path_std_sync::mpsc::channel();
    let second = std::thread::spawn({
        let manager = manager.clone();
        move || {
            let result = manager.acquire_manual(
                "manual-b".into(),
                agent_id("agent-c"),
                path("/repo/b"),
                || {},
            );
            second_tx.send(result).expect("send second waiter result");
        }
    });
    wait_until(|| manager.inner.state.lock().expect("state").waiters.len() == 2);
    assert!(
        second_rx.recv_timeout(Duration::from_millis(50)).is_err(),
        "later overlapping waiter must stay behind earlier overlapping waiter"
    );

    manager
        .unlock_manual(&agent_id("agent-a"), Path::new("/repo/a"))
        .expect("unlock blocker");
    first_rx
        .recv_timeout(Duration::from_millis(50))
        .expect("earlier overlapping waiter should acquire")
        .expect("earlier overlapping waiter result");
    assert!(
        second_rx.recv_timeout(Duration::from_millis(50)).is_err(),
        "later overlapping waiter must remain blocked until earlier waiter unlocks"
    );

    manager
        .unlock_manual(&agent_id("agent-b"), Path::new("/repo"))
        .expect("unlock root");
    second_rx
        .recv_timeout(Duration::from_millis(50))
        .expect("later overlapping waiter should acquire after root unlock")
        .expect("later overlapping waiter result");
    manager
        .unlock_manual(&agent_id("agent-c"), Path::new("/repo/b"))
        .expect("unlock sibling");
    first.join().expect("first waiter thread");
    second.join().expect("second waiter thread");
}

/// Ensures queued manual requests revalidate same-owner overlap before grant so
/// path-local queue scans cannot create duplicate manual locks for one agent.
#[test]
fn queued_same_owner_manual_waiter_errors_instead_of_duplicate_lock() {
    let manager = DirLockManager::default();
    manager
        .acquire_manual(
            "manual-root".into(),
            agent_id("agent-x"),
            path("/repo"),
            || {},
        )
        .expect("blocking manual lock");

    let (first_tx, first_rx) = path_std_sync::mpsc::channel();
    let first = std::thread::spawn({
        let manager = manager.clone();
        move || {
            let result = manager.acquire_manual(
                "manual-a".into(),
                agent_id("agent-a"),
                path("/repo/a"),
                || {},
            );
            first_tx.send(result).expect("send first waiter result");
        }
    });
    wait_until(|| manager.inner.state.lock().expect("state").waiters.len() == 1);

    let (second_tx, second_rx) = path_std_sync::mpsc::channel();
    let second = std::thread::spawn({
        let manager = manager.clone();
        move || {
            let result = manager.acquire_manual(
                "manual-a-child".into(),
                agent_id("agent-a"),
                path("/repo/a/child"),
                || {},
            );
            second_tx.send(result).expect("send second waiter result");
        }
    });
    wait_until(|| manager.inner.state.lock().expect("state").waiters.len() == 2);

    manager
        .unlock_manual(&agent_id("agent-x"), Path::new("/repo"))
        .expect("unlock blocker");
    first_rx
        .recv_timeout(Duration::from_millis(50))
        .expect("first same-owner waiter should acquire")
        .expect("first same-owner waiter result");
    assert_eq!(
        second_rx
            .recv_timeout(Duration::from_millis(50))
            .expect("second same-owner waiter should fail"),
        Err(ManualLockAcquireError::AlreadyHeld {
            dir: path("/repo/a")
        })
    );

    manager
        .unlock_manual(&agent_id("agent-a"), Path::new("/repo/a"))
        .expect("unlock acquired same-owner lock");
    first.join().expect("first waiter thread");
    second.join().expect("second waiter thread");
}

#[test]
fn manual_lock_rejects_same_owner_overlapping_lock_but_allows_auto_reentry() {
    let manager = DirLockManager::default();
    manager
        .acquire_manual(
            "manual-a".into(),
            agent_id("agent-a"),
            path("/repo/a"),
            || {},
        )
        .expect("manual lock");

    // A second manual lock by the same agent is usually a forgotten unlock,
    // so reject both exact and ancestor/child overlaps instead of hiding the
    // mistake behind extra lock ownership.
    assert_eq!(
        manager.acquire_manual(
            "manual-a-again".into(),
            agent_id("agent-a"),
            path("/repo/a"),
            || {}
        ),
        Err(ManualLockAcquireError::AlreadyHeld {
            dir: path("/repo/a")
        })
    );
    assert_eq!(
        manager.acquire_manual(
            "manual-a-child".into(),
            agent_id("agent-a"),
            path("/repo/a/child"),
            || {}
        ),
        Err(ManualLockAcquireError::AlreadyHeld {
            dir: path("/repo/a")
        })
    );
    assert_eq!(
        manager.acquire_manual(
            "manual-root".into(),
            agent_id("agent-a"),
            path("/repo"),
            || {}
        ),
        Err(ManualLockAcquireError::AlreadyHeld {
            dir: path("/repo/a")
        })
    );

    let first_guard = manager
        .acquire_auto(
            "auto-a".into(),
            agent_id("agent-a"),
            vec![path("/repo/a/child")],
            || {},
        )
        .expect("same-owner automatic tool reentry");

    // Same-owner automatic tools under a held manual lock are part of the
    // same writer critical section. They must not wait on an earlier
    // automatic call from that same agent, or a long-running shell would
    // deadlock follow-up writes by the lock owner.
    let second_guard = manager
        .acquire_auto(
            "auto-a-second".into(),
            agent_id("agent-a"),
            vec![path("/repo/a/child")],
            || panic!("same-owner automatic reentry should not wait"),
        )
        .expect("same-owner automatic tool reentry with active automatic lock");
    drop(second_guard);
    drop(first_guard);
}

#[test]
fn same_owner_auto_must_be_covered_by_manual_lock_to_reenter() {
    let manager = DirLockManager::default();
    manager
        .acquire_manual(
            "manual-child".into(),
            agent_id("agent-a"),
            path("/repo/a/child"),
            || {},
        )
        .expect("manual lock");

    let err = manager
        .acquire_auto(
            "auto-ancestor".into(),
            agent_id("agent-a"),
            vec![path("/repo/a")],
            || panic!("self-conflict should fail before waiting"),
        )
        .expect_err("uncovered same-owner auto should fail fast");

    assert_eq!(
        err,
        LockAcquireError::SelfConflict {
            uncovered_dir: path("/repo/a"),
            held_dir: path("/repo/a/child"),
        }
    );
    assert!(
        manager
            .inner
            .state
            .lock()
            .expect("state")
            .waiters
            .is_empty()
    );
    assert!(
        manager
            .inner
            .state
            .lock()
            .expect("state")
            .automatic
            .is_empty()
    );
}

/// Filesystem-backed same-owner mixed coverage reports the uncovered target and
/// held coverage while continuing to reject before an automatic lock is
/// granted.
#[test]
fn filesystem_same_owner_auto_reports_uncovered_and_held_manual_directories() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager = filesystem_lock_manager(tempdir.path());
    manager
        .acquire_manual(
            "manual-child".into(),
            agent_id("agent-a"),
            path("/repo/a/child"),
            || {},
        )
        .expect("manual lock");

    let err = manager
        .acquire_auto(
            "auto-ancestor".into(),
            agent_id("agent-a"),
            vec![path("/repo/a")],
            || panic!("self-conflict should fail before waiting"),
        )
        .expect_err("uncovered same-owner auto should fail fast");

    assert_eq!(
        err,
        LockAcquireError::SelfConflict {
            uncovered_dir: path("/repo/a"),
            held_dir: path("/repo/a/child"),
        }
    );
}

#[cfg(unix)]
#[test]
fn canonical_write_lock_dir_follows_chained_final_symlink() {
    // Automatic writer locks must target the same final file directory that
    // atomic writes will update through chained symlinks.
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let a = tempdir.path().join("a");
    let b = tempdir.path().join("b");
    let c = tempdir.path().join("c");
    std::fs::create_dir_all(&a).expect("mkdir a");
    std::fs::create_dir_all(&b).expect("mkdir b");
    std::fs::create_dir_all(&c).expect("mkdir c");
    std::fs::write(c.join("target.txt"), "old\n").expect("write target");
    path_std_os_unix::fs::symlink("../b/link2", a.join("link1")).expect("link1");
    path_std_os_unix::fs::symlink("../c/target.txt", b.join("link2")).expect("link2");

    let lock_dir = canonical_write_lock_dir(&a.join("link1")).expect("lock dir");

    assert_eq!(lock_dir, c.canonicalize().expect("canonical c"));
}

#[test]
fn disable_releases_manual_locks_and_cancels_waiters() {
    // Disabling dir_lock through config must not strand queued tools behind
    // locks that can no longer be unlocked through the disabled tool.
    let manager = DirLockManager::default();
    manager
        .acquire_manual(
            "manual-a".into(),
            agent_id("agent-a"),
            path("/repo/a"),
            || {},
        )
        .expect("manual lock");

    let waiter = std::thread::spawn({
        let manager = manager.clone();
        move || {
            manager.acquire_auto(
                "auto-b".into(),
                agent_id("agent-b"),
                vec![path("/repo/a")],
                || {},
            )
        }
    });
    wait_until(|| manager.inner.state.lock().expect("state").waiters.len() == 1);

    assert_eq!(manager.disable(), (1, 1));
    assert!(matches!(
        waiter.join().expect("waiter"),
        Err(LockAcquireError::Cancelled)
    ));
    assert!(manager.inner.state.lock().expect("state").manual.is_empty());
    assert!(
        manager
            .inner
            .state
            .lock()
            .expect("state")
            .waiters
            .is_empty()
    );

    manager
        .acquire_manual(
            "manual-after-disable".into(),
            agent_id("agent-c"),
            path("/repo/a"),
            || {},
        )
        .expect("no stale lock remains");
}

#[test]
fn release_agent_cancels_queued_waiters() {
    let manager = DirLockManager::default();
    manager
        .acquire_manual(
            "manual-a".into(),
            agent_id("agent-a"),
            path("/repo/a"),
            || {},
        )
        .expect("manual lock");

    let waiter = std::thread::spawn({
        let manager = manager.clone();
        move || {
            manager.acquire_manual(
                "manual-b".into(),
                agent_id("agent-b"),
                path("/repo/a"),
                || {},
            )
        }
    });
    wait_until(|| manager.inner.state.lock().expect("state").waiters.len() == 1);

    assert!(manager.release_agent(&agent_id("agent-b")).is_empty());
    assert_eq!(
        waiter.join().expect("waiter"),
        Err(ManualLockAcquireError::Cancelled)
    );
    assert!(
        manager
            .inner
            .state
            .lock()
            .expect("state")
            .waiters
            .is_empty()
    );

    manager
        .unlock_manual(&agent_id("agent-a"), Path::new("/repo/a"))
        .expect("unlock");
    manager
        .acquire_manual(
            "manual-c".into(),
            agent_id("agent-c"),
            path("/repo/a"),
            || {},
        )
        .expect("cancelled waiter should not leave stale queue state");
}

#[test]
fn same_owner_automatic_locks_still_serialize_without_manual_lock() {
    let manager = DirLockManager::default();
    let guard = manager
        .acquire_auto(
            "auto-a".into(),
            agent_id("agent-a"),
            vec![path("/repo/a")],
            || {},
        )
        .expect("first automatic lock");

    // Reentry is tied to an explicit manual lock. Without one, overlapping
    // automatic tools still serialize even when they come from the same
    // agent.
    let second = std::thread::spawn({
        let manager = manager.clone();
        move || {
            manager.acquire_auto(
                "auto-a-second".into(),
                agent_id("agent-a"),
                vec![path("/repo/a/child")],
                || {},
            )
        }
    });
    wait_until(|| manager.inner.state.lock().expect("state").waiters.len() == 1);
    drop(guard);
    let second_guard = second.join().expect("second").expect("second acquired");
    drop(second_guard);
}

#[test]
fn abandoned_manual_lock_errors_after_liveness_check() {
    let manager = DirLockManager::default();
    manager
        .acquire_manual(
            "manual-a".into(),
            agent_id("agent-a"),
            path("/repo/a"),
            || {},
        )
        .expect("manual lock");
    make_manual_lock_stale(&manager, "/repo/a");

    // A waiter should eventually stop waiting on an idle manual lock and
    // report the exact abandoned owner and directory instead of hanging
    // forever behind a forgotten unlock.
    let err = manager
        .acquire_auto_with_policy(
            "auto-b".into(),
            agent_id("agent-b"),
            vec![path("/repo/a/child")],
            || {},
            fast_liveness_policy(),
        )
        .expect_err("stale manual lock should error");
    let LockAcquireError::Abandoned(lock) = err else {
        panic!("expected abandoned lock error");
    };
    assert_eq!(lock.owner.as_str(), "agent-a");
    assert_eq!(lock.dir, path("/repo/a"));
    assert!(Duration::from_secs(1) < lock.idle_for);

    let failure = lock.tool_failure();
    assert_eq!(failure.message, ABANDONED_LOCK_ERROR);
    assert!(!failure.message.contains("agent-a"));
    assert!(!failure.message.contains("/repo/a"));
    let details = failure.details.as_deref().expect("structured details");
    assert_eq!(
        cbor_text_field(details, "output"),
        Some(ABANDONED_LOCK_OUTPUT)
    );
    assert_eq!(
        cbor_text_field(details, "blocking_directory"),
        Some("/repo/a")
    );
    assert_eq!(cbor_text_field(details, "lock_owner_id"), Some("agent-a"));
    let data = tau_proto::cbor_field(details, "data").expect("lock recovery");
    assert_eq!(cbor_text_field(data, "lock_owner_id"), Some("agent-a"));
    assert_eq!(cbor_text_field(data, "blocking_directory"), Some("/repo/a"));
    assert_eq!(cbor_text_field(data, "body"), Some(ABANDONED_LOCK_OUTPUT));
    for key in ["idle_seconds", "held_seconds"] {
        assert_eq!(cbor_int_field(data, key), cbor_int_field(details, key));
    }
    assert!(1 < cbor_int_field(details, "idle_seconds").expect("idle seconds"));
    assert!(1 < cbor_int_field(details, "held_seconds").expect("held seconds"));

    assert!(
        manager
            .inner
            .state
            .lock()
            .expect("state")
            .waiters
            .is_empty(),
        "abandoned waiter should be removed from the FIFO queue"
    );
}

#[test]
fn active_same_owner_auto_prevents_abandoned_lock_error() {
    let manager = DirLockManager::default();
    manager
        .acquire_manual(
            "manual-a".into(),
            agent_id("agent-a"),
            path("/repo/a"),
            || {},
        )
        .expect("manual lock");
    let guard = manager
        .acquire_auto(
            "auto-a".into(),
            agent_id("agent-a"),
            vec![path("/repo/a/child")],
            || {},
        )
        .expect("same-owner active automatic lock");

    // Both guard acquisition and release refresh last_used_at. Advance past
    // that timestamp on each observation, so only active work can prevent
    // abandonment.
    let abandoned_blocker = || {
        let state = manager.inner.state.lock().expect("state");
        let lock = &state.manual[0];
        state.abandoned_blocker(
            &agent_id("agent-b"),
            &[path("/repo/a/child")],
            WaitKind::Automatic,
            lock.last_used_at + Duration::from_secs(10),
            Duration::from_secs(5),
        )
    };
    assert!(
        abandoned_blocker().is_none(),
        "active automatic work must prevent abandonment"
    );
    drop(guard);
    let blocker = abandoned_blocker().expect("idle manual lock can become abandoned again");
    assert_eq!(blocker.owner, agent_id("agent-a"));
    assert_eq!(blocker.dir, path("/repo/a"));
}

fn fast_liveness_policy() -> LockWaitPolicy {
    LockWaitPolicy {
        liveness_interval: Duration::from_millis(5),
        abandoned_after: Duration::from_millis(5),
    }
}

fn make_manual_lock_stale(manager: &DirLockManager, dir: &str) {
    let mut state = manager.inner.state.lock().expect("state");
    let lock = state
        .manual
        .iter_mut()
        .find(|lock| lock.dir == path(dir))
        .expect("manual lock");
    let old = Instant::now() - Duration::from_secs(5);
    lock.acquired_at = old;
    lock.last_used_at = old;
}

fn wait_until(mut predicate: impl FnMut() -> bool) {
    let start = path_std_time::Instant::now();
    while !predicate() {
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
        std::thread::sleep(path_std_time::Duration::from_millis(5));
    }
}

const WAITER_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(2);

fn waiter_registration() -> (impl FnOnce(), path_std_sync::mpsc::Receiver<()>) {
    let (tx, rx) = path_std_sync::mpsc::channel();
    (
        move || {
            let _ = tx.send(());
        },
        rx,
    )
}

fn filesystem_lock_config(state_dir: &Path) -> DirLockConfig {
    DirLockConfig {
        enable: true,
        backend: DirLockBackendConfig::Filesystem,
        state_dir: Some(state_dir.to_path_buf()),
        enforce_ro_bind: true,
    }
}

fn disabled_filesystem_lock_config(state_dir: &Path) -> DirLockConfig {
    DirLockConfig {
        enable: false,
        backend: DirLockBackendConfig::Filesystem,
        state_dir: Some(state_dir.to_path_buf()),
        enforce_ro_bind: true,
    }
}

fn filesystem_lock_manager(state_dir: &Path) -> DirLockManager {
    std::fs::create_dir_all(state_dir).expect("create state dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(state_dir, path_std_fs::Permissions::from_mode(0o700))
            .expect("private state dir permissions");
    }
    let manager = DirLockManager::default();
    manager
        .configure(&filesystem_lock_config(state_dir))
        .expect("filesystem dir_lock backend");
    manager
}

/// Ensures the filesystem backend coordinates path-ancestor conflicts between
/// distinct `DirLockManager` instances, preventing separate ext-shell processes
/// from mutating the same subtree concurrently.
#[test]
fn filesystem_backend_blocks_conflicting_cross_instance_lock_until_unlock() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager_a = filesystem_lock_manager(tempdir.path());
    let manager_b = filesystem_lock_manager(tempdir.path());

    manager_a
        .acquire_manual(
            "manual-a".into(),
            agent_id("agent-a"),
            path("/repo/a"),
            || {},
        )
        .expect("manual lock a");

    let (on_wait, waiting) = waiter_registration();
    let waiter = std::thread::spawn({
        let manager_b = manager_b.clone();
        move || {
            manager_b.acquire_manual(
                "manual-b".into(),
                agent_id("agent-b"),
                path("/repo"),
                on_wait,
            )
        }
    });
    let registered = waiting.recv_timeout(WAITER_REGISTRATION_TIMEOUT);

    manager_a
        .unlock_manual(&agent_id("agent-a"), Path::new("/repo/a"))
        .expect("unlock a");
    let result = waiter.join().expect("waiter");
    assert_eq!(registered, Ok(()), "cross-instance waiter must block");
    result.expect("waiter acquired");
}

/// Ensures non-overlapping sibling paths remain independent even when lock
/// state is persisted through the shared filesystem registry.
#[test]
fn filesystem_backend_allows_sibling_locks_cross_instance() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager_a = filesystem_lock_manager(tempdir.path());
    let manager_b = filesystem_lock_manager(tempdir.path());

    manager_a
        .acquire_manual(
            "manual-a".into(),
            agent_id("agent-a"),
            path("/repo/a"),
            || {},
        )
        .expect("manual lock a");
    manager_b
        .acquire_manual(
            "manual-b".into(),
            agent_id("agent-b"),
            path("/repo/b"),
            || panic!("sibling path should not wait"),
        )
        .expect("manual lock b");
}

/// Ensures cancellation removes this instance's persisted waiter so future
/// instances do not remain FIFO-blocked behind a dead queue entry.
#[test]
fn filesystem_backend_cancellation_removes_registry_waiter() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager_a = filesystem_lock_manager(tempdir.path());
    let manager_b = filesystem_lock_manager(tempdir.path());

    manager_a
        .acquire_manual("manual-a".into(), agent_id("agent-a"), path("/repo"), || {})
        .expect("manual lock a");
    let waiter = std::thread::spawn({
        let manager_b = manager_b.clone();
        move || {
            manager_b.acquire_manual("manual-b".into(), agent_id("agent-b"), path("/repo"), || {})
        }
    });
    wait_until(|| manager_b.cancel_waiting_call(&"manual-b".into()));
    assert!(matches!(
        waiter.join().expect("waiter"),
        Err(ManualLockAcquireError::Cancelled)
    ));
    manager_a
        .unlock_manual(&agent_id("agent-a"), Path::new("/repo"))
        .expect("unlock a");
    manager_b
        .acquire_manual(
            "manual-c".into(),
            agent_id("agent-c"),
            path("/repo"),
            || panic!("cancelled waiter should be gone"),
        )
        .expect("manual lock c");
}

/// Ensures filesystem `release_agent` notifies same-process waiters even when
/// it only cancels a queued waiter and does not release any manual lock.
#[test]
fn filesystem_backend_release_agent_notifies_queued_only_cancellation() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager_a = filesystem_lock_manager(tempdir.path());
    let manager_b = filesystem_lock_manager(tempdir.path());

    manager_a
        .acquire_manual("manual-a".into(), agent_id("agent-a"), path("/repo"), || {})
        .expect("manual lock a");
    let (tx, rx) = path_std_sync::mpsc::channel();
    let waiter = std::thread::spawn({
        let manager_b = manager_b.clone();
        move || {
            let result = manager_b.acquire_manual(
                "manual-b".into(),
                agent_id("agent-b"),
                path("/repo"),
                || {},
            );
            tx.send(result).expect("send waiter result");
        }
    });
    wait_until(|| registry_waiter_count(tempdir.path()).expect("registry") == 1);
    let wake_generation = manager_b.wake_generation();

    assert!(manager_b.release_agent(&agent_id("agent-b")).is_empty());
    assert!(
        manager_b.wake_generation() > wake_generation,
        "queued-only filesystem release_agent should notify lock waiters"
    );
    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(50))
            .expect("waiter should be woken promptly"),
        Err(ManualLockAcquireError::Cancelled)
    ));
    waiter.join().expect("waiter thread");
}

/// Ensures the filesystem backend does not let a blocked waiter for one subtree
/// cause global head-of-line blocking for a later unrelated path request.
#[test]
fn filesystem_backend_blocked_waiter_does_not_block_later_independent_request() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager = filesystem_lock_manager(tempdir.path());
    manager
        .acquire_manual(
            "manual-a".into(),
            agent_id("agent-a"),
            path("/repo/a"),
            || {},
        )
        .expect("blocking manual lock");

    let (first_tx, first_rx) = path_std_sync::mpsc::channel();
    let first = std::thread::spawn({
        let manager = manager.clone();
        move || {
            let result = manager.acquire_manual(
                "manual-b".into(),
                agent_id("agent-b"),
                path("/repo/a/child"),
                || {},
            );
            first_tx.send(result).expect("send first waiter result");
        }
    });
    wait_until(|| registry_waiter_count(tempdir.path()).expect("registry") == 1);

    let (second_tx, second_rx) = path_std_sync::mpsc::channel();
    let second = std::thread::spawn({
        let manager = manager.clone();
        move || {
            let result = manager
                .acquire_auto(
                    "auto-c".into(),
                    agent_id("agent-c"),
                    vec![path("/other")],
                    || {},
                )
                .map(drop);
            second_tx.send(result).expect("send second waiter result");
        }
    });
    second_rx
        .recv()
        .expect("later independent waiter result")
        .expect("later independent waiter should not be blocked globally");
    assert_eq!(
        registry_waiter_count(tempdir.path()).expect("registry"),
        1,
        "only the overlapping waiter should remain queued"
    );

    manager
        .unlock_manual(&agent_id("agent-a"), Path::new("/repo/a"))
        .expect("unlock blocker");
    first_rx
        .recv()
        .expect("overlapping waiter result")
        .expect("overlapping waiter result");
    manager
        .unlock_manual(&agent_id("agent-b"), Path::new("/repo/a/child"))
        .expect("unlock overlapping waiter manual lock");
    first.join().expect("first waiter thread");
    second.join().expect("second waiter thread");
}

/// Ensures the filesystem backend keeps FIFO ordering among overlapping queued
/// waiters even when a later waiter does not overlap the active lock.
#[test]
fn filesystem_backend_overlapping_waiter_stays_behind_earlier_overlapping_waiter() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager = filesystem_lock_manager(tempdir.path());
    manager
        .acquire_manual(
            "manual-a".into(),
            agent_id("agent-a"),
            path("/repo/a"),
            || {},
        )
        .expect("manual lock");

    let (first_tx, first_rx) = path_std_sync::mpsc::channel();
    let first = std::thread::spawn({
        let manager = manager.clone();
        move || {
            let result = manager.acquire_manual(
                "manual-root".into(),
                agent_id("agent-b"),
                path("/repo"),
                || {},
            );
            first_tx.send(result).expect("send first waiter result");
        }
    });
    wait_until(|| registry_waiter_count(tempdir.path()).expect("registry") == 1);

    let (second_tx, second_rx) = path_std_sync::mpsc::channel();
    let second = std::thread::spawn({
        let manager = manager.clone();
        move || {
            let result = manager.acquire_manual(
                "manual-b".into(),
                agent_id("agent-c"),
                path("/repo/b"),
                || {},
            );
            second_tx.send(result).expect("send second waiter result");
        }
    });
    wait_until(|| registry_waiter_count(tempdir.path()).expect("registry") == 2);
    assert_eq!(
        registry_waiter_count(tempdir.path()).expect("registry"),
        2,
        "both overlapping filesystem waiters must remain queued"
    );

    manager
        .unlock_manual(&agent_id("agent-a"), Path::new("/repo/a"))
        .expect("unlock blocker");
    first_rx
        .recv()
        .expect("earlier overlapping waiter result")
        .expect("earlier overlapping waiter result");
    assert_eq!(
        registry_waiter_count(tempdir.path()).expect("registry"),
        1,
        "later overlapping filesystem waiter must remain queued behind the acquired root lock"
    );

    manager
        .unlock_manual(&agent_id("agent-b"), Path::new("/repo"))
        .expect("unlock root");
    second_rx
        .recv()
        .expect("later overlapping waiter result")
        .expect("later overlapping waiter result");
    manager
        .unlock_manual(&agent_id("agent-c"), Path::new("/repo/b"))
        .expect("unlock sibling");
    first.join().expect("first waiter thread");
    second.join().expect("second waiter thread");
}

/// Ensures the filesystem backend revalidates same-owner manual overlaps before
/// granting queued waiters so duplicate manual locks are rejected consistently.
#[test]
fn filesystem_backend_queued_same_owner_manual_waiter_errors_instead_of_duplicate_lock() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager = filesystem_lock_manager(tempdir.path());
    manager
        .acquire_manual(
            "manual-root".into(),
            agent_id("agent-x"),
            path("/repo"),
            || {},
        )
        .expect("blocking manual lock");

    let (first_tx, first_rx) = path_std_sync::mpsc::channel();
    let first = std::thread::spawn({
        let manager = manager.clone();
        move || {
            let result = manager.acquire_manual(
                "manual-a".into(),
                agent_id("agent-a"),
                path("/repo/a"),
                || {},
            );
            first_tx.send(result).expect("send first waiter result");
        }
    });
    wait_until(|| registry_waiter_count(tempdir.path()).expect("registry") == 1);

    let (second_tx, second_rx) = path_std_sync::mpsc::channel();
    let second = std::thread::spawn({
        let manager = manager.clone();
        move || {
            let result = manager.acquire_manual(
                "manual-a-child".into(),
                agent_id("agent-a"),
                path("/repo/a/child"),
                || {},
            );
            second_tx.send(result).expect("send second waiter result");
        }
    });
    wait_until(|| registry_waiter_count(tempdir.path()).expect("registry") == 2);

    manager
        .unlock_manual(&agent_id("agent-x"), Path::new("/repo"))
        .expect("unlock blocker");
    first_rx
        .recv()
        .expect("first same-owner waiter result")
        .expect("first same-owner waiter result");
    assert_eq!(
        second_rx.recv().expect("second same-owner waiter result"),
        Err(ManualLockAcquireError::AlreadyHeld {
            dir: path("/repo/a")
        })
    );

    manager
        .unlock_manual(&agent_id("agent-a"), Path::new("/repo/a"))
        .expect("unlock acquired same-owner lock");
    first.join().expect("first waiter thread");
    second.join().expect("second waiter thread");
}

/// Ensures filesystem backend shutdown removes this instance's registry records
/// so a later manager can acquire the same path without waiting.
#[test]
fn filesystem_backend_shutdown_releases_instance_locks() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager_a = filesystem_lock_manager(tempdir.path());
    manager_a
        .acquire_manual("manual-a".into(), agent_id("agent-a"), path("/repo"), || {})
        .expect("manual lock a");
    assert_eq!(
        manager_a.shutdown(),
        (1, 0),
        "shutdown must remove the lock"
    );

    let manager_b = filesystem_lock_manager(tempdir.path());
    manager_b
        .acquire_manual(
            "manual-b".into(),
            agent_id("agent-b"),
            path("/repo"),
            || panic!("shutdown should remove the lock before the peer tries to acquire"),
        )
        .expect("manual lock b");
    // Keep the original lease alive so dead-instance reaping cannot hide a
    // failure to remove the record.
    drop(manager_a);
}

/// Ensures force-unlock removes overlapping manual locks from the shared
/// registry so blocked work in another ext-shell instance can proceed.
#[test]
fn filesystem_backend_force_unlock_propagates_across_instances() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager_a = filesystem_lock_manager(tempdir.path());
    let manager_b = filesystem_lock_manager(tempdir.path());
    manager_a
        .acquire_manual(
            "manual-a".into(),
            agent_id("agent-a"),
            path("/repo/a"),
            || {},
        )
        .expect("manual lock a");

    let removed = manager_b
        .force_unlock_overlapping(Path::new("/repo"))
        .expect("force unlock");
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].owner, agent_id("agent-a"));
    assert_eq!(removed[0].dir, path("/repo/a"));
    manager_b
        .acquire_manual(
            "manual-b".into(),
            agent_id("agent-b"),
            path("/repo"),
            || panic!("force-unlocked registry should not block"),
        )
        .expect("manual lock b");
}

/// Ensures explicitly configured filesystem state directories fail closed when
/// they are not private, which prevents silent downgrade to process-local locks
/// or use of a shared world-readable registry.
#[cfg(unix)]
#[test]
fn filesystem_backend_rejects_insecure_configured_state_dir() {
    use std::os::unix::fs::PermissionsExt;

    let tempdir = tempfile::TempDir::new().expect("tempdir");
    std::fs::set_permissions(tempdir.path(), path_std_fs::Permissions::from_mode(0o755))
        .expect("chmod tempdir");
    let manager = DirLockManager::default();
    let error = manager
        .configure(&filesystem_lock_config(tempdir.path()))
        .expect_err("insecure state dir should be rejected");
    assert!(error.contains("must be private"));
}

fn filesystem_registry_generation(state_dir: &Path) -> u64 {
    registry_generation(state_dir).expect("read registry")
}

/// Ensures the `owner_agent_id` recovery path uses the user-visible agent id to
/// release an exact manual lock held by another filesystem-backend instance.
#[test]
fn filesystem_backend_unlock_owner_agent_id_releases_cross_instance_lock() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager_a = filesystem_lock_manager(tempdir.path());
    let manager_b = filesystem_lock_manager(tempdir.path());
    manager_a
        .acquire_manual("manual-a".into(), agent_id("agent-a"), path("/repo"), || {})
        .expect("manual lock a");

    manager_b
        .unlock_manual_with_scope(
            &agent_id("agent-a"),
            Path::new("/repo"),
            UnlockOwnerScope::AnyInstanceWithAgentId,
            None,
        )
        .expect("cross-instance owner_agent_id unlock");
    manager_b
        .acquire_manual(
            "manual-b".into(),
            agent_id("agent-b"),
            path("/repo"),
            || panic!("owner_agent_id unlock should remove blocker"),
        )
        .expect("manual lock b");
}

/// Ensures equal agent-id text in different ext-shell instances does not grant
/// same-owner automatic reentry or duplicate-manual treatment across instances.
#[test]
fn filesystem_backend_same_text_agent_ids_are_distinct_owners() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager_a = filesystem_lock_manager(tempdir.path());
    let manager_b = filesystem_lock_manager(tempdir.path());
    manager_a
        .acquire_manual("manual-a".into(), agent_id("agent-a"), path("/repo"), || {})
        .expect("manual lock a");

    let (on_wait, waiting) = waiter_registration();
    let waiter = std::thread::spawn({
        let manager_b = manager_b.clone();
        move || {
            manager_b.acquire_auto(
                "auto-b".into(),
                agent_id("agent-a"),
                vec![path("/repo")],
                on_wait,
            )
        }
    });
    let registered = waiting.recv_timeout(WAITER_REGISTRATION_TIMEOUT);
    manager_a
        .unlock_manual(&agent_id("agent-a"), Path::new("/repo"))
        .expect("unlock a");
    let result = waiter.join().expect("waiter");
    assert_eq!(
        registered,
        Ok(()),
        "same visible agent id in another instance must not reenter"
    );
    drop(result.expect("auto acquired"));
}

/// Ensures a failed filesystem backend reconfiguration reports an error without
/// clearing the active memory backend's lock state.
#[cfg(unix)]
#[test]
fn failed_filesystem_reconfigure_preserves_existing_memory_locks() {
    use std::os::unix::fs::PermissionsExt;

    let manager = DirLockManager::default();
    manager
        .acquire_manual("manual-a".into(), agent_id("agent-a"), path("/repo"), || {})
        .expect("memory manual lock");
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    std::fs::set_permissions(tempdir.path(), path_std_fs::Permissions::from_mode(0o755))
        .expect("chmod tempdir");

    assert!(
        manager
            .configure(&filesystem_lock_config(tempdir.path()))
            .is_err()
    );
    let (on_wait, waiting) = waiter_registration();
    let waiter = std::thread::spawn({
        let manager = manager.clone();
        move || {
            manager.acquire_manual(
                "manual-b".into(),
                agent_id("agent-b"),
                path("/repo"),
                on_wait,
            )
        }
    });
    let registered = waiting.recv_timeout(WAITER_REGISTRATION_TIMEOUT);
    let unlocked = manager.unlock_manual(&agent_id("agent-a"), Path::new("/repo"));
    let result = waiter.join().expect("waiter");
    assert_eq!(
        registered,
        Ok(()),
        "old memory lock must survive failed reconfigure"
    );
    unlocked.expect("unlock old memory lock");
    result.expect("manual b acquired");
}

/// Ensures automatic guards retain the original filesystem lease and release
/// handle after backend disable/reconfiguration, so other instances remain
/// blocked until the running mutating tool drops its guard.
#[test]
fn filesystem_auto_guard_survives_backend_disable_until_drop() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager_a = filesystem_lock_manager(tempdir.path());
    let manager_b = filesystem_lock_manager(tempdir.path());
    manager_a
        .acquire_manual("manual-a".into(), agent_id("agent-a"), path("/repo"), || {})
        .expect("manual lock a");
    let guard = manager_a
        .acquire_auto(
            "auto-a".into(),
            agent_id("agent-a"),
            vec![path("/repo")],
            || {},
        )
        .expect("auto lock a");
    assert_eq!(
        manager_a.disable(),
        (1, 0),
        "disable must release the manual lock"
    );

    let (on_wait, waiting) = waiter_registration();
    let waiter = std::thread::spawn({
        let manager_b = manager_b.clone();
        move || {
            manager_b.acquire_manual(
                "manual-b".into(),
                agent_id("agent-b"),
                path("/repo"),
                on_wait,
            )
        }
    });
    let registered = waiting.recv_timeout(WAITER_REGISTRATION_TIMEOUT);
    let waiter_count = registry_waiter_count(tempdir.path());
    drop(guard);
    let result = waiter.join().expect("waiter");
    assert_eq!(
        registered,
        Ok(()),
        "original automatic lease should block until guard drops"
    );
    assert_eq!(waiter_count, Ok(1), "peer should be queued in the registry");
    result.expect("manual b acquired");
}

/// Ensures waiter polling is read-only after the initial enqueue and does not
/// bump the registry generation on every timed poll.
#[test]
fn filesystem_wait_polling_does_not_bump_registry_generation() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager_a = filesystem_lock_manager(tempdir.path());
    let manager_b = filesystem_lock_manager(tempdir.path());
    manager_a
        .acquire_manual("manual-a".into(), agent_id("agent-a"), path("/repo"), || {})
        .expect("manual lock a");
    let waiter = std::thread::spawn({
        let manager_b = manager_b.clone();
        move || {
            manager_b.acquire_manual("manual-b".into(), agent_id("agent-b"), path("/repo"), || {})
        }
    });
    wait_until(|| registry_waiter_count(tempdir.path()).expect("registry") == 1);
    let generation_after_enqueue = filesystem_registry_generation(tempdir.path());
    std::thread::sleep(Duration::from_millis(175));
    assert_eq!(
        filesystem_registry_generation(tempdir.path()),
        generation_after_enqueue,
        "polling without changes must not rewrite/bump registry"
    );
    manager_b.cancel_waiting_call(&"manual-b".into());
    assert!(matches!(
        waiter.join().expect("waiter"),
        Err(ManualLockAcquireError::Cancelled)
    ));
}

/// Ensures filesystem waiters do not re-check the cross-process registry on a
/// fixed 50 ms cadence forever. The first timed wait remains responsive, but
/// subsequent waits back off while liveness checks keep their own deadline.
#[test]
fn filesystem_wait_polling_uses_adaptive_backoff() {
    let delays = wait_backoff_delays_for_test(8);
    assert_eq!(delays[0], Duration::from_millis(50));
    assert_eq!(delays[1], Duration::from_millis(100));
    assert_eq!(delays[2], Duration::from_millis(200));
    assert!(
        delays.windows(2).all(|pair| pair[0] <= pair[1]),
        "backoff delays should never shrink without an in-process wake"
    );
    assert_eq!(
        *delays.last().expect("delay"),
        Duration::from_secs(1),
        "cross-process polling must cap at the slow backoff ceiling"
    );
}

/// Ensures same-process wake notifications are paired with a generation
/// predicate. A wake observed after the registry check but before timed sleep
/// must skip the full backoff delay instead of losing the notification.
#[test]
fn filesystem_wait_polling_skips_sleep_after_observed_wake() {
    let (entered_timed_wait, next_delay) =
        wait_after_observed_wake_for_test(&DirLockManager::default());
    assert!(
        !entered_timed_wait,
        "observed same-process wake must skip the cross-process timed wait"
    );
    assert_eq!(
        next_delay,
        Duration::from_millis(50),
        "same-process wake should reset the next cross-process poll delay"
    );
}

/// Ensures the liveness deadline caps the actual timed wait without resetting
/// or preserving the current cross-process backoff step.
#[test]
fn filesystem_wait_polling_liveness_cap_consumes_backoff() {
    let (selected, next_delay) = liveness_cap_consumes_backoff_for_test();
    assert_eq!(
        selected,
        Duration::from_millis(5),
        "the liveness deadline should cap the selected wait duration"
    );
    assert_eq!(
        next_delay,
        Duration::from_secs(1),
        "a liveness-capped timed wait should still consume one max-backoff step"
    );
}

/// Ensures backend reconfiguration fails closed while a memory-backend
/// automatic lock is active, preventing new acquisitions from ignoring the
/// in-flight mutating tool that still releases through the old backend.
#[test]
fn reconfigure_to_filesystem_rejects_active_memory_auto_lock() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let state_dir = tempdir.path().join("state");
    let manager = DirLockManager::default();
    let guard = manager
        .acquire_auto(
            "auto-a".into(),
            agent_id("agent-a"),
            vec![path("/repo")],
            || {},
        )
        .expect("memory automatic lock");

    let error = manager
        .configure(&filesystem_lock_config(&state_dir))
        .expect_err("active auto lock must block backend swap");
    assert!(error.contains("automatic directory lock"));
    drop(guard);
    manager
        .configure(&filesystem_lock_config(&state_dir))
        .expect("backend can switch after active auto drops");
}

/// Ensures backend reconfiguration fails closed while a filesystem-backend
/// automatic lock is active, preserving cross-instance protection until the
/// mutating tool's guard releases its persisted lock.
#[test]
fn reconfigure_from_filesystem_rejects_active_filesystem_auto_lock() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager = filesystem_lock_manager(tempdir.path());
    let guard = manager
        .acquire_auto(
            "auto-a".into(),
            agent_id("agent-a"),
            vec![path("/repo")],
            || {},
        )
        .expect("filesystem automatic lock");

    let error = manager
        .configure(&DirLockConfig {
            enable: true,
            ..DirLockConfig::default()
        })
        .expect_err("active filesystem auto lock must block backend swap");
    assert!(error.contains("filesystem automatic directory lock"));
    drop(guard);
    manager
        .configure(&DirLockConfig {
            enable: true,
            ..DirLockConfig::default()
        })
        .expect("backend can switch after active auto drops");
}

/// Ensures `backend = "filesystem"` remains inert while directory locking is
/// disabled, so merely naming the backend does not create or validate state
/// until `dir_lock.enable = true` opts the feature in.
#[test]
fn disabled_filesystem_backend_does_not_initialize_state_dir() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let state_dir = tempdir.path().join("locks");
    let manager = DirLockManager::default();
    manager
        .configure(&disabled_filesystem_lock_config(&state_dir))
        .expect("disabled filesystem backend should not initialize");
    assert!(
        !state_dir.exists(),
        "disabled filesystem backend should not create state"
    );
}

fn subprocess_helper_env() -> Option<(PathBuf, PathBuf, PathBuf, bool)> {
    let state_dir = std::env::var_os("TAU_DIR_LOCK_SUBPROCESS_STATE").map(PathBuf::from)?;
    let ready = std::env::var_os("TAU_DIR_LOCK_SUBPROCESS_READY").map(PathBuf::from)?;
    let release = std::env::var_os("TAU_DIR_LOCK_SUBPROCESS_RELEASE").map(PathBuf::from)?;
    let abort = std::env::var_os("TAU_DIR_LOCK_SUBPROCESS_ABORT").is_some();
    Some((state_dir, ready, release, abort))
}

/// Helper invoked as a separate test process by the subprocess filesystem
/// backend tests; ignored in normal test runs because it is only meaningful
/// when the parent supplies coordination paths through environment variables.
#[test]
#[ignore]
fn filesystem_subprocess_lock_holder_helper() {
    let Some((state_dir, ready, release, abort)) = subprocess_helper_env() else {
        return;
    };
    let manager = filesystem_lock_manager(&state_dir);
    manager
        .acquire_manual(
            "manual-child".into(),
            agent_id("agent-child"),
            path("/repo"),
            || {},
        )
        .expect("child manual lock");
    std::fs::write(&ready, b"ready").expect("write ready");
    if abort {
        std::process::abort();
    }
    let start = path_std_time::Instant::now();
    while !release.exists() {
        assert!(start.elapsed() < std::time::Duration::from_secs(120));
        std::thread::sleep(path_std_time::Duration::from_millis(5));
    }
}

fn spawn_lock_holder(
    state_dir: &Path,
    ready: &Path,
    release: &Path,
    abort: bool,
) -> std::process::Child {
    let current_exe = std::env::current_exe().expect("current test binary");
    let mut command = path_std_process::Command::new(current_exe);
    command
        .arg("--ignored")
        .arg("--exact")
        .arg("dir_lock::tests::filesystem_subprocess_lock_holder_helper")
        .env("TAU_DIR_LOCK_SUBPROCESS_STATE", state_dir)
        .env("TAU_DIR_LOCK_SUBPROCESS_READY", ready)
        .env("TAU_DIR_LOCK_SUBPROCESS_RELEASE", release);
    if abort {
        command.env("TAU_DIR_LOCK_SUBPROCESS_ABORT", "1");
    }
    command.spawn().expect("spawn lock holder")
}

/// Ensures the filesystem backend really coordinates across OS processes, not
/// only across multiple managers inside one Rust process.
#[test]
fn filesystem_backend_blocks_real_subprocess_until_exit() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let state_dir = tempdir.path().join("state");
    let ready = tempdir.path().join("ready");
    let release = tempdir.path().join("release");
    let mut child = spawn_lock_holder(&state_dir, &ready, &release, false);
    wait_until(|| ready.exists());

    let manager = filesystem_lock_manager(&state_dir);
    let (on_wait, waiting) = waiter_registration();
    let waiter = std::thread::spawn({
        let manager = manager.clone();
        move || {
            manager.acquire_manual_with_policy(
                "manual-parent".into(),
                agent_id("agent-parent"),
                path("/repo"),
                on_wait,
                LockWaitPolicy {
                    liveness_interval: Duration::from_millis(25),
                    abandoned_after: Duration::from_secs(60),
                },
            )
        }
    });
    let registered = waiting.recv_timeout(WAITER_REGISTRATION_TIMEOUT);
    std::fs::write(&release, b"release").expect("release child");
    let status = child.wait().expect("child exits");
    let result = waiter.join().expect("waiter");
    assert!(status.success(), "lock holder exited with {status}");
    assert_eq!(registered, Ok(()), "subprocess lease must block parent");
    result.expect("parent acquired");
}

/// Ensures an abnormal process exit releases the OS lease and lets a peer reap
/// the abandoned registry record before acquiring the same directory.
#[test]
fn filesystem_backend_reaps_abnormally_exited_subprocess() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let state_dir = tempdir.path().join("state");
    let ready = tempdir.path().join("ready");
    let release = tempdir.path().join("release");
    let mut child = spawn_lock_holder(&state_dir, &ready, &release, true);
    wait_until(|| ready.exists());
    let _ = child.wait().expect("child abort status");

    let manager = filesystem_lock_manager(&state_dir);
    manager
        .acquire_manual(
            "manual-parent".into(),
            agent_id("agent-parent"),
            path("/repo"),
            || panic!("dead subprocess should be reaped before waiting"),
        )
        .expect("parent acquired after reap");
}

/// Ensures uncertain lease-liveness errors fail closed: if a peer lease exists
/// but cannot be opened for liveness probing, the filesystem backend reports an
/// explicit backend error instead of reaping the peer, even on a request that
/// would not conflict with its lock.
#[cfg(unix)]
#[test]
fn filesystem_backend_preserves_peer_record_on_lease_open_error() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let state_dir = tempdir.path().join("state");
    let peer = filesystem_lock_manager(&state_dir);
    let requester = filesystem_lock_manager(&state_dir);
    peer.acquire_manual(
        "manual-peer".into(),
        agent_id("agent-peer"),
        path("/unrelated"),
        || {},
    )
    .expect("peer acquires unrelated lock");
    let instances_dir = state_dir.join("instances");
    let backup = state_dir.join("instances-backup");
    std::fs::rename(&instances_dir, &backup).expect("move instances directory aside");
    // A regular file forces ENOTDIR even for a privileged test runner.
    path_std_fs::File::create(&instances_dir).expect("replace instances directory with a file");
    let result = requester.acquire_manual(
        "manual-requester".into(),
        agent_id("agent-requester"),
        path("/repo"),
        || {},
    );
    std::fs::remove_file(&instances_dir).expect("remove placeholder file");
    std::fs::rename(&backup, &instances_dir).expect("restore instances directory");
    assert!(
        matches!(&result, Err(ManualLockAcquireError::Backend(message))
            if message.contains("while checking liveness")),
        "expected a lease-liveness error, got {result:?}"
    );
    assert_eq!(peer.shutdown(), (1, 0), "peer's manual lock must survive");
}

/// Ensures backend-error exits after a filesystem waiter has been persisted
/// remove that waiter best-effort, so the live owning instance does not leave a
/// stale FIFO entry that blocks unrelated later acquisitions.
#[cfg(unix)]
#[test]
fn filesystem_backend_error_after_enqueue_cleans_up_waiter() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager_a = filesystem_lock_manager(tempdir.path());
    let manager_b = filesystem_lock_manager(tempdir.path());
    manager_a
        .acquire_manual("manual-a".into(), agent_id("agent-a"), path("/repo"), || {})
        .expect("blocking manual lock");

    let waiter = std::thread::spawn({
        let manager_b = manager_b.clone();
        move || {
            manager_b.acquire_manual_with_policy(
                "manual-b".into(),
                agent_id("agent-b"),
                path("/repo"),
                || {},
                LockWaitPolicy {
                    liveness_interval: Duration::from_millis(25),
                    abandoned_after: Duration::from_secs(60),
                },
            )
        }
    });
    wait_until(|| registry_waiter_count(tempdir.path()).expect("registry") == 1);

    set_fail_reap_for_test(Some(tempdir.path().to_path_buf()));
    assert!(matches!(
        waiter.join().expect("waiter"),
        Err(ManualLockAcquireError::Backend(_))
    ));
    set_fail_reap_for_test(None);
    assert_eq!(
        registry_waiter_count(tempdir.path()).expect("registry"),
        0,
        "backend-error cleanup should remove the failed call's waiter"
    );

    let manager_c = filesystem_lock_manager(tempdir.path());
    manager_c
        .acquire_manual(
            "manual-c".into(),
            agent_id("agent-c"),
            path("/other"),
            || panic!("unrelated later acquisition must not wait behind a stale waiter"),
        )
        .expect("unrelated later acquisition must not be FIFO-blocked by stale waiter");
}

#[test]
fn filesystem_removed_waiter_beats_same_owner_duplicate() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let manager = filesystem_lock_manager(tempdir.path());
    manager
        .acquire_manual("hold".into(), agent_id("holder"), path("/repo"), || {})
        .expect("hold");
    let (queued, ready) = path_std_sync::mpsc::channel();
    let first = std::thread::spawn({
        let manager = manager.clone();
        move || {
            manager.acquire_manual("first".into(), agent_id("owner"), path("/repo"), || {
                queued.send(()).expect("queued")
            })
        }
    });
    ready
        .recv_timeout(Duration::from_secs(5))
        .expect("first queued");
    let result = manager.acquire_manual("second".into(), agent_id("owner"), path("/repo"), || {
        manager
            .unlock_manual(&agent_id("holder"), Path::new("/repo"))
            .expect("unlock");
        first.join().expect("worker").expect("first granted");
        assert!(manager.cancel_waiting_call(&"second".into()));
    });
    assert!(matches!(result, Err(ManualLockAcquireError::Cancelled)));
}

/// Ensures a queued filesystem automatic waiter cannot become an invisible old
/// backend lock while a backend reconfiguration is paused after its active-lock
/// check. The waiter must re-enter the backend admission gate before granting;
/// if the configure wins, old-backend shutdown cancels the queued waiter.
#[test]
fn filesystem_queued_auto_grant_serializes_with_backend_reconfigure() {
    queued_grant_serializes_with_backend_reconfigure(true, false);
}

/// A queued memory grant must not slip past the active-lock check either.
#[test]
fn memory_queued_grant_serializes_with_backend_reconfigure() {
    queued_grant_serializes_with_backend_reconfigure(false, false);
    queued_grant_serializes_with_backend_reconfigure(false, true);
}

fn queued_grant_serializes_with_backend_reconfigure(from_filesystem: bool, manual: bool) {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let (manager, config) = if from_filesystem {
        (
            filesystem_lock_manager(tempdir.path()),
            DirLockConfig {
                enable: true,
                ..Default::default()
            },
        )
    } else {
        (
            DirLockManager::default(),
            filesystem_lock_config(&tempdir.path().join("locks")),
        )
    };
    manager
        .acquire_manual(
            "manual-blocker".into(),
            agent_id("agent-blocker"),
            path("/repo"),
            || {},
        )
        .expect("blocking manual lock");

    let (queued, queued_rx) = path_std_sync::mpsc::channel();
    let timeout = Duration::from_secs(5);
    let waiter = std::thread::spawn({
        let manager = manager.clone();
        move || {
            let on_wait = || queued.send(()).expect("queue observer");
            if manual {
                assert!(matches!(
                    manager.acquire_manual(
                        "manual-waiter".into(),
                        agent_id("agent-waiter"),
                        path("/repo"),
                        on_wait
                    ),
                    Err(ManualLockAcquireError::Cancelled)
                ));
            } else {
                assert!(matches!(
                    manager.acquire_auto(
                        "auto-waiter".into(),
                        agent_id("agent-waiter"),
                        vec![path("/repo")],
                        on_wait,
                    ),
                    Err(LockAcquireError::Cancelled)
                ));
            }
        }
    });
    queued_rx.recv_timeout(timeout).expect("queued");

    let (reached, reached_rx) = path_std_sync::mpsc::channel();
    let (resume_tx, resume) = path_std_sync::mpsc::channel();
    *manager.inner.configure_pause.lock().expect("test hook") =
        Some(LockPauseForTest { reached, resume });
    let configure = std::thread::spawn({
        let manager = manager.clone();
        move || manager.configure(&config)
    });
    reached_rx.recv_timeout(timeout).expect("active check");
    let (attempt, attempt_rx) = path_std_sync::mpsc::channel();
    *manager.inner.observe_admission.lock().expect("test hook") = Some(attempt);
    manager
        .unlock_manual(&agent_id("agent-blocker"), Path::new("/repo"))
        .expect("release blocker");
    attempt_rx
        .recv_timeout(timeout)
        .expect("waiter returning to gate");
    assert!(
        !waiter.is_finished(),
        "queued waiter must block on backend admission while configure is paused"
    );

    resume_tx.send(()).expect("resume configure");
    configure.join().expect("configure").expect("configure");
    waiter.join().expect("waiter");

    assert!(
        manager
            .inner
            .state
            .lock()
            .expect("lock state")
            .automatic
            .is_empty()
    );
    assert_eq!(manager.fs_backend().is_some(), !from_filesystem);
    let guard = manager
        .acquire_auto(
            "auto-new".into(),
            agent_id("agent-new"),
            vec![path("/repo")],
            || {},
        )
        .expect("new backend auto lock");
    drop(guard);
}

/// Losing coverage for Z prevents same-owner reentry against the active X+Z
/// guard. Change the remaining coverage while a second call is queued.
#[test]
fn queued_auto_revalidates_coverage_and_cancellation() {
    #[derive(Clone, Copy, Debug)]
    enum Change {
        Keep,
        Unlock,
        ReleaseOwner,
        Disable,
        Shutdown,
        Partial,
    }
    for filesystem in [false, true] {
        for change in [
            Change::Keep,
            Change::Unlock,
            Change::ReleaseOwner,
            Change::Disable,
            Change::Shutdown,
            Change::Partial,
        ] {
            let tempdir = tempfile::tempdir().expect("tempdir");
            let manager = if filesystem {
                filesystem_lock_manager(tempdir.path())
            } else {
                DirLockManager::default()
            };
            let owner = agent_id("owner");
            for dir in ["/x", "/y", "/z"] {
                manager
                    .acquire_manual(dir.into(), owner.clone(), path(dir), || {
                        panic!("unexpected blocker")
                    })
                    .expect("manual lock");
            }
            let active = manager
                .acquire_auto(
                    "first".into(),
                    owner.clone(),
                    vec![path("/x"), path("/z")],
                    || panic!("fully covered"),
                )
                .expect("first guard");
            manager
                .unlock_manual(&owner, Path::new("/z"))
                .expect("unlock z");
            let mut waited = false;
            let on_wait = || {
                waited = true;
                match change {
                    Change::Keep => {}
                    Change::Unlock => manager
                        .unlock_manual(&owner, Path::new("/x"))
                        .expect("unlock x"),
                    Change::ReleaseOwner => {
                        manager.release_agent(&owner);
                    }
                    Change::Disable => {
                        manager.disable();
                    }
                    Change::Shutdown => {
                        manager.shutdown();
                    }
                    Change::Partial => manager
                        .unlock_manual(&owner, Path::new("/y"))
                        .expect("unlock y"),
                }
                drop(active);
            };
            let result = if matches!(change, Change::Partial) {
                manager.acquire_auto(
                    "patch".into(),
                    owner.clone(),
                    vec![path("/x"), path("/y")],
                    on_wait,
                )
            } else {
                manager.acquire_auto_if_manual_covers(
                    "shell".into(),
                    owner.clone(),
                    vec![path("/x")],
                    on_wait,
                )
            };
            assert!(waited, "{change:?}, filesystem={filesystem}");
            let remaining = if filesystem {
                registry_waiter_count(tempdir.path()).expect("registry")
            } else {
                manager
                    .inner
                    .state
                    .lock()
                    .expect("lock state")
                    .waiters
                    .len()
            };
            assert_eq!(remaining, 0, "{change:?}, filesystem={filesystem}");
            match change {
                Change::Keep => drop(result.expect("still covered")),
                Change::Unlock => assert_eq!(
                    result.expect_err("unexpected queued grant"),
                    LockAcquireError::NotCovered
                ),
                Change::ReleaseOwner | Change::Disable | Change::Shutdown => {
                    assert_eq!(
                        result.expect_err("unexpected queued grant"),
                        LockAcquireError::Cancelled
                    )
                }
                Change::Partial => {
                    assert_eq!(
                        result.expect_err("unexpected queued grant"),
                        LockAcquireError::SelfConflict {
                            held_dir: path("/x"),
                            uncovered_dir: path("/y")
                        }
                    );
                    manager
                        .unlock_manual(&owner, Path::new("/x"))
                        .expect("unlock x");
                    manager
                        .acquire_manual("next".into(), agent_id("other"), path("/x"), || {
                            panic!("orphan waiter")
                        })
                        .expect("next lock");
                }
            }
        }
    }
}
