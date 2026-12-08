//! Loopback connection failures must produce useful, content-free diagnostics.

use std::io::Write;

use tokio::net::TcpSocket;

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
    let (error, log) = trace_connect(&config);
    target.join().expect("target thread");
    let LlmError::Outbound(error) = error.root_error() else {
        panic!("expected typed outbound failure");
    };
    assert_eq!(error.kind(), tau_provider::OutboundErrorKind::Transport);
    assert!(error.source_kind().is_some());
    for field in [
        "WebSocket connection failed",
        "event=\"codex_ws_connect_failed\"",
        "route=Direct",
        "stage=UpgradeRequestExchange",
        "kind=Transport",
        "source_kind=Some(",
    ] {
        assert!(log.contains(field), "missing {field}: {log}");
    }
    assert!(!log.contains("raw_os_error"), "{log}");
    assert_no_canaries(&log, address);
}

/// A real refused loopback connection must retain its I/O category and OS code.
#[test]
fn websocket_connection_warning_keeps_os_cause() {
    // Reserve the address without listening, so connecting cannot succeed.
    let socket = TcpSocket::new_v4().expect("socket");
    socket
        .bind(path_std_net::SocketAddr::from(([127, 0, 0, 1], 0)))
        .expect("bind");
    let address = socket.local_addr().expect("address");
    let mut config = test_responses_config();
    config.base_url = format!("http://{address}/private-endpoint-canary");
    config.api_key = "private-token-canary".to_owned();
    let (error, log) = trace_connect(&config);
    let LlmError::Outbound(error) = error.root_error() else {
        panic!("expected typed outbound failure");
    };
    let errno = error.raw_os_error().expect("OS error number");
    assert_eq!(
        path_std_io::Error::from_raw_os_error(errno).kind(),
        path_std_io::ErrorKind::ConnectionRefused,
    );
    for field in [
        "event=\"codex_ws_connect_failed\"",
        "route=Direct",
        "stage=ConnectionEstablishment",
        "kind=Transport",
        "source_kind=Some(Io(ConnectionRefused))",
        &format!("raw_os_error={errno}"),
    ] {
        assert!(log.contains(field), "missing {field}: {log}");
    }
    assert_no_canaries(&log, address);
    eprint!("{log}");
}

fn trace_connect(config: &ResponsesConfig) -> (LlmError, String) {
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
        WsConn::connect(
            config,
            "private-thread-canary",
            &crate::test_network_policy(),
            &mut NeverAbort,
        )
        .err()
        .expect("expected connection to fail")
    });
    let log = String::from_utf8(output.0.lock().expect("trace lock").clone()).expect("UTF-8");
    (error, log)
}

fn assert_no_canaries(log: &str, address: path_std_net::SocketAddr) {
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
