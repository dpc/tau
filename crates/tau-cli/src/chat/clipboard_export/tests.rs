use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::atomic::AtomicUsize;

use tau_proto::{BlobDescriptor, BlobRequest, HarnessInputMessage};

use super::*;

/// Completion uses immutable metadata verbatim, never payload classification
/// or a guessed label for legacy missing MIME. MIME and size use only one
/// separating space to preserve completion-menu width.
#[test]
fn completion_displays_recorded_mime_only() {
    let descriptor = BlobDescriptor::from_bytes(
        b"not an archive",
        tau_proto::BlobIdentity::metadata(None, Some("application/vnd.tau.directory".into()))
            .expect("valid directory archive MIME identity"),
    )
    .expect("describe invalid archive fixture");
    let item = row(BlobListEntry {
        descriptor,
        last_put_at: 1,
    });
    assert_eq!(item.description, "application/vnd.tau.directory 14 bytes");
    let descriptor =
        BlobDescriptor::from_bytes(b"\x89PNG\r\n\x1a\n", tau_proto::BlobIdentity::LegacyPayload)
            .expect("describe legacy PNG fixture");
    let item = row(BlobListEntry {
        descriptor,
        last_put_at: 1,
    });
    assert_eq!(item.description, "8 bytes");
}
use crate::chat::{UiIoMeter, UiWriter};

/// Creates an isolated protocol socket; no clipboard or external harness is
/// used.
fn bridge() -> (
    Arc<Rpc>,
    tau_proto::HarnessInputReader<BufReader<UnixStream>>,
) {
    let (ui, peer) = UnixStream::pair().expect("test socket pair");
    peer.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("bounded test read");
    let writer = Arc::new(Mutex::new(UiWriter::new(ui, UiIoMeter::default())));
    (
        Arc::new(Rpc::new(writer, "session".parse().expect("valid session"))),
        tau_proto::HarnessInputReader::new(BufReader::new(peer)),
    )
}

/// Reads only directed blob frames from the synthetic UI transport.
fn request(reader: &mut tau_proto::HarnessInputReader<BufReader<UnixStream>>) -> BlobRequest {
    let Some(HarnessInputMessage::BlobRequest(request)) =
        reader.read_message().expect("request frame")
    else {
        panic!("blob request")
    };
    assert_eq!(request.expected_session_id.as_str(), "session");
    request
}

/// Delivers one correlated response to the ordinary response-demultiplexing
/// seam.
fn reply(rpc: &Rpc, request: BlobRequest, value: BlobValue) {
    assert!(
        rpc.deliver(BlobResult {
            request_id: request.request_id,
            result: Ok(value)
        })
        .is_none()
    );
}

/// The UI must wait for verified Close, not merely the final chunk, before
/// bytes become available to the raw-terminal writer; corruption still closes
/// the read.
#[test]
fn verified_download_waits_for_close_and_rejects_corrupt_originals() {
    for (corrupt, named) in [(false, false), (true, false), (false, true), (true, true)] {
        let (rpc, mut reader) = bridge();
        let bytes = b"exact\0\xfforiginal".to_vec();
        let identity = if named {
            tau_proto::BlobIdentity::metadata(
                Some("source".into()),
                Some(tau_blob::DIRECTORY_MIME.into()),
            )
            .expect("directory identity")
        } else {
            tau_proto::BlobIdentity::LegacyPayload
        };
        let descriptor =
            BlobDescriptor::from_bytes(&bytes, identity.clone()).expect("bounded original");
        let key = descriptor.key.clone();
        let worker_rpc = rpc.clone();
        let (done, result) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let bytes = worker_rpc.download(
                key,
                tau_proto::BlobSize::new(16 * 1024 * 1024).expect("default clipboard limit"),
                Instant::now() + Duration::from_secs(3),
                || true,
            );
            done.send(bytes).expect("test receiver remains alive");
        });
        let open = request(&mut reader);
        assert!(matches!(open.op, BlobOp::Open { .. }));
        reply(
            &rpc,
            open,
            BlobValue::Opened {
                read: "read".parse().expect("valid read identifier"),
                descriptor,
            },
        );
        let read = request(&mut reader);
        assert!(matches!(read.op, BlobOp::Read { .. }));
        let mut body = bytes.clone();
        if corrupt {
            body[0] ^= 1;
        }
        reply(
            &rpc,
            read,
            BlobValue::Chunk {
                offset: 0,
                bytes: body,
                eof: true,
            },
        );
        let close = request(&mut reader);
        assert!(matches!(close.op, BlobOp::Close { .. }));
        if corrupt {
            assert_eq!(
                result
                    .recv_timeout(Duration::from_secs(1))
                    .expect("download completes")
                    .expect_err("corruption rejected"),
                "Blob download failed integrity verification"
            );
        } else {
            assert!(result.try_recv().is_err());
            reply(&rpc, close, BlobValue::Done);
            assert_eq!(
                result
                    .recv_timeout(Duration::from_secs(1))
                    .expect("download completes")
                    .expect("verified original"),
                (bytes, identity)
            );
        }
        rpc.stop();
        worker.join().expect("download worker exits");
    }
}

/// Opened replies to Read or Close are invalid even if they claim an oversized
/// original. Cleanup still closes the originally accepted read.
#[test]
fn download_rejects_oversized_opened_reply_to_read_or_close() {
    for at_close in [false, true] {
        let (rpc, mut reader) = bridge();
        let descriptor = BlobDescriptor::from_bytes(b"x", tau_proto::BlobIdentity::LegacyPayload)
            .expect("descriptor");
        let oversized = BlobDescriptor::new(descriptor.key.clone(), 2).expect("descriptor");
        let key = descriptor.key.clone();
        let worker_rpc = rpc.clone();
        let worker = std::thread::spawn(move || {
            worker_rpc.download(
                key,
                tau_proto::BlobSize::new(1).expect("limit"),
                Instant::now() + Duration::from_secs(3),
                || true,
            )
        });

        let open = request(&mut reader);
        assert!(matches!(open.op, BlobOp::Open { .. }));
        reply(
            &rpc,
            open,
            BlobValue::Opened {
                read: "original".parse().expect("read identifier"),
                descriptor,
            },
        );
        let read = request(&mut reader);
        assert!(matches!(read.op, BlobOp::Read { .. }));
        let unexpected = if at_close {
            reply(
                &rpc,
                read,
                BlobValue::Chunk {
                    offset: 0,
                    bytes: b"x".to_vec(),
                    eof: true,
                },
            );
            let close = request(&mut reader);
            assert!(matches!(close.op, BlobOp::Close { .. }));
            close
        } else {
            read
        };
        reply(
            &rpc,
            unexpected,
            BlobValue::Opened {
                read: "unexpected".parse().expect("read identifier"),
                descriptor: oversized,
            },
        );
        assert!(matches!(
            request(&mut reader).op,
            BlobOp::Close { read } if read.as_str() == "original"
        ));
        assert_eq!(
            worker.join().expect("download worker exits"),
            Err("Blob download returned an invalid response".to_owned())
        );
    }
}

/// An oversized original reports actual and allowed bytes before any Read,
/// closes its pinned handle, and is readable unchanged under a larger budget.
#[test]
fn clipboard_download_reports_size_limit_and_honors_larger_budget() {
    let bytes = vec![7; 16 * 1024 * 1024 + 1];
    let descriptor = BlobDescriptor::from_bytes(&bytes, tau_proto::BlobIdentity::LegacyPayload)
        .expect("descriptor");
    for limit in [16 * 1024 * 1024, bytes.len()] {
        let (rpc, mut reader) = bridge();
        let key = descriptor.key.clone();
        let worker_rpc = rpc.clone();
        let (done, result) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            done.send(worker_rpc.download(
                key,
                tau_proto::BlobSize::new(limit as u64).expect("limit"),
                Instant::now() + Duration::from_secs(10),
                || true,
            ))
            .expect("receiver");
        });
        let open = request(&mut reader);
        reply(
            &rpc,
            open,
            BlobValue::Opened {
                read: "read".parse().expect("read ID"),
                descriptor: descriptor.clone(),
            },
        );
        if limit < bytes.len() {
            let close = request(&mut reader);
            assert!(matches!(close.op, BlobOp::Close { .. }), "no chunks read");
            assert_eq!(
                result
                    .recv_timeout(Duration::from_secs(2))
                    .expect("result")
                    .expect_err("limit"),
                "Blob exceeds size limit (16777217 > 16777216 bytes)"
            );
        } else {
            for (index, chunk) in bytes.chunks(tau_proto::BLOB_CHUNK_BYTES).enumerate() {
                let read = request(&mut reader);
                let offset = index * tau_proto::BLOB_CHUNK_BYTES;
                assert!(matches!(read.op, BlobOp::Read { offset: n, .. } if n == offset as u64));
                reply(
                    &rpc,
                    read,
                    BlobValue::Chunk {
                        offset: offset as u64,
                        bytes: chunk.to_vec(),
                        eof: offset + chunk.len() == bytes.len(),
                    },
                );
            }
            let close = request(&mut reader);
            assert!(matches!(close.op, BlobOp::Close { .. }));
            assert!(result.try_recv().is_err(), "Close precedes exposure");
            reply(&rpc, close, BlobValue::Done);
            let (downloaded, _) = result
                .recv_timeout(Duration::from_secs(2))
                .expect("result")
                .expect("larger budget accepts original");
            assert_eq!(downloaded, bytes);
        }
        worker.join().expect("download worker");
    }
}

/// Completion retains only the current prefix's complete bounded page and never
/// accepts a stale response merely because its correlation was valid.
#[test]
fn completion_rejects_old_prefix_and_keeps_full_keys() {
    let (ui, peer) = UnixStream::pair().expect("test socket pair");
    peer.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("bounded test read");
    let writer = Arc::new(Mutex::new(UiWriter::new(ui, UiIoMeter::default())));
    let (control, worker) = ClipboardExport::spawn(
        writer,
        "session".parse().expect("valid session"),
        tau_proto::BlobSize::new(16 * 1024 * 1024).expect("default clipboard limit"),
    );
    let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(peer));
    let (_term, handle, _input) = tau_cli_term_raw::Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        tau_cli_term_raw::CursorShape::Bar,
    );
    let complete = control.completer(handle, true);
    assert!(complete(&[""]).is_empty());
    let first = request(&mut reader);
    assert!(matches!(&first.op, BlobOp::List { prefix, .. } if prefix.is_empty()));
    assert!(complete(&["a"]).is_empty());
    reply(&control.rpc, first, BlobValue::Listed { entries: vec![] });
    let second = request(&mut reader);
    assert!(matches!(&second.op, BlobOp::List { prefix, .. } if prefix == "a"));
    let key: BlobKey = "a".repeat(24).parse().expect("canonical key");
    reply(
        &control.rpc,
        second,
        BlobValue::Listed {
            entries: vec![BlobListEntry {
                descriptor: BlobDescriptor::new(key.clone(), 14).expect("bounded original"),
                last_put_at: 10,
            }],
        },
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    let rows = loop {
        let rows = complete(&["a"]);
        if !rows.is_empty() {
            break rows;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    };
    assert_eq!(rows[0].value, key.as_str());
    assert!(rows[0].label.is_none());
    assert_eq!(rows[0].description, "14 bytes");
    for input in ["tau-blob:a", "<tau-blob:a"] {
        let rows = complete(&[input]);
        assert_eq!(rows[0].value, key.as_str(), "{input}");
    }
    assert!(complete(&["tau-blob:a", "--raw"]).is_empty());
    control.stop();
    worker.join().expect("completion worker exits");
}

/// Editable references normalize before store filtering, but malformed complete
/// references must not turn into valid prefixes or broaden discovery.
#[test]
fn completion_normalizes_reference_prefixes() {
    let key = "a".repeat(24);
    for (input, expected) in [
        ("", ""),
        ("a", "a"),
        ("tau-", ""),
        ("<tau-", ""),
        ("tau-blob:", ""),
        ("<tau-blob:", ""),
        ("tau-blob:a", "a"),
        ("<tau-blob:a", "a"),
        (key.as_str(), key.as_str()),
    ] {
        assert_eq!(completion_prefix(input), Some(expected), "{input}");
    }
    for input in [
        format!("tau-blob:{key}"),
        format!("<tau-blob:{key}"),
        format!("<tau-blob:{key}>"),
    ] {
        assert_eq!(completion_prefix(&input), Some(key.as_str()), "{input}");
    }
    for input in [
        "<tau-blob:a>",
        "tau-blob:a>",
        "<a",
        "a>",
        "tau-blob:A",
        "tau-blob:a/path",
        "tau-blob:a?x",
        "<tau-blob:a>>",
        "tau-blob: a",
        "blake3:a",
        &"a".repeat(25),
    ] {
        assert_eq!(completion_prefix(input), None, "{input}");
    }
}

/// Completion pages must match the requested fixed-width hex prefix, not an old
/// algorithm label or an overlong identity.
#[test]
fn completion_validates_short_results_against_canonical_prefixes() {
    let entries = vec![BlobListEntry {
        descriptor: BlobDescriptor::new("a".repeat(24).parse().expect("key"), 1)
            .expect("descriptor"),
        last_put_at: 1,
    }];
    for prefix in ["a", "aa"] {
        assert!(valid_page(prefix, &entries), "{prefix}");
    }
    for prefix in ["b", "blake3:b", "blake3:G", &"a".repeat(25)] {
        assert!(!valid_page(prefix, &entries), "{prefix}");
    }
}

/// Reply, stop, and cancellation all wake the sole RPC wait; a cancellation
/// published in the check-to-wait window remains buffered rather than lost.
#[test]
fn rpc_response_stop_and_cancel_use_event_wakes() {
    for action in ["reply", "stop", "cancel"] {
        let (rpc, mut reader) = bridge();
        let live = Arc::new(AtomicBool::new(true));
        let worker_live = live.clone();
        let worker_rpc = rpc.clone();
        let checks = AtomicUsize::new(0);
        let (entered, checked) = mpsc::sync_channel(1);
        let (release, gate) = mpsc::sync_channel(1);
        let (done, result) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let response = worker_rpc.request(
                BlobOp::List {
                    prefix: String::new(),
                    limit: 1,
                },
                Instant::now() + Duration::from_secs(30),
                &mut tau_client::RetryBackoff::default(),
                || {
                    let value = worker_live.load(Ordering::Acquire);
                    if checks.fetch_add(1, Ordering::Relaxed) == 1 {
                        entered.send(()).expect("signal check-to-wait window");
                        gate.recv_timeout(Duration::from_secs(2))
                            .expect("release predicate");
                    }
                    value
                },
            );
            done.send(response).expect("test result receiver");
        });
        let frame = request(&mut reader);
        checked
            .recv_timeout(Duration::from_secs(2))
            .expect("request reaches wait");
        match action {
            "reply" => reply(&rpc, frame, BlobValue::Listed { entries: vec![] }),
            "stop" => rpc.stop(),
            "cancel" => {
                live.store(false, Ordering::Release);
                rpc.wake.try_send(()).expect("buffer retirement wake");
            }
            _ => unreachable!(),
        }
        release.send(()).expect("release predicate");
        let response = result
            .recv_timeout(Duration::from_secs(1))
            .expect("event wakes request");
        if action == "reply" {
            assert!(matches!(response, Ok(BlobValue::Listed { .. })));
        } else {
            assert!(response.is_err());
        }
        worker.join().expect("RPC worker exits");
        rpc.stop();
    }
}

/// A buffered reply is not permission to extend the absolute operation
/// deadline, even when scheduling delays the worker before it consumes that
/// reply.
#[test]
fn rpc_rejects_buffered_response_after_absolute_deadline() {
    let (rpc, mut reader) = bridge();
    let worker_rpc = rpc.clone();
    let deadline = Instant::now() + Duration::from_secs(1);
    let checks = AtomicUsize::new(0);
    let (entered, checked) = mpsc::sync_channel(1);
    let (release, gate) = mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        worker_rpc.request(
            BlobOp::Begin {
                size: tau_proto::BlobSize::new(1).expect("valid size"),
                identity: tau_proto::BlobIdentity::metadata(None, None).expect("valid metadata"),
            },
            deadline,
            &mut tau_client::RetryBackoff::default(),
            || {
                if checks.fetch_add(1, Ordering::Relaxed) == 1 {
                    entered.send(()).expect("signal reply-consumption gate");
                    gate.recv_timeout(Duration::from_secs(3))
                        .expect("release worker");
                }
                true
            },
        )
    });
    let frame = request(&mut reader);
    checked
        .recv_timeout(Duration::from_secs(2))
        .expect("request reaches consumption gate");
    let upload = "late-upload"
        .parse::<tau_proto::BlobUploadId>()
        .expect("upload ID");
    reply(
        &rpc,
        frame,
        BlobValue::Upload {
            upload: upload.clone(),
        },
    );
    // This is the actual deadline under test, not a synchronization poll.
    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
    release.send(()).expect("resume after expiry");
    assert_eq!(
        worker.join().expect("RPC worker exits"),
        Err("Blob request timed out")
    );
    assert_eq!(request(&mut reader).op, BlobOp::Abort { upload });
    assert_eq!(
        rpc.request(
            BlobOp::List {
                prefix: String::new(),
                limit: 1
            },
            deadline,
            &mut tau_client::RetryBackoff::default(),
            || true
        ),
        Err("Blob request timed out"),
    );
    rpc.stop();
}

/// Even if the reservation retires after Open succeeds, close the pinned
/// read without exposing its bytes or issuing a Read.
#[test]
fn cancelled_download_closes_buffered_open() {
    let (rpc, mut reader) = bridge();
    let worker_rpc = rpc.clone();
    let descriptor = BlobDescriptor::from_bytes(b"content", tau_proto::BlobIdentity::LegacyPayload)
        .expect("source descriptor");
    let key = descriptor.key.clone();
    let (entered, checked) = mpsc::sync_channel(1);
    let (release, gate) = mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        let checks = AtomicUsize::new(0);
        worker_rpc.download(
            key,
            descriptor.size,
            Instant::now() + Duration::from_secs(3),
            || {
                if checks.fetch_add(1, Ordering::Relaxed) == 0 {
                    return true;
                }
                entered.send(()).expect("signal waiter");
                gate.recv_timeout(Duration::from_secs(2))
                    .expect("resume after cancellation");
                false
            },
        )
    });
    let frame = request(&mut reader);
    checked
        .recv_timeout(Duration::from_secs(2))
        .expect("waiter ready");
    let read = "cancelled-read"
        .parse::<tau_proto::BlobReadId>()
        .expect("read ID");
    reply(
        &rpc,
        frame,
        BlobValue::Opened {
            read: read.clone(),
            descriptor,
        },
    );
    release.send(()).expect("release waiter");
    assert_eq!(
        worker
            .join()
            .expect("worker")
            .expect_err("download cancelled"),
        "Blob request cancelled"
    );
    assert_eq!(request(&mut reader).op, BlobOp::Close { read });
}

/// Busy on Open and subsequent Read share a single finite budget.
#[test]
fn busy_download_exhausts_one_budget_then_closes() {
    let (rpc, mut reader) = bridge();
    let worker_rpc = rpc.clone();
    let descriptor = BlobDescriptor::from_bytes(b"content", tau_proto::BlobIdentity::LegacyPayload)
        .expect("source descriptor");
    let key = descriptor.key.clone();
    let worker = std::thread::spawn(move || {
        worker_rpc.download(
            key,
            descriptor.size,
            Instant::now() + Duration::from_secs(10),
            || true,
        )
    });
    let refuse = |frame: BlobRequest| {
        assert!(
            rpc.deliver(BlobResult {
                request_id: frame.request_id,
                result: Err(tau_proto::BlobError::Busy)
            })
            .is_none()
        );
    };
    let mut budget = tau_client::RetryBackoff::default();
    assert!(budget.next_delay().is_some());
    refuse(request(&mut reader));
    let read = "busy-read"
        .parse::<tau_proto::BlobReadId>()
        .expect("read ID");
    reply(
        &rpc,
        request(&mut reader),
        BlobValue::Opened {
            read: read.clone(),
            descriptor,
        },
    );
    loop {
        let frame = request(&mut reader);
        assert!(matches!(frame.op, BlobOp::Read { offset: 0, .. }));
        refuse(frame);
        if budget.next_delay().is_none() {
            break;
        }
    }
    assert_eq!(request(&mut reader).op, BlobOp::Close { read });
    assert!(worker.join().expect("worker").is_err());
}
