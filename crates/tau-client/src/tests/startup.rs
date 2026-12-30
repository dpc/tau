use super::*;

fn subscription(prefix: String) -> HarnessInputMessage {
    HarnessInputMessage::Subscribe(tau_proto::Subscribe {
        historical_selectors: vec![],
        live_selectors: vec![EventSelector::Prefix(prefix)],
    })
}

struct ConfigureOutput {
    /// Reject after sending a notice and buffering a declaration.
    reject: bool,
}

impl TauExtension for ConfigureOutput {
    type State = ClientHandle;

    fn name(&self) -> &'static str {
        "configure-output"
    }

    fn register(self, builder: &mut ExtensionBuilder<Self::State>) {
        builder.subscribe_empty().configure_raw(move |cx| {
            cx.state.request_notice("checking", NoticeLevel::Info)?;
            cx.state.send(subscription("configured.".into()))?;
            if self.reject {
                return Err(ClientError::handler("rejected"));
            }
            Ok(())
        });
    }
}

#[test]
fn factory_handle_on_dispatch_thread_preserves_startup_order() {
    use HarnessInputMessage::*;
    for reject in [false, true] {
        let writer = SharedWriter::default();
        let result = TauExtensionRunner::new(ConfigureOutput { reject })
            .start_manual_loop_with_state(
                Cursor::new(encode_output_messages(&[])),
                writer.clone(),
                |handle| handle,
            );
        if reject {
            assert!(matches!(result, Err(ClientError::InitialConfigureRejected)));
            assert!(matches!(
                frames_from_writer(&writer).as_slice(),
                [Hello(_), ExtensionNoticeRequest(_), ConfigError(_)]
            ));
        } else {
            result.expect("startup").finish().expect("finish");
            assert!(matches!(frames_from_writer(&writer).as_slice(),
                [Hello(_), ExtensionNoticeRequest(_), Subscribe(first), Subscribe(second), Ready(_)]
                if first.live_selectors.is_empty() && second.live_selectors == [EventSelector::Prefix("configured.".into())]));
        }
    }
}

#[test]
fn factory_worker_stays_gated_during_configure() {
    struct WorkerExtension;

    impl TauExtension for WorkerExtension {
        type State = (mpsc::Sender<()>, mpsc::Receiver<[ClientResult; 2]>);

        fn name(&self) -> &'static str {
            "worker"
        }

        fn register(self, builder: &mut ExtensionBuilder<Self::State>) {
            builder.configure_raw(|cx| {
                cx.state.0.send(()).expect("start worker");
                for result in cx.state.1.recv().expect("worker sends") {
                    assert_eq!(
                        result.expect_err("pre-Ready").to_string(),
                        "client output is unavailable before startup Ready"
                    );
                }
                Ok(())
            });
        }
    }

    let writer = SharedWriter::default();
    let runtime = TauExtensionRunner::new(WorkerExtension)
        .start_manual_loop_with_state(
            Cursor::new(encode_output_messages(&[])),
            writer.clone(),
            |handle| {
                let (go, requests) = mpsc::channel();
                let (done, results) = mpsc::channel();
                std::thread::spawn(move || {
                    for () in requests {
                        done.send([
                            handle.request_notice("worker", NoticeLevel::Info),
                            handle.send(subscription("worker.".into())),
                        ])
                        .expect("send results");
                    }
                });
                (go, results)
            },
        )
        .expect("startup");
    runtime.state().0.send(()).expect("resume worker");
    for result in runtime.state().1.recv().expect("post-Ready sends") {
        result.expect("worker output after Ready");
    }
    runtime.finish().expect("finish");
    assert!(matches!(
        frames_from_writer(&writer).as_slice(),
        [
            HarnessInputMessage::Hello(_),
            HarnessInputMessage::Ready(_),
            HarnessInputMessage::ExtensionNoticeRequest(_),
            HarnessInputMessage::Subscribe(_)
        ]
    ));
}

#[test]
fn configure_can_read_through_factory_extension_data_client() {
    struct Storage;
    impl TauExtension for Storage {
        type State = ExtensionDataClient;
        fn name(&self) -> &'static str {
            "storage"
        }
        fn register(self, builder: &mut ExtensionBuilder<Self::State>) {
            builder.configure_raw(|cx| {
                let value = cx.state.request(
                    tau_proto::ExtensionDataScope::User,
                    tau_proto::ExtensionDataRequestOp::ReadFile {
                        path: tau_proto::ExtensionDataPath::new("config"),
                    },
                ).expect("Configure read");
                assert!(matches!(value, tau_proto::ExtensionDataValue::ReadFile { contents } if contents == b"config bytes"));
                Ok(())
            });
        }
    }

    let (reader, stream) = UnixStream::pair().expect("stream pair");
    write_initial_configure(&stream);
    let writer = SharedWriter::default();
    let responder = spawn_extension_data_responder(
        writer.clone(),
        stream,
        tau_proto::ExtensionDataResultPayload::Ok {
            value: tau_proto::ExtensionDataValue::ReadFile {
                contents: b"config bytes".to_vec(),
            },
        },
    );
    TauExtensionRunner::new(Storage)
        .start_manual_loop_with_extension_data_state(reader, writer.clone(), |_, data| data)
        .expect("startup")
        .finish()
        .expect("finish");
    responder.join().expect("responder");
    assert!(matches!(
        frames_from_writer(&writer).as_slice(),
        [
            HarnessInputMessage::Hello(_),
            HarnessInputMessage::ExtensionDataRequest(_),
            HarnessInputMessage::Ready(_)
        ]
    ));
}

#[derive(Clone, Copy)]
enum Failure {
    Observer,
    Flush,
}

impl TauExtension for Failure {
    type State = ();

    fn name(&self) -> &'static str {
        "startup-failure"
    }

    fn register(self, builder: &mut ExtensionBuilder<Self::State>) {
        let mut first = true;
        builder.on_output_message(move |message, _, handle| {
            if !first || !matches!(message, HarnessOutputMessage::Configure(_)) {
                return Ok(());
            }
            first = false;
            match self {
                Self::Observer => {
                    handle.send(subscription("stale.".into()))?;
                    Err(ClientError::handler("fatal observer"))
                }
                Self::Flush => {
                    handle
                        .send(subscription("x".repeat(8 * 1024 * 1024)))
                        .expect("buffer before flush");
                    handle.send(subscription("stale-tail.".into()))?;
                    Ok(())
                }
            }
        });
    }
}

#[test]
fn fatal_manual_observer_closes_writer_despite_retained_handle() {
    let written = SharedWriter::default();
    let (dropped, signal) = mpsc::channel();
    let writer = DropSignalWriter {
        dropped,
        written: written.clone(),
    };
    let mut retained = None;
    let result = TauExtensionRunner::new(Failure::Observer).start_manual_loop_with_state(
        Cursor::new(encode_output_messages(&[])),
        writer,
        |handle| retained = Some(handle),
    );
    let handle = retained.expect("factory clone");
    assert!(matches!(result, Err(ClientError::Handler(message)) if message == "fatal observer"));
    signal.try_recv().expect("writer dropped before return");
    assert!(matches!(
        handle.emit_detached(outbound_event("late")),
        Err(ClientError::WriterClosed)
    ));
    assert!(matches!(
        frames_from_writer(&written).as_slice(),
        [HarnessInputMessage::Hello(_)]
    ));
}

#[test]
fn failed_deferred_startup_cannot_retry_initial_configure() {
    for failure in [Failure::Observer, Failure::Flush] {
        let writer = SharedWriter::default();
        let mut runtime = TauExtensionRunner::new(failure)
            .start_manual_loop_deferred_startup(
                Cursor::new(encode_output_messages(&[
                    configure_message(),
                    configure_message(),
                ])),
                writer.clone(),
                (),
            )
            .expect("startup");
        let ManualRuntimeInput::Message(first) = runtime.recv().expect("receive") else {
            panic!("missing Configure")
        };
        let error = runtime.dispatch_one(first).expect_err("initial failure");
        match failure {
            Failure::Observer => assert_eq!(error.to_string(), "fatal observer"),
            Failure::Flush => assert!(matches!(error, ClientError::Overloaded)),
        }
        runtime
            .handle()
            .flush_configure_outputs()
            .expect("no stale output");
        let ManualRuntimeInput::Message(second) = runtime.recv().expect("receive") else {
            panic!("missing second Configure")
        };
        runtime.dispatch_one(second).expect("ordinary dispatch");
        assert!(
            runtime
                .startup_subscribe([EventSelector::Prefix("later.".into())])
                .is_err()
        );
        assert!(runtime.startup_ready(None).is_err());
        runtime.finish().expect("finish");
        assert!(matches!(
            frames_from_writer(&writer).as_slice(),
            [HarnessInputMessage::Hello(_)]
        ));
    }
}

#[test]
fn oversized_config_error_preserves_ready_and_detached_order() {
    for detached in [false, true] {
        let writer = SharedWriter::default();
        let written = writer.clone();
        let (sender, receiver) = crate::writer_thread::writer_channel();
        let handle = ClientHandle::new(sender);
        let thread = std::thread::spawn(move || crate::writer_thread::run_writer(writer, receiver));
        handle
            .emit_detached(outbound_event("held"))
            .expect("queued");
        let error = HarnessInputMessage::ConfigError(tau_proto::ConfigError {
            message: "x".repeat(8 * 1024 * 1024),
        });
        let result = if detached {
            handle.send_detached(error)
        } else {
            handle.send(error)
        };
        assert!(matches!(result, Err(ClientError::Overloaded)));
        assert!(!handle.startup_rejected());
        handle.send_ready(None).expect("Ready");
        handle.shutdown().expect("shutdown");
        thread.join().expect("join").expect("writer");
        assert!(matches!(
            frames_from_writer(&written).as_slice(),
            [HarnessInputMessage::Ready(_), HarnessInputMessage::Emit(_)]
        ));
    }
}
