use std::io::{self, Write};
use std::sync::{Arc, Mutex, mpsc};

use super::*;
use crate::{CursorShape, Event, RawEvent, Term, TermHandle};

/// Dedicated packets carry the complete count-one bundle, including a maximum
/// original beyond the raw cap once framing is added, without aliases.
#[test]
fn file_packets_preserve_bundle_and_never_use_raw_family() {
    for (size, limit) in [
        (0, 16 * 1024 * 1024),
        (1, 16 * 1024 * 1024),
        (4095, 16 * 1024 * 1024),
        (4096, 16 * 1024 * 1024),
        (16 * 1024 * 1024, 16 * 1024 * 1024),
        (16 * 1024 * 1024 + 1, 32 * 1024 * 1024),
    ] {
        let body: Vec<_> = (0..size).map(|n| (n % 251) as u8).collect();
        let name = crate::ClipboardFileName::new("x".repeat(255)).expect("maximum basename");
        let mut export = ClipboardExport::new(Instant::now(), ClipboardExportLimit::new(limit));
        assert!(
            export
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_+.".contains(&b))
        );
        export
            .supply_file(body.clone(), &name)
            .expect("bounded original");
        let opener = export.admit_packet().expect("file opener");
        assert_eq!(
            opener,
            format!("\x1b]5522;type=write-file:id={}\x1b\\", export.id).as_bytes()
        );
        let prefix = format!(
            "\x1b]5522;type=write-file-data:id={}:mime={};",
            export.id,
            STANDARD.encode("application/vnd.tau.file-export-v1")
        );
        let mut encoded = String::new();
        let mut commit = false;
        while let Some(packet) = export.admit_packet() {
            let text = std::str::from_utf8(&packet).expect("ASCII packet");
            if let Some(data) = text.strip_prefix(&prefix) {
                assert!(!commit);
                let data = data.strip_suffix("\x1b\\").expect("OSC terminator");
                assert!(STANDARD.decode(data).expect("base64 chunk").len() <= RAW_CHUNK);
                encoded.push_str(data);
            } else {
                assert!(!commit);
                assert_eq!(
                    text,
                    format!("\x1b]5522;type=write-file-data:id={}\x1b\\", export.id)
                );
                commit = true;
            }
        }
        assert!(commit);
        let decoded = STANDARD.decode(encoded).expect("continuous base64");
        let mut expected = b"TAUFILES\0".to_vec();
        expected.extend_from_slice(&1_u32.to_be_bytes());
        expected.extend_from_slice(&255_u16.to_be_bytes());
        expected.extend_from_slice(&0_u16.to_be_bytes());
        expected.extend_from_slice(&(size as u64).to_be_bytes());
        expected.extend_from_slice(name.as_str().as_bytes());
        expected.extend_from_slice(&body);
        assert_eq!(decoded, expected);
        assert!(export.bytes.is_empty() && export.header.is_empty());
    }
    let mut export = ClipboardExport::new(Instant::now(), ClipboardExportLimit::default());
    let name = crate::ClipboardFileName::new("file".into()).expect("safe basename");
    assert!(
        export
            .supply_file(vec![0; 16 * 1024 * 1024 + 1], &name)
            .is_err()
    );
    assert!(!export.ready());
}

/// A reservation captures the caller's byte budget for both raw and file
/// writes; a new reservation can use a different budget without leaking one.
#[test]
fn reservation_budget_controls_file_and_raw_admission() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let (_term, handle, _input) =
        Term::new_virtual(80, 24, "> ", Box::new(Capture(output)), CursorShape::Bar);
    native(&handle);
    let name = crate::ClipboardFileName::new("file".into()).expect("basename");
    let token = handle
        .reserve_clipboard_export(ClipboardExportLimit::new(8))
        .expect("reservation");
    assert!(
        handle
            .supply_clipboard_file_export(token, vec![0; 9], &name)
            .is_err()
    );
    assert!(
        handle
            .supply_clipboard_export(token, vec![0; 9], "text/plain", false)
            .is_err()
    );
    assert!(handle.cancel_clipboard_export());
    native(&handle);
    let token = handle
        .reserve_clipboard_export(ClipboardExportLimit::new(9))
        .expect("new reservation");
    handle
        .supply_clipboard_file_export(token, vec![0; 9], &name)
        .expect("exact budget");
    assert!(handle.cancel_clipboard_export());
}

/// File completion requires exactly its own schema, correlation and commit;
/// raw/private MIME traffic cannot acknowledge or turn into a file offer.
#[test]
fn file_replies_are_strict_and_raw_private_mime_stays_raw() {
    let mut export = ClipboardExport::new(Instant::now(), ClipboardExportLimit::default());
    let name = crate::ClipboardFileName::new("file".into()).expect("safe basename");
    export.supply_file(vec![], &name).expect("empty original");
    let done = format!("5522;type=write-file:id={}:status=DONE", export.id);
    assert!(export.receive(done.as_bytes()).is_none());
    assert!(export.cancelled_notice().contains("before commit"));
    while export.admit_packet().is_some() {}
    for invalid in [
        done.replace("write-file", "write"),
        done.replace(&export.id, "old"),
        done.replace(&export.id, ""),
        done.replace(&export.id, &format!("{}!", export.id)),
        format!("{done}:extra=x"),
        format!("{done}:status=DONE"),
        format!("{done};"),
        format!("{done};payload"),
        "5522;type=write-file:status=DONE".to_owned(),
    ] {
        assert!(export.receive(invalid.as_bytes()).is_none(), "{invalid}");
    }
    assert_eq!(
        export.receive(done.as_bytes()),
        Some("File offered to clipboard (1h)")
    );
    assert!(export.cancelled_notice().contains("unknown"));
    for status in ["EPERM", "ENOSYS", "EBUSY", "EINVAL", "EFBIG", "EIO"] {
        assert!(
            export
                .receive(done.replace("DONE", status).as_bytes())
                .is_some()
        );
    }
    export.deadline = Instant::now();
    assert!(export.receive(done.as_bytes()).is_none());

    let mut raw = ClipboardExport::new(Instant::now(), ClipboardExportLimit::default());
    raw.supply(
        b"TAUFILES\0".to_vec(),
        "application/vnd.tau.file-export-v1",
        false,
    )
    .expect("private MIME remains valid for raw writes");
    assert!(
        String::from_utf8(raw.admit_packet().expect("raw opener"))
            .expect("ASCII packet")
            .contains("type=write:")
    );
    assert!(
        String::from_utf8(raw.admit_packet().expect("raw data"))
            .expect("ASCII packet")
            .contains("type=wdata:")
    );
    assert!(
        String::from_utf8(raw.admit_packet().expect("raw commit"))
            .expect("ASCII packet")
            .contains("type=wdata:")
    );
    assert!(raw.admit_packet().is_none());
}

/// A canceled reservation cannot publish a late file body; an unsupported old
/// hop times out after only dedicated packets, never retries as an ordinary
/// write.
#[test]
fn file_reservations_cancel_and_expire_without_raw_fallback() {
    let output = Arc::new(Mutex::new(Vec::new()));
    let (_term, handle, _input) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(Capture(output.clone())),
        CursorShape::Bar,
    );
    native(&handle);
    let name = crate::ClipboardFileName::new("file".into()).expect("safe basename");
    let token = handle
        .reserve_clipboard_export(ClipboardExportLimit::default())
        .expect("native reservation");
    assert!(handle.cancel_clipboard_export());
    assert!(
        handle
            .supply_clipboard_file_export(token, vec![], &name)
            .is_err()
    );
    native(&handle);
    let token = handle
        .reserve_clipboard_export(ClipboardExportLimit::default())
        .expect("native reservation");
    handle
        .supply_clipboard_file_export(token, vec![1, 2, 3], &name)
        .expect("verified original");
    handle.redraw_sync();
    handle
        .lock()
        .terminal
        .clipboard_export
        .as_mut()
        .expect("active reservation")
        .deadline = Instant::now();
    assert!(handle.expire_clipboard_export());
    handle.redraw_sync();
    assert!(!handle.clipboard_export_live(token));
    let bytes = output.lock().expect("captured output mutex");
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("type=write-file:"));
    assert!(!text.contains("type=write:"));
    assert!(!text.contains("type=wdata:"));
    assert!(!text.contains("type=walias:"));
}

/// The rendered status belongs to the attachment, survives transcript
/// replacement, and updates in place only for the owning transfer.
#[test]
fn tracked_export_updates_one_terminal_row() {
    const WIDTH: u16 = 32;
    let output = Arc::new(Mutex::new(Vec::new()));
    let (term, handle, input) = Term::new_virtual(
        usize::from(WIDTH),
        24,
        "> ",
        Box::new(Capture(output.clone())),
        CursorShape::Bar,
    );
    let screen = || {
        handle.redraw_sync();
        let mut parser = vt100::Parser::new(24, WIDTH, 0);
        parser.process(&output.lock().expect("captured terminal output"));
        parser.screen().rows(0, WIDTH).collect::<Vec<_>>()
    };
    native(&handle);
    let reserve = || {
        let token = handle
            .reserve_clipboard_export_with_status(ClipboardExportLimit::default())
            .expect("native reservation");
        let id = handle
            .lock()
            .terminal
            .clipboard_export
            .as_ref()
            .expect("live reservation")
            .id
            .clone();
        (token, id)
    };
    let send_done = |id: &str| {
        input
            .send(RawEvent::Osc(
                format!("5522;type=write-file:id={id}:status=DONE").into_bytes(),
            ))
            .expect("synthetic DONE");
        input
            .send(RawEvent::FocusChanged { focused: true })
            .expect("sentinel after DONE");
        assert!(matches!(next(&term), Event::FocusChanged { focused: true }));
    };
    let name = crate::ClipboardFileName::new("file".into()).expect("safe basename");
    let commit_file = |token, id: &str| {
        handle
            .supply_clipboard_file_export(token, b"file".to_vec(), &name)
            .expect("verified original");
        let commit = format!("type=write-file-data:id={id}\x1b\\");
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            handle.redraw_sync();
            if output
                .lock()
                .expect("captured terminal output")
                .windows(commit.len())
                .any(|bytes| bytes == commit.as_bytes())
            {
                break;
            }
            assert!(Instant::now() < deadline, "terminal did not send commit");
            std::thread::yield_now();
        }
    };

    let (token, id) = reserve();
    let _old_transcript = handle.take_output_snapshot();
    handle.print_output("new-transcript", "Another agent's transcript");
    send_done(&id); // Too early to acknowledge.
    let pending = screen();
    let rows = pending
        .iter()
        .enumerate()
        .filter_map(|(row, line)| line.starts_with("Copying to clipboard").then_some(row))
        .collect::<Vec<_>>();
    let [row] = rows[..] else {
        panic!("one pending row survives transcript switch: {pending:?}");
    };
    commit_file(token, &id);
    assert_eq!(screen(), pending, "commit is not acknowledgment");
    send_done(&id);
    let replace_row = |caption: String| {
        let mut frame = pending.clone();
        frame[row] = caption;
        frame
    };
    assert_eq!(
        screen(),
        replace_row("File offered to clipboard (1h)".to_owned()),
        "only the existing row should change"
    );

    let (new, _) = reserve();
    send_done(&id); // An ACK from the retired reservation cannot replace the row.
    handle.fail_clipboard_export(token, "Late worker failure");
    assert_eq!(screen(), pending);
    handle.fail_clipboard_export(new, "Blob exceeds size limit (16777217 > 16777216 bytes)");
    let failed = screen();
    assert!(failed[row].starts_with("Blob exceeds size limit"));
    assert_eq!(failed, replace_row(failed[row].clone()));

    let (token, id) = reserve();
    commit_file(token, &id);
    assert!(handle.cancel_clipboard_export());
    let cancelled = screen();
    assert!(cancelled[row].starts_with("Clipboard outcome unknown"));
    assert_eq!(cancelled, replace_row(cancelled[row].clone()));
    send_done(&id); // An admitted commit's late reply must not overwrite cancellation.
    assert_eq!(screen(), cancelled);
}

/// Isolated terminal output collector, never connected to a real clipboard.
struct Capture(
    /// Shared captured wire bytes.
    Arc<Mutex<Vec<u8>>>,
);

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .expect("captured output mutex")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Arms only synthetic capability state; tests never query the system
/// clipboard.
fn native(handle: &TermHandle) {
    let now = Instant::now();
    let mut st = handle.lock();
    st.editor.clipboard.probe(now);
    st.editor.clipboard.mode_report(true, now);
}

/// Ignores the reservation's ordinary wake event, retaining semantic outcomes.
fn next(term: &Term) -> Event {
    loop {
        let event = term.get_next_event().expect("virtual terminal event");
        if !matches!(event, Event::CompletionRefresh) {
            return event;
        }
    }
}

/// Every byte sequence, including empty and maximum-size originals, survives
/// continuous base64 chunking without middle padding or oversized packets.
#[test]
fn packets_preserve_originals_and_bound_each_write() {
    for size in [0, 1, 2, 4095, 4096, 8191, 16 * 1024 * 1024] {
        let bytes: Vec<_> = (0..size).map(|n| (n % 251) as u8).collect();
        let mut export = ClipboardExport::new(Instant::now(), ClipboardExportLimit::default());
        export
            .supply(bytes.clone(), "application/octet-stream", false)
            .expect("bounded original");
        let mut encoded = String::new();
        let mut packets = 0;
        while let Some(packet) = export.admit_packet() {
            assert!(packet.len() < 6144);
            let text = std::str::from_utf8(&packet).expect("ASCII OSC packet");
            assert!(text.starts_with("\x1b]5522;"));
            assert!(text.ends_with("\x1b\\"));
            if text.contains(":mime=") {
                let (_, data) = text
                    .split_once(":mime=")
                    .expect("MIME metadata")
                    .1
                    .split_once(';')
                    .expect("data separator");
                encoded.push_str(data.strip_suffix("\x1b\\").expect("OSC terminator"));
            }
            packets += 1;
        }
        assert!(packets >= 3); // Begin, MIME-bearing data (even empty), commit.
        assert_eq!(STANDARD.decode(encoded).expect("continuous base64"), bytes);
        assert!(export.cancelled_notice().contains("unknown"));
    }
}

/// Writer replies are independent from ingress, strictly correlated and
/// accepted at commit admission (including an ACK racing the local flush
/// return).
#[test]
fn acknowledgments_require_writer_identity_and_commit_admission() {
    let mut export = ClipboardExport::new(Instant::now(), ClipboardExportLimit::default());
    export
        .supply(b"hello".to_vec(), "text/plain;charset=utf-8", true)
        .expect("bounded text");
    let done = format!("5522;type=write:id={}:status=DONE", export.id);
    assert!(export.receive(done.as_bytes()).is_none());
    assert!(
        export
            .receive(b"5522;type=write:id=old:status=DONE")
            .is_none()
    );
    while export.admit_packet().is_some() {}
    assert_eq!(
        export.receive(done.as_bytes()),
        Some("Terminal acknowledged clipboard export.")
    );
    assert!(
        export
            .receive(format!("{done};payload").as_bytes())
            .is_none()
    );
    assert!(
        export
            .receive(format!("{done}:id={}", export.id).as_bytes())
            .is_none()
    );
    assert!(
        export
            .receive(done.replace("type=write", "type=read").as_bytes())
            .is_none()
    );
    assert!(
        export
            .receive(done.replace("DONE", "EPERM").as_bytes())
            .expect("correlated denial")
            .contains("denied")
    );
    export.deadline = Instant::now();
    assert!(export.receive(done.as_bytes()).is_none());
}

/// Fake output that blocks exactly one data packet, not display writes.
struct BlockData {
    /// Observed private output in this synthetic test only.
    bytes: Arc<Mutex<Vec<u8>>>,
    /// One-shot notification after writer packet admission.
    started: Option<mpsc::SyncSender<()>>,
    /// Test-controlled release, bounded to avoid a wedged test teardown.
    release: mpsc::Receiver<()>,
}

impl Write for BlockData {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(bytes);
        if (text.contains("type=wdata:") || text.contains("type=write-file-data:"))
            && let Some(started) = self.started.take()
        {
            let _ = started.send(());
            self.release
                .recv_timeout(Duration::from_secs(3))
                .map_err(|_| io::Error::other("synthetic gate expired"))?;
        }
        self.bytes
            .lock()
            .expect("captured output mutex")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Cancellation must return while output is blocked, keep the admitted OSC
/// intact, and suppress all later chunks/commit without allowing another
/// exporter to race.
#[test]
fn cancel_during_inflight_packet_never_admits_commit() {
    cancel_inflight(false);
    cancel_inflight(true);
}

/// Runs the same admission/cancel boundary for both output families.
fn cancel_inflight(file: bool) {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let (started, entered) = mpsc::sync_channel(1);
    let (release, gate) = mpsc::sync_channel(1);
    let (term, handle, input) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(BlockData {
            bytes: bytes.clone(),
            started: Some(started),
            release: gate,
        }),
        CursorShape::Bar,
    );
    native(&handle);
    let token = handle
        .reserve_clipboard_export(ClipboardExportLimit::default())
        .expect("native reservation");
    if file {
        handle
            .supply_clipboard_file_export(
                token,
                vec![7; 20_000],
                &crate::ClipboardFileName::new("file".into()).expect("safe basename"),
            )
            .expect("verified original");
    } else {
        handle
            .supply_clipboard_export(token, vec![7; 20_000], "application/octet-stream", false)
            .expect("bounded original");
    }
    entered
        .recv_timeout(Duration::from_secs(2))
        .expect("data admitted");
    assert!(handle.lock().terminal.clipboard_export_inflight);
    for focused in [false, true] {
        input
            .send(RawEvent::FocusChanged { focused })
            .expect("focus during admitted data");
        assert!(
            matches!(next(&term), Event::FocusChanged { focused: actual } if actual == focused)
        );
        assert!(handle.clipboard_export_live(token));
    }
    assert!(handle.cancel_clipboard_export());
    assert!(!handle.clipboard_export_live(token));
    native(&handle);
    assert!(
        handle
            .reserve_clipboard_export(ClipboardExportLimit::default())
            .is_err()
    );
    release.send(()).expect("release blocked writer");
    handle.redraw_sync();
    assert!(!handle.lock().terminal.clipboard_export_inflight);
    let output = String::from_utf8(bytes.lock().expect("captured output mutex").clone())
        .expect("ASCII wire output");
    let opener = if file {
        "type=write-file:"
    } else {
        "type=write:"
    };
    let continuation = if file {
        "type=write-file-data:"
    } else {
        "type=wdata:"
    };
    assert_eq!(output.matches(opener).count(), 1);
    assert_eq!(output.matches(continuation).count(), 1);
    let data = output.split(continuation).nth(1).expect("data packet");
    assert!(data.contains(":mime="));
    assert!(data.contains("\x1b\\"));
}

/// Ordinary and duplicate focus reports neither emit clipboard controls nor
/// revoke a pending probe, admitted capability, or the real-handoff drain duty.
#[test]
fn focus_preserves_probe_and_capability_without_terminal_controls() {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let (mut term, handle, input) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(Capture(bytes.clone())),
        CursorShape::Bar,
    );
    handle.lock().editor.clipboard.probe(Instant::now());
    let deadline = handle.lock().editor.clipboard.deadline();
    for admitted in [false, true] {
        if admitted {
            input
                .send(RawEvent::ClipboardModeReport(true))
                .expect("supported probe reply");
            input
                .send(RawEvent::Resize(80, 24))
                .expect("pump probe reply");
            assert!(matches!(next(&term), Event::Resize { .. }));
        }
        for focused in [false, false, true, true] {
            // A staged event is consumed before the real reader can start.
            // Exercise the real-mode focus path using only the isolated writer,
            // then restore virtual ownership before assertions or cleanup.
            term.staged_input
                .borrow_mut()
                .push_back(RawEvent::FocusChanged { focused });
            term.owns_raw_mode = true;
            let event = term.get_next_event();
            term.owns_raw_mode = false;
            assert!(
                matches!(event.expect("focus report"), Event::FocusChanged { focused: actual } if actual == focused)
            );
            let st = handle.lock();
            assert_eq!(st.editor.clipboard.native_available(), admitted);
            assert_eq!(st.editor.clipboard.needs_fence(), admitted);
            if !admitted {
                assert_eq!(st.editor.clipboard.deadline(), deadline);
            }
        }
    }
    handle.redraw_sync();
    let output = String::from_utf8(bytes.lock().expect("captured output mutex").clone())
        .expect("ASCII output");
    assert!(!output.contains("\x1b[?5522l"));
    assert!(!output.contains("\x1b[?5522$p"));
    assert_eq!(output.matches("\x1b[?5522h").count(), 1);
}

/// Foreground pause and disconnect revoke slow source publication before
/// terminal output begins; none can resurrect the reserved download.
#[test]
fn lifecycle_revokes_reserved_downloads() {
    let (term, handle, _input) =
        Term::new_virtual(80, 24, "> ", Box::new(io::sink()), CursorShape::Bar);
    native(&handle);
    let token = handle
        .reserve_clipboard_export(ClipboardExportLimit::default())
        .expect("native reservation");
    term.pause_for_external_with_release(|| Ok(()))
        .expect("synthetic handoff");
    assert!(!handle.clipboard_export_live(token));
    assert!(
        handle
            .reserve_clipboard_export(ClipboardExportLimit::default())
            .is_err()
    );
    handle.lock().terminal.external_paused = false;
    native(&handle);
    let token = handle
        .reserve_clipboard_export(ClipboardExportLimit::default())
        .expect("native reservation");
    handle.request_input_shutdown();
    assert!(!handle.clipboard_export_live(token));
}

/// Focus loss/gain preserves an explicit download and its correlated ACK, even
/// without resetting read capability; no fresh reservation or observer wake
/// may replace the active transfer.
#[test]
fn focus_changes_preserve_download_and_ack_ownership() {
    for file in [false, true] {
        let (term, handle, input) =
            Term::new_virtual(80, 24, "> ", Box::new(io::sink()), CursorShape::Bar);
        native(&handle);
        let token = handle
            .reserve_clipboard_export(ClipboardExportLimit::default())
            .expect("reservation");
        let (wake, retired) = mpsc::sync_channel(1);
        handle
            .watch_clipboard_export(token, wake)
            .expect("register retirement");
        let id = handle
            .lock()
            .terminal
            .clipboard_export
            .as_ref()
            .expect("reservation")
            .id
            .clone();
        // Exercise both focus edges before download completion, then again
        // after output has reached the terminal commit/ACK phase.
        for supplied in [false, true] {
            if supplied {
                if file {
                    handle
                        .supply_clipboard_file_export(
                            token,
                            b"exact".to_vec(),
                            &crate::ClipboardFileName::new("file".into()).expect("safe basename"),
                        )
                        .expect("verified original after focus changes");
                } else {
                    handle
                        .supply_clipboard_export(
                            token,
                            b"exact".to_vec(),
                            "application/octet-stream",
                            false,
                        )
                        .expect("verified original after focus changes");
                }
                for _ in 0..3 {
                    handle.redraw_sync();
                }
                assert!(matches!(
                    handle
                        .lock()
                        .terminal
                        .clipboard_export
                        .as_ref()
                        .expect("live export")
                        .phase,
                    Phase::Acknowledgment
                ));
            }
            for focused in [false, false, true, true] {
                input
                    .send(RawEvent::FocusChanged { focused })
                    .expect("inject focus");
                assert!(
                    matches!(next(&term), Event::FocusChanged { focused: actual } if actual == focused)
                );
                assert!(handle.clipboard_export_live(token));
                assert!(handle.lock().editor.clipboard.native_available());
                assert!(
                    handle
                        .reserve_clipboard_export(ClipboardExportLimit::default())
                        .is_err()
                );
                assert!(matches!(retired.try_recv(), Err(mpsc::TryRecvError::Empty)));
            }
        }
        let family = if file { "write-file" } else { "write" };
        input
            .send(RawEvent::Osc(
                format!("5522;type={family}:id=wrong-id:status=DONE").into_bytes(),
            ))
            .expect("unrelated ACK");
        input
            .send(RawEvent::FocusChanged { focused: false })
            .expect("focus after unrelated ACK");
        assert!(matches!(
            next(&term),
            Event::FocusChanged { focused: false }
        ));
        assert!(handle.clipboard_export_live(token));
        input
            .send(RawEvent::Osc(
                format!("5522;type={family}:id={id}:status=DONE").into_bytes(),
            ))
            .expect("matching ACK");
        let expected = if file {
            "File offered to clipboard"
        } else {
            "acknowledged"
        };
        assert!(matches!(next(&term), Event::Notice(notice) if notice.contains(expected)));
        assert!(!handle.clipboard_export_live(token));
        retired.try_recv().expect("ACK retires reservation");
    }
}

/// A native denial retires the write immediately and does not enter paste
/// routing.
#[test]
fn native_denial_is_a_directed_notice_without_fallback() {
    let (term, handle, input) =
        Term::new_virtual(80, 24, "> ", Box::new(io::sink()), CursorShape::Bar);
    native(&handle);
    let token = handle
        .reserve_clipboard_export(ClipboardExportLimit::default())
        .expect("native reservation");
    let id = handle
        .lock()
        .terminal
        .clipboard_export
        .as_ref()
        .expect("reserved export")
        .id
        .clone();
    input
        .send(RawEvent::Osc(
            format!("5522;type=write:id={id}:status=EPERM").into_bytes(),
        ))
        .expect("inject native denial");
    let Event::Notice(notice) = next(&term) else {
        panic!("notice")
    };
    assert!(notice.contains("denied"));
    assert!(!handle.clipboard_export_live(token));
}

/// Retirement wakes a registered waiter without polling, and registration can
/// never revive an already-cancelled reservation.
#[test]
fn retirement_registration_is_atomic_with_cancellation() {
    let (_term, handle, _input) =
        Term::new_virtual(80, 24, "> ", Box::new(io::sink()), CursorShape::Bar);
    native(&handle);
    let token = handle
        .reserve_clipboard_export(ClipboardExportLimit::default())
        .expect("native reservation");
    let (wake, receiver) = mpsc::sync_channel(1);
    handle
        .watch_clipboard_export(token, wake.clone())
        .expect("register observer");
    assert!(handle.watch_clipboard_export(token, wake.clone()).is_err());
    assert!(handle.cancel_clipboard_export());
    receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("retirement wakes observer");
    assert!(handle.watch_clipboard_export(token, wake.clone()).is_err());
    native(&handle);
    let next = handle
        .reserve_clipboard_export(ClipboardExportLimit::default())
        .expect("next reservation");
    assert!(handle.cancel_clipboard_export());
    assert!(handle.watch_clipboard_export(next, wake).is_err());
}

/// FIFO virtual EOF retires the reservation without a redraw or dropping Term.
#[test]
fn virtual_input_eof_retires_clipboard_export() {
    let (term, handle, input) =
        Term::new_virtual(80, 24, "> ", Box::new(io::sink()), CursorShape::Bar);
    native(&handle);
    let token = handle
        .reserve_clipboard_export(ClipboardExportLimit::default())
        .expect("native reservation");
    let (wake, retired) = mpsc::sync_channel(1);
    handle
        .watch_clipboard_export(token, wake)
        .expect("register observer");
    drop(input);
    let (events_tx, events_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let first = next(&term);
        let second = term.get_next_event();
        let _ = events_tx.send((first, second, term));
    });
    let (first, second, _term) = events_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("virtual input should return sticky EOF");
    assert!(matches!(first, Event::Eof));
    assert!(matches!(second.expect("sticky EOF"), Event::Eof));
    retired
        .recv_timeout(Duration::from_secs(1))
        .expect("EOF wakes the download owner");
    assert!(!handle.clipboard_export_live(token));
    assert!(
        handle
            .supply_clipboard_export(token, b"late".to_vec(), "text/plain", false)
            .is_err()
    );
}

/// Fake writer that admits the final commit but blocks its flush return.
struct BlockCommit {
    /// One-shot notification after the commit's bytes enter the writer.
    entered: Option<mpsc::SyncSender<()>>,
    /// Test-controlled completion of the admitted flush.
    release: mpsc::Receiver<()>,
    /// Whether the current flush includes the final commit.
    commit: bool,
}

impl Write for BlockCommit {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(bytes);
        self.commit |= (text.contains("type=wdata:") || text.contains("type=write-file-data:"))
            && !text.contains(":mime=");
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.commit
            && let Some(entered) = self.entered.take()
        {
            let _ = entered.send(());
            self.release
                .recv_timeout(Duration::from_secs(3))
                .map_err(|_| io::Error::other("synthetic commit flush expired"))?;
        }
        Ok(())
    }
}

/// DONE may retire the reservation before commit flush returns, but a second
/// export must remain excluded until that admitted packet finishes.
#[test]
fn done_before_commit_flush_keeps_inflight_exclusion() {
    done_before_flush(false);
    done_before_flush(true);
}

/// Checks that file ACKs have the same packet-drain exclusion as raw ACKs.
fn done_before_flush(file: bool) {
    let (entered, started) = mpsc::sync_channel(1);
    let (release, gate) = mpsc::sync_channel(1);
    let (term, handle, input) = Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(BlockCommit {
            entered: Some(entered),
            release: gate,
            commit: false,
        }),
        CursorShape::Bar,
    );
    native(&handle);
    let token = handle
        .reserve_clipboard_export(ClipboardExportLimit::default())
        .expect("native reservation");
    let id = handle
        .lock()
        .terminal
        .clipboard_export
        .as_ref()
        .expect("reservation")
        .id
        .clone();
    if file {
        handle
            .supply_clipboard_file_export(
                token,
                b"exact".to_vec(),
                &crate::ClipboardFileName::new("file".into()).expect("safe basename"),
            )
            .expect("verified original");
    } else {
        handle
            .supply_clipboard_export(token, b"exact".to_vec(), "application/octet-stream", false)
            .expect("verified original");
    }
    started
        .recv_timeout(Duration::from_secs(2))
        .expect("commit flush entered");
    for focused in [false, false, true, true] {
        input
            .send(RawEvent::FocusChanged { focused })
            .expect("focus during admitted commit");
        assert!(
            matches!(next(&term), Event::FocusChanged { focused: actual } if actual == focused)
        );
        assert!(handle.clipboard_export_live(token));
        assert!(
            handle
                .reserve_clipboard_export(ClipboardExportLimit::default())
                .is_err()
        );
    }
    let family = if file { "write-file" } else { "write" };
    input
        .send(RawEvent::Osc(
            format!("5522;type={family}:id={id}:status=DONE").into_bytes(),
        ))
        .expect("synthetic DONE");
    let expected = if file {
        "File offered to clipboard"
    } else {
        "acknowledged"
    };
    assert!(matches!(next(&term), Event::Notice(notice) if notice.contains(expected)));
    assert!(!handle.clipboard_export_live(token));
    assert!(
        handle
            .reserve_clipboard_export(ClipboardExportLimit::default())
            .is_err()
    );
    release.send(()).expect("release commit flush");
    handle.redraw_sync();
    assert!(
        handle
            .reserve_clipboard_export(ClipboardExportLimit::default())
            .is_ok()
    );
}
