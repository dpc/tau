use std::io::{Cursor, Error as IoError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use tau_proto::BlobIdentity;

use super::*;
use crate::display::ErrorExplanation;

/// Every accepted tool spelling normalizes before any transfer is scheduled.
#[test]
fn import_argument_spellings_normalize_to_the_same_download() {
    let key = tau_proto::BlobKey::parse("0123456789abcdef01234567").expect("canonical key");
    for spelling in [
        key.to_string(),
        tau_proto::blob_uri(&key),
        tau_proto::blob_reference(&key),
    ] {
        let (mut invoke, lifecycle, _output, _rx) =
            active_invocation("import-spelling", IMPORT_TOOL_NAME);
        invoke.arguments = CborValue::Map(vec![(
            CborValue::Text("key".into()),
            CborValue::Text(spelling),
        )]);
        let Ok(Command::StartImport { download, .. }) =
            prepare_import_with_limit(invoke, lifecycle, tau_proto::BLOB_MAX_BYTES)
        else {
            panic!("accepted import spelling")
        };
        assert!(
            matches!(download.next_op(), Some(tau_proto::BlobOp::Open { key: parsed }) if parsed == key)
        );
    }
}

/// Named imports retain a file kind, private parent ownership, exact metadata,
/// and independent paths; cancellation and undelivered completions clean
/// parents.
#[test]
fn named_imports_restore_metadata_and_clean_private_parents() {
    let identity =
        tau_proto::BlobIdentity::metadata(Some("example.txt".into()), Some("text/plain".into()))
            .expect("valid named text blob identity");
    let cancel = AtomicBool::new(false);
    let limits = tau_blob::Limits::default();
    let first =
        write_import(b"same", &cancel, limits, &identity).expect("write first named import");
    let second =
        write_import(b"same", &cancel, limits, &identity).expect("write second named import");
    let parent = first
        .path()
        .parent()
        .expect("named import has a parent directory")
        .to_owned();
    assert_ne!(first.path(), second.path());
    assert_eq!(
        first
            .path()
            .file_name()
            .expect("named import has a filename"),
        "example.txt"
    );
    assert!(!first.directory);
    assert_eq!(first.mime_type.as_deref(), Some("text/plain"));
    assert_eq!(
        fs::read(first.path()).expect("read imported payload"),
        b"same"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&parent)
                .expect("read import directory metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(first.path())
                .expect("read imported file metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let mut manager = BlobTransferManager::unavailable();
    assert!(
        manager
            .control
            .send(Command::ImportWritten {
                dispatch: None,
                call_id: "named".into(),
                size: 4,
                result: Ok(first),
            })
            .is_ok()
    );
    manager.shutdown();
    drop(manager);
    assert!(!parent.exists());
    let second_parent = second
        .path()
        .parent()
        .expect("second import has a parent directory")
        .to_owned();
    drop(second);
    assert!(!second_parent.exists());
    cancel.store(true, Ordering::Release);
    assert!(write_import(b"same", &cancel, limits, &identity).is_err());
    cancel.store(false, Ordering::Release);
    for name in [
        "",
        ".",
        "..",
        "../escape",
        "/absolute",
        "a\\b",
        "a\0b",
        "a\nb",
        "C:drive",
    ] {
        let identity = tau_proto::BlobIdentity::metadata(Some(name.into()), None)
            .expect("unsafe path component remains valid identity metadata");
        let temp = write_import(b"same", &cancel, limits, &identity)
            .expect("import unsafe filename using anonymous path");
        assert!(temp.cleanup_parent.is_none(), "{name:?}");
        assert_eq!(
            temp.path().extension().and_then(|ext| ext.to_str()),
            Some("txt")
        );
        assert_eq!(temp.mime_type, None);
    }
}
#[cfg(unix)]
use crate::config::ExtConfig;
#[cfg(unix)]
use crate::runtime::ShellRuntime;
use crate::tool_lifecycle::ToolLifecycleRegistry;

/// Unreported extracted directories are removed recursively; cancellation and
/// malformed directory archives never return a misleading regular-file success.
#[test]
fn directory_import_cleanup_and_type_identity() {
    let source = tempfile::tempdir().expect("private source");
    fs::write(source.path().join("data"), b"binary\0data").expect("binary source");
    let limits = tau_blob::Limits::default();
    let bytes = tau_blob::pack(source.path(), limits, || false).expect("encode fixture");
    let cancel = AtomicBool::new(false);
    let identity = tau_proto::BlobIdentity::metadata(
        Some("source".into()),
        Some(tau_blob::DIRECTORY_MIME.into()),
    )
    .expect("directory identity");
    let temp = write_import(&bytes, &cancel, limits, &identity).expect("import fixture");
    let path = temp.path().to_owned();
    assert!(temp.directory);
    assert_eq!(
        fs::read(path.join("data")).expect("imported bytes"),
        b"binary\0data"
    );
    drop(temp);
    assert!(!path.exists());
    cancel.store(true, Ordering::Release);
    assert!(write_import(&bytes, &cancel, limits, &identity).is_err());
    cancel.store(false, Ordering::Release);
    assert!(write_import(&bytes[..bytes.len() - 1], &cancel, limits, &identity).is_err());
    assert!(write_import(b"not a directory", &cancel, limits, &identity).is_err());
    let file_identity = tau_proto::BlobIdentity::metadata(
        Some("source.tar.zst".into()),
        Some("application/zstd".into()),
    )
    .expect("ordinary archive identity");
    let ordinary =
        write_import(&bytes, &cancel, limits, &file_identity).expect("ordinary archive import");
    assert!(
        !ordinary.directory,
        "identical tar.zst bytes stay a file under ordinary media metadata"
    );
    assert_eq!(
        fs::read(ordinary.path()).expect("ordinary archive bytes"),
        bytes
    );
}

/// Reservation spans preparation/transfer/write lifetimes without allowing a
/// queue's entry count to multiply a configured large original-byte ceiling.
#[test]
fn original_buffer_reservations_bound_concurrency() {
    let budget = buffer_budget::BufferBudget::default();
    let a = budget
        .try_reserve(64 * 1024 * 1024, None)
        .expect("first reservation");
    let b = budget
        .try_reserve(64 * 1024 * 1024, None)
        .expect("second reservation");
    assert!(budget.try_reserve(1, None).is_none());
    drop((a, b));
    let large = budget
        .try_reserve(BLOB_MAX_BYTES, None)
        .expect("exclusive large reservation");
    assert!(budget.try_reserve(1, None).is_none());
    drop(large);
    assert!(budget.try_reserve(BLOB_MAX_BYTES, None).is_some());
}

/// A preparation that cannot obtain capacity reports one error at the end of
/// its wait, without opening the source or handing off an RPC.
#[test]
fn export_buffer_admission_expires_before_source_io() {
    let root = tempfile::tempdir().expect("source directory");
    let missing_source = root.path().join("missing");
    let manager = BlobTransferManager::unavailable();
    let scheduler = WorkScheduler::new(crate::scheduler::SchedulerConfig {
        control_workers: 0,
        user_workers: 0,
        cheap_workers: 1,
        general_workers: 0,
        ..Default::default()
    });
    let control = manager.control();
    let capacity = control
        .buffers
        .try_reserve(BLOB_MAX_BYTES, Some(scheduler.eligibility_wake()))
        .expect("exclusive reservation");
    let (invoke, lifecycle, output, rx, _) = export_preparation_fixture(&missing_source);
    // The direct preparation fixture has started its effect; use a fresh
    // lifecycle to exercise the original cancellation/dispatch boundary.
    drop(lifecycle);
    let registry = ToolLifecycleRegistry::default();
    let lifecycle = registry.admit(
        invoke.call_id.clone(),
        invoke.tool_name.clone(),
        invoke.agent_id.clone(),
        output.clone(),
    );
    let worker = control.clone();
    control
        .enqueue_preparation(
            &scheduler,
            WorkMeta {
                call_id: Some(invoke.call_id.clone()),
                agent_id: Some(invoke.agent_id.clone()),
                queued_bytes: 0,
            },
            false,
            move |preparation| {
                assert!(!worker.dispatch_preparation(
                    preparation,
                    invoke,
                    lifecycle.clone(),
                    root.path(),
                    &output,
                ));
                lifecycle.finish();
            },
        )
        .expect("parked export");

    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(50)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    let tau_proto::HarnessInputMessage::Emit(emit) = rx
        .recv_timeout(BUFFER_WAIT + Duration::from_secs(2))
        .expect("admission timeout")
    else {
        panic!("expected terminal emit");
    };
    let Event::ToolErrorReported(error) = *emit.event else {
        panic!("expected tool error");
    };
    assert!(
        error
            .explanation()
            .contains("blob buffer capacity is still busy")
    );
    drop(capacity);
    drop(scheduler);
    assert!(rx.try_recv().is_err(), "expiry is the only terminal");
    assert!(control.queue.lock().expect("blob queue").is_empty());
}

/// Harness-supplied limits reach off-loop export preparation before upload
/// admission, rather than using the codec's or transport's larger defaults.
#[test]
fn configured_policy_rejects_export_before_rpc() {
    let root = tempfile::tempdir().expect("private source");
    let path = root.path().join("source");
    fs::write(&path, b"two bytes exceed one").expect("source bytes");
    let mut manager = BlobTransferManager::unavailable();
    manager.configure_limits(tau_proto::BlobLimits {
        stored_bytes: tau_proto::BlobSize::new(1).expect("small stored limit"),
        expanded_bytes: tau_proto::BlobSize::new(1).expect("small expanded limit"),
    });
    let (invoke, lifecycle, output, rx, _) = export_preparation_fixture(&path);
    assert!(
        !manager
            .control
            .prepare(invoke, lifecycle, root.path(), &output)
    );
    assert!(
        manager
            .control
            .queue
            .lock()
            .expect("command queue")
            .is_empty()
    );
    let tau_proto::HarnessInputMessage::Emit(emit) = rx.recv().expect("error terminal") else {
        panic!("expected terminal emit");
    };
    assert!(matches!(*emit.event, Event::ToolErrorReported(_)));
}

/// A packing worker owns the terminal before the main loop has an upload.
#[test]
fn directory_export_cancelled_during_preparation_reports_one_terminal() {
    let source = tempfile::tempdir().expect("private source");
    fs::write(source.path().join("member"), b"directory payload").expect("source member");
    let (invoke, lifecycle, output, rx, registry) = export_preparation_fixture(source.path());
    let call_id = invoke.call_id.clone();
    let tool_name = invoke.tool_name.clone();
    assert!(matches!(
        registry.cancel(&call_id),
        Some(crate::tool_lifecycle::CancelOutcome::EffectStarted)
    ));

    let manager = BlobTransferManager::unavailable();
    assert!(
        !manager
            .control
            .prepare(invoke, lifecycle.clone(), source.path(), &output),
        "cancelled packing must not hand work to the main loop"
    );
    let tau_proto::HarnessInputMessage::Emit(emit) = rx
        .recv_timeout(Duration::from_secs(1))
        .expect("cancellation terminal")
    else {
        panic!("expected terminal emit");
    };
    let Event::ToolCancelledReported(cancelled) = *emit.event else {
        panic!("expected cancellation, got {}", emit.event.name());
    };
    assert_eq!(cancelled.call_id, call_id);
    assert_eq!(cancelled.tool_name, tool_name);

    // The scheduler still owns lifecycle retirement on this path.
    assert!(!output.mandatory_output_failed());
    lifecycle.finish();
    assert!(registry.cancel(&call_id).is_none());
    assert!(manager.control.queue.lock().expect("queue").is_empty());
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

/// Minimal client extension used to obtain a real production blob writer.
struct BlobClientFixture;

impl tau_client::TauExtension for BlobClientFixture {
    type State = BlobTransferManager;

    fn name(&self) -> &'static str {
        "blob-client-fixture"
    }

    fn register(self, _builder: &mut tau_client::ExtensionBuilder<Self::State>) {}
}

/// Thread-safe byte sink retaining complete protocol frames for assertions.
#[derive(Clone, Default)]
struct CapturedWriter {
    /// Bytes successfully accepted before any configured failure.
    bytes: Arc<Mutex<Vec<u8>>>,
    /// Whether later writes should fail to close client admission.
    fail: Arc<AtomicBool>,
}

impl std::io::Write for CapturedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.fail.load(Ordering::Acquire) {
            return Err(IoError::other("forced blob writer failure"));
        }
        self.bytes
            .lock()
            .expect("captured writer")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl CapturedWriter {
    /// Waits for and returns the first outbound blob operation matching
    /// `predicate`.
    fn wait_for_blob_op(
        &self,
        predicate: impl Fn(&tau_proto::BlobOp) -> bool,
    ) -> tau_proto::BlobRequest {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let bytes = self.bytes.lock().expect("captured writer").clone();
            let mut reader = tau_proto::HarnessInputReader::new(Cursor::new(bytes));
            while let Ok(Some(message)) = reader.read_message() {
                if let tau_proto::HarnessInputMessage::BlobRequest(request) = message
                    && predicate(&request.op)
                {
                    return request;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for blob operation"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Counts complete outbound blob operations matching `predicate`.
    fn blob_op_count(&self, predicate: impl Fn(&tau_proto::BlobOp) -> bool) -> usize {
        let bytes = self.bytes.lock().expect("captured writer").clone();
        let mut reader = tau_proto::HarnessInputReader::new(Cursor::new(bytes));
        let mut count = 0;
        while let Ok(Some(message)) = reader.read_message() {
            if let tau_proto::HarnessInputMessage::BlobRequest(request) = message
                && predicate(&request.op)
            {
                count += 1;
            }
        }
        count
    }

    /// Makes the production writer reject every later frame.
    fn fail_writes(&self) {
        self.fail.store(true, Ordering::Release);
    }
}

/// Returns a configured real client runtime whose state owns a blob
/// manager.
fn live_blob_manager() -> (
    tau_client::ManualExtensionRuntime<BlobTransferManager>,
    CapturedWriter,
) {
    let configure = HarnessOutputMessage::Configure(tau_proto::Configure {
        purpose: tau_proto::ConfigurePurpose::Runtime,
        blob_limits: Default::default(),
        harness_protocol_version: None,
        tool_prefix: None,
        instance_name: "blob-client-fixture".parse().expect("extension name"),
        config: CborValue::Map(Vec::new()),
        state_dir: None,
        secrets: Default::default(),
        absent_optional_secrets: Default::default(),
        settings_files: Default::default(),
    });
    let mut input = Vec::new();
    tau_proto::HarnessOutputWriter::new(&mut input)
        .write_message(&configure)
        .expect("encode configure");
    let writer = CapturedWriter::default();
    let captured = writer.clone();
    let runtime = tau_client::TauExtensionRunner::new(BlobClientFixture)
        .start_manual_loop_with_state(Cursor::new(input), writer, |handle| {
            BlobTransferManager::new(BlobClient::new(handle))
        })
        .expect("start blob client fixture");
    (runtime, captured)
}

/// Builds one admitted lifecycle and invocation for direct manager tests.
fn active_invocation(
    call_id: &str,
    tool_name: &str,
) -> (
    ToolStarted,
    ToolLifecycle,
    Output,
    mpsc::Receiver<tau_proto::HarnessInputMessage>,
) {
    let (tx, rx) = mpsc::channel();
    let output = Output::channel(tx);
    let invoke = ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: Default::default(),
        call_id: call_id.into(),
        tool_name: tau_proto::ToolName::new(tool_name),
        arguments: CborValue::Map(Vec::new()),
        agent_id: "agent-blob-error".parse().expect("agent id"),
        originator: tau_proto::PromptOriginator::User,
    };
    let lifecycle = ToolLifecycleRegistry::default().admit(
        invoke.call_id.clone(),
        invoke.tool_name.clone(),
        invoke.agent_id.clone(),
        output.clone(),
    );
    assert!(lifecycle.start_effect());
    (invoke, lifecycle, output, rx)
}

/// Extracts the one terminal tool error from a direct output channel.
fn expect_tool_error(rx: &mpsc::Receiver<tau_proto::HarnessInputMessage>) -> tau_proto::ToolError {
    let tau_proto::HarnessInputMessage::Emit(emit) = rx
        .recv_timeout(Duration::from_secs(1))
        .expect("tool terminal")
    else {
        panic!("expected terminal emit");
    };
    let Event::ToolErrorReported(error) = *emit.event else {
        panic!("expected tool error");
    };
    error
}

/// Prevents error and cancellation replacements from erasing the transferred
/// file's source, without claiming a successful destination or byte count.
#[test]
fn blob_failure_displays_preserve_source_context() {
    for (tool, field, source) in [
        (EXPORT_TOOL_NAME, "path", "relative/image.png"),
        (IMPORT_TOOL_NAME, "key", "blake3:unavailable"),
    ] {
        let (mut invoke, lifecycle, output, rx, _) = export_preparation_fixture(Path::new(source));
        invoke.tool_name = tau_proto::ToolName::new(tool);
        invoke.arguments = CborValue::Map(vec![text_entry(field, source.to_owned())]);
        report_error(
            &output,
            &invoke,
            "storage unavailable\nmore detail".to_owned(),
        );
        let error = expect_tool_error(&rx);
        let display = error.display.expect("error display");
        assert_eq!(display.args, source);
        assert_eq!(display.status, tau_proto::ToolUseStatus::Error);
        assert_eq!(display.status_text, "storage unavailable");
        assert_eq!(display.stats.bytes, None);
        assert_eq!(display.payload, None);

        report_cancelled(&output, invoke, lifecycle);
        let tau_proto::HarnessInputMessage::Emit(emit) = rx.recv().expect("cancel terminal") else {
            panic!("expected terminal emit");
        };
        let Event::ToolCancelledReported(cancelled) = *emit.event else {
            panic!("expected tool cancellation");
        };
        let display = cancelled.display.expect("cancel display");
        assert_eq!(display.args, source);
        assert_eq!(display.status, tau_proto::ToolUseStatus::Warning);
        assert_eq!(display.status_text, "cancelled");
        assert_eq!(display.stats.bytes, None);
        assert_eq!(display.payload, None);
    }
}

/// Builds one export invocation and admitted lifecycle for direct preparation
/// coverage.
fn export_preparation_fixture(
    path: &Path,
) -> (
    ToolStarted,
    ToolLifecycle,
    Output,
    mpsc::Receiver<tau_proto::HarnessInputMessage>,
    ToolLifecycleRegistry,
) {
    let (tx, rx) = mpsc::channel();
    let output = Output::channel(tx);
    let invoke = ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: Default::default(),
        call_id: "export-preparation".into(),
        tool_name: tau_proto::ToolName::new(EXPORT_TOOL_NAME),
        arguments: CborValue::Map(vec![(
            CborValue::Text("path".to_owned()),
            CborValue::Text(path.display().to_string()),
        )]),
        agent_id: "agent-export".parse().expect("agent id"),
        originator: tau_proto::PromptOriginator::User,
    };
    let registry = ToolLifecycleRegistry::default();
    let lifecycle = registry.admit(
        invoke.call_id.clone(),
        invoke.tool_name.clone(),
        invoke.agent_id.clone(),
        output.clone(),
    );
    assert!(lifecycle.start_effect());
    (invoke, lifecycle, output, rx, registry)
}

/// Ensures ordinary regular files still preserve their exact bytes through
/// export preparation.
#[test]
fn regular_file_export_preparation_preserves_bytes() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let path = tempdir.path().join("original.bin");
    let expected = b"blob bytes".to_vec();
    fs::write(&path, &expected).expect("write fixture");
    let (invoke, lifecycle, _output, _rx, _) = export_preparation_fixture(&path);

    let Ok(Command::StartExport { mut upload, .. }) =
        prepare_export(invoke, lifecycle, tempdir.path())
    else {
        panic!("regular file should prepare an export command");
    };
    let Some(tau_proto::BlobOp::Begin { size, identity }) = upload.next_op() else {
        panic!("expected upload begin");
    };
    assert_eq!(identity.filename(), Some("original.bin"));
    assert_eq!(size.get(), expected.len() as u64);
    upload
        .accept(tau_proto::BlobValue::Upload {
            upload: "regular-upload".parse().expect("upload id"),
        })
        .expect("accept upload");
    let Some(tau_proto::BlobOp::Write { bytes, .. }) = upload.next_op() else {
        panic!("expected upload write");
    };
    assert_eq!(bytes, expected);
}

/// Configured caps survive worker preparation into both tool details and UI.
#[test]
fn export_reports_effective_byte_limits() {
    let source = tempfile::tempdir().expect("source");
    let file = source.path().join("data");
    fs::write(&file, [0; 43]).expect("example file");
    for (path, stored, expanded, kind, limit, observation, size) in [
        (file.as_path(), 31, 256, "stored", 31, "observed_bytes", 43),
        (
            source.path(),
            256,
            32,
            "expanded",
            32,
            "observed_at_least_bytes",
            43,
        ),
        (
            source.path(),
            1,
            256,
            "stored",
            1,
            "observed_at_least_bytes",
            0,
        ),
    ] {
        let (invoke, lifecycle, output, rx, _) = export_preparation_fixture(path);
        let mut manager = BlobTransferManager::unavailable();
        manager.configure_limits(tau_proto::BlobLimits {
            stored_bytes: tau_proto::BlobSize::new(stored).expect("valid stored limit"),
            expanded_bytes: tau_proto::BlobSize::new(expanded).expect("valid expanded limit"),
        });
        assert!(
            !manager
                .control
                .prepare(invoke, lifecycle, source.path(), &output)
        );
        assert!(manager.control.queue.lock().expect("queue").is_empty());
        let error = expect_tool_error(&rx);
        let details = tau_proto::ToolOutput::from_cbor(&error.details.expect("tool details"))
            .expect("structured tool details");
        let headers = details.headers();
        let header = |key| {
            headers
                .iter()
                .find(|header| header.key == key)
                .unwrap_or_else(|| panic!("missing header {key}"))
                .value
                .as_str()
        };
        assert_eq!(header("limit_kind"), kind);
        assert_eq!(header("limit_bytes"), limit.to_string());
        let observed = header(observation).parse::<u64>().expect("observed bytes");
        if size == 0 {
            assert!(observed > limit, "compressed output should cross the limit");
        } else {
            assert_eq!(observed, size);
        }
        let display = error.display.expect("user-visible diagnostic");
        let minimum = if observation == "observed_at_least_bytes" {
            ">="
        } else {
            ""
        };
        assert_eq!(
            display.status_text,
            format!("{kind}: {minimum}{observed} > {limit} B")
        );
        assert!(rx.try_recv().is_err(), "only one failure terminal");
    }
}

/// A declared member size can be much larger than any configured cap.
#[test]
fn blob_size_error_fits_the_terminal_error_chip_at_maximum_width() {
    let (message, _) = Failure::Size(tau_blob::SizeLimitExceeded {
        kind: tau_blob::SizeLimitKind::Expanded,
        limit_bytes: BLOB_MAX_BYTES,
        observed_bytes: u64::MAX,
        at_least: true,
    })
    .presentation();
    assert_eq!(
        message,
        format!("expanded: >={} > {BLOB_MAX_BYTES} B", u64::MAX)
    );
    assert!(message.len() + ": ".len() <= 48);
}

/// The opened file may grow after the metadata check; report only the
/// bounded bytes the reader actually inspected.
#[test]
fn regular_file_export_reports_a_lower_bound_after_growth() {
    let root = tempfile::tempdir().expect("source directory");
    let path = root.path().join("data");
    fs::write(&path, [0; 11]).expect("example file");
    let mut file = File::open(&path).expect("open source");
    let size = file.metadata().expect("initial metadata").len();
    fs::write(&path, [0; 43]).expect("grow the opened source");
    let failure = read_export_file(&mut file, &path, size, 31).expect_err("bounded read");
    let (_, details) = failure.presentation();
    assert!(
        details
            .headers()
            .iter()
            .any(|header| { header.key == "observed_at_least_bytes" && header.value == "32" })
    );
}

/// A file MIME override cannot opt into directory extraction and break the
/// source-kind roundtrip contract before any blob is uploaded.
#[test]
fn regular_file_export_rejects_reserved_directory_mime() {
    let tempdir = tempfile::tempdir().expect("file fixture");
    let path = tempdir.path().join("ordinary.tar.zst");
    fs::write(&path, b"ordinary file").expect("source bytes");
    let (mut invoke, lifecycle, _output, _rx, _) = export_preparation_fixture(&path);
    let CborValue::Map(arguments) = &mut invoke.arguments else {
        panic!("export arguments")
    };
    arguments.push((
        CborValue::Text("mime_type".to_owned()),
        CborValue::Text(tau_blob::DIRECTORY_MIME.to_owned()),
    ));
    let Err((_, _, error)) = prepare_export(invoke, lifecycle, tempdir.path()) else {
        panic!("reserved MIME must not queue an upload")
    };
    assert_eq!(
        error.presentation().0,
        "directory MIME is reserved for directory exports"
    );
}

/// The shell boundary must reject directory-root links even when trailing slash
/// or dot spellings would bypass a naive final-component NOFOLLOW open.
#[cfg(unix)]
#[test]
fn directory_root_symlink_spellings_are_rejected() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().expect("source fixture");
    fs::create_dir(root.path().join("target")).expect("target directory");
    symlink("target", root.path().join("link")).expect("root link");
    for name in ["link", "link/", "link/.", "link/./"] {
        let (invoke, lifecycle, _output, _rx, _) =
            export_preparation_fixture(&root.path().join(name));
        assert!(
            prepare_export(invoke, lifecycle, root.path()).is_err(),
            "{name}"
        );
    }
}

/// Ensures Unix exports continue to follow a symlink whose opened target is a
/// regular file.
#[cfg(unix)]
#[test]
fn symlink_to_regular_file_export_preparation_preserves_bytes() {
    use std::os::unix::fs::symlink;

    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let target = tempdir.path().join("target.bin");
    let link = tempdir.path().join("linked.bin");
    let expected = b"linked blob bytes".to_vec();
    fs::write(&target, &expected).expect("write target");
    symlink("target.bin", &link).expect("symlink target");
    let (invoke, lifecycle, _output, _rx, _) = export_preparation_fixture(&link);

    let Ok(Command::StartExport { mut upload, .. }) =
        prepare_export(invoke, lifecycle, tempdir.path())
    else {
        panic!("linked regular file should prepare an export command");
    };
    upload
        .accept(tau_proto::BlobValue::Upload {
            upload: "symlink-upload".parse().expect("upload id"),
        })
        .expect("accept upload");
    let Some(tau_proto::BlobOp::Write { bytes, .. }) = upload.next_op() else {
        panic!("expected upload write");
    };
    assert_eq!(bytes, expected);
}

/// Runs the FIFO rejection through direct preparation and the real scheduled
/// runtime path. The parent test isolates this helper so an old blocking open
/// can be killed instead of hanging the test binary.
#[cfg(unix)]
#[test]
#[ignore = "subprocess helper"]
fn fifo_export_rejection_subprocess_helper() {
    let path = std::env::var_os("TAU_EXPORT_FIFO_PATH")
        .map(PathBuf::from)
        .expect("FIFO path");
    let (invoke, lifecycle, output, rx, _) = export_preparation_fixture(&path);
    let manager = BlobTransferManager::unavailable();

    assert!(
        !manager
            .control()
            .prepare(invoke, lifecycle, Path::new("/"), &output)
    );
    assert!(
        manager.control.queue.lock().expect("blob queue").is_empty(),
        "rejected FIFO must not queue StartExport"
    );
    let tau_proto::HarnessInputMessage::Emit(emit) = rx.recv().expect("preparation error") else {
        panic!("expected terminal emit");
    };
    let Event::ToolErrorReported(error) = *emit.event else {
        panic!("expected preparation error");
    };
    assert_eq!(
        error.explanation(),
        "export path is not a regular file or directory"
    );

    let (tx, runtime_rx) = mpsc::channel();
    let mut runtime = ShellRuntime::new_for_test_harness(
        Output::channel(tx),
        ExtConfig::default(),
        crate::DiscoverySourcePolicy::Environment,
        PathBuf::from("/"),
    );
    let scheduled = ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: Default::default(),
        call_id: "scheduled-fifo-export".into(),
        tool_name: tau_proto::ToolName::new(EXPORT_TOOL_NAME),
        arguments: CborValue::Map(vec![(
            CborValue::Text("path".to_owned()),
            CborValue::Text(path.display().to_string()),
        )]),
        agent_id: "agent-scheduled-export".parse().expect("agent id"),
        originator: tau_proto::PromptOriginator::User,
    };
    let local_name = scheduled.tool_name.clone();
    runtime
        .handle_scoped_tool_started(scheduled, &local_name)
        .expect("schedule FIFO export");
    loop {
        let tau_proto::HarnessInputMessage::Emit(emit) = runtime_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("scheduled FIFO terminal")
        else {
            continue;
        };
        if let Event::ToolErrorReported(error) = *emit.event {
            assert_eq!(error.call_id.as_str(), "scheduled-fifo-export");
            assert_eq!(
                error.explanation(),
                "export path is not a regular file or directory"
            );
            break;
        }
    }
    runtime.final_shutdown();
}

/// Ensures a FIFO with no writer, including through a symlink, is rejected
/// promptly without queuing an upload or retaining a worker during final
/// shutdown.
#[cfg(unix)]
#[test]
fn fifo_exports_reject_without_blocking_worker_or_final_shutdown() {
    use std::os::unix::fs::symlink;
    use std::process::{Command as ProcessCommand, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let fifo = tempdir.path().join("blob.fifo");
    let status = ProcessCommand::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("run mkfifo");
    assert!(status.success(), "mkfifo failed");
    let link = tempdir.path().join("blob-link.fifo");
    symlink("blob.fifo", &link).expect("symlink FIFO");

    for path in [&fifo, &link] {
        let mut child = ProcessCommand::new(std::env::current_exe().expect("current test binary"))
            .arg("--ignored")
            .arg("--exact")
            .arg("blob_transfer::tests::fifo_export_rejection_subprocess_helper")
            .arg("--nocapture")
            .env("TAU_EXPORT_FIFO_PATH", path)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn FIFO export helper");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().expect("poll FIFO export helper") {
                assert!(status.success(), "FIFO export helper failed: {status}");
                break;
            }
            if Instant::now() >= deadline {
                child.kill().expect("kill blocked FIFO export helper");
                let _ = child.wait();
                panic!("FIFO export helper blocked for {}", path.display());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Builds one active export transfer for main-loop response rejection tests.
fn export_transfer_fixture() -> (
    BlobTransferManager,
    WorkScheduler,
    mpsc::Receiver<tau_proto::HarnessInputMessage>,
    tau_proto::BlobRequestId,
) {
    let mut manager = BlobTransferManager::unavailable();
    let scheduler = WorkScheduler::new(Default::default());
    let (tx, rx) = mpsc::channel();
    let output = Output::channel(tx);
    let invoke = ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: Default::default(),
        call_id: "blob-call".into(),
        tool_name: tau_proto::ToolName::new(EXPORT_TOOL_NAME),
        arguments: CborValue::Map(Vec::new()),
        agent_id: "agent-a".parse().expect("agent id"),
        originator: tau_proto::PromptOriginator::User,
    };
    let lifecycle = ToolLifecycleRegistry::default().admit(
        invoke.call_id.clone(),
        invoke.tool_name.clone(),
        invoke.agent_id.clone(),
        output,
    );
    assert!(lifecycle.start_effect());
    manager.transfers.insert(
        invoke.call_id.clone(),
        Transfer::Export {
            reservation: None,
            directory: false,
            invoke,
            lifecycle,
            upload: BlobUpload::new(b"x".to_vec()).expect("upload"),
            retry: tau_client::RetryBackoff::default(),
        },
    );
    let request_id: tau_proto::BlobRequestId = "oversized-response".parse().expect("request id");
    manager
        .requests
        .insert(request_id.clone(), "blob-call".into());
    (manager, scheduler, rx, request_id)
}

/// Ensures imported originals cannot bypass the dedicated queued/running byte
/// budget even though their scheduler metadata excludes already-charged bytes.
#[test]
fn import_write_budget_rejects_bytes_above_aggregate_limit() {
    let budget = ImportWriteBudget::default();
    let reservation = budget
        .reserve(IMPORT_WRITE_BYTES_LIMIT)
        .expect("exact limit");
    assert!(budget.reserve(1).is_err());
    drop(reservation);
    assert!(budget.reserve(1).is_ok());
}

/// Ensures cancellation observed by the temp writer after creation removes the
/// retained file instead of returning an unreported local path.
#[test]
fn cancelled_private_temp_write_returns_no_path() {
    let cancelled = AtomicBool::new(true);
    assert!(write_private_temp(b"original", &cancelled, None).is_err());
}

/// Export can preserve an explicit declaration even when the extension differs;
/// absent declarations only infer known extensions and never invent unknown
/// types.
#[test]
fn export_blob_media_hints_preserve_explicit_claims_and_bound_them() {
    let (mut invoke, _lifecycle, _output, _rx) = active_invocation("media", EXPORT_TOOL_NAME);
    assert_eq!(
        hints::export_mime(&invoke, Some("photo.JPEG")),
        Some("image/jpeg".into())
    );
    assert_eq!(
        hints::export_mime(&invoke, Some("program.RS")),
        Some("text/x-rust".into())
    );
    assert_eq!(
        hints::export_mime(&invoke, Some("archive.ZST")),
        Some("application/zstd".into())
    );
    assert_eq!(
        hints::export_mime(&invoke, Some("utterance.ogg")),
        Some("audio/ogg".into())
    );
    assert_eq!(hints::export_mime(&invoke, Some("unknown.custom")), None);
    assert_eq!(hints::export_mime(&invoke, None), None);
    invoke.arguments = CborValue::Map(vec![text_entry("mime_type", "   ".into())]);
    assert_eq!(
        hints::export_mime(&invoke, Some("photo.png")),
        Some("image/png".into())
    );
    invoke.arguments = CborValue::Map(vec![text_entry("mime_type", "custom/type".into())]);
    assert_eq!(
        hints::export_mime(&invoke, Some("photo.png")),
        Some("custom/type".into())
    );
    invoke.arguments = CborValue::Map(vec![text_entry("mime_type", "é".repeat(200))]);
    let hint = hints::export_mime(&invoke, None).expect("bounded declaration");
    assert!(hint.len() <= 255);
    assert!(hint.is_char_boundary(hint.len()));
}

/// Repeated imports of identical bytes create distinct private generic files,
/// without recovering a filename from shared storage.
#[test]
fn import_temp_names_remain_unique_and_private() {
    let cancel = AtomicBool::new(false);
    let identity = BlobIdentity::metadata(None, Some("text/plain;charset=utf-8".into()))
        .expect("clipboard text metadata");
    let a = write_import(b"same", &cancel, Default::default(), &identity).expect("first");
    let b = write_import(b"same", &cancel, Default::default(), &identity).expect("second");
    let a_path = a.path.as_ref().expect("path");
    let b_path = b.path.as_ref().expect("path");
    assert_ne!(a_path, b_path);
    for path in [a_path, b_path] {
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("txt"));
        assert!(
            path.file_name()
                .and_then(|name| name.to_str())
                .expect("generated basename is UTF-8")
                .starts_with("tau-blob-")
        );
        assert_eq!(fs::read(path).expect("bytes"), b"same");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path).expect("metadata").permissions().mode() & 0o777,
                0o600
            );
        }
    }
}

/// Missing names do not erase known media or change the original, and
/// unrecognized media cannot inject arbitrary filename suffixes.
#[test]
fn unnamed_imports_use_known_suffixes_without_rewriting_mime() {
    for (mime, bytes, extension) in [
        (Some("text/markdown"), b"# Heading".as_slice(), "md"),
        (Some("audio/wav"), b"\0", "wav"),
        (Some("audio/ogg"), b"OggS\0", "ogg"),
        (None, b"legacy text", "txt"),
        (Some("application/custom"), b"\0", "bin"),
    ] {
        let identity = BlobIdentity::metadata(None, mime.map(str::to_owned)).expect("identity");
        let temp = write_import(
            bytes,
            &AtomicBool::new(false),
            Default::default(),
            &identity,
        )
        .expect("unnamed import");
        assert_eq!(
            temp.path().extension().and_then(|ext| ext.to_str()),
            Some(extension)
        );
        assert_eq!(temp.mime_type.as_deref(), mime);
        assert_eq!(fs::read(temp.path()).expect("bytes"), bytes);
    }
}

/// Ensures a completed temp write queued immediately before disconnect remains
/// cleanup-owned even when the main loop never drains its completion.
#[test]
fn queued_import_completion_unlinks_unreported_temp_on_shutdown_drop() {
    let mut manager = BlobTransferManager::unavailable();
    let temp = tempfile::NamedTempFile::new().expect("temp");
    let (_, path) = temp.keep().expect("retain temp");
    assert!(
        manager
            .control
            .send(Command::ImportWritten {
                dispatch: None,
                call_id: "finished-import".into(),
                size: 0,
                result: Ok(RetainedTemp {
                    cleanup_parent: None,
                    mime_type: None,
                    reservation: None,
                    directory: false,
                    path: Some(path.clone()),
                }),
            })
            .is_ok()
    );
    manager.shutdown();
    assert!(path.exists(), "queued command still owns the file");
    drop(manager);
    assert!(
        !path.exists(),
        "dropping the undrained completion must unlink"
    );
}

/// Ensures a full completion queue never blocks a worker and a rejected
/// completion immediately drops its retained-temp cleanup guard.
#[test]
fn full_blob_completion_queue_rejects_without_blocking_or_leaking() {
    let manager = BlobTransferManager::unavailable();
    for index in 0..BLOB_COMMAND_LIMIT {
        assert!(
            manager
                .control
                .send(Command::ImportWritten {
                    dispatch: None,
                    call_id: format!("queued-{index}").into(),
                    size: 0,
                    result: Err("fixture".to_owned().into()),
                })
                .is_ok()
        );
    }
    let temp = tempfile::NamedTempFile::new().expect("temp");
    let (_, path) = temp.keep().expect("retain temp");
    let rejected = manager.control.send(Command::ImportWritten {
        dispatch: None,
        call_id: "rejected".into(),
        size: 0,
        result: Ok(RetainedTemp {
            cleanup_parent: None,
            mime_type: None,
            reservation: None,
            directory: false,
            path: Some(path.clone()),
        }),
    });
    assert!(rejected.is_err());
    drop(rejected);
    assert!(!path.exists());
}

/// Ensures an oversized response with the exact outstanding correlation settles
/// the tool terminally instead of leaving the transfer pinned indefinitely.
#[test]
fn oversized_matching_response_settles_transfer_but_stale_response_is_ignored() {
    let (mut manager, scheduler, rx, request_id) = export_transfer_fixture();
    let (output_tx, output_rx) = mpsc::channel();
    let output = Output::channel(output_tx);
    manager.handle_result(
        BlobResult {
            request_id,
            result: Ok(tau_proto::BlobValue::Chunk {
                offset: 0,
                bytes: vec![0; tau_proto::BLOB_FRAME_BYTES],
                eof: true,
            }),
        },
        &scheduler,
        &output,
    );
    assert!(manager.transfers.is_empty());
    let tau_proto::HarnessInputMessage::Emit(emit) = output_rx.recv().expect("terminal error")
    else {
        panic!("expected terminal emit");
    };
    assert!(matches!(*emit.event, Event::ToolErrorReported(_)));

    manager.handle_result(
        BlobResult {
            request_id: "stale-response".parse().expect("request id"),
            result: Ok(tau_proto::BlobValue::Chunk {
                offset: 0,
                bytes: vec![0; tau_proto::BLOB_FRAME_BYTES],
                eof: true,
            }),
        },
        &scheduler,
        &output,
    );
    assert!(output_rx.try_recv().is_err());
    drop(rx);
}

/// Installs a live upload waiting for a write response.
fn pending_export(
    manager: &mut BlobTransferManager,
) -> (
    BlobRequestId,
    ToolStarted,
    Output,
    mpsc::Receiver<tau_proto::HarnessInputMessage>,
) {
    manager.bind_session("blob-session".parse().expect("session id"));
    let (invoke, lifecycle, output, rx) = active_invocation("upload-error", EXPORT_TOOL_NAME);
    let mut upload = BlobUpload::new(b"x".to_vec()).expect("upload");
    upload
        .accept(tau_proto::BlobValue::Upload {
            upload: "known-upload".parse().expect("upload id"),
        })
        .expect("accept upload");
    let request_id: BlobRequestId = "upload-error-request".parse().expect("request id");
    manager
        .requests
        .insert(request_id.clone(), invoke.call_id.clone());
    manager.transfers.insert(
        invoke.call_id.clone(),
        Transfer::Export {
            reservation: None,
            directory: false,
            invoke: invoke.clone(),
            lifecycle,
            upload,
            retry: tau_client::RetryBackoff::default(),
        },
    );
    (request_id, invoke, output, rx)
}

/// Persistent Busy exhausts the budget, while other errors give up
/// immediately. Both abort the live upload once and ignore late replies.
#[test]
fn correlated_upload_error_aborts_known_upload_once() {
    for (error, retries, explanation) in [
        (
            BlobError::Busy,
            6,
            "blob storage is still busy after retries; let other blob operations finish before retrying this tool call",
        ),
        (
            BlobError::Invalid,
            0,
            "blob request or response was invalid",
        ),
    ] {
        let (mut runtime, captured) = live_blob_manager();
        let manager = runtime.state_mut();
        let (mut request_id, invoke, output, rx) = pending_export(manager);
        let scheduler = WorkScheduler::new(Default::default());
        let reply = |id| BlobResult {
            request_id: id,
            result: Err(error),
        };
        for _ in 0..retries {
            manager.handle_result(reply(request_id.clone()), &scheduler, &output);
            let at = manager.retry_deadline().expect("parked retry");
            manager.retry_due(at - Duration::from_nanos(1), &output);
            assert!(manager.requests.is_empty(), "must wait before resending");
            assert!(rx.try_recv().is_err());

            manager.retry_due(at, &output);
            let next = manager
                .requests
                .keys()
                .next()
                .expect("resent write")
                .clone();
            assert_ne!(request_id, next);
            request_id = next;
        }
        manager.handle_result(reply(request_id.clone()), &scheduler, &output);
        assert!(manager.transfers.is_empty());
        assert!(manager.requests.is_empty());
        assert_eq!(manager.retry_deadline(), None);
        assert_eq!(expect_tool_error(&rx).explanation(), explanation);

        let is_abort = |op: &tau_proto::BlobOp| matches!(op, tau_proto::BlobOp::Abort { upload } if upload.as_str() == "known-upload");
        let release = captured.wait_for_blob_op(is_abort);
        manager.handle_result(reply(request_id), &scheduler, &output);
        manager.handle_result(
            BlobResult {
                request_id: release.request_id,
                result: Ok(tau_proto::BlobValue::Done),
            },
            &scheduler,
            &output,
        );
        manager.cancel(&invoke.call_id, &output);
        manager.shutdown();
        assert!(rx.try_recv().is_err());
        runtime.finish().expect("finish client fixture");
        assert_eq!(captured.blob_op_count(is_abort), 1);
        assert_eq!(
            captured.blob_op_count(|op| matches!(op, tau_proto::BlobOp::Write { .. })),
            retries,
        );
    }
}

/// A cancelled parked export sends Abort, not the due retry, and late
/// responses for the retired write cannot park it again.
#[test]
fn cancelling_parked_export_retires_retry() {
    let (mut runtime, captured) = live_blob_manager();
    let manager = runtime.state_mut();
    let (request_id, invoke, output, rx) = pending_export(manager);
    let scheduler = WorkScheduler::new(Default::default());
    let busy = BlobResult {
        request_id,
        result: Err(BlobError::Busy),
    };
    manager.handle_result(busy.clone(), &scheduler, &output);
    let at = manager.retry_deadline().expect("parked retry");
    manager.cancel(&invoke.call_id, &output);
    manager.handle_result(busy, &scheduler, &output);
    manager.retry_due(at, &output);
    assert_eq!(manager.retry_deadline(), None);
    let tau_proto::HarnessInputMessage::Emit(emit) = rx.try_recv().expect("cancellation terminal")
    else {
        panic!("expected terminal emit");
    };
    assert!(
        matches!(*emit.event, Event::ToolCancelledReported(cancelled) if cancelled.call_id == invoke.call_id)
    );
    assert!(rx.try_recv().is_err());
    runtime.finish().expect("finish client fixture");
    assert_eq!(
        captured.blob_op_count(|op| matches!(op, tau_proto::BlobOp::Abort { upload } if upload.as_str() == "known-upload")),
        1,
    );
    assert_eq!(
        captured.blob_op_count(|op| matches!(op, tau_proto::BlobOp::Write { .. })),
        0,
    );
}

/// Ensures a correlated terminal download error releases its known server read
/// with one real Close and never publishes imported bytes.
#[test]
fn correlated_download_error_closes_known_read_once() {
    let (mut runtime, captured) = live_blob_manager();
    let manager = runtime.state_mut();
    manager.bind_session("blob-session".parse().expect("session id"));
    let (invoke, lifecycle, output, rx) = active_invocation("download-error", IMPORT_TOOL_NAME);
    let key = tau_proto::BlobKey::from_digest(blake3::hash(b"x").to_hex().as_str()).expect("key");
    let descriptor = tau_proto::BlobDescriptor::new(key.clone(), 1).expect("descriptor");
    let mut download = BlobDownload::new(key);
    download
        .accept(tau_proto::BlobValue::Opened {
            read: "known-read".parse().expect("read id"),
            descriptor,
        })
        .expect("accept opened");
    let request_id: BlobRequestId = "download-error-request".parse().expect("request id");
    manager
        .requests
        .insert(request_id.clone(), invoke.call_id.clone());
    manager.transfers.insert(
        invoke.call_id.clone(),
        Transfer::Import {
            retry: Default::default(),
            reservation: None,
            continuation: None,
            invoke,
            lifecycle,
            download,
        },
    );

    manager.handle_result(
        BlobResult {
            request_id,
            result: Err(BlobError::Io),
        },
        &WorkScheduler::new(Default::default()),
        &output,
    );

    captured.wait_for_blob_op(
        |op| matches!(op, tau_proto::BlobOp::Close { read } if read.as_str() == "known-read"),
    );
    assert_eq!(
        expect_tool_error(&rx).explanation(),
        "blob storage I/O failed"
    );
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
    runtime.finish().expect("finish client fixture");
    assert_eq!(
        captured.blob_op_count(
            |op| matches!(op, tau_proto::BlobOp::Close { read } if read.as_str() == "known-read")
        ),
        1
    );
}

/// Ensures a later local admission failure drops the transfer only after a real
/// best-effort Abort attempt, while an initial failure invents no identity.
#[test]
fn local_request_failure_releases_only_known_transfer_identity() {
    let (mut runtime, captured) = live_blob_manager();
    let manager = runtime.state_mut();
    manager.bind_session("blob-session".parse().expect("session id"));
    let (invoke, lifecycle, output, rx) = active_invocation("local-error", EXPORT_TOOL_NAME);
    let mut upload = BlobUpload::new(b"x".to_vec()).expect("upload");
    upload
        .accept(tau_proto::BlobValue::Upload {
            upload: "local-known-upload".parse().expect("upload id"),
        })
        .expect("accept upload");
    manager.transfers.insert(
        invoke.call_id.clone(),
        Transfer::Export {
            reservation: None,
            directory: false,
            invoke: invoke.clone(),
            lifecycle,
            upload,
            retry: tau_client::RetryBackoff::default(),
        },
    );
    manager.reject_next_request = true;

    manager.start_next(&invoke.call_id, &output);

    captured.wait_for_blob_op(
        |op| matches!(op, tau_proto::BlobOp::Abort { upload } if upload.as_str() == "local-known-upload"),
    );
    assert!(manager.transfers.is_empty());
    assert_eq!(
        expect_tool_error(&rx).explanation(),
        "blob request failed: tau client detached FIFO or frame byte limit is exhausted"
    );

    let (initial, initial_lifecycle, initial_output, initial_rx) =
        active_invocation("initial-error", EXPORT_TOOL_NAME);
    manager.transfers.insert(
        initial.call_id.clone(),
        Transfer::Export {
            reservation: None,
            directory: false,
            invoke: initial.clone(),
            lifecycle: initial_lifecycle,
            upload: BlobUpload::new(b"x".to_vec()).expect("upload"),
            retry: tau_client::RetryBackoff::default(),
        },
    );
    manager.reject_next_request = true;
    manager.start_next(&initial.call_id, &initial_output);
    assert_eq!(
        expect_tool_error(&initial_rx).explanation(),
        "blob request failed: tau client detached FIFO or frame byte limit is exhausted"
    );
    runtime.finish().expect("finish client fixture");
    assert_eq!(
        captured.blob_op_count(|op| matches!(op, tau_proto::BlobOp::Abort { .. })),
        1,
        "an initial Begin failure must not invent an upload identity"
    );
}

/// Ensures failure to admit best-effort cleanup cannot replace or duplicate the
/// original correlated tool error.
#[test]
fn cleanup_admission_failure_preserves_original_terminal() {
    let (mut runtime, captured) = live_blob_manager();
    captured.fail_writes();
    let handle = runtime.handle();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let request = tau_proto::BlobRequest {
            request_id: "force-writer-close".parse().expect("request id"),
            expected_session_id: "blob-session".parse().expect("session id"),
            op: tau_proto::BlobOp::Available,
        };
        if handle
            .send_detached(tau_proto::HarnessInputMessage::BlobRequest(request))
            .is_err()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "client writer did not close after forced failure"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let manager = runtime.state_mut();
    manager.bind_session("blob-session".parse().expect("session id"));
    let (invoke, lifecycle, output, rx) = active_invocation("cleanup-fails", EXPORT_TOOL_NAME);
    let mut upload = BlobUpload::new(b"x".to_vec()).expect("upload");
    upload
        .accept(tau_proto::BlobValue::Upload {
            upload: "cleanup-fails-upload".parse().expect("upload id"),
        })
        .expect("accept upload");
    let request_id: BlobRequestId = "cleanup-fails-request".parse().expect("request id");
    manager
        .requests
        .insert(request_id.clone(), invoke.call_id.clone());
    manager.transfers.insert(
        invoke.call_id.clone(),
        Transfer::Export {
            reservation: None,
            directory: false,
            invoke,
            lifecycle,
            upload,
            retry: tau_client::RetryBackoff::default(),
        },
    );

    manager.handle_result(
        BlobResult {
            request_id,
            result: Err(BlobError::Integrity),
        },
        &WorkScheduler::new(Default::default()),
        &output,
    );

    assert_eq!(
        expect_tool_error(&rx).explanation(),
        "blob size or digest verification failed"
    );
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
    let _ = runtime.finish();
}

/// A cancellation terminal can precede local import settlement. Even then an
/// unlock must wait through the writer and cleanup of any undelivered file.
#[test]
fn response_barriers_join_cancelled_import_write_and_cleanup() {
    use tau_proto::{BlobValue, ToolName};

    use crate::cwd_state::CwdState;
    use crate::response_order::{Orders, Start};
    for cancel_before_write in [true, false] {
        let mut manager = BlobTransferManager::unavailable();
        let scheduler = WorkScheduler::new(Default::default());
        let registry = ToolLifecycleRegistry::default();
        let (mut invoke, _, output, rx) = active_invocation("ordered-import", IMPORT_TOOL_NAME);
        invoke.invocation_policy.response_phase = Some(Box::new(tau_proto::ToolResponsePhase {
            declaration: tau_proto::ObservationId::random(),
            preceding_barriers: 0,
        }));
        let cwd = CwdState::new();
        let mut orders = Orders::default();
        let start = |invoke: ToolStarted| Start {
            cwd: cwd.snapshot(&invoke.agent_id),
            local: invoke.tool_name.clone(),
            invoke,
        };
        let (_, scoped) = orders
            .admit(start(invoke.clone()), &output)
            .expect("immediate import");
        let mut unlock = invoke.clone();
        unlock.call_id = "unlock".into();
        unlock.tool_name = ToolName::new("dir_lock");
        assert!(orders.admit(start(unlock), &output).is_none());
        let id = invoke.call_id.clone();
        let lifecycle = registry.admit(
            id.clone(),
            invoke.tool_name.clone(),
            invoke.agent_id.clone(),
            scoped,
        );
        assert!(lifecycle.start_effect());
        let key =
            tau_proto::BlobKey::from_digest(blake3::hash(b"x").to_hex().as_str()).expect("key");
        let mut download = BlobDownload::new(key.clone());
        download
            .accept(BlobValue::Opened {
                read: "known-read".parse().expect("read"),
                descriptor: tau_proto::BlobDescriptor::new(key, 1).expect("descriptor"),
            })
            .expect("open");
        download
            .accept(BlobValue::Chunk {
                offset: 0,
                bytes: b"x".to_vec(),
                eof: true,
            })
            .expect("chunk");
        let request_id: BlobRequestId = "close".parse().expect("request");
        manager.requests.insert(request_id.clone(), id.clone());
        manager.transfers.insert(
            id.clone(),
            Transfer::Import {
                retry: Default::default(),
                reservation: None,
                continuation: None,
                invoke,
                lifecycle,
                download,
            },
        );
        let (hit, paused) = mpsc::sync_channel(1);
        let (resume, go) = mpsc::channel();
        registry.pause_after_dequeue(hit, go);
        manager.handle_result(
            BlobResult {
                request_id,
                result: Ok(BlobValue::Done),
            },
            &scheduler,
            &output,
        );
        paused
            .recv_timeout(Duration::from_secs(2))
            .expect("paused import");
        if cancel_before_write {
            manager.cancel(&id, &output);
            assert!(orders.drain(&cwd, &output).is_empty());
        }
        resume.send(()).expect("resume");
        drop(scheduler); // Join the worker, leaving its completion queued.
        let path = if cancel_before_write {
            None
        } else {
            manager.cancel(&id, &output);
            let queue = manager.control.queue.lock().expect("queue");
            let Some(Command::ImportWritten {
                result: Ok(temp), ..
            }) = queue.front()
            else {
                panic!("import completion")
            };
            assert!(temp.path().exists());
            Some(temp.path().to_owned())
        };
        assert!(
            matches!(rx.try_recv(),Ok(tau_proto::HarnessInputMessage::Emit(emit)) if matches!(*emit.event, Event::ToolCancelledReported(_)))
        );
        assert!(orders.drain(&cwd, &output).is_empty());
        manager.drain(&WorkScheduler::new(Default::default()), &output);
        assert!(path.is_none_or(|p| !p.exists()));
        let ready = orders.drain(&cwd, &output);
        assert_eq!(ready[0].0.invoke.call_id.as_str(), "unlock");
    }
}
