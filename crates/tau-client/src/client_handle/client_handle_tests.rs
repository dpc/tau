use std::io::{Cursor, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::*;

/// Thread-safe byte sink used to inspect frames emitted by the writer.
#[derive(Clone, Default)]
struct TestWriter {
    /// Encoded protocol frames written by the writer thread.
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl Write for TestWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes
            .lock()
            .expect("lock test writer")
            .extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Construct one declaration whose startup-buffer treatment is easy to
/// distinguish from ordinary output.
fn declaration() -> tau_proto::HarnessInputMessage {
    tau_proto::HarnessInputMessage::Subscribe(tau_proto::Subscribe {
        historical_selectors: Vec::new(),
        live_selectors: Vec::new(),
    })
}

/// Decode every frame captured by the test writer.
fn frames(writer: &TestWriter) -> Vec<tau_proto::HarnessInputMessage> {
    let bytes = writer.bytes.lock().expect("lock test writer").clone();
    let mut reader = tau_proto::HarnessInputReader::new(Cursor::new(bytes));
    let mut frames = Vec::new();
    while let Some(frame) = reader.read_message().expect("decode test frame") {
        frames.push(frame);
    }
    frames
}

/// Start one handle and writer thread for direct startup-admission tests.
fn handle_and_writer() -> (
    ClientHandle,
    TestWriter,
    std::thread::JoinHandle<ClientResult<()>>,
) {
    let writer = TestWriter::default();
    let captured = writer.clone();
    let (sender, receiver) = crate::writer_thread::writer_channel();
    let handle = ClientHandle::new(sender);
    let writer_thread =
        std::thread::spawn(move || crate::writer_thread::run_writer(writer, receiver));
    (handle, captured, writer_thread)
}

/// A declaration admitted before Configure closure remains in the finite
/// buffer and drains between static startup output and `Ready`.
#[test]
fn declaration_admitted_before_configure_close_reaches_startup_drain() {
    let (handle, writer, writer_thread) = handle_and_writer();
    let scope = handle.configure_scope();
    handle
        .send(declaration())
        .expect("admit declaration before close");
    drop(scope);

    handle
        .flush_configure_outputs()
        .expect("drain admitted declaration");
    handle.send_ready(None).expect("send Ready");
    handle.shutdown().expect("shutdown writer");
    writer_thread.join().expect("join writer").expect("writer");

    assert!(matches!(
        frames(&writer).as_slice(),
        [
            tau_proto::HarnessInputMessage::Subscribe(_),
            tau_proto::HarnessInputMessage::Ready(_)
        ]
    ));
}

/// Unwinding through initial callbacks must revoke the dispatch thread's
/// temporary privilege even when a handle survives the callback.
#[test]
fn configure_unwind_closes_admission() {
    let (handle, writer, writer_thread) = handle_and_writer();
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _scope = handle.configure_scope();
        panic!("callback failed");
    }));
    assert!(unwind.is_err());
    handle
        .send(declaration())
        .expect_err("dispatch privilege expired");
    handle.flush_configure_outputs().expect("empty buffer");
    handle.shutdown().expect("shutdown writer");
    writer_thread.join().expect("join writer").expect("writer");
    assert!(frames(&writer).is_empty());
}

/// Rejection discards every admitted declaration, and a declaration that
/// loses the closure race cannot repopulate the discarded startup buffer.
#[test]
fn configure_rejection_discards_admitted_output_without_late_repopulation() {
    let (handle, _writer, writer_thread) = handle_and_writer();
    let scope = handle.configure_scope();
    handle
        .send(declaration())
        .expect("admit declaration before rejection");
    drop(scope);
    handle.discard_configure_outputs();

    handle
        .send(declaration())
        .expect_err("closed pre-Ready admission must reject declaration");
    assert!(
        handle
            .configure_outputs
            .lock()
            .expect("lock Configure buffer")
            .pending
            .is_empty()
    );

    handle.shutdown().expect("shutdown writer");
    writer_thread.join().expect("join writer").expect("writer");
}

/// Closed Configure admission preserves the ordinary controls: declarations
/// fail before `Ready` and use immediate writer output after `Ready`.
#[test]
fn closed_configure_admission_preserves_pre_and_post_ready_controls() {
    let (handle, writer, writer_thread) = handle_and_writer();
    handle
        .send(declaration())
        .expect_err("pre-Ready declaration must be unavailable");
    handle.send_ready(None).expect("send Ready");
    handle
        .send(declaration())
        .expect("post-Ready declaration uses immediate output");
    handle.shutdown().expect("shutdown writer");
    writer_thread.join().expect("join writer").expect("writer");

    assert!(matches!(
        frames(&writer).as_slice(),
        [
            tau_proto::HarnessInputMessage::Ready(_),
            tau_proto::HarnessInputMessage::Subscribe(_)
        ]
    ));
}

/// A runtime diagnostic can enter the command lane before the runner
/// receives its Ready acknowledgement.
#[test]
fn ready_handoff_orders_held_output_before_runtime_config_error() {
    use tau_proto::HarnessInputMessage::*;
    let (handle, writer, writer_thread) = handle_and_writer();
    handle.send_detached(declaration()).expect("hold output");
    let ack = handle.enqueue_ready(None).expect("enqueue Ready");
    handle
        .clone()
        .config_error("runtime diagnostic")
        .expect("write diagnostic");
    ClientHandle::wait_for_ack(ack).expect("Ready");
    assert!(!handle.startup_rejected());
    handle.shutdown().expect("shutdown");
    writer_thread.join().expect("join writer").expect("writer");
    assert!(matches!(
        frames(&writer).as_slice(),
        [Ready(_), Subscribe(_), ConfigError(_)]
    ));
}

/// Pause the first flush until explicitly released.
struct GatedWriter {
    /// Captured frames.
    writer: TestWriter,
    /// Signal once, on entry to the first flush.
    flushing: Option<mpsc::Sender<()>>,
    /// Wait for the test to release the flush.
    release: mpsc::Receiver<()>,
}

impl Write for GatedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.writer.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(flushing) = self.flushing.take() {
            flushing.send(()).expect("signal first flush");
            self.release.recv().expect("release first flush");
        }
        Ok(())
    }
}

#[test]
fn detached_config_error_admits_while_startup_command_lane_is_full() {
    use tau_proto::HarnessInputMessage::*;

    for sync_config_error in [true, false] {
        let (flushing, started) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let written = TestWriter::default();
        let writer = GatedWriter {
            writer: written.clone(),
            flushing: Some(flushing),
            release: resume,
        };
        let (sender, receiver) = crate::writer_thread::writer_channel();
        let handle = ClientHandle::new(sender.clone());
        let writer_thread =
            std::thread::spawn(move || crate::writer_thread::run_writer(writer, receiver));
        let runner = handle.clone();
        let startup = std::thread::spawn(move || runner.send_startup(declaration()));
        started
            .recv_timeout(Duration::from_secs(5))
            .expect("startup declaration flushing");
        // The wake occupies the only command slot while the declaration
        // flushes.
        handle.send_detached(declaration()).expect("hold output");

        let enqueue = sender.watch_ordered_enqueue();
        let runner = handle.clone();
        let synchronous = std::thread::spawn(move || {
            if sync_config_error {
                runner.config_error("synchronous")
            } else {
                runner.send_ready(None)
            }
        });
        enqueue
            .recv_timeout(Duration::from_secs(5))
            .expect("synchronous startup reached the full command lane");

        let (result, admitted) = mpsc::channel();
        let worker = handle.clone();
        let detached = std::thread::spawn(move || {
            let admission = worker.send_detached(ConfigError(tau_proto::ConfigError {
                message: "detached".to_owned(),
            }));
            result.send(admission).expect("report admission");
        });
        let admission = admitted.recv_timeout(Duration::from_secs(5));
        release.send(()).expect("release declaration");
        detached.join().expect("join detached sender");
        admission
            .expect("detached admission must not wait for writer progress")
            .expect("admit detached diagnostic");
        startup.join().expect("join startup").expect("declaration");
        let result = synchronous.join().expect("join synchronous startup");
        let ready = if sync_config_error {
            result.expect("flush synchronous diagnostic");
            handle.send_ready(None)
        } else {
            result
        };
        assert_eq!(
            ready
                .expect_err("detached diagnostic withholds Ready")
                .to_string(),
            "startup cannot send Ready after ConfigError"
        );
        handle.shutdown().expect("shutdown");
        writer_thread.join().expect("join writer").expect("writer");

        let outbound = frames(&written);
        assert!(matches!(&outbound[..2], [Subscribe(_), Subscribe(_)]));
        let diagnostics: Vec<_> = outbound[2..]
            .iter()
            .map(|frame| match frame {
                ConfigError(error) => error.message.as_str(),
                other => panic!("unexpected startup frame: {other:?}"),
            })
            .collect();
        assert_eq!(
            diagnostics,
            if sync_config_error {
                &["detached", "synchronous"][..]
            } else {
                &["detached"][..]
            }
        );
    }
}

#[test]
fn ready_handoff_during_shutdown_still_drains_held_output() {
    use tau_proto::HarnessInputMessage::*;
    let (flushing, started) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let written = TestWriter::default();
    let writer = GatedWriter {
        writer: written.clone(),
        flushing: Some(flushing),
        release: resume,
    };
    let (sender, receiver) = crate::writer_thread::writer_channel();
    let handle = ClientHandle::new(sender.clone());
    let writer_thread =
        std::thread::spawn(move || crate::writer_thread::run_writer(writer, receiver));
    handle.send_detached(declaration()).expect("hold output");
    let runner = handle.clone();
    let ready = std::thread::spawn(move || runner.send_ready(None));
    started.recv().expect("Ready flush");
    let closer = handle.clone();
    let shutdown = std::thread::spawn(move || closer.shutdown());

    // Taking the handle's sender precedes closing the FIFO. Observe the
    // latter directly without adding any more output.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(
        sender.reserve_detached_capacity(),
        Err(ClientError::WriterClosed)
    ) {
        assert!(Instant::now() < deadline, "FIFO still open");
        std::thread::yield_now();
    }
    release.send(()).expect("release Ready");
    assert!(matches!(
        ready.join().expect("join runner"),
        Err(ClientError::WriterClosed)
    ));
    shutdown.join().expect("join shutdown").expect("shutdown");
    writer_thread.join().expect("join writer").expect("writer");
    assert!(!handle.startup_complete.load(Ordering::Acquire));
    assert!(matches!(
        frames(&written).as_slice(),
        [Ready(_), Subscribe(_)]
    ));
}
