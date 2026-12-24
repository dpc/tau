use tau_proto::Event;

use super::*;
use crate::openai_tests::cache_refresh_admission_tests::{reply as secret, with_runtime};
use crate::openai_tests::{input_event, prompt};

type State = ProviderRuntime<fn(Option<&ProviderName>) -> BuiltinProviderProfiles>;

fn request_credentials(state: &mut State, handle: &ClientHandle) -> tau_proto::ExtensionDataResult {
    state.images.tools = images();
    state
        .images
        .tools
        .declarations
        .insert(started().tool_name, Some(prompt().model.provider));
    state.images.tools.executor = |_, _, _, _, _, _| Err(GenerationError::Quota);
    state.start_image_call(started(), handle).expect("start");
    reply(state, Ok(BlobValue::Done), handle);
    let Phase::Credentials { request_id, .. } = &state.images.tools.calls[&started().call_id].phase
    else {
        panic!("waiting for Secret")
    };
    secret(request_id.clone(), false)
}

#[test]
fn image_cancel_does_not_wait_for_secret() {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let frames = with_runtime(|runtime| {
            let handle = runtime.handle();
            let state = runtime.state_mut();
            let held = request_credentials(state, &handle);
            state
                .handle_event(
                    Event::ToolCancelRequest(tau_proto::ToolCancelRequest {
                        target_call_id: started().call_id,
                    }),
                    &handle,
                )
                .expect("cancel");
            assert!(state.images.tools.calls.is_empty());
            state.route_credential_result(held, &handle).expect("late");
            assert!(state.images.tools.workers.is_empty());
        });
        tx.send(frames).expect("notify");
    });
    let frames = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("cancel before Secret reply");
    assert_eq!(
        frames
            .iter()
            .filter(|frame| matches!(input_event(frame), Some(Event::ToolCancelledReported(_))))
            .count(),
        1
    );
    assert_no_late_effects(&frames);
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(input_event(frame), Some(Event::ToolErrorReported(_))))
    );
}

fn begin(state: &mut State, handle: &ClientHandle, id: ToolCallId) -> BlobRequestId {
    let mut image = call(Phase::Generating);
    image.started.call_id = id.clone();
    state.images.tools.calls.insert(id.clone(), image);
    state
        .images
        .tools
        .generated(id.clone(), Ok(input_png()), handle)
        .expect("generated");
    state
        .images
        .tools
        .requests
        .iter()
        .find(|(_, owner)| **owner == id)
        .expect("Begin")
        .0
        .clone()
}

fn upload() -> BlobValue {
    BlobValue::Upload {
        upload: "pending-upload".parse().expect("upload"),
    }
}

#[test]
fn image_late_begin_aborts_once() {
    for timeout in [false, true] {
        let frames = with_handle(|handle| {
            let mut state = crate::tests::observation_test_runtime();
            let request_id = begin(&mut state, handle, started().call_id);
            if timeout {
                state
                    .images
                    .tools
                    .timeout(&started().call_id, handle)
                    .expect("timeout");
            } else {
                state
                    .images
                    .tools
                    .cancel(&started().call_id, handle)
                    .expect("cancel");
            }
            let late = BlobResult {
                request_id,
                result: Ok(upload()),
            };
            for _ in 0..2 {
                state
                    .handle_image_blob_result(late.clone(), handle)
                    .expect("late");
            }
        });
        let ops = frames
            .iter()
            .filter_map(|frame| match frame {
                HarnessInputMessage::BlobRequest(request) => Some(&request.op),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            matches!(ops.as_slice(), [BlobOp::Begin { .. }, BlobOp::Abort { upload }] if upload.as_str() == "pending-upload")
        );
        assert_eq!(frames.iter().filter_map(input_event).count(), 1);
    }
}

fn assert_no_late_effects(frames: &[HarnessInputMessage]) {
    assert_eq!(
        frames
            .iter()
            .filter(|frame| matches!(input_event(frame), Some(Event::ProviderModelsDeclared(_))))
            .count(),
        1,
        "only startup"
    );
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(input_event(frame), Some(Event::ToolResultReported(_))))
    );
}

#[test]
fn image_secret_loses_authority_on_shutdown_disconnect_or_timeout() {
    enum End {
        Shutdown,
        Disconnect,
        Timeout,
        Expired,
    }
    for end in [End::Shutdown, End::Disconnect, End::Timeout, End::Expired] {
        let frames = with_runtime(|runtime| {
            let handle = runtime.handle();
            let state = runtime.state_mut();
            let held = request_credentials(state, &handle);
            match end {
                End::Shutdown => state.handle_session_shutdown(&handle).expect("shutdown"),
                End::Disconnect => state.begin_input_shutdown(),
                End::Timeout => {
                    state
                        .worker_tx
                        .send(WorkerMessage::ImageTimedOut {
                            call_id: started().call_id,
                        })
                        .expect("timeout");
                    state
                        .drain_workers_and_start_prompts(&handle)
                        .expect("drain");
                }
                End::Expired => expire(state),
            }
            state.route_credential_result(held, &handle).expect("late");
            assert!(state.images.tools.calls.is_empty());
            assert!(state.images.tools.workers.is_empty());
        });
        assert_no_late_effects(&frames);
        assert_eq!(
            frames
                .iter()
                .filter(|frame| matches!(
                    input_event(frame),
                    Some(Event::ToolErrorReported(_) | Event::ToolCancelledReported(_))
                ))
                .count(),
            usize::from(!matches!(end, End::Disconnect))
        );
    }
}

#[test]
fn image_secret_requires_current_valid_generation() {
    enum Read {
        Current,
        Malformed,
        Unavailable,
        Identical,
        Rotated,
    }
    for read in [
        Read::Current,
        Read::Malformed,
        Read::Unavailable,
        Read::Identical,
        Read::Rotated,
    ] {
        let frames = with_runtime(|runtime| {
            let handle = runtime.handle();
            let state = runtime.state_mut();
            let mut held = request_credentials(state, &handle);
            let provider = prompt().model.provider;
            match read {
                Read::Malformed => {
                    held.result = tau_proto::ExtensionDataResultPayload::Ok {
                        value: tau_proto::ExtensionDataValue::ReadFile {
                            contents: b"bad".to_vec(),
                        },
                    }
                }
                Read::Unavailable => {
                    held.result = tau_proto::ExtensionDataResultPayload::Error {
                        kind: tau_proto::ExtensionDataErrorKind::NotFound,
                        message: String::new(),
                    }
                }
                Read::Identical | Read::Rotated => {
                    let mut profiles = (state.load_prompt_profiles)(Some(&provider));
                    let payload = if matches!(read, Read::Rotated) {
                        secret(String::new(), true).result
                    } else {
                        held.result.clone()
                    };
                    let observations = crate::hydrate_selected_reply(&mut profiles, payload);
                    state
                        .images
                        .tools
                        .supersede_credentials(Some(&provider), &observations);
                    let seq = state.declared.issue_read();
                    state
                        .publish_selected_models_if_changed(
                            seq,
                            &provider,
                            &profiles,
                            observations,
                            &handle,
                        )
                        .expect("newer read");
                }
                Read::Current => {}
            }
            let prior = state.declared.credential_observations.clone();
            for _ in 0..2 {
                state
                    .route_credential_result(held.clone(), &handle)
                    .expect("Secret");
            }
            if matches!(read, Read::Identical | Read::Rotated) {
                assert!(state.declared.credential_observations == prior);
            }
            let dispatch = matches!(read, Read::Current | Read::Identical);
            assert_eq!(state.images.tools.workers.len(), usize::from(dispatch));
            if dispatch {
                assert!(matches!(
                    state
                        .worker_rx
                        .recv_timeout(Duration::from_secs(3))
                        .expect("worker"),
                    WorkerMessage::ImageGenerated {
                        result: Err(GenerationError::Quota),
                        ..
                    }
                ));
            }
        });
        let errors = frames
            .iter()
            .filter(|frame| matches!(input_event(frame), Some(Event::ToolErrorReported(_))))
            .count();
        assert_eq!(
            errors,
            usize::from(!matches!(read, Read::Current | Read::Identical))
        );
    }
}

fn expire(state: &mut State) {
    state
        .images
        .tools
        .calls
        .get_mut(&started().call_id)
        .expect("live")
        .deadline_at = Instant::now();
}

#[test]
fn image_deadline_beats_blob_and_worker_replies_before_timer_delivery() {
    enum Stage {
        Open,
        Generated,
        Begin,
        Finalize,
    }
    for stage in [Stage::Open, Stage::Generated, Stage::Begin, Stage::Finalize] {
        let frames = with_transport(|handle, waker| {
            let mut state = input_runtime(waker);
            let late = match stage {
                Stage::Open => {
                    state
                        .start_image_call(attached(started(), &[input_png()]), handle)
                        .expect("start");
                    reply(&mut state, Ok(BlobValue::Done), handle);
                    BlobValue::Opened {
                        read: "pending-read".parse().expect("read"),
                        descriptor: descriptor(&input_png()),
                    }
                }
                Stage::Generated => {
                    state
                        .images
                        .tools
                        .calls
                        .insert(started().call_id, call(Phase::Generating));
                    expire(&mut state);
                    state
                        .images
                        .tools
                        .generated(started().call_id, Ok(input_png()), handle)
                        .expect("late");
                    return;
                }
                Stage::Begin => {
                    begin(&mut state, handle, started().call_id);
                    upload()
                }
                Stage::Finalize => {
                    begin(&mut state, handle, started().call_id);
                    reply(&mut state, Ok(upload()), handle);
                    reply(
                        &mut state,
                        Ok(BlobValue::Written {
                            next_offset: input_png().len() as u64,
                        }),
                        handle,
                    );
                    BlobValue::Descriptor(descriptor(&input_png()))
                }
            };
            expire(&mut state);
            reply(&mut state, Ok(late), handle);
            assert!(state.images.tools.calls.is_empty());
        });
        let last = frames.iter().rev().find_map(|frame| match frame {
            HarnessInputMessage::BlobRequest(request) => Some(&request.op),
            _ => None,
        });
        match stage {
            Stage::Open => assert!(matches!(last, Some(BlobOp::Close { .. }))),
            Stage::Generated => assert!(last.is_none()),
            Stage::Begin | Stage::Finalize => assert!(matches!(last, Some(BlobOp::Abort { .. }))),
        }
        assert_eq!(
            frames
                .iter()
                .filter(|frame| matches!(input_event(frame), Some(Event::ToolErrorReported(_))))
                .count(),
            1
        );
        assert!(
            !frames
                .iter()
                .any(|frame| matches!(input_event(frame), Some(Event::ToolResultReported(_))))
        );
    }
}

#[test]
fn image_pending_begin_charges_one_slot_until_late_reply() {
    with_transport(|handle, waker| {
        let mut state = input_runtime(waker);
        let mut pending = Vec::new();
        for i in 0..MAX_CALLS {
            let id = ToolCallId::new(format!("upload-{i}"));
            pending.push(begin(&mut state, handle, id.clone()));
            state.start_image_call(started(), handle).expect("probe");
            assert_eq!(
                state.images.tools.calls.contains_key(&started().call_id),
                i + 1 < MAX_CALLS
            );
            state
                .images
                .tools
                .cancel(&started().call_id, handle)
                .expect("remove probe");
            state
                .images
                .tools
                .cancel(&id, handle)
                .expect("cancel Begin");
        }
        state.start_image_call(started(), handle).expect("busy");
        assert!(state.images.tools.calls.is_empty());
        for result in [Ok(upload()), Err(BlobError::Busy)] {
            state
                .handle_image_blob_result(
                    BlobResult {
                        request_id: pending.pop().expect("pending"),
                        result,
                    },
                    handle,
                )
                .expect("late");
            let mut probe = started();
            probe.call_id = ToolCallId::new(format!("new-{}", pending.len()));
            state
                .start_image_call(probe.clone(), handle)
                .expect("restored");
            assert!(state.images.tools.calls.contains_key(&probe.call_id));
        }
        state.images.tools.abandon_all();
        assert!(state.images.tools.allocations.is_empty());
    });
}

/// A queued prompt must not republish its older credential after synchronous
/// hydration read past both outstanding replies on the same connection.
#[test]
fn image_sync_rotation_survives_older_prompt_publication() {
    let frames = with_runtime(|runtime| {
        let handle = runtime.handle();
        let state = runtime.state_mut();
        let provider = prompt().model.provider;
        state
            .prepare_provider_attempt(crate::tests::test_preparation(&prompt(), "old-prompt"))
            .expect("prepare");
        let request_id = state
            .credential_admission
            .admissions
            .front()
            .expect("prompt")
            .request_id
            .clone()
            .expect("read");
        let held = request_credentials(state, &handle);
        let mut profiles = (state.load_prompt_profiles)(Some(&provider));
        let observations =
            crate::hydrate_selected_reply(&mut profiles, secret(String::new(), true).result);
        state
            .images
            .tools
            .supersede_credentials(Some(&provider), &observations);
        let seq = state.declared.issue_read();
        state
            .publish_selected_models_if_changed(seq, &provider, &profiles, observations, &handle)
            .expect("newer sync read");
        let current = state.declared.credential_observations.clone();
        state
            .route_credential_result(
                tau_proto::ExtensionDataResult {
                    request_id,
                    result: held.result.clone(),
                },
                &handle,
            )
            .expect("older prompt");
        state
            .drain_workers_and_start_prompts(&handle)
            .expect("prompt publication");
        assert_eq!(state.declared.credential_observations, current);
        state
            .route_credential_result(held, &handle)
            .expect("older image");
        assert!(state.images.tools.workers.is_empty());
    });
    assert_eq!(
        frames
            .iter()
            .filter(|frame| matches!(input_event(frame), Some(Event::ToolErrorReported(_))))
            .count(),
        1
    );
}

#[test]
fn parked_prompt_cannot_undo_newer_image_login() {
    let frames = with_runtime(|runtime| {
        let handle = runtime.handle();
        let state = runtime.state_mut();
        state
            .prepare_provider_attempt(crate::tests::test_preparation(&prompt(), "head"))
            .expect("head");
        let mut parked = prompt();
        parked.agent_prompt_id = "parked".parse().expect("id");
        state
            .prepare_provider_attempt(crate::tests::test_preparation(&parked, "parked"))
            .expect("prepare");
        let request_id = state
            .credential_admission
            .admissions
            .back()
            .expect("parked")
            .request_id
            .clone()
            .expect("read");
        state
            .route_credential_result(
                tau_proto::ExtensionDataResult {
                    request_id,
                    result: tau_proto::ExtensionDataResultPayload::Error {
                        kind: tau_proto::ExtensionDataErrorKind::NotFound,
                        message: String::new(),
                    },
                },
                &handle,
            )
            .expect("missing");
        state.drain_prompt_admissions(&handle).expect("park");
        let image = request_credentials(state, &handle);
        state
            .route_credential_result(image, &handle)
            .expect("image");
        let prior = state.declared.credential_observations.clone();
        state.release_provider_attempt("head");
        state.drain_prompt_admissions(&handle).expect("admit");
        assert_eq!(state.declared.credential_observations, prior);
        assert!(!state.declared.models.as_ref().expect("models").is_empty());
    });
    assert_eq!(
        frames
            .iter()
            .filter(|f| matches!(input_event(f), Some(Event::ProviderModelsDeclared(_))))
            .count(),
        2
    );
    assert!(frames.iter().any(|f|matches!(input_event(f),Some(Event::ProviderAttemptAdmissionReported(report)) if report.admission_id=="parked" && report.stage==tau_proto::ProviderAttemptAdmissionStage::Prepared)));
}

/// A due Finalize must survive inter-frame worker drains without bypassing
/// cancellation, and the absolute cutoff wins even before timer delivery.
#[test]
fn image_parked_finalize_yields_to_cancel_and_timeout() {
    for timeout in [false, true] {
        let frames = with_runtime(|runtime| {
            let handle = runtime.handle();
            let state = runtime.state_mut();
            let mut upload = BlobUpload::new(b"original".to_vec()).expect("upload");
            upload.accept(self::upload()).expect("begin");
            upload
                .accept(BlobValue::Written { next_offset: 8 })
                .expect("write");
            let mut parked = call(Phase::Uploading(upload));
            assert!(
                parked
                    .retry
                    .schedule(Instant::now() - Duration::from_secs(1))
            );
            state.images.tools.calls.insert(started().call_id, parked);
            if timeout {
                expire(state);
            } else {
                state
                    .drain_workers_and_start_prompts(&handle)
                    .expect("inter-frame drain");
                state
                    .handle_event(
                        Event::ToolCancelRequest(tau_proto::ToolCancelRequest {
                            target_call_id: started().call_id,
                        }),
                        &handle,
                    )
                    .expect("cancel");
            }
            state
                .images
                .tools
                .retry_due(Instant::now(), &handle)
                .expect("idle");
            assert!(state.images.tools.calls.is_empty());
        });
        let ops: Vec<_> = frames
            .iter()
            .filter_map(|frame| match frame {
                HarnessInputMessage::BlobRequest(request) => Some(&request.op),
                _ => None,
            })
            .collect();
        assert!(matches!(ops.as_slice(), [BlobOp::Abort { .. }]));
    }
}
