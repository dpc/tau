use std::cell::RefCell;

use serde_json::{Value, json};
use tau_proto::{PROTOCOL_VERSION, ProtocolVersion, SessionId};
use tau_provider::debug_capture_writer::ProviderDebugCaptureClass;

use super::*;

#[tokio::test]
async fn writer_captures_bounded_wire_differences_only_after_successful_flush() {
    let records = capture_requests(Some(PROTOCOL_VERSION)).await;
    let request_id = |id| {
        json!({
            "agent_prompt_id": id,
            "logical_attempt": null,
            "wire_dispatch_index": null,
        })
    };
    let record = |previous, current, offset, old, new| {
        json!({
            "previous_request_id": request_id(previous),
            "current_request_id": request_id(current),
            "first_different_byte_offset": offset,
            "previous_hex": old,
            "current_hex": new,
        })
    };
    assert_eq!(
        records,
        [
            (2, record("ap-first", "ap-change", 1, "a93132", "aa3536")),
            (4, record("ap-identical", "ap-longer", 6, "", "2b")),
            (5, record("ap-longer", "ap-shorter", 6, "2b", "")),
        ]
    );
}

#[tokio::test]
async fn writer_omits_wire_differences_without_harness_support() {
    assert!(
        capture_requests(Some(ProtocolVersion::new(29, 25)))
            .await
            .is_empty()
    );
    assert!(capture_requests(None).await.is_empty());
}

/// Exercise actual writer and flush ordering with scripted sink
/// acknowledgements.
async fn capture_requests(protocol: Option<ProtocolVersion>) -> Vec<(usize, Value)> {
    let (tx, rx) = mpsc::unbounded_channel();
    let session = SessionId::parse("session-a").expect("fixture session");
    let other = SessionId::parse("session-b").expect("other fixture session");
    let requests = [
        ("é1234", "ap-first", &session, true),
        ("ê5678", "ap-change", &session, true),
        ("ê5678", "ap-identical", &session, true),
        ("ê5678+", "ap-longer", &session, true),
        ("ê5678", "ap-shorter", &session, true),
        ("new-session", "ap-other", &other, true),
        ("uncaptured", "ap-unselected", &other, false),
        ("fresh-baseline", "ap-fresh", &other, true),
        ("failed-flush", "ap-failed", &other, true),
    ];
    for (text, id, session_id, selected) in requests {
        tx.send(WsCommand::SendText(
            text.to_owned(),
            RequestIdentity::selected(selected, session_id, id, None),
        ))
        .expect("queue scripted request");
    }
    drop(tx);

    let flushed = RefCell::new(Vec::new());
    let sink = futures_util::sink::unfold(&flushed, |flushed, message| async move {
        let Message::Text(text) = message else {
            panic!("unexpected control frame");
        };
        tokio::task::yield_now().await;
        if text.as_str() == "failed-flush" {
            return Err(());
        }
        flushed.borrow_mut().push(text.as_str().to_owned());
        Ok(flushed)
    });
    let mut records: Vec<(usize, Value)> = Vec::new();
    write_loop(
        Box::pin(sink),
        rx,
        Arc::new(InboundControl::new()),
        Duration::from_secs(25),
        None,
        protocol,
        |capture| {
            assert_eq!(
                capture.class(),
                ProviderDebugCaptureClass::WebsocketRequestDifference
            );
            assert_eq!(capture.session_id(), &session);
            records.push((
                flushed.borrow().len(),
                serde_json::from_slice(capture.json()).expect("decode private difference"),
            ));
        },
    )
    .await;
    assert_eq!(
        *flushed.borrow(),
        requests[..8]
            .iter()
            .map(|request| request.0)
            .collect::<Vec<_>>()
    );
    records
}
