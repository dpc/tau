//! Loopback connection failures must produce useful, content-free diagnostics.

use std::io::Write;

use super::*;

/// Exercise an actual failed HTTP upgrade and ensure library response text,
/// request identifiers, credentials and endpoints never reach the warning.
#[test]
fn websocket_connection_warning_retains_safe_source_without_payloads() {
    let listener = path_std_net::TcpListener::bind("127.0.0.1:0").expect("listener");
    let address = listener.local_addr().expect("address");
    let target = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("connection");
        let _ = read_http_head(&mut stream);
        stream
            .write_all(b"not-http-private-response-canary\r\n\r\n")
            .expect("malformed response");
    });
    let mut config = test_responses_config();
    config.base_url = format!("http://{address}/private-endpoint-canary");
    config.api_key = "private-token-canary".to_owned();
    let output = TraceWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer({
            let output = output.clone();
            move || output.clone()
        })
        .finish();
    let error = tracing::subscriber::with_default(subscriber, || {
        outbound_error(WsConn::connect(
            &config,
            "private-thread-canary",
            &crate::test_network_policy(),
            &mut NeverAbort,
        ))
    });
    target.join().expect("target thread");
    assert_eq!(error.kind(), tau_provider::OutboundErrorKind::Transport);
    assert!(error.source_kind().is_some());
    let log = String::from_utf8(output.0.lock().expect("trace lock").clone()).expect("UTF-8");
    for field in [
        "WebSocket connection failed",
        "route=Direct",
        "phase=Request",
        "kind=Transport",
        "source_kind=Some(",
    ] {
        assert!(log.contains(field), "missing {field}: {log}");
    }
    for canary in [
        address.to_string().as_str(),
        "private-response-canary",
        "private-endpoint-canary",
        "private-token-canary",
        "private-thread-canary",
    ] {
        assert!(!log.contains(canary), "leaked {canary}: {log}");
    }
}
