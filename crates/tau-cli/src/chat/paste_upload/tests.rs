use std::io::BufReader;
use std::os::unix::net::UnixStream;

use super::*;
use crate::chat::{UiIoMeter, UiWriter};

/// Arbitrary native audio bytes use the existing blob wire and carry only
/// an untrusted media hint, not an invented source filename.
#[test]
fn opaque_audio_uses_existing_original_upload_and_safe_hint() {
    let (ui, peer) = UnixStream::pair().expect("socket pair");
    peer.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read timeout");
    let writer = Arc::new(Mutex::new(UiWriter::new(ui, UiIoMeter::default())));
    let (control, worker) = PasteUpload::spawn(writer);
    let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(peer));
    let (term, handle, input) = tau_cli_term_raw::Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term_raw::CursorShape::Bar,
    );
    handle.enable_paste_uploads(1);
    input
        .send(tau_cli_term_raw::RawEvent::Paste("freeze".into()))
        .expect("freeze editor");
    let tau_cli_term_raw::Event::PasteUpload { id, .. } =
        term.get_next_event().expect("pending paste")
    else {
        panic!("pending paste");
    };
    let mime = format!("audio/{}", "x".repeat(20_000));
    let content = tau_cli_term::PasteContent::Opaque {
        bytes: Arc::from(&b"\0\xffMP3"[..]),
        mime_type: Arc::from(mime.as_str()),
    };
    control.start_content("s1".parse().expect("session"), id, content, handle.clone());
    let available = read_request(&mut reader);
    assert!(matches!(available.op, BlobOp::Available));
    reply(&control, available, Ok(BlobValue::Done));
    let key = finish_original(
        &control,
        &mut reader,
        b"\0\xffMP3",
        "audio",
        original_identity(None, Some(&mime[..255])),
    );
    assert!(matches!(
        term.get_next_event().expect("uploaded"),
        tau_cli_term_raw::Event::BufferChanged
    ));
    assert_eq!(
        handle.get_buffer(),
        format!(
            "{} (size: 5 B, mime_type: {})",
            tau_proto::blob_reference(&key),
            &mime[..255]
        )
    );
    control.stop();
    worker.join().expect("worker exit");
}

const FIRST_FILE: (&str, Option<&str>, &[u8]) = ("song.mp3", Some("audio/mpeg"), b"\0\xffMP3");
const SECOND_FILE: (&str, Option<&str>, &[u8]) = ("café <ref>.dat", None, b"second");

/// Builds two opaque originals with per-use metadata, not remote paths.
fn file_source() -> tau_cli_term::PasteContent {
    let mut bytes = b"TAUFILES\0".to_vec();
    bytes.extend_from_slice(&2u32.to_be_bytes());
    for (name, mime, body) in [FIRST_FILE, SECOND_FILE] {
        let mime = mime.unwrap_or_default();
        bytes.extend_from_slice(&(name.len() as u16).to_be_bytes());
        bytes.extend_from_slice(&(mime.len() as u16).to_be_bytes());
        bytes.extend_from_slice(&(body.len() as u64).to_be_bytes());
        bytes.extend_from_slice(name.as_bytes());
        bytes.extend_from_slice(mime.as_bytes());
        bytes.extend_from_slice(body);
    }
    tau_cli_term::PasteContent::Files(Arc::new(
        tau_cli_term::ClipboardFiles::parse(bytes.into()).expect("fixture files"),
    ))
}

fn original_identity(filename: Option<&str>, mime: Option<&str>) -> tau_proto::BlobIdentity {
    tau_proto::BlobIdentity::metadata(filename.map(str::to_owned), mime.map(str::to_owned))
        .expect("valid original identity")
}

/// Checks the worker's request against fixture metadata before the peer
/// replies.
fn expect_begin(
    reader: &mut tau_proto::HarnessInputReader<BufReader<UnixStream>>,
    expected_size: usize,
    expected_identity: &tau_proto::BlobIdentity,
) -> BlobRequest {
    let begin = read_request(reader);
    let BlobOp::Begin {
        ref size,
        ref identity,
        ..
    } = begin.op
    else {
        panic!("expected Begin, got {:?}", begin.op);
    };
    assert_eq!(size.get(), expected_size as u64);
    assert_eq!(identity, expected_identity);
    begin
}

/// Drives one small original through the real worker's blob request stream.
fn finish_original(
    control: &PasteUpload,
    reader: &mut tau_proto::HarnessInputReader<BufReader<UnixStream>>,
    bytes: &[u8],
    upload: &str,
    identity: tau_proto::BlobIdentity,
) -> tau_proto::BlobKey {
    let begin = expect_begin(reader, bytes.len(), &identity);
    reply(
        control,
        begin,
        Ok(BlobValue::Upload {
            upload: upload.parse().expect("upload identity"),
        }),
    );
    let write = read_request(reader);
    assert!(
        matches!(write.op, BlobOp::Write { offset: 0, bytes: ref actual, .. } if actual == bytes)
    );
    reply(
        control,
        write,
        Ok(BlobValue::Written {
            next_offset: bytes.len() as u64,
        }),
    );
    let finalize = read_request(reader);
    assert!(matches!(finalize.op, BlobOp::Finalize { .. }));
    let key: tau_proto::BlobKey = identity.digest(bytes).to_hex()[..24]
        .to_owned()
        .parse()
        .expect("original key");
    reply(
        control,
        finalize,
        Ok(BlobValue::Descriptor(tau_proto::BlobDescriptor {
            identity,
            key: key.clone(),
            size: tau_proto::BlobSize::new(bytes.len() as u64).expect("original size"),
        })),
    );
    key
}

/// The worker uploads each file's body (not the envelope), retains the first
/// finalized original on second-file retry, and inserts all references
/// together. A frozen editor is established through its existing paste path;
/// file-specific acquisition/source retention has its own raw-input oracle.
#[test]
fn copied_files_upload_sequentially_and_retry_without_partial_prompt_insertion() {
    retry_second_file("s1", tau_proto::BlobError::Busy);
}

/// A new session must restart the group rather than reuse the previous
/// session's unfinished upload or privately accumulated references.
#[test]
fn copied_files_restart_after_session_mismatch() {
    retry_second_file("s2", tau_proto::BlobError::SessionMismatch);
}

fn retry_second_file(retry_session: &str, failure: tau_proto::BlobError) {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use tau_cli_term_raw::{Event, RawEvent};
    let (ui, peer) = UnixStream::pair().expect("socket pair");
    peer.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read timeout");
    let writer = Arc::new(Mutex::new(UiWriter::new(ui, UiIoMeter::default())));
    let (control, worker) = PasteUpload::spawn(writer);
    let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(peer));
    let (term, handle, input) = tau_cli_term_raw::Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term_raw::CursorShape::Bar,
    );
    handle.enable_paste_uploads(1);
    handle.set_buffer("draft: ".into(), 7);
    input
        .send(RawEvent::Paste("freeze".into()))
        .expect("freeze editor");
    let Event::PasteUpload { id, .. } = term.get_next_event().expect("pending paste") else {
        panic!("pending paste");
    };
    let content = file_source();
    control.start_content(
        "s1".parse().expect("session"),
        id,
        content.clone(),
        handle.clone(),
    );
    let available = read_request(&mut reader);
    assert!(matches!(available.op, BlobOp::Available));
    reply(&control, available, Ok(BlobValue::Done));
    let (first_name, first_mime, first_bytes) = FIRST_FILE;
    let first_identity = original_identity(Some(first_name), first_mime);
    let first_key = finish_original(
        &control,
        &mut reader,
        first_bytes,
        "first-file",
        first_identity.clone(),
    );
    assert_eq!(handle.get_buffer(), "draft: ");
    let (second_name, second_mime, second_bytes) = SECOND_FILE;
    let second_identity = original_identity(Some(second_name), second_mime);
    let begin = expect_begin(&mut reader, second_bytes.len(), &second_identity);
    reply(
        &control,
        begin,
        Ok(BlobValue::Upload {
            upload: "second-file".parse().expect("upload"),
        }),
    );
    let first_write = read_request(&mut reader);
    assert!(matches!(first_write.op, BlobOp::Write { ref bytes, .. } if bytes == second_bytes));
    reply(&control, first_write.clone(), Err(failure));
    assert!(matches!(
        term.get_next_event().expect("failure"),
        Event::Notice(_)
    ));
    assert_eq!(handle.get_buffer(), "draft: ");
    input
        .send(RawEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))
        .expect("retry");
    let Event::PasteUpload { id: retry_id, .. } = term.get_next_event().expect("retry") else {
        panic!("explicit retry");
    };
    control.start_content(
        retry_session.parse().expect("session"),
        retry_id,
        content,
        handle.clone(),
    );
    if retry_session != "s1" {
        let abort = read_request(&mut reader);
        assert_eq!(abort.expected_session_id.as_str(), "s1");
        assert!(matches!(abort.op, BlobOp::Abort { upload } if upload.as_str() == "second-file"));
        let available = read_request(&mut reader);
        assert_eq!(available.expected_session_id.as_str(), retry_session);
        assert!(matches!(available.op, BlobOp::Available));
        reply(&control, available, Ok(BlobValue::Done));
        let begin = expect_begin(&mut reader, first_bytes.len(), &first_identity);
        assert_eq!(begin.expected_session_id.as_str(), retry_session);
        assert_eq!(handle.get_buffer(), "draft: ");
        control.stop();
        worker.join().expect("worker exit");
        return;
    }
    let retry = read_request(&mut reader);
    assert_eq!(
        retry.op, first_write.op,
        "no repeated first-file upload or second Begin"
    );
    assert_ne!(retry.request_id, first_write.request_id);
    reply(
        &control,
        retry,
        Ok(BlobValue::Written {
            next_offset: second_bytes.len() as u64,
        }),
    );
    let finalize = read_request(&mut reader);
    assert!(matches!(finalize.op, BlobOp::Finalize { .. }));
    let second_key: tau_proto::BlobKey = second_identity.digest(second_bytes).to_hex()[..24]
        .to_owned()
        .parse()
        .expect("key");
    reply(
        &control,
        finalize,
        Ok(BlobValue::Descriptor(tau_proto::BlobDescriptor {
            key: second_key.clone(),
            identity: second_identity,
            size: tau_proto::BlobSize::new(second_bytes.len() as u64).expect("size"),
        })),
    );
    assert!(matches!(
        term.get_next_event().expect("group completion"),
        Event::BufferChanged
    ));
    assert_eq!(
        handle.get_buffer(),
        format!(
            "draft: {} (size: 5 B, filename: song.mp3)\n{} (size: 6 B, filename: caf___ref_.dat)",
            tau_proto::blob_reference(&first_key),
            tau_proto::blob_reference(&second_key)
        ),
    );
    control.stop();
    worker.join().expect("worker exit");
}

/// Canceling after the first file finalized aborts only the current unfinished
/// upload; no partial group enters the draft and immutable originals are not
/// deleted as an invented rollback operation.
#[test]
fn copied_files_cancel_preserves_draft_and_aborts_only_unfinished_original() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use tau_cli_term_raw::{Event, RawEvent};
    let (ui, peer) = UnixStream::pair().expect("socket pair");
    peer.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read timeout");
    let writer = Arc::new(Mutex::new(UiWriter::new(ui, UiIoMeter::default())));
    let (control, worker) = PasteUpload::spawn(writer);
    let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(peer));
    let (term, handle, input) = tau_cli_term_raw::Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term_raw::CursorShape::Bar,
    );
    handle.enable_paste_uploads(1);
    handle.set_buffer("draft".into(), 5);
    input
        .send(RawEvent::Paste("freeze".into()))
        .expect("freeze");
    let Event::PasteUpload { id, .. } = term.get_next_event().expect("pending") else {
        panic!("pending");
    };
    control.start_content(
        "s1".parse().expect("session"),
        id,
        file_source(),
        handle.clone(),
    );
    reply(&control, read_request(&mut reader), Ok(BlobValue::Done));
    let (first_name, first_mime, first_bytes) = FIRST_FILE;
    finish_original(
        &control,
        &mut reader,
        first_bytes,
        "first-file",
        original_identity(Some(first_name), first_mime),
    );
    let (second_name, second_mime, second_bytes) = SECOND_FILE;
    let begin = expect_begin(
        &mut reader,
        second_bytes.len(),
        &original_identity(Some(second_name), second_mime),
    );
    reply(
        &control,
        begin,
        Ok(BlobValue::Upload {
            upload: "second-file".parse().expect("upload"),
        }),
    );
    let outstanding = read_request(&mut reader);
    assert!(matches!(outstanding.op, BlobOp::Write { .. }));
    input
        .send(RawEvent::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )))
        .expect("discard");
    assert!(matches!(
        term.get_next_event().expect("cancel"),
        Event::PasteCancelled { .. }
    ));
    control.cancel(id);
    let abort = read_request(&mut reader);
    assert!(matches!(abort.op, BlobOp::Abort { upload } if upload.as_str() == "second-file"));
    assert_eq!(handle.get_buffer(), "draft");
    reply(
        &control,
        outstanding,
        Ok(BlobValue::Written { next_offset: 6 }),
    );
    control.stop();
    worker.join().expect("worker exit");
}

/// A mixed-version UI can still attach, but may not upload, list or read blobs.
#[test]
fn ui_blob_rpc_version_gate() {
    use tau_proto::ProtocolVersion;

    use crate::chat::blob_rpc::supported;

    assert!(!supported(None));
    assert!(!supported(Some(ProtocolVersion::new(29, u32::MAX))));
    assert!(supported(Some(ProtocolVersion::new(30, 0))));
    assert!(supported(Some(ProtocolVersion::new(30, 1))));
    assert!(!supported(Some(ProtocolVersion::new(31, 0))));
}

/// Completed clipboard blobs carry their known media claim beside the
/// canonical key, without inventing an original filename from permission
/// labels.
#[test]
fn clipboard_blob_reference_preserves_png_and_normalized_text_hints() {
    let key = blake3::hash(b"original").to_hex()[..24]
        .to_owned()
        .parse()
        .expect("key");
    let reference = tau_proto::blob_reference(&key);
    assert_eq!(
        paste_reference(
            &key,
            &tau_cli_term::PasteContent::Png(Arc::from(vec![0; 1536]))
        ),
        format!("{reference} (size: 1.5 KiB, mime_type: image/png)")
    );
    assert_eq!(
        paste_reference(&key, &tau_cli_term::PasteContent::Text(Arc::from("café"))),
        format!("{reference} (size: 5 B, mime_type: text/plain;charset=utf-8)")
    );
}

/// PNG bytes traverse the same upload preflight/chunk/digest flow as text;
/// media bytes do not become provider image messages or a new wire operation.
#[test]
fn png_paste_uses_existing_original_byte_blob_flow() {
    use tau_cli_term_raw::{Event, RawEvent};

    let (ui, peer) = UnixStream::pair().expect("socket pair");
    peer.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read timeout");
    let writer = Arc::new(Mutex::new(UiWriter::new(ui, UiIoMeter::default())));
    let (control, worker) = PasteUpload::spawn(writer);
    let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(peer));
    let (term, handle, input) = tau_cli_term_raw::Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term_raw::CursorShape::Bar,
    );
    handle.enable_paste_uploads(1);
    input
        .send(RawEvent::Paste("freeze".into()))
        .expect("freeze editor");
    let Event::PasteUpload { id, .. } = term.get_next_event().expect("pending paste") else {
        panic!("pending paste");
    };
    let source = b"\x89PNG\r\n\x1a\n\x00\xffbinary";
    control.start_content(
        "s1".parse().expect("session identity"),
        id,
        tau_cli_term::PasteContent::Png(Arc::from(source.as_slice())),
        handle.clone(),
    );
    let available = read_request(&mut reader);
    assert!(matches!(available.op, BlobOp::Available));
    reply(&control, available, Ok(BlobValue::Done));
    let key = finish_original(
        &control,
        &mut reader,
        source,
        "png-upload",
        original_identity(None, Some("image/png")),
    );
    assert!(matches!(
        term.get_next_event().expect("uploaded"),
        Event::BufferChanged
    ));
    assert_eq!(
        handle.get_buffer(),
        format!(
            "{} (size: 16 B, mime_type: image/png)",
            tau_proto::blob_reference(&key)
        )
    );
    control.stop();
    worker.join().expect("upload worker exit");
}

/// Unrelated/late results do not advance a transfer, and Cancel sends Abort
/// while leaving the interactive writer usable.
#[test]
fn paste_upload_correlates_retries_and_cancel_without_closing_ui() {
    let (ui, peer) = UnixStream::pair().expect("socket pair");
    peer.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read timeout");
    let writer = Arc::new(Mutex::new(UiWriter::new(ui, UiIoMeter::default())));
    let (control, worker) = PasteUpload::spawn(writer.clone());
    let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(peer));
    let (_term, handle, _input) = tau_cli_term_raw::Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term_raw::CursorShape::Bar,
    );
    let session = "s1".parse().expect("session");
    let text: Arc<str> = "x".repeat(8192).into();
    control.start(session, 1, text, handle);
    let available = read_request(&mut reader);
    assert!(matches!(available.op, BlobOp::Available));
    control.deliver(BlobResult {
        request_id: "unrelated".parse().expect("request id"),
        result: Ok(BlobValue::Done),
    });
    assert_eq!(
        *control.expected.lock().expect("correlation lock"),
        Some(available.request_id.clone())
    );
    control.deliver(BlobResult {
        request_id: available.request_id,
        result: Ok(BlobValue::Done),
    });
    let begin = read_request(&mut reader);
    assert!(matches!(begin.op, BlobOp::Begin { .. }));
    let upload_id: tau_proto::BlobUploadId = "upload-1".parse().expect("upload id");
    control.deliver(BlobResult {
        request_id: begin.request_id,
        result: Ok(BlobValue::Upload {
            upload: upload_id.clone(),
        }),
    });
    let write = read_request(&mut reader);
    assert!(matches!(write.op, BlobOp::Write { offset: 0, .. }));
    control.cancel(1);
    let abort = read_request(&mut reader);
    assert!(matches!(abort.op, BlobOp::Abort { upload } if upload == upload_id));
    control.deliver(BlobResult {
        request_id: write.request_id,
        result: Ok(BlobValue::Written { next_offset: 8192 }),
    });
    send_frame(
        &writer,
        &HarnessInputMessage::GetCurrentSession(tau_proto::GetCurrentSession {
            request_id: "still-live".to_owned(),
        }),
    )
    .expect("ordinary UI request");
    assert!(matches!(
        reader.read_message().expect("ordinary UI frame"),
        Some(HarnessInputMessage::GetCurrentSession(_))
    ));
    control.stop();
    worker.join().expect("worker exit");
}

/// Explicit retry resends the same acknowledged upload identity and chunk;
/// only a verified final descriptor releases a reference and media hint into
/// the draft.
#[test]
fn paste_upload_retry_preserves_identity_and_inserts_only_verified_reference() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use tau_cli_term_raw::{Event, RawEvent};
    let (ui, peer) = UnixStream::pair().expect("socket pair");
    peer.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read timeout");
    let writer = Arc::new(Mutex::new(UiWriter::new(ui, UiIoMeter::default())));
    let (control, worker) = PasteUpload::spawn(writer);
    let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(peer));
    let (term, handle, input) = tau_cli_term_raw::Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term_raw::CursorShape::Bar,
    );
    handle.enable_paste_uploads(8192);
    handle.set_buffer("draft: ".to_owned(), 7);
    let text = "x".repeat(8192);
    input
        .send(RawEvent::Paste(text.clone()))
        .expect("paste input");
    let Event::PasteUpload { id, text: source } = term.get_next_event().expect("upload event")
    else {
        panic!("paste")
    };
    control.start("s1".parse().expect("session"), id, source, handle.clone());
    reply(&control, read_request(&mut reader), Ok(BlobValue::Done));
    reply(
        &control,
        read_request(&mut reader),
        Ok(BlobValue::Upload {
            upload: "retry-upload".parse().expect("upload id"),
        }),
    );
    let first_write = read_request(&mut reader);
    reply(
        &control,
        first_write.clone(),
        Err(tau_proto::BlobError::Busy),
    );
    assert!(matches!(
        term.get_next_event().expect("failure notice"),
        Event::Notice(_)
    ));
    assert_eq!(handle.get_buffer(), "draft: ");
    input
        .send(RawEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))
        .expect("retry key");
    let Event::PasteUpload { id, text: source } = term.get_next_event().expect("retry event")
    else {
        panic!("retry")
    };
    control.start("s1".parse().expect("session"), id, source, handle.clone());
    let retry = read_request(&mut reader);
    assert_eq!(first_write.op, retry.op);
    assert_ne!(first_write.request_id, retry.request_id);
    reply(
        &control,
        retry,
        Ok(BlobValue::Written {
            next_offset: text.len() as u64,
        }),
    );
    let finalize = read_request(&mut reader);
    assert!(matches!(finalize.op, BlobOp::Finalize { .. }));
    let identity = tau_proto::BlobIdentity::metadata(None, Some("text/plain;charset=utf-8".into()))
        .expect("valid UTF-8 text blob identity");
    let key = identity.digest(text.as_bytes()).to_hex()[..24]
        .to_owned()
        .parse()
        .expect("digest key");
    let reference = tau_proto::blob_reference(&key);
    reply(
        &control,
        finalize,
        Ok(BlobValue::Descriptor(tau_proto::BlobDescriptor {
            key,
            size: tau_proto::BlobSize::new(text.len() as u64).expect("object size"),
            identity,
        })),
    );
    assert!(matches!(
        term.get_next_event().expect("completion event"),
        Event::BufferChanged
    ));
    assert_eq!(
        handle.get_buffer(),
        format!("draft: {reference} (size: 8 KiB, mime_type: text/plain;charset=utf-8)")
    );
    control.stop();
    worker.join().expect("worker exit");
}

/// Correlates a fake harness reply without bypassing the production
/// demultiplexer.
fn reply(
    control: &PasteUpload,
    request: BlobRequest,
    result: Result<BlobValue, tau_proto::BlobError>,
) {
    control.deliver(BlobResult {
        request_id: request.request_id,
        result,
    });
}

/// Reads one blob request from the same writer used for ordinary UI frames.
fn read_request(reader: &mut tau_proto::HarnessInputReader<BufReader<UnixStream>>) -> BlobRequest {
    let Some(HarnessInputMessage::BlobRequest(request)) =
        reader.read_message().expect("blob request")
    else {
        panic!("expected blob request")
    };
    request
}
