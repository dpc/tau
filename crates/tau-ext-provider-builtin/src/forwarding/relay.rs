//! A single sequential Responses session. Never pool, replay or reconnect here.
use std::io::{BufReader, Read, Write};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tau_client::socket::Stream;
use tau_provider_codex::relay as wire;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::spawn_blocking;
use tokio::time::{Instant as Deadline, timeout, timeout_at};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::Request;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{WebSocketStream, accept_hdr_async_with_config};

use super::Service;
use super::chatgpt::Native;
use super::meter::{Outcome, Ticket};

type Down = WebSocketStream<DuplexStream>;
type Up = WebSocketStream<reqwest::Upgraded>;
type Generation = Option<watch::Receiver<blake3::Hash>>;
type Failure = (u16, Option<u64>);
const WRITE: Duration = Duration::from_secs(30);

/// Bridge the blocking SDK in both directions with bounded backpressure. The
/// enclosing HTTP reset guard interrupts the workers on timeout or withdrawal.
pub(super) async fn serve(
    reader: BufReader<Stream>,
    head: Vec<u8>,
    native: &Native,
    service: &Service,
    scope: Option<&str>,
) {
    let mut writer = reader.get_ref().clone();
    let (client, bridge) = tokio::io::duplex(64 * 1024);
    let (mut rx, mut tx) = tokio::io::split(bridge);
    let runtime = Handle::current();
    spawn_blocking(move || {
        let mut input = Read::chain(&head[..], reader);
        let mut buffer = [0; 16384];
        let mut forwarding = true;
        while let Ok(n @ 1..) = input.read(&mut buffer) {
            // During a graceful drain the peer may still be uploading its
            // next create. Return credit until EOF or the HTTP guard's reset
            // so it can finish writing and read our final response and FIN.
            if forwarding {
                forwarding = runtime.block_on(tx.write_all(&buffer[..n])).is_ok();
            }
        }
        let _ = runtime.block_on(tx.shutdown());
    });
    let runtime = Handle::current();
    let drain = spawn_blocking(move || {
        let mut buffer = [0; 16384];
        while let Ok(n @ 1..) = runtime.block_on(rx.read(&mut buffer)) {
            if writer.write_all(&buffer[..n]).is_err() {
                return;
            }
        }
        if writer.shutdown_write().is_ok() {
            // Let the peer consume a final error before the HTTP guard resets.
            let _ = writer.wait_closed();
        }
    });
    let mut stop = service.stop.subscribe();
    tokio::select! {
        biased;
        _ = stop.wait_for(|s| *s) => (),
        _ = async {
            if let Exit::Drain = session(client, native, service, scope).await {
                let _ = timeout(WRITE, drain).await;
            }
        } => (),
    }
}

enum Exit {
    /// A terminal frame may still be queued in the bridge.
    Drain,
    /// Drop the HTTP reset guard now, interrupting both SDK workers.
    Reset,
}

async fn session(
    client: DuplexStream,
    native: &Native,
    service: &Service,
    scope: Option<&str>,
) -> Exit {
    let mut thread = None;
    let config = WebSocketConfig::default()
        .max_message_size(Some(16_000_000))
        .max_frame_size(Some(16_000_000));
    let upgrade = accept_hdr_async_with_config(
        client,
        #[allow(clippy::result_large_err)]
        |req: &Request, response| {
            let headers = req.headers();
            thread = headers
                .get("thread-id")
                .into_iter()
                .chain(headers.get("session-id"))
                .filter_map(|v| v.to_str().ok())
                .find(|s| !s.is_empty())
                .map(str::to_owned);
            Ok(response)
        },
        Some(config),
    );
    let Ok(Ok(mut down)) = timeout(Duration::from_secs(15), upgrade).await else {
        return Exit::Reset;
    };
    // Rebuild the upstream handshake; never copy caller credentials or headers.
    let thread = thread.unwrap_or_else(|| format!("{:032x}", rand::random::<u128>()));
    let mut idle_exit = Exit::Reset;
    let mut up = None;
    let mut generation = None;
    loop {
        let text = tokio::select! {
            biased;
            _ = retired(&mut generation) => return idle_exit,
            keep = idle_upstream(&mut up) => if keep { continue } else { return idle_exit },
            frame = down.next() => match frame {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Ping(bytes))) => {
                    if let Some(socket) = up.as_mut()
                        && send(socket, Message::Ping(bytes)).await.is_err()
                    {
                        return Exit::Reset;
                    }
                    continue;
                }
                Some(Ok(Message::Pong(_))) => continue,
                _ => return Exit::Reset,
            }
        };
        // From admission until another completion, only an explicitly
        // enqueued final error warrants draining.
        let (model, mut ticket) = match admit(native, scope, &text) {
            Ok(turn) => turn,
            Err(failure) => return error(&mut down, failure).await,
        };
        let setup = prepare(native, &model, &thread, service, up.is_none());
        // Even a continuously readable stream of idle notifications must
        // yield to the setup deadline, but not to dispatch on a dirty socket.
        let deadline = tokio::time::sleep(Duration::from_secs(90));
        tokio::pin!(setup, deadline);
        let result = loop {
            tokio::select! {
                biased;
                _ = retired(&mut generation) => return Exit::Reset,
                _ = read_create_or_close(&mut down) => return Exit::Reset,
                _ = &mut deadline => break Err((503, None)),
                keep = idle_upstream(&mut up) => if !keep { return Exit::Reset },
                result = &mut setup => break result,
            }
        };
        let (idle, connected) = match result {
            Ok(pair) => pair,
            Err(failure) => {
                ticket.outcome = Outcome::Failed;
                drop(ticket);
                return error(&mut down, failure).await;
            }
        };
        if let Some((socket, pin)) = connected {
            up = Some(socket);
            generation = pin;
        }
        if *service.stop.borrow()
            || generation
                .as_ref()
                .is_some_and(|g| !matches!(g.has_changed(), Ok(false)))
        {
            return Exit::Reset;
        }
        let socket = up.as_mut().expect("connected or reused");
        tokio::select! {
            biased;
            _ = retired(&mut generation) => return Exit::Reset,
            done = turn(socket, &mut down, Message::Text(text), ticket, idle) => match done {
                Ok(()) => idle_exit = Exit::Drain,
                Err(exit) => return exit,
            },
        }
    }
}

async fn prepare(
    native: &Native,
    model: &str,
    thread: &str,
    service: &Service,
    needs_connect: bool,
) -> Result<(Duration, Option<(Up, Generation)>), Failure> {
    let resolved = native.resolve(model).await.ok_or((503, None))?;
    let idle = resolved.config.application_idle_timeout();
    if !needs_connect {
        return Ok((idle, None));
    }
    let mut pin = resolved.generation;
    let socket = tokio::select! {
        biased;
        _ = retired(&mut pin) => return Err((503, None)),
        result = wire::connect(&resolved.config, thread, &service.network) => result?,
    };
    Ok((idle, Some((socket, pin))))
}

/// Only quota notifications and control frames are valid between turns,
/// including while waiting for credentials for a reused socket.
async fn idle_upstream(up: &mut Option<Up>) -> bool {
    let Some(socket) = up else {
        return std::future::pending().await;
    };
    match socket.next().await {
        Some(Ok(Message::Ping(_) | Message::Pong(_))) => true,
        Some(Ok(Message::Text(text))) => serde_json::from_str::<Value>(&text)
            .is_ok_and(|event| event["type"] == "codex.rate_limits"),
        _ => false,
    }
}
async fn retired(pin: &mut Generation) {
    match pin {
        Some(rx) => {
            let _ = rx.changed().await;
        }
        None => std::future::pending().await,
    }
}
async fn read_create_or_close(down: &mut Down) {
    while matches!(
        down.next().await,
        Some(Ok(Message::Ping(_) | Message::Pong(_)))
    ) {}
}
fn admit(native: &Native, scope: Option<&str>, text: &str) -> Result<(String, Ticket), Failure> {
    if let Some(model) = wire::create_model(text, &native.lite_models) {
        let ticket = native.admit(scope, &model, text.len())?;
        return Ok((model.into_owned(), ticket));
    }
    let mut meter = native.meter.lock().expect("meter");
    meter
        .check(scope, Instant::now())
        .map_err(|status| (status, None))?;
    meter.reject(scope, None);
    Err((400, None))
}
async fn send<S: futures_util::Sink<Message> + Unpin>(
    socket: &mut S,
    frame: Message,
) -> Result<(), Exit> {
    match timeout(WRITE, socket.send(frame)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(Exit::Reset),
    }
}
async fn error(down: &mut Down, (status, retry): Failure) -> Exit {
    let code = match status {
        429 => "rate_limit_exceeded",
        401 | 403 => "authentication_error",
        426 => "upgrade_required",
        400 | 404 | 413 | 422 => "invalid_prompt",
        _ => "server_error",
    };
    let body = json!({"type":"error","status":status,"error":{"code":code,"message":"forwarding unavailable","resets_in_seconds":retry}});
    final_error(down, body).await
}

async fn final_error(down: &mut Down, body: Value) -> Exit {
    match send(down, Message::text(body.to_string())).await {
        Ok(()) => Exit::Drain,
        Err(exit) => exit,
    }
}

async fn turn(
    up: &mut Up,
    down: &mut Down,
    request: Message,
    mut ticket: Ticket,
    idle: Duration,
) -> Result<(), Exit> {
    // A large create can backpressure a Unix pair before the first event.
    // Observe cancellation even when the upstream has stopped reading.
    tokio::select! {
        biased;
        _ = read_create_or_close(down) => return Err(Exit::Reset),
        result = async { ticket.dispatch(); send(up, request).await } => if result.is_err() {
            ticket.outcome = Outcome::Failed;
            return Err(Exit::Reset);
        },
    }
    let mut deadline = Deadline::now() + idle;
    loop {
        let frame = tokio::select! {
            biased;
            frame = down.next() => match frame {
                Some(Ok(Message::Ping(bytes))) => {
                    send(up, Message::Ping(bytes)).await?;
                    continue;
                }
                Some(Ok(Message::Pong(_))) => continue,
                _ => return Err(Exit::Reset),
            },
            frame = timeout_at(deadline, up.next()) => frame,
        };
        let text = match frame {
            Ok(Some(Ok(Message::Text(text)))) => text,
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            _ => {
                ticket.outcome = Outcome::Failed;
                return Err(Exit::Reset);
            }
        };
        deadline = Deadline::now() + idle;
        let Ok(event) = serde_json::from_str::<Value>(&text) else {
            ticket.outcome = Outcome::Failed;
            return Err(Exit::Reset);
        };
        let Some(kind) = event["type"].as_str() else {
            ticket.outcome = Outcome::Failed;
            return Err(Exit::Reset);
        };
        if !kind.starts_with("response.") && kind != "error" {
            continue;
        }
        if let Some(usage) = event["response"]
            .get("usage")
            .or_else(|| event.get("usage"))
        {
            ticket.responses(usage);
        }
        if kind.ends_with(".delta") || kind == "response.output_item.done" {
            ticket.first.get_or_insert_with(Instant::now);
        }
        match kind {
            "error" | "response.failed" | "response.incomplete" => {
                ticket.outcome = Outcome::Failed;
                drop(ticket);
                return Err(final_error(down, wire::sanitized_failure(&event)).await);
            }
            "response.completed" | "response.done" => {
                ticket.outcome = Outcome::Completed;
                drop(ticket);
                return send(down, Message::Text(text)).await;
            }
            _ => send(down, Message::Text(text)).await?,
        }
    }
}

#[cfg(all(test, unix))]
mod tests;
