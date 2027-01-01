//! Tests for extension lifecycle behavior.

use std::collections::HashSet;

use super::*;

/// Keeps both shell surfaces focused on the active locking rule without
/// exposing configuration choices, while preserving directory-lock registration
/// defaults.
#[test]
fn shell_descriptions_only_include_active_directory_lock_guidance() {
    let rule = "Commands are inferred read-write only while the agent holds a matching directory lock; otherwise they are read-only.";
    for enabled in [false, true] {
        let tools = registered_tool_specs(enabled);
        for name in [SHELL_TOOL_NAME, GPT_SHELL_TOOL_NAME] {
            let tool = tools
                .iter()
                .find(|tool| tool.name.as_str() == name)
                .expect("shell tool remains registered");
            let description = tool.description.as_deref().expect("shell description");
            assert_eq!(description.contains(rule), enabled);
            assert!(!description.contains("directory locking"));
            if !enabled {
                assert!(!description.contains("dir_lock"));
                assert!(!description.contains("read-only"));
                assert!(!description.contains("read-write"));
            }
            assert_eq!(tool.enabled_by_default, name == SHELL_TOOL_NAME);
        }
        let lock = tools
            .iter()
            .find(|tool| tool.name.as_str() == DIR_LOCK_TOOL_NAME)
            .expect("directory-lock tool remains registered");
        assert_eq!(lock.enabled_by_default, enabled);
    }
}

/// Keeps default blob transfers independent of shell-read filtering while
/// preserving blob direction and turn data-fetch classification.
#[test]
fn blob_transfer_declarations_are_not_shell_read_tools() {
    let tools = registered_tool_specs(false);
    let import = tools
        .iter()
        .find(|tool| tool.name.as_str() == IMPORT_TOOL_NAME)
        .expect("import tool");
    let schema = import.parameters.as_ref().expect("import parameters");
    assert_eq!(
        schema["properties"]["key"]["pattern"],
        tau_proto::BLOB_ARGUMENT_PATTERN
    );
    let pattern = regex::Regex::new(
        schema["properties"]["key"]["pattern"]
            .as_str()
            .expect("key pattern"),
    )
    .expect("valid key regex");
    let key = "0123456789abcdef01234567";
    for text in [
        key.to_owned(),
        format!("tau-blob:{key}"),
        format!("<tau-blob:{key}>"),
    ] {
        assert!(pattern.is_match(&text));
        assert_eq!(
            tau_proto::parse_blob_reference(&text)
                .expect("accepted spelling")
                .as_str(),
            key
        );
    }
    for invalid in [
        "a".repeat(64),
        "A".repeat(24),
        format!("tau-blob:{key}/data"),
        format!("tau-blob:{key}?query"),
        format!("tau-blob:{key}#fragment"),
        format!("<{key}>"),
        format!(" {key}"),
        format!("{key}\n"),
    ] {
        assert!(!pattern.is_match(&invalid), "{invalid}");
        assert!(
            tau_proto::parse_blob_reference(&invalid).is_err(),
            "{invalid}"
        );
    }
    for (name, direction) in [
        (EXPORT_TOOL_NAME, "blob:write"),
        (IMPORT_TOOL_NAME, "blob:read"),
    ] {
        let tool = tools
            .iter()
            .find(|tool| tool.name.as_str() == name)
            .expect("transfer tool");
        assert!(tool.enabled_by_default, "{name}");
        assert_eq!(
            tool.tags,
            tool_tags(&[direction, tau_proto::TURN_DATA_FETCH_TOOL_TAG]),
            "{name}"
        );
    }
}

/// Drives one fake Blob RPC operation and returns the request payload.
fn next_blob_request(reader: &mut TestExtensionReader) -> tau_proto::BlobRequest {
    loop {
        let message = reader
            .read_raw_message()
            .expect("read extension output")
            .expect("extension output");
        if let HarnessInputMessage::BlobRequest(request) = message {
            return request;
        }
    }
}

/// Sends one exact-correlated fake Blob RPC result.
fn send_blob_result(
    writer: &mut TestExtensionWriter,
    request_id: tau_proto::BlobRequestId,
    result: Result<tau_proto::BlobValue, tau_proto::BlobError>,
) {
    writer
        .write_frame(&HarnessOutputMessage::BlobResult(Box::new(
            tau_proto::BlobResult { request_id, result },
        )))
        .expect("blob result");
    writer.flush().expect("flush blob result");
}

/// Injects Busy and reads the identical operation under a new request ID,
/// without sending any other input to wake the extension.
fn retry_busy_blob_op(
    reader: &mut TestExtensionReader,
    writer: &mut TestExtensionWriter,
    original: tau_proto::BlobRequest,
) -> tau_proto::BlobRequest {
    send_blob_result(
        writer,
        original.request_id.clone(),
        Err(tau_proto::BlobError::Busy),
    );
    let retry = next_blob_request(reader);
    assert_eq!(retry.op, original.op);
    assert_ne!(retry.request_id, original.request_id);
    retry
}

/// Fill the original-byte budget with four tiny imports. A burst of blocked
/// imports and exports must leave a worker free to finalize an active import.
#[test]
fn blob_buffer_contention_allows_import_finalization_and_wakes_waiters() {
    use tau_proto::{BlobDescriptor, BlobIdentity, BlobOp, BlobValue};

    let (mut reader, mut writer, done) = spawn_extension_with_exit();
    let deadline = reader.arm_deadline(Instant::now() + Duration::from_secs(5));
    drain_startup(&mut reader);
    writer
        .write_event(&Event::SessionStarted(tau_proto::SessionStarted {
            session_id: "blob-session".parse().expect("session id"),
            reason: tau_proto::SessionStartReason::Initial,
        }))
        .expect("session start");

    let root = TempDir::new().expect("source directory");
    let source = root.path().join("waiter.txt");
    fs::write(&source, b"export after capacity returns").expect("source file");
    let bytes = b"tiny import";
    let descriptor = BlobDescriptor::from_bytes(
        bytes,
        BlobIdentity::metadata(Some("import.txt".into()), None).expect("metadata"),
    )
    .expect("descriptor");
    let key = descriptor.key.to_string();
    let mut closes = Vec::new();
    for index in 0..4 {
        let call_id = format!("holding-{index}");
        writer
            .write_event(&tool_started(
                &call_id,
                IMPORT_TOOL_NAME,
                cbor_text_map(vec![("key", &key)]),
                &call_id,
            ))
            .expect("holding import");
        writer.flush().expect("flush import");
        let open = next_blob_request(&mut reader);
        assert!(matches!(open.op, BlobOp::Open { .. }));
        send_blob_result(
            &mut writer,
            open.request_id,
            Ok(BlobValue::Opened {
                read: format!("read-{index}").parse().expect("read id"),
                descriptor: descriptor.clone(),
            }),
        );
        let read = next_blob_request(&mut reader);
        assert!(matches!(read.op, BlobOp::Read { .. }));
        send_blob_result(
            &mut writer,
            read.request_id,
            Ok(BlobValue::Chunk {
                offset: 0,
                bytes: bytes.to_vec(),
                eof: true,
            }),
        );
        let close = next_blob_request(&mut reader);
        assert!(matches!(close.op, BlobOp::Close { .. }));
        closes.push(close.request_id);
    }

    // Fill the 32 Cheap slots: four are retained by the live imports.
    // Submit from distinct agents to bypass per-agent ordering.
    for index in 0..28 {
        let call_id = format!("waiting-{index}");
        let (tool, args) = if index == 1 {
            (
                EXPORT_TOOL_NAME,
                cbor_text_map(vec![("path", source.to_str().expect("path"))]),
            )
        } else {
            (IMPORT_TOOL_NAME, cbor_text_map(vec![("key", &key)]))
        };
        writer
            .write_event(&tool_started(&call_id, tool, args, &call_id))
            .expect("queue blob waiter");
    }
    writer
        .write_event(&Event::ToolCancelRequest(tau_proto::ToolCancelRequest {
            target_call_id: "waiting-0".into(),
        }))
        .expect("cancel parked import");
    for id in ["replacement", "overflow"] {
        writer
            .write_event(&tool_started(
                id,
                IMPORT_TOOL_NAME,
                cbor_text_map(vec![("key", &key)]),
                id,
            ))
            .expect("fill or overflow lane");
    }
    writer.flush().expect("flush waiters");

    let mut cancelled = 0;
    loop {
        match reader
            .read_raw_message()
            .expect("waiter progress")
            .expect("message")
        {
            HarnessInputMessage::Emit(emit) => match *emit.event {
                Event::ToolCancelledReported(event) if event.call_id.as_str() == "waiting-0" => {
                    cancelled += 1;
                }
                Event::ToolErrorReported(error) if error.call_id.as_str() == "overflow" => {
                    assert!(error.explanation().contains("queue limit is 32"));
                    break;
                }
                Event::ToolErrorReported(error) => panic!("premature error: {error:?}"),
                _ => {}
            },
            HarnessInputMessage::BlobRequest(request) => {
                panic!("new transfer without capacity: {:?}", request.op);
            }
            _ => {}
        }
    }
    assert_eq!(cancelled, 1);

    for close in closes {
        send_blob_result(&mut writer, close, Ok(BlobValue::Done));
    }
    let mut completed = HashSet::new();
    let mut opened = 0;
    let mut began = 0;
    while completed.len() < 4 || opened < 3 || began < 1 {
        match reader
            .read_raw_message()
            .expect("import finalization")
            .expect("message")
        {
            HarnessInputMessage::Emit(emit) => match *emit.event {
                Event::ToolResultReported(event) => {
                    assert!(event.call_id.as_str().starts_with("holding-"));
                    assert!(completed.insert(event.call_id));
                    let path =
                        Path::new(cbor_map_text(&event.result, "path").expect("private path"));
                    assert_eq!(fs::read(path).expect("imported bytes"), bytes);
                    fs::remove_dir_all(path.parent().expect("private parent")).expect("cleanup");
                }
                Event::ToolCancelledReported(event) if event.call_id.as_str() == "waiting-0" => {
                    panic!("duplicate cancellation");
                }
                Event::ToolErrorReported(error) => panic!("unexpected transfer error: {error:?}"),
                _ => {}
            },
            HarnessInputMessage::BlobRequest(request) => match request.op {
                BlobOp::Begin { .. } => began += 1,
                BlobOp::Open { .. } => opened += 1,
                op => panic!("unexpected transfer operation: {op:?}"),
            },
            _ => {}
        }
    }
    assert_eq!((began, opened), (1, 3));
    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush disconnect");
    deadline
        .stream()
        .shutdown(Shutdown::Write)
        .expect("close the harness input");
    while let Some(message) = reader.read_raw_message().expect("shutdown output") {
        if let HarnessInputMessage::BlobRequest(request) = message {
            assert!(
                !matches!(request.op, BlobOp::Begin { .. } | BlobOp::Open { .. }),
                "shutdown released capacity before retiring parked calls",
            );
        }
    }
    done.recv_timeout(Duration::from_secs(2))
        .expect("scheduler shutdown")
        .expect("clean exit");
    deadline.finish();
}

/// Ensures export preserves original bytes and import produces a private local
/// file for ordinary filesystem consumers.
#[test]
fn blob_export_import_round_trip_preserves_original_and_private_path() {
    blob_roundtrip(false, false);
}

/// Immutable directory metadata survives key-only RPC import, and extraction
/// returns a private directory with binary/empty members.
#[test]
fn directory_blob_round_trip_with_key_only_import() {
    blob_roundtrip(true, false);
}

/// A regular tar.zst file stays a file even when its bytes exactly match a
/// directory export. Filesystem kind chooses immutable blob media metadata.
#[test]
fn encoded_directory_file_round_trip_preserves_file_kind() {
    blob_roundtrip(true, true);
}

fn blob_roundtrip(directory: bool, preencoded: bool) {
    let tempdir = TempDir::new().expect("tempdir");
    let basename = if preencoded {
        "original.tar.zst"
    } else {
        "original.png"
    };
    let source = tempdir.path().join(basename);
    let original = if directory {
        fs::create_dir(&source).expect("source directory");
        fs::create_dir(source.join("empty")).expect("empty member");
        fs::write(source.join("data"), [0, 255, 1]).expect("binary member");
        tau_blob::pack(&source, tau_blob::Limits::default(), || false).expect("expected bundle")
    } else {
        image::DynamicImage::new_rgba8(2, 2)
            .save(&source)
            .expect("write png");
        fs::read(&source).expect("read png")
    };
    if preencoded {
        fs::remove_dir_all(&source).expect("replace source tree");
        fs::write(&source, &original).expect("write already-encoded bundle");
    }
    let directory = directory && !preencoded;
    let descriptor = tau_proto::BlobDescriptor::from_bytes(
        &original,
        tau_proto::BlobIdentity::metadata(
            Some(basename.into()),
            Some(
                if directory {
                    tau_blob::DIRECTORY_MIME
                } else if preencoded {
                    "application/zstd"
                } else {
                    "application/x-custom"
                }
                .into(),
            ),
        )
        .expect("metadata"),
    )
    .expect("descriptor");
    let key = descriptor.key.clone();

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);
    let source_text = source.display().to_string();
    let mut arguments = vec![("path", source_text.as_str())];
    if !preencoded {
        arguments.push(("mime_type", "application/x-custom"));
    }
    writer
        .write_event(&Event::SessionStarted(tau_proto::SessionStarted {
            session_id: "blob-session".parse().expect("session id"),
            reason: tau_proto::SessionStartReason::Initial,
        }))
        .expect("session start");
    writer
        .write_event(&tool_started(
            "export-call",
            EXPORT_TOOL_NAME,
            cbor_text_map(arguments),
            "agent-blob",
        ))
        .expect("export");
    writer.flush().expect("flush export");

    assert_pending(&mut reader, "export-call", &source_text);
    let begin = next_blob_request(&mut reader);
    assert!(matches!(begin.op, tau_proto::BlobOp::Begin { .. }));
    let begin = if !directory && !preencoded {
        retry_busy_blob_op(&mut reader, &mut writer, begin)
    } else {
        begin
    };
    send_blob_result(
        &mut writer,
        begin.request_id,
        Ok(tau_proto::BlobValue::Upload {
            upload: "upload-1".parse().expect("upload id"),
        }),
    );
    let write = next_blob_request(&mut reader);
    let tau_proto::BlobOp::Write { bytes, .. } = &write.op else {
        panic!("expected write");
    };
    assert_eq!(bytes, &original);
    let write = if !directory && !preencoded {
        retry_busy_blob_op(&mut reader, &mut writer, write)
    } else {
        write
    };
    send_blob_result(
        &mut writer,
        write.request_id,
        Ok(tau_proto::BlobValue::Written {
            next_offset: original.len() as u64,
        }),
    );
    let finalize = next_blob_request(&mut reader);
    assert!(matches!(finalize.op, tau_proto::BlobOp::Finalize { .. }));
    let finalize = if !directory && !preencoded {
        retry_busy_blob_op(&mut reader, &mut writer, finalize)
    } else {
        finalize
    };
    send_blob_result(
        &mut writer,
        finalize.request_id,
        Ok(tau_proto::BlobValue::Descriptor(descriptor.clone())),
    );
    let export = reader.read_event().expect("export result").expect("event");
    let Event::ToolResult(export) = export else {
        panic!("expected export result");
    };
    let reference = key.to_string();
    assert_eq!(
        cbor_map_text(&export.result, "blob"),
        Some(reference.as_str())
    );
    assert_eq!(tau_proto::cbor_int_field(&export.result, "size"), None);
    let rendered_export = tau_proto::ToolResponse::from_cbor(&export.result).render();
    assert_eq!(
        rendered_export,
        format!(
            "kind: {}\nblob: {reference}",
            if directory { "directory" } else { "file" }
        )
    );
    assert_eq!(cbor_map_text(&export.result, "filename"), None);
    assert_eq!(cbor_map_text(&export.result, "mime_type"), None);
    assert_eq!(
        cbor_map_text(&export.result, "kind"),
        Some(if directory { "directory" } else { "file" })
    );
    let display = export.display.as_ref().expect("export display");
    assert_eq!(display.args, source_text);
    assert_eq!(display.blobs, [(&descriptor).into()]);
    assert_eq!(display.blob_output, None);
    assert_eq!(display.stats.bytes, None);
    assert_eq!(display.status, tau_proto::ToolUseStatus::Success);
    assert_eq!(
        display.payload,
        Some(tau_proto::ToolUsePayload::Text {
            text: format!("blob: {reference}"),
        })
    );

    writer
        .write_event(&tool_started(
            "import-call",
            IMPORT_TOOL_NAME,
            cbor_text_map(vec![("key", reference.as_str())]),
            "agent-blob",
        ))
        .expect("import");
    writer.flush().expect("flush import");
    assert_pending(&mut reader, "import-call", &tau_proto::blob_uri(&key));
    let open = next_blob_request(&mut reader);
    let open = if !directory && !preencoded {
        retry_busy_blob_op(&mut reader, &mut writer, open)
    } else {
        open
    };
    assert!(matches!(open.op, tau_proto::BlobOp::Open { .. }));
    send_blob_result(
        &mut writer,
        open.request_id,
        Ok(tau_proto::BlobValue::Opened {
            read: "read-1".parse().expect("read id"),
            descriptor: descriptor.clone(),
        }),
    );
    let read = next_blob_request(&mut reader);
    let read = if !directory && !preencoded {
        retry_busy_blob_op(&mut reader, &mut writer, read)
    } else {
        read
    };
    send_blob_result(
        &mut writer,
        read.request_id,
        Ok(tau_proto::BlobValue::Chunk {
            offset: 0,
            bytes: original.clone(),
            eof: true,
        }),
    );
    let close = next_blob_request(&mut reader);
    let close = if !directory && !preencoded {
        retry_busy_blob_op(&mut reader, &mut writer, close)
    } else {
        close
    };
    assert!(matches!(close.op, tau_proto::BlobOp::Close { .. }));
    send_blob_result(
        &mut writer,
        close.request_id,
        Ok(tau_proto::BlobValue::Done),
    );
    let imported = reader.read_event().expect("import result").expect("event");
    let Event::ToolResult(imported) = imported else {
        panic!("expected import result");
    };
    assert_eq!(
        tau_proto::cbor_int_field(&imported.result, "size"),
        Some(original.len() as i128)
    );
    let rendered_import = tau_proto::ToolResponse::from_cbor(&imported.result).render();
    assert!(rendered_import.contains(&format!("size: {}\n", original.len())));
    assert!(rendered_import.contains("path: "));
    let path = PathBuf::from(cbor_map_text(&imported.result, "path").expect("import path"));
    assert_eq!(
        cbor_map_text(&imported.result, "mime_type"),
        descriptor.identity.mime_type()
    );
    if !directory {
        assert_eq!(
            path.file_name().expect("imported blob has a filename"),
            basename
        );
        assert!(
            path.parent()
                .expect("imported blob has a parent directory")
                .file_name()
                .expect("imported blob parent has a directory name")
                .to_string_lossy()
                .starts_with("tau-blob-")
        );
    }
    let display = imported.display.as_ref().expect("import display");
    assert_eq!(display.args, path.display().to_string());
    assert_eq!(display.blobs, [(&descriptor).into()]);
    assert_eq!(display.blob_output, None);
    assert_eq!(display.stats.bytes, Some(original.len() as u64));
    assert_eq!(display.status, tau_proto::ToolUseStatus::Success);
    assert_eq!(
        display.payload,
        Some(tau_proto::ToolUsePayload::Text {
            text: format!("blob: {reference}"),
        })
    );
    assert_eq!(
        cbor_map_text(&imported.result, "kind"),
        Some(if directory { "directory" } else { "file" })
    );
    if directory {
        assert!(path.join("empty").is_dir());
        assert_eq!(
            fs::read(path.join("data")).expect("imported member"),
            [0, 255, 1]
        );
    } else {
        assert_eq!(fs::read(&path).expect("imported bytes"), original);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).expect("metadata").permissions().mode() & 0o777,
            if directory { 0o700 } else { 0o600 }
        );
    }

    if directory {
        fs::remove_dir_all(path).expect("remove imported tree");
    } else {
        fs::remove_dir_all(path.parent().expect("imported blob has a parent directory"))
            .expect("remove imported parent");
    }
    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush disconnect");
}

#[test]
fn extension_finds_files() {
    let tempdir = TempDir::new().expect("tempdir");
    fs::create_dir_all(tempdir.path().join("src/nested")).expect("mkdir");
    fs::write(tempdir.path().join("src/lib.rs"), "pub fn one() {}\n").expect("write");
    fs::write(
        tempdir.path().join("src/nested/mod.rs"),
        "pub fn two() {}\n",
    )
    .expect("write");
    fs::write(tempdir.path().join("README.md"), "# hi\n").expect("write");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-1".into(),
            tool_name: tau_proto::ToolName::new(FIND_TOOL_NAME),
            arguments: CborValue::Map(vec![
                (
                    CborValue::Text("pattern".to_owned()),
                    CborValue::Text("**/*.rs".to_owned()),
                ),
                (
                    CborValue::Text("path".to_owned()),
                    CborValue::Text(tempdir.path().display().to_string()),
                ),
            ]),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let result = reader.read_event().expect("read").expect("result");
    let Event::ToolResult(result) = result else {
        panic!("expected tool result");
    };
    assert_eq!(result.tool_name, FIND_TOOL_NAME);
    assert_eq!(cbor_int_field(&result.result, "matches"), Some(2));
    let output = cbor_map_text(&result.result, "output").expect("output");
    assert!(output.contains("src/lib.rs"));
    assert!(output.contains("src/nested/mod.rs"));
    assert!(!output.contains("README.md"));

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn startup_declares_exact_shell_subscriptions_and_ready_after_publications() {
    let (mut reader, mut writer, _done) = spawn_configured(
        None,
        None,
        tau_proto::json_to_cbor(&serde_json::json!({
            "shell": {"allowlist": [{"command": "cargo *", "workdir": "/project/**"}]}
        })),
    );

    let hello = reader
        .read_raw_message()
        .expect("read hello")
        .expect("hello frame");
    assert!(matches!(hello, HarnessInputMessage::Hello(_)));

    let subscribe = reader
        .read_raw_message()
        .expect("read subscribe")
        .expect("subscribe frame");
    let HarnessInputMessage::Subscribe(subscribe) = subscribe else {
        panic!("expected Subscribe after Hello");
    };
    assert_eq!(
        subscribe.live_selectors,
        [
            EventSelector::Exact(EventName::TOOL_STARTED),
            EventSelector::Exact(EventName::TOOL_CANCEL_REQUEST),
            EventSelector::Exact(EventName::ACTION_INVOKE),
            EventSelector::Exact(EventName::SESSION_STARTED),
            EventSelector::Exact(EventName::SESSION_AGENT_LOADED),
            EventSelector::Exact(EventName::SESSION_AGENT_UNLOADED),
            EventSelector::Exact(EventName::AGENT_RUNTIME_UNAVAILABLE),
            EventSelector::Exact(EventName::AGENT_REPLAY_COMPLETE),
            EventSelector::Exact(EventName::HARNESS_AGENT_DISCOVERY_REFRESH_REQUESTED),
            EventSelector::Exact(EventName::HARNESS_AGENT_CONTEXT_INITIALIZED),
            EventSelector::Exact(EventName::AGENT_METADATA_SET),
            EventSelector::Exact(EventName::AGENT_METADATA_UNSET),
            EventSelector::Exact(EventName::SESSION_SHUTDOWN),
            EventSelector::Exact(EventName::AGENT_START_ACCEPTED),
            EventSelector::Exact(EventName::AGENT_START_RESULT),
            EventSelector::Exact(EventName::EXT_ACTIVITY_LEASE_RESULT),
            EventSelector::Exact(EventName::EXT_PASSIVE_CONTEXT_APPEND_RESULT),
            EventSelector::Exact(
                tau_shell_interaction::REQUEST_EVENT
                    .parse()
                    .expect("request name")
            ),
        ]
    );
    assert_eq!(
        subscribe.historical_selectors,
        [
            EventSelector::Exact(EventName::SESSION_STARTED),
            EventSelector::Exact(EventName::SESSION_AGENT_LOADED),
            EventSelector::Exact(EventName::SESSION_AGENT_UNLOADED),
            EventSelector::Exact(EventName::AGENT_METADATA_SET),
            EventSelector::Exact(EventName::AGENT_METADATA_UNSET),
        ]
    );

    for expected_tool in [
        ECHO_TOOL_NAME,
        READ_TOOL_NAME,
        TEXT_READ_TOOL_NAME,
        WRITE_TOOL_NAME,
        EXPORT_TOOL_NAME,
        IMPORT_TOOL_NAME,
        EDIT_TOOL_NAME,
        REPLACE_TOOL_NAME,
        APPLY_PATCH_TOOL_NAME,
        DIR_LOCK_TOOL_NAME,
        GREP_TOOL_NAME,
        FIND_TOOL_NAME,
        LS_TOOL_NAME,
        WORKDIR_TOOL_NAME,
        SHELL_TOOL_NAME,
        GPT_SHELL_TOOL_NAME,
        #[cfg(unix)]
        "socket_expose",
        #[cfg(unix)]
        "socket_forward",
        #[cfg(unix)]
        "socket_close",
    ] {
        let message = reader
            .read_raw_message()
            .expect("read startup tool")
            .expect("startup tool frame");
        let HarnessInputMessage::Emit(emit) = message else {
            panic!("expected tool registration before Ready, got {message:?}");
        };
        let Event::ToolRegistrationDeclared(register) = *emit.event else {
            panic!(
                "expected tool registration before Ready, got {:?}",
                emit.event
            );
        };
        assert_eq!(register.tool.name, expected_tool);
    }

    let mut fragments = Vec::new();
    for expected in [
        EventName::EXTENSION_CONTEXT_PROVIDER_REGISTER,
        EventName::EXTENSION_SESSION_CONTEXT_PROVIDER_REGISTER,
        EventName::EXTENSION_PROMPT_FRAGMENT_PUBLISH,
        EventName::ACTION_SCHEMA_DECLARED,
        EventName::EXTENSION_PROMPT_FRAGMENT_PUBLISH,
    ] {
        let message = reader
            .read_raw_message()
            .expect("read startup publication")
            .expect("startup publication frame");
        let HarnessInputMessage::Emit(emit) = message else {
            panic!("expected startup Emit before Ready, got {message:?}");
        };
        assert_eq!(emit.event.name(), expected);
        if let Event::ExtPromptFragmentPublish(publish) = *emit.event {
            assert!(!emit.persist);
            let template = publish.fragment.template;
            match publish.fragment.name.as_str() {
                "shell.workdir" => {
                    assert!(template.contains("### Shell workdirs"));
                    assert!(!template.contains("cargo *"));
                }
                "shell.allowlist" => assert!(template.contains(r#"command_glob: "cargo *""#)),
                other => panic!("unexpected startup fragment {other}"),
            }
            fragments.push(publish.fragment.name);
        }
    }
    assert_eq!(fragments, ["shell.workdir", "shell.allowlist"]);

    let ready = reader
        .read_raw_message()
        .expect("read ready")
        .expect("ready frame");
    assert!(
        matches!(ready, HarnessInputMessage::Ready(_)),
        "Ready must follow all startup publications, got {ready:?}"
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

/// Ensures the deterministic skill, AGENTS.md, and readiness batch uses
/// `persist=false` wire metadata for every session-discovery event.
#[test]
fn extension_reads_file() {
    let tempdir = TempDir::new().expect("tempdir");
    let file_path = tempdir.path().join("README.txt");
    fs::write(&file_path, "hello from file").expect("write fixture");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-1".into(),
            tool_name: tau_proto::ToolName::new(READ_TOOL_NAME),
            arguments: CborValue::Map(vec![(
                CborValue::Text("path".to_owned()),
                CborValue::Text(file_path.display().to_string()),
            )]),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let result = reader.read_event().expect("read").expect("result");
    let Event::ToolResult(result) = result else {
        panic!("expected tool result");
    };
    assert_eq!(result.tool_name, READ_TOOL_NAME);
    assert_eq!(
        optional_argument_text(&result.result, "line-numbered content"),
        Ok(Some("1(no_nl) hello from file".to_owned()))
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn extension_read_missing_file_reports_error() {
    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-1".into(),
            tool_name: tau_proto::ToolName::new(READ_TOOL_NAME),
            arguments: CborValue::Map(vec![(
                CborValue::Text("path".to_owned()),
                CborValue::Text("/definitely/missing/file.txt".to_owned()),
            )]),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let error = reader.read_event().expect("read").expect("error");
    let Event::ToolError(error) = error else {
        panic!("expected tool error");
    };
    assert!(!error.explanation().contains("failed to read"));
    assert!(error.explanation().contains("No such file or directory"));
    assert!(
        body_only_diagnostic(error.details.as_ref()),
        "read errors should not echo arguments"
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

/// Ensures an advertised replace invocation passes runtime admission and emits
/// one terminal result instead of being silently ignored by the dispatcher.
#[test]
fn extension_replace_dispatches_to_a_terminal_result() {
    let tempdir = TempDir::new().expect("tempdir");
    let path = tempdir.path().join("source.txt");
    fs::write(&path, "before\n").expect("write source");
    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    writer
        .write_event(&tool_started(
            "replace-terminal",
            REPLACE_TOOL_NAME,
            replace_arguments(&path, "before", "after"),
            "agent-replace",
        ))
        .expect("replace");
    writer.flush().expect("flush replace");
    assert_pending(
        &mut reader,
        "replace-terminal",
        path.to_str().expect("path"),
    );

    loop {
        match reader.read_event().expect("read").expect("event") {
            Event::ToolResult(result) if result.call_id.as_str() == "replace-terminal" => {
                assert_eq!(result.tool_name, REPLACE_TOOL_NAME);
                break;
            }
            Event::ToolError(error) if error.call_id.as_str() == "replace-terminal" => {
                panic!("replace unexpectedly failed: {error:?}");
            }
            _ => {}
        }
    }
    assert_eq!(fs::read_to_string(&path).expect("read result"), "after\n");
    writer
        .write_event(&tool_started(
            "replace-again",
            REPLACE_TOOL_NAME,
            replace_arguments(&path, "before", "after"),
            "agent-replace",
        ))
        .expect("replace");
    writer.flush().expect("flush");
    let Event::ToolError(error) = reader.read_event().expect("read").expect("event") else {
        panic!("expected failure")
    };
    assert_eq!(error.display.expect("error").args, path.to_string_lossy());
    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn extension_edit_creates_file() {
    let tempdir = TempDir::new().expect("tempdir");
    let file_path = tempdir.path().join("output.txt");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-1".into(),
            tool_name: tau_proto::ToolName::new(EDIT_TOOL_NAME),
            arguments: edit_arguments(
                &file_path,
                vec![context_half_open_edit(1, 1, "written content", "")],
            ),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let result = reader.read_event().expect("read").expect("result");
    let Event::ToolResult(result) = result else {
        panic!("expected tool result");
    };
    assert_eq!(result.tool_name, EDIT_TOOL_NAME);
    assert_eq!(
        fs::read_to_string(&file_path).expect("read back"),
        "written content\n"
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn extension_edit_rejects_oversized_existing_file_before_mutation() {
    let tempdir = TempDir::new().expect("tempdir");
    let file_path = tempdir.path().join("large.txt");
    let file = fs::File::create(&file_path).expect("create large file");
    file.set_len(TEST_SAFE_FILE_READ_LIMIT + 1)
        .expect("make sparse large file");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-oversized-edit".into(),
            tool_name: tau_proto::ToolName::new(EDIT_TOOL_NAME),
            arguments: edit_arguments(&file_path, vec![context_half_open_edit(1, 1, "x", "")]),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let error = reader.read_event().expect("read").expect("error");
    let Event::ToolError(error) = error else {
        panic!("expected tool error");
    };
    assert_eq!(error.tool_name, EDIT_TOOL_NAME);
    assert!(
        error
            .explanation()
            .contains("file is too large to read safely")
    );
    assert_eq!(
        fs::metadata(&file_path).expect("metadata").len(),
        TEST_SAFE_FILE_READ_LIMIT + 1
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn extension_edit_missing_parent_reports_short_error() {
    let tempdir = TempDir::new().expect("tempdir");
    let missing_parent = tempdir.path().join("missing-parent");
    let file_path = missing_parent.join("child.txt");
    fs::write(&missing_parent, "not a dir").expect("write blocker");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-1".into(),
            tool_name: tau_proto::ToolName::new(EDIT_TOOL_NAME),
            arguments: edit_arguments(&file_path, vec![context_half_open_edit(1, 1, "x", "")]),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let error = reader.read_event().expect("read").expect("error");
    let Event::ToolError(error) = error else {
        panic!("expected tool error");
    };
    assert_eq!(error.tool_name, EDIT_TOOL_NAME);
    assert!(!error.explanation().contains("failed to create directories"));
    assert!(
        !error
            .explanation()
            .contains(file_path.to_string_lossy().as_ref())
    );
    assert!(error.explanation().contains("Not a directory"));

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn extension_edit_directory_reports_short_error() {
    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-1".into(),
            tool_name: tau_proto::ToolName::new(EDIT_TOOL_NAME),
            arguments: edit_arguments(
                Path::new("/tmp"),
                vec![context_half_open_edit(1, 1, "x", "")],
            ),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let error = reader.read_event().expect("read").expect("error");
    let Event::ToolError(error) = error else {
        panic!("expected tool error");
    };
    assert_eq!(error.tool_name, EDIT_TOOL_NAME);
    assert!(!error.explanation().contains("failed to write"));
    assert!(error.explanation().contains("Is a directory"));

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn extension_edit_creates_directories() {
    let tempdir = TempDir::new().expect("tempdir");
    let file_path = tempdir.path().join("a/b/c/deep.txt");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-1".into(),
            tool_name: tau_proto::ToolName::new(EDIT_TOOL_NAME),
            arguments: edit_arguments(
                &file_path,
                vec![context_half_open_edit(1, 1, "deep content", "")],
            ),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let result = reader.read_event().expect("read").expect("result");
    assert!(matches!(result, Event::ToolResult(_)));
    assert_eq!(
        fs::read_to_string(&file_path).expect("read back"),
        "deep content\n"
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

/// Ensures a completed one-file freeform patch exposes the changed file only
/// through UI-only structured metadata, allowing the terminal to label hunks
/// without duplicating the compact model-visible result.
#[test]
fn extension_apply_patch_updates_file() {
    let tempdir = TempDir::new().expect("tempdir");
    let file_path = tempdir.path().join("patch.txt");
    fs::write(&file_path, "before\n").expect("write");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-before\n+after\n*** End Patch",
        file_path.display()
    );
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-patch-1".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(patch),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let result = reader.read_event().expect("read").expect("result");
    let Event::ToolResult(result) = result else {
        panic!("expected tool result");
    };
    assert_eq!(result.tool_name, APPLY_PATCH_TOOL_NAME);
    assert_eq!(
        fs::read_to_string(&file_path).expect("read back"),
        "after\n"
    );
    assert_eq!(
        tau_proto::ToolResponse::from_cbor(&result.result).render(),
        format!("format: status path...\n\nM {}", file_path.display())
    );
    let display = result.display.expect("apply_patch display");
    assert_eq!(display.args, file_path.display().to_string());
    assert_eq!(display.info_chips, ["1F"]);
    let Some(ToolUsePayload::Diffs { files }) = display.payload else {
        panic!("single-file apply_patch must retain its structured display path");
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, file_path.display().to_string());

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

/// Ensures an expected-lines mismatch leaves the target unchanged while
/// separating a safe single-line error header from multiline recovery details.
#[test]
fn extension_apply_patch_reports_context_mismatch_without_writing() {
    let tempdir = TempDir::new().expect("tempdir");
    let file_path = tempdir.path().join("patch.txt");
    fs::write(&file_path, "before\n").expect("write");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-missing\n+after\n*** End Patch",
        file_path.display()
    );
    let size = format!("{} B", patch.len());
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-patch-2".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(patch),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    assert_pending(&mut reader, "call-patch-2", &size);
    let error = reader.read_event().expect("read").expect("error");
    let Event::ToolError(error) = error else {
        panic!("expected tool error");
    };
    assert_eq!(error.tool_name, APPLY_PATCH_TOOL_NAME);
    assert_eq!(
        error
            .explanation()
            .split("\n\n")
            .next()
            .expect("diagnostic"),
        format!("Failed to find expected lines in {}", file_path.display())
    );
    assert!(!error.message.contains(['\n', '\r']));
    let expected_output = format!(
        "Failed to find expected lines in {}\n\nExpected lines in {}:\nmissing",
        file_path.display(),
        file_path.display()
    );
    assert_eq!(
        cbor_map_text(error.details.as_ref().expect("mismatch details"), "output"),
        Some(expected_output.as_str())
    );
    assert_eq!(
        fs::read_to_string(&file_path).expect("read back"),
        "before\n"
    );
    let display = error.display.expect("failed apply_patch display");
    assert!(display.args.is_empty());
    assert!(display.info_chips.is_empty());

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

/// Ensures apply_patch semantically escapes paths in model-visible summaries
/// and UI-only diffs so malicious filenames cannot inject fake records or
/// headers.
#[test]
fn extension_apply_patch_escapes_control_characters_in_paths() {
    let tempdir = TempDir::new().expect("tempdir");
    let file_path = tempdir.path().join("line\tbreak.txt");
    fs::write(&file_path, "before\n").expect("write");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-before\n+after\n*** End Patch",
        file_path.display()
    );
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-patch-escaped-success".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(patch),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let result = reader.read_event().expect("read").expect("result");
    let Event::ToolResult(result) = result else {
        panic!("expected tool result");
    };
    let output = tau_proto::ToolResponse::from_cbor(&result.result).render();
    assert_eq!(
        output,
        format!(
            "format: status path...\n\nM {}",
            crate::tools::find::escape_path_text(&file_path.to_string_lossy())
        )
    );
    assert!(
        output.contains("line\\tbreak.txt"),
        "escaped path missing: {output}"
    );
    assert!(
        !output.contains("line\tbreak.txt"),
        "path tab should be escaped in output: {output}"
    );
    let display = result.display.expect("apply_patch display");
    let Some(ToolUsePayload::Diffs { files }) = display.payload else {
        panic!("apply_patch display must preserve escaped path metadata");
    };
    assert_eq!(files.len(), 1);
    assert!(files[0].path.contains("line\\tbreak.txt"));
    assert!(!files[0].path.contains("line\tbreak.txt"));

    let created_path = tempdir.path().join("created\tfile.txt");
    let missing_path = tempdir.path().join("missing\tfile.txt");
    let patch = format!(
        "*** Begin Patch\n*** Add File: {}\n+hello\n*** Update File: {}\n@@\n-old\n+new\n*** End Patch",
        created_path.display(),
        missing_path.display(),
    );
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-patch-escaped-partial".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(patch),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let error = reader.read_event().expect("read").expect("error");
    let Event::ToolError(error) = error else {
        panic!("expected tool error");
    };
    assert!(
        error.explanation().contains("missing\\tfile.txt"),
        "escaped error path missing: {}",
        error.message
    );
    let display = error.display.expect("partial apply_patch display");
    let Some(ToolUsePayload::Diffs { files }) = display.payload else {
        panic!("partial apply_patch display must preserve the changed file path");
    };
    assert_eq!(files.len(), 1);
    assert!(files[0].path.contains("created\\tfile.txt"));
    assert!(!files[0].path.contains("created\tfile.txt"));
    let details = error.details.expect("partial changes details");
    let details = tau_proto::ToolOutput::from_cbor(&details).expect("explicit diagnostic");
    let CborValue::Map(entries) = details.machine_data().expect("partial change data") else {
        panic!("expected structured partial change details");
    };
    let partial_changes = entries
        .iter()
        .find_map(|(key, value)| match (key, value) {
            (CborValue::Text(key), CborValue::Array(changes)) if key == "partial_changes" => {
                Some(changes)
            }
            _ => None,
        })
        .expect("partial_changes detail");
    let CborValue::Map(change) = &partial_changes[0] else {
        panic!("expected partial change map");
    };
    assert!(change.iter().any(|(key, value)| matches!(
        (key, value),
        (CborValue::Text(key), CborValue::Text(value))
            if key == "path" && value.contains("created\\tfile.txt")
    )));

    let dir_path = tempdir.path().join("dir\tname");
    fs::create_dir(&dir_path).expect("create tab dir");
    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-old\n+new\n*** End Patch",
        dir_path.display(),
    );
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-patch-escaped-io-error".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(patch),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let error = reader.read_event().expect("read").expect("error");
    let Event::ToolError(error) = error else {
        panic!("expected tool error");
    };
    assert!(
        error.explanation().contains("dir\\tname"),
        "escaped diagnostic path missing: {}",
        error.message
    );
    assert!(
        !error.explanation().contains("dir\tname"),
        "embedded I/O diagnostic should not keep raw tabs: {}",
        error.message
    );

    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-patch-escaped-invalid-op".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(
                "*** Begin Patch\n*** Bad\tOperation\n*** End Patch".to_owned(),
            ),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let error = reader.read_event().expect("read").expect("error");
    let Event::ToolError(error) = error else {
        panic!("expected tool error");
    };
    assert!(
        error.explanation().contains("Bad\\tOperation"),
        "escaped invalid operation missing: {}",
        error.message
    );
    assert!(
        !error.explanation().contains("Bad\tOperation"),
        "invalid operation should not keep raw tabs: {}",
        error.message
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

/// Ensures a successful move labels its destination in UI-only diff metadata,
/// so the terminal describes the file that now owns the changed contents.
#[test]
fn extension_apply_patch_move_renames_file() {
    let tempdir = TempDir::new().expect("tempdir");
    let src = tempdir.path().join("old.txt");
    let dst = tempdir.path().join("new.txt");
    fs::write(&src, "before\n").expect("write");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n*** Move to: {}\n@@\n-before\n+after\n*** End Patch",
        src.display(),
        dst.display()
    );
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-patch-3".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(patch),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let result = reader.read_event().expect("read").expect("result");
    let Event::ToolResult(result) = result else {
        panic!("expected tool result");
    };
    let display = result.display.expect("apply_patch display");
    assert_eq!(display.args, dst.display().to_string());
    assert_eq!(display.info_chips, ["1F"]);
    let Some(ToolUsePayload::Diffs { files }) = display.payload else {
        panic!("moved apply_patch file must retain its destination path");
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, dst.display().to_string());
    assert!(!src.exists(), "source path should be removed after move");
    assert_eq!(fs::read_to_string(&dst).expect("read back"), "after\n");

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

/// Ensures apply_patch moves do not silently clobber an existing destination.
/// Move patches must fail before mutating either path so accidental data loss
/// is reported as a tool error instead of hidden in UI diff metadata.
#[test]
fn extension_apply_patch_move_rejects_existing_destination() {
    let tempdir = TempDir::new().expect("tempdir");
    let src = tempdir.path().join("old.txt");
    let dst = tempdir.path().join("new.txt");
    fs::write(&src, "before\n").expect("write src");
    fs::write(&dst, "existing\n").expect("write dst");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n*** Move to: {}\n@@\n-before\n+after\n*** End Patch",
        src.display(),
        dst.display()
    );
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-patch-move-existing".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(patch),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let error = reader.read_event().expect("read").expect("error");
    let Event::ToolError(error) = error else {
        panic!("expected tool error");
    };
    assert_eq!(error.tool_name, APPLY_PATCH_TOOL_NAME);
    assert!(
        error
            .explanation()
            .contains("Move destination already exists")
    );
    assert_eq!(fs::read_to_string(&src).expect("read src"), "before\n");
    assert_eq!(fs::read_to_string(&dst).expect("read dst"), "existing\n");

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn extension_apply_patch_applies_multiple_operations() {
    let tempdir = TempDir::new().expect("tempdir");
    let add_path = tempdir.path().join("nested/new.txt");
    let modify_path = tempdir.path().join("modify.txt");
    let delete_path = tempdir.path().join("delete.txt");
    fs::write(&modify_path, "line1\nline2\n").expect("write modify");
    fs::write(&delete_path, "obsolete\n").expect("write delete");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    let patch = format!(
        "*** Begin Patch\n*** Add File: {}\n+created\n*** Delete File: {}\n*** Update File: {}\n@@\n-line2\n+changed\n*** End Patch",
        add_path.display(),
        delete_path.display(),
        modify_path.display(),
    );
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-patch-4".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(patch),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let result = reader.read_event().expect("read").expect("result");
    let Event::ToolResult(result) = result else {
        panic!("expected tool result");
    };
    assert_eq!(result.tool_name, APPLY_PATCH_TOOL_NAME);
    assert_eq!(
        fs::read_to_string(&add_path).expect("read added"),
        "created\n"
    );
    assert_eq!(
        fs::read_to_string(&modify_path).expect("read modified"),
        "line1\nchanged\n"
    );
    assert!(!delete_path.exists(), "deleted path should be removed");
    assert_eq!(
        tau_proto::ToolResponse::from_cbor(&result.result).render(),
        format!(
            "format: status path...\n\nA {}\nM {}\nD {}",
            add_path.display(),
            modify_path.display(),
            delete_path.display(),
        )
    );
    let display = result.display.expect("apply_patch display");
    assert_eq!(display.args, format!("{},…", add_path.display()));
    assert_eq!(display.info_chips, ["3F"]);
    let Some(ToolUsePayload::Diffs { files }) = display.payload else {
        panic!("expected multi-file structured diff payload");
    };
    assert_eq!(files.len(), 3);
    assert!(
        files
            .iter()
            .any(|file| file.path == add_path.display().to_string())
    );
    assert!(
        files
            .iter()
            .any(|file| file.path == delete_path.display().to_string())
    );
    let modify_diff = files
        .iter()
        .find(|file| file.path == modify_path.display().to_string())
        .expect("modify diff");
    assert!(
        modify_diff
            .diff
            .hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .any(|line| matches!(line, tau_proto::DiffLine::Modify { .. }))
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn extension_apply_patch_applies_multiple_chunks() {
    let tempdir = TempDir::new().expect("tempdir");
    let target_path = tempdir.path().join("multi.txt");
    fs::write(&target_path, "line1\nline2\nline3\nline4\n").expect("write");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-line2\n+changed2\n@@\n-line4\n+changed4\n*** End Patch",
        target_path.display(),
    );
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-patch-5".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(patch),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let result = reader.read_event().expect("read").expect("result");
    assert!(matches!(result, Event::ToolResult(_)));
    assert_eq!(
        fs::read_to_string(&target_path).expect("read back"),
        "line1\nchanged2\nline3\nchanged4\n"
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

/// Ensures a later expected-context mismatch retains an already-added file,
/// exposes bounded multiline recovery plus partial-change details, and keeps
/// the matching UI-only diff.
#[test]
fn extension_apply_patch_context_mismatch_after_partial_success_leaves_changes() {
    let tempdir = TempDir::new().expect("tempdir");
    let created_path = tempdir.path().join("created.txt");
    let mismatch_path = tempdir.path().join("mismatch.txt");
    fs::write(&mismatch_path, "present\n").expect("write mismatch target");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    let patch = format!(
        "*** Begin Patch\n*** Add File: {}\n+hello\n*** Update File: {}\n@@\n-old\n+new\n*** End Patch",
        created_path.display(),
        mismatch_path.display(),
    );
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-patch-5b".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(patch),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let error = reader.read_event().expect("read").expect("error");
    let Event::ToolError(error) = error else {
        panic!("expected tool error");
    };
    assert_eq!(error.tool_name, APPLY_PATCH_TOOL_NAME);
    assert_eq!(
        error
            .explanation()
            .split("\n\n")
            .next()
            .expect("diagnostic"),
        format!(
            "Failed to find expected lines in {}",
            mismatch_path.display()
        )
    );
    assert!(!error.message.contains(['\n', '\r']));
    let details = error.details.expect("partial changes details");
    let details = tau_proto::ToolOutput::from_cbor(&details).expect("explicit diagnostic");
    let CborValue::Map(entries) = details.machine_data().expect("partial change data") else {
        panic!("expected structured partial change details");
    };
    let expected_output = format!(
        "Failed to find expected lines in {}\n\nExpected lines in {}:\nold",
        mismatch_path.display(),
        mismatch_path.display()
    );
    assert!(details.body_text().starts_with(expected_output.as_str()));
    assert_eq!(
        tau_proto::cbor_field(details.machine_data().expect("partial change data"), "path")
            .and_then(CborValue::as_text),
        mismatch_path.to_str()
    );
    assert!(details.body_text().contains("A "));
    let partial_changes = entries
        .iter()
        .find_map(|(key, value)| match (key, value) {
            (CborValue::Text(key), CborValue::Array(changes)) if key == "partial_changes" => {
                Some(changes)
            }
            _ => None,
        })
        .expect("partial_changes detail");
    assert_eq!(partial_changes.len(), 1);
    let CborValue::Map(change) = &partial_changes[0] else {
        panic!("expected partial change map");
    };
    assert!(change.iter().any(|(key, value)| matches!(
        (key, value),
        (CborValue::Text(key), CborValue::Text(value)) if key == "status" && value == "A"
    )));
    assert_eq!(
        change.len(),
        2,
        "partial change exposes only status and path"
    );
    assert!(change.iter().any(|(key, value)| matches!(
        (key, value),
        (CborValue::Text(key), CborValue::Text(value))
            if key == "path" && value == &created_path.display().to_string()
    )));
    let display = error.display.expect("error display");
    assert_eq!(display.args, created_path.display().to_string());
    assert_eq!(display.info_chips, ["1F"]);
    let Some(ToolUsePayload::Diffs { files }) = display.payload else {
        panic!("expected structured diff payload for partial apply_patch failure");
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, created_path.display().to_string());
    let diff = &files[0].diff;
    assert_eq!(diff.added, 1);
    assert_eq!(diff.removed, 0);
    assert!(
        diff.hunks
            .iter()
            .flat_map(|hunk| hunk.lines.iter())
            .any(|line| matches!(line, tau_proto::DiffLine::Add { text } if text == "hello")),
        "partial add should be visible in structured diff"
    );
    assert_eq!(
        fs::read_to_string(&created_path).expect("created file should remain"),
        "hello\n"
    );
    assert_eq!(
        fs::read_to_string(&mismatch_path).expect("mismatch target remains"),
        "present\n"
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn extension_apply_patch_rejects_oversized_update_before_mutation() {
    let tempdir = TempDir::new().expect("tempdir");
    let file_path = tempdir.path().join("large.txt");
    let file = fs::File::create(&file_path).expect("create large file");
    file.set_len(TEST_SAFE_FILE_READ_LIMIT + 1)
        .expect("make sparse large file");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-old\n+new\n*** End Patch",
        file_path.display(),
    );
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-oversized-patch".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(patch),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let error = reader.read_event().expect("read").expect("error");
    let Event::ToolError(error) = error else {
        panic!("expected tool error");
    };
    assert_eq!(error.tool_name, APPLY_PATCH_TOOL_NAME);
    assert!(
        error
            .explanation()
            .contains("file is too large to read safely")
    );
    assert_eq!(
        fs::metadata(&file_path).expect("metadata").len(),
        TEST_SAFE_FILE_READ_LIMIT + 1
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn extension_apply_patch_requires_existing_file_for_update() {
    let tempdir = TempDir::new().expect("tempdir");
    let missing_path = tempdir.path().join("missing.txt");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-old\n+new\n*** End Patch",
        missing_path.display(),
    );
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-patch-6".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(patch),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let error = reader.read_event().expect("read").expect("error");
    let Event::ToolError(error) = error else {
        panic!("expected tool error");
    };
    assert_eq!(error.tool_name, APPLY_PATCH_TOOL_NAME);
    assert!(
        error
            .explanation()
            .contains("Failed to read file to update")
    );
    assert!(
        body_only_diagnostic(error.details.as_ref()),
        "apply_patch errors should not echo patch text"
    );
    assert!(
        error
            .explanation()
            .contains(missing_path.to_string_lossy().as_ref())
    );
    assert!(!missing_path.exists());

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

/// Ensures apply_patch Add File rejects existing files instead of silently
/// overwriting content that required an explicit Update File hunk.
#[test]
fn extension_apply_patch_add_rejects_existing_file() {
    let tempdir = TempDir::new().expect("tempdir");
    let path = tempdir.path().join("duplicate.txt");
    fs::write(&path, "old content\n").expect("write");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    let patch = format!(
        "*** Begin Patch\n*** Add File: {}\n+new content\n*** End Patch",
        path.display(),
    );
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-patch-7".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(patch),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let error = reader.read_event().expect("read").expect("error");
    let Event::ToolError(error) = error else {
        panic!("expected tool error");
    };
    assert!(
        error.message == "patch-target-exists",
        "unexpected error: {}",
        error.message
    );
    assert_eq!(
        fs::read_to_string(&path).expect("read back"),
        "old content\n"
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn extension_apply_patch_update_appends_trailing_newline() {
    let tempdir = TempDir::new().expect("tempdir");
    let path = tempdir.path().join("no_newline.txt");
    fs::write(&path, "no newline at end").expect("write");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-no newline at end\n+first line\n+second line\n*** End Patch",
        path.display(),
    );
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-patch-8".into(),
            tool_name: tau_proto::ToolName::new(APPLY_PATCH_TOOL_NAME),
            arguments: CborValue::Text(patch),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let result = reader.read_event().expect("read").expect("result");
    assert!(matches!(result, Event::ToolResult(_)));
    let contents = fs::read_to_string(&path).expect("read back");
    assert!(contents.ends_with('\n'));
    assert_eq!(contents, "first line\nsecond line\n");

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn extension_lists_directory_contents() {
    let tempdir = TempDir::new().expect("tempdir");
    fs::create_dir_all(tempdir.path().join("src")).expect("mkdir");
    fs::write(tempdir.path().join("README.md"), "# hi\n").expect("write");
    fs::write(tempdir.path().join(".env"), "SECRET=1\n").expect("write");

    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-1".into(),
            tool_name: tau_proto::ToolName::new(LS_TOOL_NAME),
            arguments: CborValue::Map(vec![(
                CborValue::Text("path".to_owned()),
                CborValue::Text(tempdir.path().display().to_string()),
            )]),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let result = reader.read_event().expect("read").expect("result");
    let Event::ToolResult(result) = result else {
        panic!("expected tool result");
    };
    assert_eq!(result.tool_name, LS_TOOL_NAME);
    assert_eq!(cbor_int_field(&result.result, "entries"), Some(3));
    let output = cbor_map_text(&result.result, "output").expect("output");
    assert!(output.contains(".env"));
    assert!(output.contains("README.md"));
    assert!(output.contains("src/"));

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn startup_registers_schema_valid_tool_examples() {
    // Provider-owned examples are shown after failed calls, so every startup
    // registration must keep them aligned with that tool's current schema.
    let (mut reader, mut writer) = spawn_extension();

    let mut checked = Vec::new();
    for _ in 0..crate::registered_tool_specs(false).len() {
        let event = reader
            .read_event()
            .expect("read")
            .expect("startup event should arrive");
        let Event::ToolRegistrationDeclared(register) = event else {
            continue;
        };
        tau_proto::validate_tool_examples(&register.tool)
            .unwrap_or_else(|error| panic!("invalid examples for {}: {error}", register.tool.name));
        checked.push(register.tool.name.to_string());
    }
    for tool_name in [
        READ_TOOL_NAME,
        TEXT_READ_TOOL_NAME,
        WRITE_TOOL_NAME,
        EXPORT_TOOL_NAME,
        IMPORT_TOOL_NAME,
        EDIT_TOOL_NAME,
        APPLY_PATCH_TOOL_NAME,
        DIR_LOCK_TOOL_NAME,
        GREP_TOOL_NAME,
        FIND_TOOL_NAME,
        LS_TOOL_NAME,
        WORKDIR_TOOL_NAME,
        SHELL_TOOL_NAME,
        GPT_SHELL_TOOL_NAME,
    ] {
        assert!(
            checked.iter().any(|name| name == tool_name),
            "expected to validate examples for {tool_name}"
        );
    }

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

/// A mandatory discovery write failure on the production client adapter must
/// escape the manual loop and terminate the extension connection.
#[test]
fn mandatory_discovery_write_failure_exits_production_manual_loop() {
    let (runtime_stream, harness_stream) = UnixStream::pair().expect("stream pair");
    let runtime_reader = runtime_stream.try_clone().expect("runtime reader");
    let (done_tx, done_rx) = path_std_sync::mpsc::channel();
    thread::spawn(move || {
        let result = run_impl(
            runtime_reader,
            runtime_stream,
            DiscoverySourcePolicy::EmptyFixture,
            RuntimeCwdSource::Fixture(PathBuf::from("/tmp")),
            false,
        )
        .map_err(|error| error.to_string());
        let _ = done_tx.send(result);
    });
    let mut input = EventWriter::new(
        harness_stream
            .try_clone()
            .expect("harness input writer clone"),
    );
    input
        .write_frame(&HarnessOutputMessage::Configure(tau_proto::Configure {
            purpose: tau_proto::ConfigurePurpose::Runtime,
            blob_limits: Default::default(),
            harness_protocol_version: None,
            tool_prefix: None,
            instance_name: tau_proto::ExtensionName::parse("test-extension")
                .expect("extension name"),
            config: CborValue::Map(Vec::new()),
            state_dir: None,
            secrets: Default::default(),
            absent_optional_secrets: Default::default(),
            settings_files: Default::default(),
        }))
        .expect("configure");
    input.flush().expect("flush configure");
    let mut output = HarnessInputReader::new(
        harness_stream
            .try_clone()
            .expect("harness output reader clone"),
    );
    while !matches!(
        output.read_message().expect("startup output"),
        Some(HarnessInputMessage::Ready(_))
    ) {}

    harness_stream
        .shutdown(Shutdown::Read)
        .expect("close harness output direction");
    input
        .write_event(&Event::SessionStarted(tau_proto::SessionStarted {
            session_id: tau_proto::SessionId::parse("session-write-failure").expect("session id"),
            reason: tau_proto::SessionStartReason::Initial,
        }))
        .expect("session start");
    input.flush().expect("flush session start");

    let result = done_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("extension must exit after mandatory write failure");
    assert!(result.is_err());
}

/// A production model-tool terminal flush failure must escape the manual loop
/// instead of leaving its routed call owned by a connected extension.
#[test]
fn mandatory_model_tool_terminal_failure_exits_production_manual_loop() {
    let event = tool_started(
        "call-mandatory-terminal-failure",
        ECHO_TOOL_NAME,
        cbor_text_map(vec![("text", "settle me")]),
        "main",
    );
    assert_mandatory_frame_failure_exits(event, b"tool.result_reported", "model tool terminal");
}

/// A worker-side terminal budget failure must wake and exit the production
/// manual loop while harness input remains open, without reaching the writer.
#[test]
fn mandatory_terminal_preparation_failure_exits_production_manual_loop() {
    let path = "\u{1}".repeat(950_000);
    let patch = format!("*** Begin Patch\n*** Delete File: {path}\n*** End Patch");
    let event = tool_started(
        "call-terminal-preparation-failure",
        APPLY_PATCH_TOOL_NAME,
        CborValue::Text(patch),
        "main",
    );
    let (runtime_stream, harness_stream) = UnixStream::pair().expect("stream pair");
    let runtime_reader = runtime_stream.try_clone().expect("runtime reader");
    let (done_tx, done_rx) = path_std_sync::mpsc::channel();
    thread::spawn(move || {
        let result = run_impl(
            runtime_reader,
            runtime_stream,
            DiscoverySourcePolicy::EmptyFixture,
            RuntimeCwdSource::Fixture(PathBuf::from("/tmp")),
            false,
        )
        .map_err(|error| error.to_string());
        let _ = done_tx.send(result);
    });
    let mut input = EventWriter::new(
        harness_stream
            .try_clone()
            .expect("harness input writer clone"),
    );
    input
        .write_frame(&HarnessOutputMessage::Configure(tau_proto::Configure {
            purpose: tau_proto::ConfigurePurpose::Runtime,
            blob_limits: Default::default(),
            harness_protocol_version: None,
            tool_prefix: None,
            instance_name: test_extension_name("test-extension"),
            config: cbor_map(vec![(
                "dir_lock",
                cbor_map(vec![("enable", CborValue::Bool(false))]),
            )]),
            state_dir: None,
            secrets: Default::default(),
            absent_optional_secrets: Default::default(),
            settings_files: Default::default(),
        }))
        .expect("configure");
    input.flush().expect("flush configure");
    let mut output = HarnessInputReader::new(
        harness_stream
            .try_clone()
            .expect("harness output reader clone"),
    );
    while !matches!(
        output.read_message().expect("startup output"),
        Some(HarnessInputMessage::Ready(_))
    ) {}

    input
        .write_event(&event)
        .expect("oversized terminal producer");
    input.flush().expect("flush input");

    let error = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("terminal preparation failure must wake the manual loop")
        .expect_err("terminal preparation failure must exit with an error");
    assert!(
        error.contains("frame byte limit"),
        "unexpected preparation failure: {error}"
    );
}

/// Reconfiguration replaces just the instance allowlist, including on removal.
#[test]
fn configured_allowlist_publishes_effective_prompt_fragment() {
    let workdir = TempDir::new().expect("workdir");
    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);
    send_shell_regex_allowlist_config(
        &mut writer,
        vec![(
            workdir.path().to_str().expect("UTF-8 workdir"),
            r"printf allowed",
            Some("Run only the documented printf form."),
        )],
    );

    let mut next_allowlist = || loop {
        let HarnessInputMessage::Emit(emit) =
            reader.read_raw_message().expect("read").expect("emit")
        else {
            continue;
        };
        assert!(!emit.persist);
        let Event::ExtPromptFragmentPublish(publish) = *emit.event else {
            panic!("expected prompt publication");
        };
        assert_eq!(publish.fragment.name, "shell.allowlist");
        assert_eq!(
            publish.fragment.section,
            Some(tau_proto::PromptSection::Tools)
        );
        break publish.fragment.template;
    };
    let template = next_allowlist();
    assert!(template.starts_with("Shell command enforcement"));
    assert!(template.contains("canonical effective workdir must both match one selector pair"));
    assert!(template.contains(&format!(
        r#"command_regex: "printf allowed"; workdir: "{}"; description: "Run only the documented printf form.""#,
        workdir.path().display()
    )));

    send_shell_regex_allowlist_config(
        &mut writer,
        vec![(
            workdir.path().to_str().expect("UTF-8 workdir"),
            r"printf allowed",
            Some("Updated operator guidance."),
        )],
    );
    assert!(next_allowlist().contains(r#"description: "Updated operator guidance.""#));

    send_shell_regex_allowlist_config(&mut writer, vec![]);
    assert!(next_allowlist().contains("none (all shell commands are denied)"));

    // Omit shell.allowlist entirely to clear this instance's slot.
    send_dir_lock_config(&mut writer, false);
    assert!(next_allowlist().is_empty());

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn shell_tool_applies_configured_prefix_and_command() {
    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    writer
        .write_frame(&HarnessOutputMessage::Configure(tau_proto::Configure {
            purpose: tau_proto::ConfigurePurpose::Runtime,
            blob_limits: Default::default(),
            harness_protocol_version: None,
            tool_prefix: None,
            instance_name: tau_proto::ExtensionName::parse("test-extension")
                .expect("test extension name must satisfy the identifier grammar"),
            config: CborValue::Map(vec![(
                CborValue::Text("shell".to_owned()),
                CborValue::Map(vec![
                    (
                        CborValue::Text("prefix".to_owned()),
                        CborValue::Array(vec![
                            CborValue::Text("env".to_owned()),
                            CborValue::Text("TAU_SHELL_PREFIX_TEST=ok".to_owned()),
                        ]),
                    ),
                    (
                        CborValue::Text("command".to_owned()),
                        CborValue::Text("sh".to_owned()),
                    ),
                ]),
            )]),
            state_dir: None,
            secrets: path_std_collections::BTreeMap::new(),
            absent_optional_secrets: Default::default(),
            settings_files: Default::default(),
        }))
        .expect("configure");
    writer
        .write_event(&Event::ToolStarted(ToolStarted {
            model_visible_name: None,
            parent_call_id: None,
            invocation_policy: tau_proto::ToolInvocationPolicy::default(),
            call_id: "call-1".into(),
            tool_name: tau_proto::ToolName::new(SHELL_TOOL_NAME),
            arguments: CborValue::Map(vec![(
                CborValue::Text("command".to_owned()),
                CborValue::Text("printf %s \"$TAU_SHELL_PREFIX_TEST\"".to_owned()),
            )]),
            agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
            originator: tau_proto::PromptOriginator::User,
        }))
        .expect("invoke");
    writer.flush().expect("flush");

    let _progress = reader.read_event().expect("read").expect("progress");
    let result = reader.read_event().expect("read").expect("result");
    let Event::ToolResult(result) = result else {
        panic!("expected tool result");
    };
    assert_eq!(
        optional_argument_text(&result.result, "output"),
        Ok(Some("ok [no_nl]".to_owned()))
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn shell_extension_rejects_invalid_config() {
    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    writer
        .write_frame(&HarnessOutputMessage::Configure(tau_proto::Configure {
            purpose: tau_proto::ConfigurePurpose::Runtime,
            blob_limits: Default::default(),
            harness_protocol_version: None,
            tool_prefix: None,
            instance_name: tau_proto::ExtensionName::parse("test-extension")
                .expect("test extension name must satisfy the identifier grammar"),
            config: CborValue::Map(vec![(
                CborValue::Text("shell".to_owned()),
                CborValue::Map(vec![(
                    CborValue::Text("prefix".to_owned()),
                    CborValue::Text("nope".to_owned()),
                )]),
            )]),
            state_dir: None,
            secrets: path_std_collections::BTreeMap::new(),
            absent_optional_secrets: Default::default(),
            settings_files: Default::default(),
        }))
        .expect("configure");
    writer.flush().expect("flush");

    let error = loop {
        let message = reader.read_message().expect("read").expect("message");
        if let HarnessInputMessage::ConfigError(error) = message {
            break error;
        }
    };
    assert!(error.message.contains("invalid type"));

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

#[test]
fn shell_working_directory_cannot_change_after_startup() {
    let current = ExtConfig {
        working_directory: Some(PathBuf::from("/srv/one")),
        ..Default::default()
    };
    let same = ExtConfig {
        working_directory: Some(PathBuf::from("/srv/one")),
        ..Default::default()
    };
    let changed = ExtConfig {
        working_directory: Some(PathBuf::from("/srv/two")),
        ..Default::default()
    };

    apply_working_directory(&current, &same, false).expect("same cwd is idempotent");
    let err = apply_working_directory(&current, &changed, false).expect_err("cwd change rejected");
    assert!(err.contains("cannot be changed after startup"));
}

#[test]
fn shell_extension_reports_invalid_working_directory_config() {
    // `working_directory` is applied by ext-shell itself after Configure. A bad
    // path should surface as ConfigError instead of silently leaving relative
    // filesystem tools rooted at an unexpected directory.
    let (mut reader, mut writer) = spawn_extension();
    drain_startup(&mut reader);

    let td = TempDir::new().expect("tempdir");
    let missing_dir = td.path().join("missing");

    writer
        .write_frame(&HarnessOutputMessage::Configure(tau_proto::Configure {
            purpose: tau_proto::ConfigurePurpose::Runtime,
            blob_limits: Default::default(),
            harness_protocol_version: None,
            tool_prefix: None,
            instance_name: tau_proto::ExtensionName::parse("test-extension")
                .expect("test extension name must satisfy the identifier grammar"),
            config: cbor_text_map(vec![(
                "working_directory",
                missing_dir.to_str().expect("utf8 temp path"),
            )]),
            state_dir: None,
            secrets: path_std_collections::BTreeMap::new(),
            absent_optional_secrets: Default::default(),
            settings_files: Default::default(),
        }))
        .expect("configure");
    writer.flush().expect("flush");

    let error = loop {
        let message = reader.read_message().expect("read").expect("message");
        if let HarnessInputMessage::ConfigError(error) = message {
            break error;
        }
    };
    assert!(
        error
            .message
            .contains("failed to set ext-shell working_directory")
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

/// Covers startup registration defaults, groups, names, and core tool schemas
/// through the real extension protocol publication path.
#[test]
fn startup_registers_echo_disabled_by_default_and_gpt_shell_visible_name() {
    let (mut reader, mut writer) = spawn_extension();

    let mut found_echo_disabled = false;
    let mut found_gpt_shell_visible_name = false;
    let mut found_read_schema = false;
    let mut found_edit_schema = false;
    let mut found_write = false;
    let mut found_text_read = false;
    for _ in 0..crate::registered_tool_specs(false).len() {
        let event = reader
            .read_event()
            .expect("read")
            .expect("startup event should arrive");
        let Event::ToolRegistrationDeclared(register) = event else {
            continue;
        };
        if register.tool.name == ECHO_TOOL_NAME {
            assert!(!register.tool.enabled_by_default);
            assert_eq!(
                register
                    .tool_group
                    .as_ref()
                    .map(|group| group.name.as_str()),
                Some("test")
            );
            found_echo_disabled = true;
        }
        if matches!(
            register.tool.name.as_str(),
            SHELL_TOOL_NAME | GPT_SHELL_TOOL_NAME
        ) {
            let parameters = register.tool.parameters.as_ref().expect("shell schema");
            assert_eq!(parameters["properties"]["stream"]["type"], "boolean");
            assert_eq!(parameters["properties"]["stream"]["default"], true);
            assert!(
                !parameters["required"]
                    .as_array()
                    .expect("required parameters")
                    .iter()
                    .any(|name| name == "stream"),
                "stream must remain optional"
            );
        }
        if register.tool.name == SHELL_TOOL_NAME {
            assert_eq!(
                register.tool.model_visible_name,
                Some(tau_proto::ToolName::new("bash"))
            );
        }
        if register.tool.name == GPT_SHELL_TOOL_NAME {
            assert_eq!(
                register.tool.model_visible_name,
                Some(tau_proto::ToolName::new("exec_command"))
            );
            found_gpt_shell_visible_name = true;
        }
        if register.tool.name == READ_TOOL_NAME {
            assert_eq!(
                register
                    .tool_group
                    .as_ref()
                    .map(|group| group.name.as_str()),
                Some("shell")
            );
            let tags = register
                .tool
                .tags
                .iter()
                .map(|tag| tag.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                tags,
                vec![
                    "shell:read",
                    "shell:read:line",
                    tau_proto::TURN_DATA_FETCH_TOOL_TAG
                ]
            );
            let parameters = register.tool.parameters.as_ref().expect("parameters");
            let range_item = &parameters["properties"]["ranges"]["items"];
            assert_eq!(
                range_item["required"],
                serde_json::json!(["start_line", "end_line"])
            );
            found_read_schema = true;
        }
        if register.tool.name == EDIT_TOOL_NAME {
            let parameters = register.tool.parameters.as_ref().expect("parameters");
            let edit_item = &parameters["properties"]["edits"]["items"];
            assert_eq!(
                edit_item["required"],
                serde_json::json!([
                    "start_line",
                    "end_line_exclusive",
                    "newText",
                    "context_line"
                ])
            );
            assert_eq!(
                edit_item["properties"]["after_line"],
                serde_json::Value::Null
            );
            assert_eq!(
                edit_item["properties"]["before_line"],
                serde_json::Value::Null
            );
            assert_eq!(edit_item["properties"]["end_line"], serde_json::Value::Null);
            assert_eq!(edit_item["properties"]["oldText"], serde_json::Value::Null);
            assert_eq!(
                edit_item["properties"]["context_line"]["type"],
                serde_json::json!("string")
            );
            found_edit_schema = true;
        }
        if register.tool.name == TEXT_READ_TOOL_NAME {
            assert_eq!(register.tool.model_visible_name.as_deref(), Some("read"));
            let schema = register.tool.parameters.as_ref().expect("read parameters");
            assert_eq!(schema["required"], serde_json::json!(["path"]));
            assert_eq!(
                schema["properties"].as_object().expect("properties").len(),
                3
            );
            for field in ["offset", "limit"] {
                assert_eq!(schema["properties"][field]["type"], "integer");
                assert_eq!(schema["properties"][field]["minimum"], 1);
            }
            found_text_read = true;
        }
        if register.tool.name == WRITE_TOOL_NAME {
            let schema = register.tool.parameters.as_ref().expect("write parameters");
            assert_eq!(schema["required"], serde_json::json!(["path", "content"]));
            assert_eq!(schema["properties"]["content"]["type"], "string");
            assert_eq!(schema["additionalProperties"], false);
            assert!(!register.tool.enabled_by_default);
            found_write = true;
        }
    }
    assert!(found_echo_disabled, "expected echo tool registration");
    assert!(
        found_gpt_shell_visible_name,
        "expected gpt_shell tool registration"
    );
    assert!(found_read_schema, "expected multi-range read schema");
    assert!(found_edit_schema, "expected line-oriented edit schema");
    assert!(
        found_write && found_text_read,
        "missing file tool registration"
    );

    writer
        .write_frame(&disconnect_frame(None))
        .expect("disconnect");
    writer.flush().expect("flush");
}

/// A user-shell completion flush failure must exit the extension loop so the
/// UI observes endpoint loss instead of an indefinitely accepted command.
#[test]
fn mandatory_user_shell_completion_failure_exits_production_manual_loop() {
    assert_mandatory_frame_failure_exits(
        ui_shell_command("ui-mandatory-completion-failure", "printf done"),
        b"finished",
        "user shell completion",
    );
}

/// Observing the first worker output error must not clear the sticky marker
/// that keeps call ownership retained until disconnect cleanup.
#[test]
fn mandatory_output_failure_remains_sticky_after_loop_observation() {
    let (tx, rx) = path_std_sync::mpsc::channel();
    drop(rx);
    let output = Output::channel(tx);
    output
        .send_checked(HarnessInputMessage::emit_transient(Event::TermBell(
            tau_proto::TermBell {},
        )))
        .expect_err("closed output must fail");
    output
        .take_mandatory_failure()
        .expect_err("manual loop observes first failure");
    assert!(output.mandatory_output_failed());
}

/// Exercise the registered local names (including opt-ins) through queue
/// admission and cancellation without starting an effect or socket broker.
#[test]
fn registered_shell_tools_keep_safe_identity_when_cancelled() {
    let scheduler = WorkScheduler::new(crate::scheduler::SchedulerConfig {
        control_workers: 0,
        user_workers: 0,
        cheap_workers: 0,
        general_workers: 0,
        ..Default::default()
    });
    let (tx, rx) = mpsc::channel();
    let output = Output::channel(tx);
    let specs = registered_tool_specs(true);
    for spec in specs {
        let local = spec.name;
        let name = local.as_str();
        let one = |key, value| cbor_text_map(vec![(key, value)]);
        let (arguments, expected) = match name {
            ECHO_TOOL_NAME => continue,
            READ_TOOL_NAME => (one("path", "src"), "src .."),
            WRITE_TOOL_NAME => (
                cbor_text_map(vec![("path", "src"), ("content", "secret")]),
                "src",
            ),
            TEXT_READ_TOOL_NAME | EXPORT_TOOL_NAME | LS_TOOL_NAME => (one("path", "src"), "src"),
            IMPORT_TOOL_NAME => (
                one("key", "0123456789abcdef01234567"),
                "tau-blob:0123456789abcdef01234567",
            ),
            EDIT_TOOL_NAME => (
                edit_arguments(Path::new("src"), vec![line_edit(1, 2, "secret")]),
                "src 1..<3",
            ),
            REPLACE_TOOL_NAME => (
                replace_arguments(Path::new("src"), "before", "secret"),
                "src",
            ),
            APPLY_PATCH_TOOL_NAME => (CborValue::Text("秘密".into()), "6 B"),
            SHELL_TOOL_NAME => (one("command", "echo ok\nsecret"), "echo ok"),
            GPT_SHELL_TOOL_NAME => (one("cmd", "echo ok\nsecret"), "echo ok"),
            WORKDIR_TOOL_NAME => (CborValue::Map(vec![]), "get"),
            GREP_TOOL_NAME => (one("pattern", "needle"), "\"needle\" in ."),
            FIND_TOOL_NAME => (one("pattern", "*.rs"), "*.rs in ."),
            DIR_LOCK_TOOL_NAME => (
                cbor_text_map(vec![("command", "update"), ("directory", "src")]),
                "update src",
            ),
            "socket_expose" => (one("target", "/secret"), "Unix"),
            "socket_forward" => (one("socket", "tau-socket:secret"), "local Unix"),
            "socket_close" => (
                one("handle", "0123456789abcdef0123456789abcdef"),
                "01234567…",
            ),
            _ => panic!("missing display case for {name}"),
        };
        let Event::ToolStarted(mut invoke) = tool_started(name, name, arguments, "agent") else {
            unreachable!()
        };
        invoke.model_visible_name = spec.model_visible_name;
        invoke.parent_call_id = Some("exec".into());
        let call_id = invoke.call_id.clone();
        let cancellation = ToolCancellationState::default();
        schedule_tool_started(
            (invoke, &local, None),
            &scheduler,
            &output,
            ExtConfig::default(),
            DirLockManager::default(),
            cancellation.clone(),
            CwdState::new(),
            BlobTransferManager::unavailable().control(),
        )
        .expect("queue");
        assert!(cancellation.lifecycles.cancel(&call_id).is_some());
        assert!(scheduler.cancel_queued_call(&call_id));
        let HarnessInputMessage::Emit(emit) = rx.recv().expect("terminal") else {
            panic!("missing emit")
        };
        let Event::ToolCancelledReported(cancel) = *emit.event else {
            panic!("missing cancellation")
        };
        assert_eq!(cancel.call_id, call_id);
        let display = cancel.display.expect("standalone cancellation identity");
        assert_eq!(display.args, expected, "{name}");
        assert_eq!(display.status, ToolUseStatus::Warning);
        assert!(display.payload.is_none());
    }
}

/// Read the real UI-only report before a terminal or a blob RPC.
fn assert_pending(reader: &mut TestExtensionReader, call_id: &str, expected: &str) {
    loop {
        match reader.read_raw_message().expect("read").expect("frame") {
            HarnessInputMessage::Emit(m) => match *m.event {
                Event::ToolProgressReported(p) => {
                    assert_eq!(p.call_id.as_str(), call_id);
                    assert!(p.message.is_none());
                    let display = p.display.expect("progress");
                    assert_eq!(display.status, ToolUseStatus::InProgress);
                    assert_eq!(display.args, expected);
                    assert!(display.payload.is_none());
                    return;
                }
                Event::ToolErrorReported(_) | Event::ToolResultReported(_) => {
                    panic!("terminal before progress")
                }
                _ => {}
            },
            HarnessInputMessage::BlobRequest(_) => panic!("transfer before progress"),
            _ => {}
        }
    }
}
