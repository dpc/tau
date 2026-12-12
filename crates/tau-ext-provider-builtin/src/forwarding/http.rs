//! One bounded HTTP/1 request per broker stream, with explicit response
//! framing.
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tau_client::socket::{Sockets, Stream};
use tokio::runtime::Builder;
use tokio::sync::{Semaphore, watch};
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use super::meter::{Outcome, Ticket};
use super::{Service, request, stream};

pub(super) fn serve(
    sockets: Sockets,
    name: String,
    descriptor: Vec<u8>,
    service: Arc<Service>,
    mut stop: watch::Receiver<bool>,
) -> io::Result<()> {
    let runtime = Builder::new_current_thread().enable_all().build()?;
    if *stop.borrow() {
        return Ok(());
    }
    let listener = Arc::new(sockets.listen_named(&name, &descriptor)?);
    let connections = Arc::new(Semaphore::new(20));
    runtime.block_on(async {
        loop {
            let rx = listener.clone();
            let accepted = tokio::select! {
                biased;
                _ = stop.wait_for(|b| *b) => break,
                accepted = spawn_blocking(move || rx.accept()) => accepted,
            };
            let socket = match accepted {
                Ok(Ok(socket)) => socket,
                // Per-offer pressure must not retire unrelated live streams.
                Ok(Err(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
                _ => break,
            };
            let Ok(permit) = connections.clone().try_acquire_owned() else {
                socket.reset();
                continue;
            };
            let service = service.clone();
            tokio::spawn(async move {
                let _permit = permit;
                connection(socket, service).await;
            });
        }
        listener.close();
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    Ok(())
}

/// Interrupt SDK workers when their owning future times out or is dropped.
struct Reset(Stream);
impl Drop for Reset {
    fn drop(&mut self) {
        self.0.reset();
    }
}
async fn connection(socket: Stream, service: Arc<Service>) {
    let guard = Reset(socket.clone());
    let limit = service.route.bytes;
    let reader = socket.clone();
    let read = spawn_blocking(move || read_request(reader, limit));
    let Ok(Ok(parsed)) = timeout(Duration::from_secs(15), read).await else {
        return;
    };
    let (req, mut reader) = match parsed {
        Ok(request) => request,
        Err(code) => {
            error(&socket, code, None).await;
            let _ = socket.shutdown_write();
            // Give a client time to drain the framed error before resetting.
            let mut reader = socket.clone();
            let _ = timeout(
                Duration::from_secs(5),
                spawn_blocking(move || std::io::copy(&mut reader, &mut std::io::sink())),
            )
            .await;
            return;
        }
    };
    // Keep reading while waiting for the first token. A reset cancels send and
    // response futures; a clean half-close still permits the whole response.
    let mut drain = spawn_blocking(move || {
        if matches!(reader.read(&mut [0u8; 1]), Ok(0)) {
            let _ = reader.get_ref().wait_closed();
        }
    });
    let work = async {
        if let Err((code, retry)) = handle(&socket, &service, req).await {
            error(&socket, code, retry).await;
        }
        let _ = socket.shutdown_write();
    };
    tokio::select! {
        biased;
        _ = &mut drain => return,
        result = timeout(Duration::from_secs(600), work) => if result.is_err() { return; },
    }
    let _ = timeout(Duration::from_secs(5), drain).await;
    drop(guard);
}
struct Request {
    /// Case-sensitive HTTP verb.
    method: String,
    /// Origin form only.
    path: String,
    /// Exact content-length bytes.
    body: Vec<u8>,
}
fn read_request(socket: Stream, limit: usize) -> Result<(Request, BufReader<Stream>), u16> {
    let mut reader = BufReader::new(socket);
    let mut head = vec![];
    while !head.ends_with(b"\r\n\r\n") {
        let remaining = 16384 - head.len();
        if reader
            .by_ref()
            .take(remaining as u64)
            .read_until(b'\n', &mut head)
            .map_err(|_| 400u16)?
            == 0
        {
            return Err(400);
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    if req.parse(&head).map_err(|_| 400u16)? != httparse::Status::Complete(head.len()) {
        return Err(400);
    }
    let mut length = None;
    for h in req.headers.iter() {
        match h.name.to_ascii_lowercase().as_str() {
            "content-length" if length.is_none() => {
                length = Some(
                    std::str::from_utf8(h.value)
                        .ok()
                        .and_then(|s| s.parse::<usize>().ok())
                        .ok_or(400u16)?,
                )
            }
            "content-length"
            | "content-encoding"
            | "transfer-encoding"
            | "authorization"
            | "proxy-authorization"
            | "x-api-key"
            | "upgrade" => return Err(400),
            _ => (),
        }
    }
    let path = req.path.ok_or(400u16)?;
    let length = length.unwrap_or(0);
    if limit < length || (path.starts_with("/tau/") && 1024 < length) {
        return Err(413);
    }
    if req
        .headers
        .iter()
        .any(|h| h.name.eq_ignore_ascii_case("expect"))
    {
        reader
            .get_mut()
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .map_err(|_| 400u16)?;
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).map_err(|_| 400u16)?;
    Ok((
        Request {
            method: req.method.ok_or(400u16)?.into(),
            path: path.into(),
            body,
        },
        reader,
    ))
}
pub(super) async fn write(socket: &Stream, bytes: Vec<u8>) -> Result<(), ()> {
    let mut tx = socket.clone();
    timeout(
        Duration::from_secs(30),
        spawn_blocking(move || tx.write_all(&bytes)),
    )
    .await
    .map_err(|_| ())?
    .map_err(|_| ())?
    .map_err(|_| ())
}
async fn respond(socket: &Stream, code: u16, body: Value, retry: Option<u64>) {
    let body = body.to_string();
    let reason = if code == 200 { "OK" } else { "Error" };
    let delay = retry
        .map(|n| format!("Retry-After: {n}\r\n"))
        .unwrap_or_default();
    let _=write(socket,format!("HTTP/1.1 {code} {reason}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{delay}\r\n{body}",body.len()).into_bytes()).await;
}
async fn error(socket: &Stream, code: u16, retry: Option<u64>) {
    let message = match code {
        410 => "stale or mismatched snapshot",
        409 => "busy or at capacity",
        404 => "unknown route or scope",
        429 => "export limit reached",
        502 => "upstream failed",
        503 => "route unavailable",
        _ => "unsupported request",
    };
    respond(socket, code, json!({"error":{"message":message}}), retry).await;
}
type Failure = (u16, Option<u64>);
async fn handle(socket: &Stream, service: &Service, req: Request) -> Result<(), Failure> {
    let route = &service.route;
    if let Some(path) = req.path.strip_prefix("/tau/v1/") {
        if !req.body.is_empty() {
            return Err((400, None));
        }
        let value = route
            .meter
            .lock()
            .expect("meter")
            .control(&req.method, path, Instant::now())
            .map_err(|code| (code, None))?;
        respond(socket, 200, value, None).await;
        return Ok(());
    }
    let (scope, path) = if let Some(scoped) = req.path.strip_prefix("/scopes/") {
        let (id, path) = scoped.split_once('/').ok_or((404, None))?;
        (Some(id), path)
    } else {
        (None, req.path.strip_prefix('/').ok_or((404, None))?)
    };
    route
        .meter
        .lock()
        .expect("meter")
        .check(scope, Instant::now())
        .map_err(|code| (code, None))?;
    match (req.method.as_str(), path) {
        ("GET", "v1/models") => {
            let list: Vec<_> = route
                .models
                .keys()
                .map(|id| json!({"id":id,"object":"model"}))
                .collect();
            respond(socket, 200, json!({"object":"list","data":list}), None).await;
            Ok(())
        }
        ("POST", "v1/chat/completions") => inference(socket, service, scope, &req.body).await,
        _ => Err((404, None)),
    }
}
async fn inference(
    socket: &Stream,
    service: &Service,
    scope: Option<&str>,
    body: &[u8],
) -> Result<(), Failure> {
    let route = &service.route;
    let value = serde_json::from_slice::<Value>(body).unwrap_or_default();
    let model = value["model"].as_str().and_then(|id| route.models.get(id));
    let Some((model, (bytes, max))) = model.and_then(|m| Some((m, request::validate(value, m)?)))
    else {
        route
            .meter
            .lock()
            .expect("meter")
            .reject(scope, model.map(|m| m.settings.id.as_str()));
        return Err((400, None));
    };
    let mut ticket = Ticket::admit(route.meter.clone(), scope, model.settings.id.as_str(), max)
        .map_err(|delay| (429, Some(delay)))?;
    let key = if let Some(secret) = &service.secret {
        let Some(key) = secret.key().await else {
            ticket.outcome = Outcome::Failed;
            service.stop.send_replace(true);
            return Err((503, None));
        };
        Some(key)
    } else {
        None
    };
    let local = route
        .socket
        .clone()
        .map(tau_provider::OutboundNetworkPolicy::for_unix_socket);
    let network = local.as_ref().unwrap_or(&service.network);
    let client = network
        .client_for_without_retries(&route.url)
        .map_err(|_| {
            ticket.outcome = Outcome::Failed;
            (503, None)
        })?;
    let mut request = client
        .post(&route.url)
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .body(bytes);
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    let request = request.build().map_err(|_| {
        ticket.outcome = Outcome::Failed;
        (503, None)
    })?;
    if *service.stop.borrow() {
        return Err((503, None));
    }
    ticket.dispatch();
    let Ok(Ok(response)) = timeout(route.idle, client.execute(request)).await else {
        ticket.outcome = Outcome::Failed;
        return Err((502, None));
    };
    if response.status() != 200
        || !response
            .headers()
            .get("content-type")
            .and_then(|s| s.to_str().ok())
            .is_some_and(|s| {
                s.split(';')
                    .next()
                    .is_some_and(|t| t.trim().eq_ignore_ascii_case("text/event-stream"))
            })
    {
        ticket.outcome = Outcome::Failed;
        return Err((502, None));
    }
    ticket.outcome = stream::relay(socket, response, model, &mut ticket, route.idle).await;
    Ok(())
}
