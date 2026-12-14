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
        while let Ok(n @ 1..) = input.read(&mut buffer) {
            if runtime.block_on(tx.write_all(&buffer[..n])).is_err() {
                break;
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
        _=stop.wait_for(|s|*s)=>return,
        _=session(client,native,service,scope)=>(),
    }
    let _ = timeout(WRITE, drain).await;
}

async fn session(
    client: DuplexStream,
    native: &Native,
    service: &Service,
    scope: Option<&str>,
) -> Option<()> {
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
                .filter(|id| Some(*id) == headers.get("session-id"))
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.is_empty() && s.len() <= 256)
                .map(str::to_owned);
            Ok(response)
        },
        Some(config),
    );
    let mut down = timeout(Duration::from_secs(15), upgrade).await.ok()?.ok()?;
    let thread = thread?;
    let mut up = None;
    let mut generation = None;
    loop {
        let text = tokio::select! {
            biased;
            _=retired(&mut generation)=>return None,
            frame=upstream(&mut up)=>{
                // Quota notifications and control frames can arrive between turns.
                match frame? {
                    Message::Ping(_) | Message::Pong(_)=>continue,
                    Message::Text(text) if serde_json::from_str::<Value>(&text).ok()?["type"]=="codex.rate_limits"=>continue,
                    _=>return None,
                }
            }
            frame=down.next()=>match frame?.ok()? {
                Message::Text(text)=>text,
                Message::Ping(bytes)=>{if let Some(socket)=up.as_mut(){send(socket,Message::Ping(bytes)).await?;}continue;}
                Message::Pong(_)=>continue,
                _=>return None,
            }
        };
        let (model, mut ticket) = match admit(native, scope, &thread, &text) {
            Ok(turn) => turn,
            Err(failure) => {
                error(&mut down, failure).await;
                return None;
            }
        };
        let setup = async {
            let resolved = native.resolve(&model).await.ok_or((503, None))?;
            let idle = resolved.config.application_idle_timeout();
            if up.is_none() {
                let mut pin = resolved.generation;
                let socket = tokio::select! {
                    biased;
                    _=retired(&mut pin)=>return Err((503,None)),
                    result=wire::connect(&resolved.config,&thread,&service.network)=>result?,
                };
                up = Some(socket);
                Ok((idle, pin))
            } else {
                Ok((idle, None))
            }
        };
        let result = tokio::select! {
            biased;
            _=retired(&mut generation)=>return None,
            _=read_create_or_close(&mut down)=>return None,
            result=timeout(Duration::from_secs(90),setup)=>result.unwrap_or(Err((503,None))),
        };
        let (idle, pin) = match result {
            Ok(pair) => pair,
            Err(failure) => {
                ticket.outcome = Outcome::Failed;
                drop(ticket);
                error(&mut down, failure).await;
                return None;
            }
        };
        if pin.is_some() {
            generation = pin;
        }
        if *service.stop.borrow()
            || generation
                .as_ref()
                .is_some_and(|g| !matches!(g.has_changed(), Ok(false)))
        {
            return None;
        }
        let socket = up.as_mut()?;
        tokio::select! {
            biased;
            _=retired(&mut generation)=>return None,
            done=turn(socket,&mut down,Message::Text(text),ticket,idle)=>done?,
        }
    }
}

async fn upstream(up: &mut Option<Up>) -> Option<Message> {
    match up {
        Some(up) => up.next().await?.ok(),
        None => std::future::pending().await,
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
fn admit(
    native: &Native,
    scope: Option<&str>,
    thread: &str,
    text: &str,
) -> Result<(String, Ticket), Failure> {
    if let Some(model) = wire::create_model(text, thread, &native.lite_models) {
        return Ok((model.to_owned(), native.admit(scope, model, text.len())?));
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
) -> Option<()> {
    timeout(WRITE, socket.send(frame)).await.ok()?.ok()
}
async fn error(down: &mut Down, (status, retry): Failure) {
    let code = match status {
        429 => "rate_limit_exceeded",
        401 | 403 => "authentication_error",
        400 | 404 | 413 => "invalid_prompt",
        _ => "server_error",
    };
    let body = json!({"type":"error","status":status,"error":{"code":code,"message":"forwarding unavailable","resets_in_seconds":retry}});
    send(down, Message::text(body.to_string())).await;
}

async fn turn(
    up: &mut Up,
    down: &mut Down,
    request: Message,
    mut ticket: Ticket,
    idle: Duration,
) -> Option<()> {
    // A large create can backpressure a Unix pair before the first event.
    // Observe cancellation even when the upstream has stopped reading.
    tokio::select! {
        biased;
        _ = read_create_or_close(down) => return None,
        result = async {ticket.dispatch(); send(up,request).await} => if result.is_none(){
            ticket.outcome=Outcome::Failed;
            return None;
        },
    }
    let mut deadline = Deadline::now() + idle;
    loop {
        let frame = tokio::select! {
            biased;
            frame=down.next()=>match frame?.ok()? {
                Message::Ping(bytes)=>{send(up,Message::Ping(bytes)).await?;continue;}
                Message::Pong(_)=>continue,
                _=>return None,
            },
            frame=timeout_at(deadline,up.next())=>frame,
        };
        let text = match frame {
            Ok(Some(Ok(Message::Text(text)))) => text,
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            _ => {
                ticket.outcome = Outcome::Failed;
                return None;
            }
        };
        deadline = Deadline::now() + idle;
        let Ok(event) = serde_json::from_str::<Value>(&text) else {
            ticket.outcome = Outcome::Failed;
            return None;
        };
        let Some(kind) = event["type"].as_str() else {
            ticket.outcome = Outcome::Failed;
            return None;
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
                send(
                    down,
                    Message::text(wire::sanitized_failure(&event).to_string()),
                )
                .await;
                return None;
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
