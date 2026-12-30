use std::io;
use std::sync::mpsc::Sender;

use super::*;

/// Repeated focus events cannot extend an unanswered probe's deadline.
#[test]
fn focus_retries_only_after_probe_timeout() {
    let now = Instant::now();
    let mut owner = ClipboardPaste::default();
    owner.probe(now);
    assert!(
        owner
            .focus_gained(now + Duration::from_millis(500))
            .output
            .is_empty()
    );
    assert_eq!(
        owner.focus_gained(now + Duration::from_secs(1)).output,
        b"\x1b[?5522$p"
    );
}

/// Native non-text media become opaque originals without UTF-8 conversion;
/// MIME parameters affect wire correlation, not textual hint authority.
#[test]
fn opaque_native_media_preserve_bytes_and_existing_preference() {
    for inventory in ["audio/mpeg", "audio/mpeg;codecs=mp3 image/jpeg"] {
        let (mut owner, now, request) = offered(inventory.as_bytes());
        let mime = inventory.split_ascii_whitespace().next().expect("MIME");
        assert!(request.contains(&STANDARD.encode(mime)));
        let id = read_id(&owner);
        owner.receive(&packet("OK", Some(&id), None, b""), now, false);
        owner.receive(
            &packet("DATA", Some(&id), Some(mime), b"\0\xffMP3"),
            now,
            false,
        );
        let effects = owner.receive(&packet("DONE", Some(&id), None, b""), now, false);
        let Some(PasteContent::Opaque { bytes, mime_type }) = effects.content else {
            panic!("opaque original");
        };
        assert_eq!(&*bytes, b"\0\xffMP3");
        assert_eq!(&*mime_type, "audio/mpeg");
    }
    for (inventory, expected) in [
        ("audio/mpeg image/png text/plain", "image/png"),
        ("audio/mpeg text/plain", "text/plain"),
    ] {
        let (owner, _, _) = offered(inventory.as_bytes());
        assert_eq!(owner.transfer.as_ref().expect("read").mime, expected);
    }
}

/// File-manager references, URI inventories and selection/portal control tokens
/// must not masquerade as uploaded file bodies or grant remote path authority.
#[test]
fn reference_and_control_metadata_do_not_become_opaque_files() {
    for inventory in [
        "text/uri-list",
        "TEXT/URI-LIST",
        "x-special/gnome-copied-files",
        "application/x-kde4-urilist application/x-kde-cutselection",
        "application/vnd.portal.filetransfer",
        "TARGETS MULTIPLE TIMESTAMP SAVE_TARGETS",
        "application/vnd.tau.files-v2",
        "text/x-moz-url application/x-qt-windows-mime;value=FileNameW",
    ] {
        let now = Instant::now();
        let mut owner = ClipboardPaste::default();
        owner.probe(now);
        owner.mode_report(true, now);
        owner.receive(&packet("OK", None, None, b""), now, false);
        owner.receive(
            &packet("DATA", None, Some("."), inventory.as_bytes()),
            now,
            false,
        );
        let effects = owner.receive(&packet("DONE", None, None, b""), now, false);
        assert!(effects.output.is_empty());
        assert!(effects.content.is_none());
        assert!(effects.notice.is_some());
        assert!(!owner.busy());
    }
}

/// Opaque audio follows the existing frozen-draft retry/cancel path, retaining
/// complete bytes without new clipboard reads or accidental prompt submission.
#[test]
fn opaque_input_owner_retains_source_on_retry_and_discard() {
    use crate::{CursorShape, Event, KeyCode, KeyEvent, KeyModifiers, RawEvent, Term};
    let (term, handle, input) =
        Term::new_virtual(80, 24, "> ", Box::new(std::io::sink()), CursorShape::Bar);
    handle.set_buffer("draft".into(), 5);
    let id = begin_read(&term, &handle, &input, "audio/mpeg");
    for body in [
        packet("OK", Some(&id), None, b""),
        packet("DATA", Some(&id), Some("audio/mpeg"), b"\0\xffMP3"),
        packet("DONE", Some(&id), None, b""),
    ] {
        input.send(RawEvent::Osc(body)).expect("audio response");
    }
    let Event::PasteBlobsUpload { id, content } = term.get_next_event().expect("opaque upload")
    else {
        panic!("opaque upload");
    };
    assert_eq!(content.blob(0).expect("original").bytes, b"\0\xffMP3");
    assert_eq!(handle.get_buffer(), "draft");
    handle.finish_paste_upload(id, Err("retry fixture".into()));
    assert!(matches!(
        term.get_next_event().expect("failure"),
        Event::Notice(_)
    ));
    input
        .send(RawEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))
        .expect("retry");
    let Event::PasteBlobsUpload {
        content: retried, ..
    } = term.get_next_event().expect("retry")
    else {
        panic!("opaque retry");
    };
    assert!(content.same_source(&retried));
    input
        .send(RawEvent::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )))
        .expect("discard");
    assert!(matches!(
        term.get_next_event().expect("discard"),
        Event::PasteCancelled { .. }
    ));
    assert_eq!(handle.get_buffer(), "draft");
}

/// File bundles outrank URI/plaintext inventory entries, require matching DONE,
/// and retain the exact source across failed-upload retry without rereading.
#[test]
fn copied_files_require_done_and_preserve_retry_source() {
    use crate::{CursorShape, Event, KeyCode, KeyEvent, KeyModifiers, RawEvent, Term};
    let (term, handle, input) =
        Term::new_virtual(80, 24, "> ", Box::new(std::io::sink()), CursorShape::Bar);
    handle.set_buffer("draft".into(), 5);
    let id = begin_read(
        &term,
        &handle,
        &input,
        &format!("text/uri-list text/plain {FILES_MIME} image/png"),
    );
    assert_eq!(
        handle
            .lock()
            .editor
            .clipboard
            .transfer
            .as_ref()
            .expect("read")
            .mime,
        FILES_MIME
    );
    let mut bundle = b"TAUFILES\0".to_vec();
    bundle.extend_from_slice(&1u32.to_be_bytes());
    bundle.extend_from_slice(&8u16.to_be_bytes());
    bundle.extend_from_slice(&0u16.to_be_bytes());
    bundle.extend_from_slice(&3u64.to_be_bytes());
    bundle.extend_from_slice(b"song.mp3\0\xffx");
    for body in [
        packet("OK", Some(&id), None, b""),
        packet("DATA", Some(&id), Some(FILES_MIME), &bundle),
        packet("DONE", Some("stale"), None, b""),
    ] {
        input.send(RawEvent::Osc(body)).expect("inject file read");
    }
    input.send(RawEvent::Resize(80, 24)).expect("pump marker");
    assert!(matches!(
        term.get_next_event().expect("incomplete read"),
        Event::Resize { .. }
    ));
    assert_eq!(handle.get_buffer(), "draft");
    input
        .send(RawEvent::Osc(packet("DONE", Some(&id), None, b"")))
        .expect("complete read");
    let Event::PasteBlobsUpload {
        id,
        content: PasteContent::Files(files),
    } = term.get_next_event().expect("files")
    else {
        panic!("completed files must upload");
    };
    assert_eq!(files.file(0).expect("original").bytes, b"\0\xffx");
    assert_eq!(handle.get_buffer(), "draft");
    handle.finish_paste_upload(id, Err("retry fixture".into()));
    assert!(matches!(
        term.get_next_event().expect("failure"),
        Event::Notice(_)
    ));
    input
        .send(RawEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))
        .expect("retry");
    let Event::PasteBlobsUpload {
        content: PasteContent::Files(retried),
        ..
    } = term.get_next_event().expect("retry files")
    else {
        panic!("retry retains file bundle");
    };
    assert!(Arc::ptr_eq(&files, &retried));
}

/// Matches Kitty's read-response grammar and WezTerm's ClipboardResponse
/// serializer: only DATA carries a payload separator.
fn packet(status: &str, id: Option<&str>, mime: Option<&str>, bytes: &[u8]) -> Vec<u8> {
    let mut metadata = format!("5522;type=read:status={status}");
    if let Some(id) = id {
        metadata.push_str(&format!(":id={id}"))
    }
    if let Some(mime) = mime {
        metadata.push_str(&format!(":mime={}", STANDARD.encode(mime)))
    }
    if status == "DATA" {
        format!("{metadata};{}", STANDARD.encode(bytes)).into_bytes()
    } else {
        assert!(bytes.is_empty(), "metadata-only response has no bytes");
        metadata.into_bytes()
    }
}

/// Literal WezTerm offer/control frames must open an acquisition and release
/// PNG bytes only after the matching metadata-only DONE, not on DATA.
#[test]
fn wezterm_metadata_only_controls_complete_png_read() {
    let now = Instant::now();
    let mut owner = ClipboardPaste::default();
    owner.probe(now);
    owner.mode_report(true, now);
    owner.receive(b"5522;type=read:status=OK:pw=c2VjcmV0", now, false);
    assert!(owner.busy());
    owner.receive(
        b"5522;type=read:status=DATA:mime=Lg==;aW1hZ2UvcG5n",
        now,
        false,
    );
    let request = owner.receive(b"5522;type=read:status=DONE", now, false);
    assert!(!request.output.is_empty());
    let id = read_id(&owner);
    assert!(
        owner
            .receive(
                format!("5522;type=read:id={id}:status=OK").as_bytes(),
                now,
                false,
            )
            .content
            .is_none()
    );
    assert!(
        owner
            .receive(
                format!("5522;type=read:id={id}:status=DATA:mime=aW1hZ2UvcG5n;iVBORw0KGgo=")
                    .as_bytes(),
                now,
                false,
            )
            .content
            .is_none()
    );
    assert!(
        owner
            .receive(b"5522;type=read:id=wrong:status=DONE", now, false)
            .content
            .is_none()
    );
    let effects = owner.receive(
        format!("5522;type=read:id={id}:status=DONE").as_bytes(),
        now,
        false,
    );
    assert!(
        matches!(effects.content, Some(PasteContent::Png(ref bytes)) if &**bytes == b"\x89PNG\r\n\x1a\n")
    );
}

/// A missing DATA delimiter must not become an empty chunk or blob, and
/// unknown metadata-only statuses must not complete an active read.
#[test]
fn metadata_only_data_and_unknown_status_discard_acquisition() {
    for status in ["DATA:mime=aW1hZ2UvcG5n", "UNKNOWN"] {
        let (mut owner, now, _) = offered(b"image/png");
        let id = read_id(&owner);
        owner.receive(&packet("OK", Some(&id), None, b""), now, false);
        let effects = owner.receive(
            format!("5522;type=read:id={id}:status={status}").as_bytes(),
            now,
            false,
        );
        assert!(effects.notice.is_some());
        assert!(effects.content.is_none());
        assert!(!owner.busy());
    }
}

/// Malformed matching frames cannot leave partial PNG bytes publishable.
#[test]
fn malformed_matching_read_discards_partial_png() {
    for (opened, malformed) in [
        (true, "status=DATA:mime=aW1hZ2UvcG5n:mime=aW1hZ2UvcG5n;ZA=="),
        (true, "status=DATA:broken"),
        (true, "status=DONE;ZA=="),
        (false, "status=OK;ZA=="),
    ] {
        let (mut owner, now, _) = offered(b"image/png");
        let id = read_id(&owner);
        if opened {
            owner.receive(&packet("OK", Some(&id), None, b""), now, false);
            owner.receive(
                &packet("DATA", Some(&id), Some("image/png"), b"partial"),
                now,
                false,
            );
        }
        let unrelated = owner.receive(
            format!("5522;type=read:id=stale:{malformed}").as_bytes(),
            now,
            false,
        );
        assert!(unrelated.notice.is_none());
        assert!(owner.busy());
        let failure = owner.receive(
            format!("5522;type=read:id={id}:{malformed}").as_bytes(),
            now,
            false,
        );
        assert!(failure.notice.is_some());
        assert!(failure.content.is_none());
        assert!(!owner.busy());
        let done = owner.receive(&packet("DONE", Some(&id), None, b""), now, false);
        assert!(done.content.is_none());
    }
}

/// A malformed id-less read frame discards an in-progress MIME inventory.
#[test]
fn malformed_matching_offer_does_not_start_content_read() {
    let now = Instant::now();
    let mut owner = ClipboardPaste::default();
    owner.probe(now);
    owner.mode_report(true, now);
    owner.receive(&packet("OK", None, None, b""), now, false);
    owner.receive(&packet("DATA", None, Some("."), b"image/png"), now, false);
    let failure = owner.receive(b"5522;type=read:status=DATA:bad=\xff;WA==", now, false);
    assert!(failure.notice.is_some());
    assert!(!owner.busy());
    assert!(
        owner
            .receive(&packet("DONE", None, None, b""), now, false)
            .output
            .is_empty()
    );
}

/// Supported text MIME spellings select text but correlate with the exact wire
/// token.
#[test]
fn plaintext_offer_matching_is_ascii_case_insensitive() {
    for (inventory, mime) in [
        ("text/plain;charset=UTF-8", "text/plain;charset=UTF-8"),
        (
            "audio/mpeg text/plain TEXT/PLAIN;CHARSET=UTF-8",
            "TEXT/PLAIN;CHARSET=UTF-8",
        ),
        ("audio/mpeg Text/Plain", "Text/Plain"),
    ] {
        let (mut owner, now, request) = offered(inventory.as_bytes());
        assert!(request.ends_with(&format!(";{}\x1b\\", STANDARD.encode(mime))));
        let id = read_id(&owner);
        owner.receive(&packet("OK", Some(&id), None, b""), now, false);
        owner.receive(
            &packet("DATA", Some(&id), Some(mime), "café".as_bytes()),
            now,
            false,
        );
        let done = owner.receive(&packet("DONE", Some(&id), None, b""), now, false);
        assert!(matches!(done.content, Some(PasteContent::Text(text)) if &*text == "café"));
    }

    for (offered_mime, data_mime, bytes) in [
        (
            "text/plain;charset=UTF-8",
            "text/plain;charset=utf-8",
            &b"ascii"[..],
        ),
        (
            "text/plain;charset=UTF-8",
            "text/plain;charset=UTF-8",
            &b"\xff"[..],
        ),
        (
            "text/plain;charset=iso-8859-1",
            "text/plain;charset=iso-8859-1",
            &b"\xe9"[..],
        ),
    ] {
        let (mut owner, now, _) = offered(offered_mime.as_bytes());
        let id = read_id(&owner);
        owner.receive(&packet("OK", Some(&id), None, b""), now, false);
        let data = owner.receive(
            &packet("DATA", Some(&id), Some(data_mime), bytes),
            now,
            false,
        );
        let done = owner.receive(&packet("DONE", Some(&id), None, b""), now, false);
        if offered_mime.ends_with("iso-8859-1") {
            assert!(
                matches!(done.content, Some(PasteContent::Opaque { bytes: original, .. }) if &*original == bytes)
            );
        } else {
            assert!(data.notice.or(done.notice).is_some());
            assert!(done.content.is_none());
        }
    }
}

/// Enables a probed owner and supplies a complete unsolicited MIME inventory.
fn offered(mimes: &[u8]) -> (ClipboardPaste, Instant, String) {
    let now = Instant::now();
    let mut owner = ClipboardPaste::default();
    owner.probe(now);
    assert_eq!(owner.mode_report(true, now).output, b"\x1b[?5522h");
    owner.receive(&packet("OK", None, None, b""), now, false);
    owner.receive(&packet("DATA", None, Some("."), mimes), now, false);
    let request = owner.receive(&packet("DONE", None, None, b""), now, false);
    let request = String::from_utf8(request.output).expect("ASCII content request");
    (owner, now, request)
}

/// PNG wins even when plain text is also available; chunks decode independently
/// and only matching DONE releases completed bytes.
#[test]
fn png_chunks_complete_only_after_correlated_done() {
    let (mut owner, now, request) = offered(b"text/plain image/png text/uri-list");
    assert!(request.ends_with(&format!(";{}\x1b\\", STANDARD.encode("image/png"))));
    let read_id = read_id(&owner);
    let id = read_id.as_str();
    owner.receive(&packet("OK", Some(id), None, b""), now, false);
    assert!(
        owner
            .receive(
                &packet("DATA", Some(id), Some("image/png"), b"abc"),
                now,
                false
            )
            .content
            .is_none()
    );
    owner.receive(
        &packet("DATA", Some(id), Some("image/png"), b"d"),
        now,
        false,
    );
    assert!(
        owner
            .receive(&packet("DONE", Some("stale"), None, b""), now, false)
            .content
            .is_none()
    );
    let effects = owner.receive(&packet("DONE", Some(id), None, b""), now, false);
    assert!(matches!(effects.content, Some(PasteContent::Png(ref bytes)) if &**bytes == b"abcd"));
    assert!(!owner.busy());
}

/// UTF-8 text fallback uses a real read transaction; a URI inventory never
/// becomes filesystem authority.
#[test]
fn plaintext_and_unsupported_mime_are_explicit() {
    let (mut owner, now, request) = offered(b"text/plain");
    let id = read_id(&owner);
    assert!(request.ends_with(&format!(";{}\x1b\\", STANDARD.encode("text/plain"))));
    owner.receive(&packet("OK", Some(&id), None, b""), now, false);
    owner.receive(
        &packet("DATA", Some(&id), Some("text/plain"), "é\n".as_bytes()),
        now,
        false,
    );
    let effects = owner.receive(&packet("DONE", Some(&id), None, b""), now, false);
    assert!(matches!(effects.content, Some(PasteContent::Text(ref text)) if &**text == "é\n"));
    let (owner, _, request) = offered(b"text/uri-list");
    assert!(request.is_empty());
    assert!(!owner.busy());
}

/// Missing capabilities and incomplete reads have fixed deadlines; late packets
/// cannot resurrect discarded data or enable an expired capability probe.
#[test]
fn timeouts_reset_and_stale_ids_are_bounded() {
    let mut owner = ClipboardPaste::default();
    let now = Instant::now();
    owner.probe(now);
    owner.expire(now + Duration::from_secs(2));
    assert!(
        owner
            .mode_report(true, now + Duration::from_secs(2))
            .output
            .is_empty()
    );
    let (mut owner, now, _) = offered(b"image/png");
    let id = read_id(&owner);
    owner.receive(&packet("OK", Some(&id), None, b""), now, false);
    owner.receive(
        &packet("DATA", Some(&id), Some("image/png"), b"partial"),
        now,
        false,
    );
    assert!(owner.expire(now + Duration::from_secs(16)).notice.is_some());
    assert!(
        owner
            .receive(&packet("DONE", Some(&id), None, b""), now, false)
            .content
            .is_none()
    );
    owner.reset();
    owner.probe(now);
    owner.mode_report(true, now);
    owner.receive(&packet("OK", None, None, b""), now, false);
    owner.receive(&packet("DATA", None, Some("."), b"image/png"), now, false);
    let request = owner.receive(&packet("DONE", None, None, b""), now, false);
    assert!(
        String::from_utf8(request.output)
            .expect("ASCII content request")
            .contains(&format!("id=tau-paste-{}-2", owner.identity))
    );
}

/// Read errors replace OK and second gestures do not destroy an active read.
#[test]
fn read_errors_and_busy_preserve_transaction_identity() {
    for status in ["EPERM", "EBUSY", "ENOSYS"] {
        let (mut owner, now, _) = offered(b"image/png");
        let id = read_id(&owner);
        assert!(
            owner
                .receive(&packet("OK", None, None, b""), now, false)
                .notice
                .is_some()
        );
        assert!(owner.busy());
        let error = owner.receive(&packet(status, Some(&id), None, b""), now, false);
        assert!(error.notice.is_some());
        assert!(!owner.busy());
    }
}

/// Invalid base64, wrong MIME, excess chunks and aggregate overflow must never
/// publish partial blobs.
#[test]
fn invalid_chunks_and_aggregate_overflow_discard_all_bytes() {
    for (mime, bytes) in [("image/png", vec![0; 4097]), ("text/plain", vec![0; 1])] {
        let (mut owner, now, _) = offered(b"image/png");
        let id = read_id(&owner);
        owner.receive(&packet("OK", Some(&id), None, b""), now, false);
        assert!(
            owner
                .receive(&packet("DATA", Some(&id), Some(mime), &bytes), now, false)
                .notice
                .is_some()
        );
        assert!(!owner.busy());
    }
    let (mut owner, now, _) = offered(b"image/png");
    let id = read_id(&owner);
    owner.receive(&packet("OK", Some(&id), None, b""), now, false);
    let chunk = packet("DATA", Some(&id), Some("image/png"), &[0; MAX_CHUNK]);
    for _ in 0..MAX_BYTES / MAX_CHUNK {
        assert!(owner.receive(&chunk, now, false).notice.is_none());
    }
    assert!(owner.receive(&chunk, now, false).notice.is_some());
    assert!(!owner.busy());
}

/// Location/grant/name metadata are preserved and MIME requests use the
/// payload.
#[test]
fn primary_grant_is_preserved_without_ambient_reads() {
    let now = Instant::now();
    let mut owner = ClipboardPaste::default();
    owner.probe(now);
    owner.mode_report(true, now);
    owner.receive(
        b"5522;type=read:status=OK:loc=primary:pw=c2VjcmV0;",
        now,
        false,
    );
    owner.receive(&packet("DATA", None, Some("."), b"image/png"), now, false);
    let request = owner.receive(&packet("DONE", None, None, b""), now, false);
    let request = String::from_utf8(request.output).expect("ASCII content request");
    assert!(request.contains(":loc=primary:pw=c2VjcmV0:name=UGFzdGUgZXZlbnQ="));
    assert!(!request.contains(":mime="));
}

/// Pumps an offer through the actual input owner, then returns its fresh read
/// ID.
fn begin_read(
    term: &crate::Term,
    handle: &crate::TermHandle,
    input: &Sender<crate::RawEvent>,
    mime: &str,
) -> String {
    handle.lock().editor.clipboard.probe(Instant::now());
    input
        .send(crate::RawEvent::ClipboardModeReport(true))
        .expect("inject supported mode report");
    for body in [
        packet("OK", None, None, b""),
        packet("DATA", None, Some("."), mime.as_bytes()),
        packet("DONE", None, None, b""),
    ] {
        input
            .send(crate::RawEvent::Osc(body))
            .expect("inject MIME offer");
    }
    input
        .send(crate::RawEvent::Resize(80, 24))
        .expect("inject pump marker");
    assert!(matches!(
        term.get_next_event().expect("pump MIME offer"),
        crate::Event::Resize { .. }
    ));
    read_id(&handle.lock().editor.clipboard)
}

/// Discarding clipboard work must not count toward canceling a response.
#[test]
fn ctrl_c_requires_fresh_confirmation_after_clipboard_discard() {
    use crate::{
        ClipboardExportLimit, CursorShape, Event, KeyCode, KeyEvent, KeyModifiers, RawEvent, Term,
    };

    for action in ["upload", "acquire", "export"] {
        let (term, handle, input) =
            Term::new_virtual(80, 24, "> ", Box::new(std::io::sink()), CursorShape::Bar);
        let press = || {
            input
                .send(RawEvent::Key(KeyEvent::new(
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL,
                )))
                .expect("ctrl-c")
        };
        let next = || loop {
            let event = term.get_next_event().expect("clipboard event");
            if !matches!(event, Event::CompletionRefresh) {
                break event;
            }
        };
        press();
        assert!(matches!(next(), Event::Notice(_)));
        match action {
            "upload" => {
                handle.enable_paste_uploads(1);
                input.send(RawEvent::Paste("large".into())).expect("paste");
                assert!(matches!(next(), Event::PasteUpload { .. }));
                press();
                assert!(matches!(next(), Event::PasteCancelled { .. }));
            }
            "acquire" => {
                begin_read(&term, &handle, &input, "image/png");
                press();
                assert!(matches!(next(), Event::Notice(message) if message.contains("discarded")));
            }
            _ => {
                let now = Instant::now();
                handle.lock().editor.clipboard.probe(now);
                handle.lock().editor.clipboard.mode_report(true, now);
                let token = handle
                    .reserve_clipboard_export(ClipboardExportLimit::default())
                    .expect("reserve");
                press();
                assert!(matches!(next(), Event::Notice(_)));
                assert!(!handle.clipboard_export_live(token));
            }
        }
        assert_eq!(handle.get_buffer(), "");
        press();
        assert!(
            matches!(next(), Event::Notice(message) if message.contains("Ctrl-C again")),
            "{action}"
        );
        press();
        assert!(matches!(next(), Event::CancelPrompt));
    }
}

/// Real input-owner plumbing freezes acquisition and PNG upload, retries only
/// captured upload bytes, rejects stale completions, and never submits a
/// prompt.
#[test]
fn png_input_owner_freezes_draft_and_preserves_upload_retry_source() {
    use crate::{CursorShape, Event, KeyCode, KeyEvent, KeyModifiers, RawEvent, Term};
    let (term, handle, input) =
        Term::new_virtual(80, 24, "> ", Box::new(std::io::sink()), CursorShape::Bar);
    handle.set_buffer("before after".into(), 7);
    let id = begin_read(&term, &handle, &input, "image/png");
    handle.set_buffer("WRONG".into(), 0);
    assert_eq!(handle.get_buffer(), "before after");
    for key in [KeyCode::Char('x'), KeyCode::Enter] {
        input
            .send(RawEvent::Key(KeyEvent::new(key, KeyModifiers::NONE)))
            .expect("inject blocked key");
    }
    for body in [
        packet("OK", Some(&id), None, b""),
        packet(
            "DATA",
            Some(&id),
            Some("image/png"),
            b"\x89PNG\r\n\x1a\nopaque",
        ),
        packet("DONE", Some("wrong"), None, b""),
        packet("DONE", Some(&id), None, b""),
    ] {
        input
            .send(RawEvent::Osc(body))
            .expect("inject PNG response");
    }
    let Event::PastePngUpload { id: upload, bytes } =
        term.get_next_event().expect("complete PNG acquisition")
    else {
        panic!("PNG must upload, never submit or append");
    };
    assert_eq!(&*bytes, b"\x89PNG\r\n\x1a\nopaque");
    assert_eq!(handle.get_buffer(), "before after");
    handle.finish_paste_upload(upload, Err("test failure".into()));
    assert!(matches!(
        term.get_next_event().expect("upload failure notice"),
        Event::Notice(_)
    ));
    input
        .send(RawEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))
        .expect("inject explicit upload retry");
    let Event::PastePngUpload {
        id: retry,
        bytes: retried,
    } = term.get_next_event().expect("PNG upload retry")
    else {
        panic!("retry must retain PNG");
    };
    assert_ne!(upload, retry);
    assert!(Arc::ptr_eq(&bytes, &retried));
    handle.finish_paste_upload(upload, Ok("WRONG".into()));
    handle.finish_paste_upload(retry, Ok("<tau-blob:key>".into()));
    assert!(matches!(
        term.get_next_event().expect("matching upload completion"),
        Event::BufferChanged
    ));
    assert_eq!(handle.get_buffer(), "before <tau-blob:key>after");
    assert_eq!(handle.get_cursor(), "before <tau-blob:key>".len());
}

/// Completed5522 text follows the same normalization and byte threshold as2004.
#[test]
fn native_text_keeps_legacy_threshold_and_newline_semantics() {
    use crate::{CursorShape, Event, RawEvent, Term};
    for (text, uploaded) in [("x\r\ny", false), ("long\r\npaste", true)] {
        let (term, handle, input) =
            Term::new_virtual(80, 24, "> ", Box::new(std::io::sink()), CursorShape::Bar);
        handle.enable_paste_uploads(8);
        handle.set_buffer("draft".into(), 2);
        let id = begin_read(&term, &handle, &input, "text/plain");
        for body in [
            packet("OK", Some(&id), None, b""),
            packet("DATA", Some(&id), Some("text/plain"), text.as_bytes()),
            packet("DONE", Some(&id), None, b""),
        ] {
            input
                .send(RawEvent::Osc(body))
                .expect("inject text response");
        }
        match term.get_next_event().expect("complete text acquisition") {
            Event::PasteUpload { text: source, .. } if uploaded => {
                assert_eq!(&*source, "long\npaste");
                assert_eq!(handle.get_buffer(), "draft");
            }
            Event::BufferChanged if !uploaded => assert_eq!(handle.get_buffer(), "drx\nyaft"),
            _ => panic!("text must use existing threshold, not submit"),
        }
    }
}

/// The shared gate rejects a sensitive splice even for a completed native read.
#[test]
fn native_large_text_rejects_sensitive_splice() {
    use crate::{CursorShape, Event, RawEvent, Term};
    let (term, handle, input) =
        Term::new_virtual(80, 24, "> ", Box::new(std::io::sink()), CursorShape::Bar);
    handle.enable_paste_uploads(8);
    handle.set_sensitive_prompt_policy(|text| {
        text.starts_with(":sensitive command ").then(String::new)
    });
    handle.set_buffer(":sensitive comtail".into(), ":sensitive com".len());
    let id = begin_read(&term, &handle, &input, "text/plain");
    for body in [
        packet("OK", Some(&id), None, b""),
        packet("DATA", Some(&id), Some("text/plain"), b"mand PRIVATE "),
        packet("DONE", Some(&id), None, b""),
    ] {
        input.send(RawEvent::Osc(body)).expect("inject response");
    }
    assert!(matches!(
        term.get_next_event().expect("paste refusal"),
        Event::Notice(notice) if !notice.contains("PRIVATE")
    ));
    assert_eq!(handle.get_buffer(), ":sensitive comtail");
    assert_eq!(handle.get_cursor(), ":sensitive com".len());
    input
        .send(RawEvent::Paste("ok".into()))
        .expect("next paste");
    assert!(matches!(
        term.get_next_event().expect("inline paste"),
        Event::BufferChanged
    ));
    assert_eq!(handle.get_buffer(), ":sensitive comoktail");
}

/// Focus loss/gain preserves an authorized partial read; explicit cancellation
/// still discards partial bytes and ignores late DONE without touching the
/// draft.
#[test]
fn acquisition_survives_focus_but_cancel_retires_incomplete_bytes() {
    use crate::{CursorShape, Event, KeyCode, KeyEvent, KeyModifiers, RawEvent, Term};
    for focus_loss in [false, true] {
        let (term, handle, input) =
            Term::new_virtual(80, 24, "> ", Box::new(std::io::sink()), CursorShape::Bar);
        handle.set_buffer("draft".into(), 2);
        let id = begin_read(&term, &handle, &input, "image/png");
        input
            .send(RawEvent::Osc(packet("OK", Some(&id), None, b"")))
            .expect("inject read OK");
        input
            .send(RawEvent::Osc(packet(
                "DATA",
                Some(&id),
                Some("image/png"),
                b"partial",
            )))
            .expect("inject partial DATA");
        if focus_loss {
            for focused in [false, false, true, true] {
                input
                    .send(RawEvent::FocusChanged { focused })
                    .expect("inject focus");
                assert!(matches!(
                    term.get_next_event().expect("focus event"),
                    Event::FocusChanged { focused: actual } if actual == focused
                ));
                assert_eq!(read_id(&handle.lock().editor.clipboard), id);
            }
        } else {
            input
                .send(RawEvent::Key(KeyEvent::new(
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL,
                )))
                .expect("inject acquisition cancellation");
        }
        if !focus_loss {
            assert!(matches!(
                term.get_next_event().expect("acquisition discard notice"),
                Event::Notice(_)
            ));
        }
        input
            .send(RawEvent::Osc(packet("DONE", Some(&id), None, b"")))
            .expect("inject read DONE");
        if focus_loss {
            let Event::PastePngUpload { bytes, .. } =
                term.get_next_event().expect("authorized read completes")
            else {
                panic!("focus must not discard the authorized read");
            };
            assert_eq!(&*bytes, b"partial");
        }
        input
            .send(RawEvent::Osc(packet("DONE", Some(&id), None, b"")))
            .expect("inject duplicate or canceled DONE");
        input
            .send(RawEvent::Resize(80, 24))
            .expect("inject pump marker");
        assert!(matches!(
            term.get_next_event().expect("stale DONE ignored"),
            Event::Resize { .. }
        ));
        assert_eq!(handle.get_buffer(), "draft");
        assert_eq!(handle.get_cursor(), 2);
    }
}

/// Mismatched grants and malformed chunks never result in content admission.
#[test]
fn grant_mismatch_and_invalid_base64_discard_incomplete_state() {
    let now = Instant::now();
    let mut owner = ClipboardPaste::default();
    owner.probe(now);
    owner.mode_report(true, now);
    owner.receive(b"5522;type=read:status=OK:pw=b25l;", now, false);
    let effects = owner.receive(
        b"5522;type=read:status=DATA:mime=Lg==:pw=dHdv;aW1hZ2UvcG5n",
        now,
        false,
    );
    assert!(effects.notice.is_some());
    assert!(!owner.busy());
    let (mut owner, now, _) = offered(b"image/png");
    let id = read_id(&owner);
    owner.receive(&packet("OK", Some(&id), None, b""), now, false);
    let malformed = format!("5522;type=read:status=DATA:id={id}:mime=aW1hZ2UvcG5n;%%%%");
    assert!(
        owner
            .receive(malformed.as_bytes(), now, false)
            .notice
            .is_some()
    );
    assert!(!owner.busy());
}

/// Generic native events reach the existing input owner without logging bytes
/// or turning unrelated reports into editor keystrokes.
#[test]
fn crossterm_response_mapping_uses_existing_reader() {
    use crossterm::event::{Event, ModeReport, ModeStatus};
    let mut events = [
        Event::ModeReport(ModeReport {
            mode: 2004,
            status: ModeStatus::Set,
        }),
        Event::ModeReport(ModeReport {
            mode: 5522,
            status: ModeStatus::Reset,
        }),
        Event::Osc(b"5522;type=read:status=OK;".to_vec()),
    ]
    .into_iter();
    assert!(matches!(
        crate::read_real_raw_event(
            || Ok(events.next().expect("mode report fixture")),
            || Ok((80, 24)),
        )
        .expect("native mode mapping"),
        crate::RawEvent::ClipboardModeReport(true)
    ));
    assert!(matches!(crate::read_real_raw_event(
        || Ok(events.next().expect("OSC fixture")), || Ok((80, 24)),
    ).expect("native OSC mapping"), crate::RawEvent::Osc(ref body) if body == b"5522;type=read:status=OK;"));
}

/// Output controls belong to the redraw writer, not a separate stdout writer;
/// an injected flush failure fail-stops the attachment rather than losing a
/// read.
#[test]
fn clipboard_controls_use_output_owner_and_propagate_failure() {
    use crate::{CursorShape, Event, RawEvent, Term};
    /// Accepts writes but rejects flushes to exercise the retained output
    /// failure.
    struct RejectingWriter;
    impl std::io::Write for RejectingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(io::Error::other("injected flush failure"))
        }
    }
    let (term, handle, input) =
        Term::new_virtual(80, 24, "> ", Box::new(RejectingWriter), CursorShape::Bar);
    handle.lock().editor.clipboard.probe(Instant::now());
    input
        .send(RawEvent::ClipboardModeReport(true))
        .expect("inject supported mode report");
    assert!(term.get_next_event().is_err());
    assert!(handle.lock().terminal.output_failure.is_some());
    assert!(!matches!(
        term.get_next_event(),
        Ok(Event::PastePngUpload { .. })
    ));
}

/// Extracts the correlated request identity after successful offer admission.
fn read_id(owner: &ClipboardPaste) -> String {
    owner
        .transfer
        .as_ref()
        .expect("active content read")
        .id
        .clone()
        .expect("correlated content read identity")
}
