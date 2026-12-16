//! The FIFO owns admission, credit and identity. Lease-local tasks own
//! cancellable IPC. All updates carry both the endpoint and setup serial.
use std::io;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::Duration;

use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};

use super::*;
use crate::event::{HarnessCommand, HarnessEvent};
use crate::sharing::Lease;
use crate::sharing::client::sockets::{Opener, Pending, Stream};

/// Authority and return path captured in one FIFO turn.
pub(super) struct Context<'a> {
    pub(super) lease: Option<&'a Lease>,
    pub(super) tx: &'a Sender<HarnessEvent>,
}

/// One asynchronous observation; never sent to the semantic event log.
pub(crate) struct SocketUpdate(Key, u64, Update);

enum Update {
    Published(Capability),
    Attached(Opener),
    Offer(Claim),
    Cancelled(u64),
    Ready,
    Frame(Frame),
    /// Permit sending the drain receipt only after FIFO admission.
    Fin(oneshot::Sender<()>),
    Finished,
    Reset,
}

#[derive(Clone)]
struct Sink(Key, u64, Sender<HarnessEvent>);
impl Sink {
    fn send(&self, msg: Update) {
        let update = SocketUpdate(self.0.clone(), self.1, msg);
        let _ = self
            .2
            .send(HarnessEvent::Command(HarnessCommand::SocketUpdate(
                Box::new(update),
            )));
    }
}

/// One live bearer operation.
pub(super) struct Shared {
    /// Unique even if a raw client reuses an endpoint.
    id: u64,
    /// Listener or attachment owning this stream.
    pub(super) parent: Option<Key>,
    /// Abort before the next admission can observe this node as live.
    task: JoinHandle<()>,
    /// Only committed controls and streams are usable.
    state: State,
}
impl Drop for Shared {
    fn drop(&mut self) {
        self.task.abort()
    }
}

enum State {
    Starting,
    Listening(HashMap<u64, Claim>),
    Attached(Opener),
    Stream(Pipe),
}

/// A single-use handoff from the claim monitor to the accepted stream.
struct Claim {
    _slot: tokio::sync::OwnedSemaphorePermit,
    /// Listener-local cancellation correlation.
    tag: u64,
    /// Dropping the sender rejects this offer.
    accept: oneshot::Sender<oneshot::Sender<Pending>>,
}

impl Context<'_> {
    fn spawn<F>(
        &self,
        key: &Key,
        id: u64,
        parent: Option<Key>,
        state: State,
        run: impl FnOnce(Sink) -> F,
    ) -> Result<Node, Failure>
    where
        F: Future<Output = io::Result<()>> + Send + 'static,
    {
        let runtime = &self.lease.ok_or(Failure::Denied)?.runtime;
        let sink = Sink(key.clone(), id, self.tx.clone());
        let job = run(sink.clone());
        let task = runtime.spawn(async move {
            sink.send(if job.await.is_ok() {
                Update::Finished
            } else {
                Update::Reset
            })
        });
        Ok(Node::Shared(Box::new(Shared {
            id,
            parent,
            state,
            task,
        })))
    }

    pub(super) fn start(
        &self,
        key: &Key,
        id: u64,
        name: &ExtensionName,
        op: Op,
    ) -> Result<Node, Failure> {
        let lease = self.lease.ok_or(Failure::Denied)?;
        match op {
            Op::ListenCapability if lease.publishers.contains(name) => {
                let client = lease.client();
                self.spawn(key, id, None, State::Starting, |sink| async move {
                    let (token, mut listener) = client.listen().await?;
                    sink.send(Update::Published(Capability(token)));
                    let mut jobs = JoinSet::new();
                    // Charge queued observations even if the opener already
                    // canceled and this FIFO has stopped advancing.
                    let slots = Arc::new(Semaphore::new(32));
                    for tag in 1..=u64::MAX {
                        let offer = listener.next().await?;
                        while jobs.try_join_next().is_some() {}
                        let Ok(slot) = slots.clone().try_acquire_owned() else {
                            continue;
                        };
                        let sink = sink.clone();
                        jobs.spawn(async move {
                            if let Ok(pending) = offer.claim().await {
                                monitor(sink, tag, pending, slot).await
                            }
                        });
                    }
                    Err(io::Error::other("socket tag exhausted"))
                })
            }
            Op::AttachCapability(token) if lease.connectors.contains(name) => {
                let client = lease.client();
                self.spawn(key, id, None, State::Starting, |sink| async move {
                    let (control, opener) = client.attach(token.0).await?;
                    sink.send(Update::Attached(opener));
                    control.closed().await;
                    Err(io::Error::other("revoked"))
                })
            }
            _ => Err(Failure::Denied),
        }
    }

    fn stream(
        &self,
        key: &Key,
        id: u64,
        parent: Key,
        setup: impl Future<Output = io::Result<Stream>> + Send + 'static,
    ) -> Result<Node, Failure> {
        let (outgoing, output) = mpsc::channel(2);
        let (consumed, input) = mpsc::channel(1);
        let pipe = Pipe {
            outgoing,
            consumed,
            ready: false,
            credit: true,
            unread: false,
            sent: false,
            received: false,
        };
        self.spawn(
            key,
            id,
            Some(parent),
            State::Stream(pipe),
            |sink| async move {
                let stream = setup.await?;
                sink.send(Update::Ready);
                relay(stream, sink, output, input).await
            },
        )
    }
}

async fn monitor(
    sink: Sink,
    tag: u64,
    mut pending: Pending,
    slot: tokio::sync::OwnedSemaphorePermit,
) {
    let (accept, decision) = oneshot::channel();
    sink.send(Update::Offer(Claim {
        tag,
        accept,
        _slot: slot,
    }));
    tokio::select! {
        biased;
        _=pending.cancelled()=>sink.send(Update::Cancelled(tag)),
        reply=decision=>if let Ok(reply)=reply{let _=reply.send(pending);},
    }
}

impl Broker {
    pub(super) fn open_shared(
        &self,
        key: &Key,
        attachment: u64,
        id: u64,
        ctx: &Context<'_>,
    ) -> Option<Result<Node, Failure>> {
        self.nodes.iter().find_map(|(parent, node)| {
            let Node::Shared(n) = node else { return None };
            let State::Attached(opener) = &n.state else {
                return None;
            };
            if parent.0 != key.0 || attachment != n.id {
                return None;
            }
            let opener = opener.clone();
            Some(ctx.stream(key, id, parent.clone(), async move { opener.open().await }))
        })
    }

    pub(super) fn accept_shared(
        &mut self,
        key: &Key,
        offer: u64,
        id: u64,
        ctx: &Context<'_>,
    ) -> Option<Result<Node, Failure>> {
        self.nodes.iter_mut().find_map(|(parent, node)| {
            if parent.0 != key.0 {
                return None;
            }
            let Node::Shared(n) = node else { return None };
            let State::Listening(offers) = &mut n.state else {
                return None;
            };
            let claim = offers.remove(&offer)?;
            let (send, receive) = oneshot::channel();
            if claim.accept.send(send).is_err() {
                return Some(Err(Failure::Stale));
            }
            Some(ctx.stream(key, id, parent.clone(), async move {
                receive.await.map_err(io::Error::other)?.accept().await
            }))
        })
    }

    pub(super) fn reject(&mut self, key: &Key, offer: u64) {
        if let Some(Node::Shared(n)) = self.nodes.get_mut(key)
            && let State::Listening(offers) = &mut n.state
        {
            offers.remove(&offer);
        }
    }

    pub(in crate::harness) fn update(&mut self, SocketUpdate(key, id, msg): SocketUpdate) {
        let serial = matches!(msg, Update::Offer(_)).then(|| self.issue());
        let Some(Node::Shared(n)) = self.nodes.get_mut(&key) else {
            return;
        };
        if n.id != id {
            return;
        }
        let notice = match msg {
            Update::Published(token) => {
                n.state = State::Listening(HashMap::new());
                Notice::Published(token)
            }
            Update::Attached(opener) => {
                n.state = State::Attached(opener);
                Notice::Ready(id)
            }
            Update::Offer(claim) => {
                let State::Listening(offers) = &mut n.state else {
                    return;
                };
                if claim.accept.is_closed() || offers.len() >= 32 {
                    return;
                }
                let offer = serial.expect("allocated offer");
                offers.insert(offer, claim);
                Notice::Offer(offer)
            }
            Update::Cancelled(tag) => {
                let State::Listening(offers) = &mut n.state else {
                    return;
                };
                let Some(offer) = offers
                    .iter()
                    .find_map(|(&id, c)| (c.tag == tag).then_some(id))
                else {
                    return;
                };
                offers.remove(&offer);
                Notice::Canceled(offer)
            }
            Update::Ready => {
                let State::Stream(pipe) = &mut n.state else {
                    return;
                };
                pipe.ready = true;
                Notice::SharedStream(id)
            }
            Update::Fin(committed) => {
                let State::Stream(pipe) = &mut n.state else {
                    return;
                };
                pipe.received = true;
                self.send(&key, Notice::Stream(Frame::Fin));
                let _ = committed.send(());
                return;
            }
            Update::Frame(frame) => {
                let State::Stream(pipe) = &mut n.state else {
                    return;
                };
                match frame {
                    Frame::Fin => unreachable!("FIN requires FIFO commit"),
                    Frame::Consumed => pipe.credit = true,
                    Frame::Data(_) => pipe.unread = true,
                }
                Notice::Stream(frame)
            }
            Update::Reset => {
                self.close(&key, Failure::Reset);
                return;
            }
            Update::Finished => {
                self.nodes.remove(&key);
                Notice::Drained(true)
            }
        };
        self.send(&key, notice)
    }
}

/// One Data plus an optional trailing FIN; independent inbound credit.
struct Pipe {
    /// Credit-limited extension writes.
    outgoing: mpsc::Sender<Vec<u8>>,
    /// Inbound chunk was fully consumed.
    consumed: mpsc::Sender<()>,
    /// Both ends committed setup.
    ready: bool,
    /// The caller may submit a data frame.
    credit: bool,
    /// The extension owes one acknowledgment.
    unread: bool,
    /// Outbound FIN queued.
    sent: bool,
    /// Inbound FIN delivered.
    received: bool,
}

impl Shared {
    /// A normal SDK drop after both FINs must not cancel the queued write.
    pub(super) fn draining(&self) -> bool {
        matches!(&self.state,State::Stream(p) if p.received && p.sent)
    }

    pub(super) fn forward(&mut self, frame: Frame) -> Result<(), Failure> {
        let State::Stream(p) = &mut self.state else {
            return Err(Failure::Invalid);
        };
        if !p.ready {
            return Err(Failure::Invalid);
        }
        match frame {
            Frame::Data(bytes) if !p.sent && p.credit && (1..=CHUNK).contains(&bytes.len()) => {
                p.credit = false;
                p.outgoing.try_send(bytes).map_err(|_| Failure::Reset)
            }
            Frame::Fin if !p.sent => {
                p.sent = true;
                p.outgoing.try_send(Vec::new()).map_err(|_| Failure::Reset)
            }
            Frame::Consumed if p.unread => {
                p.unread = false;
                // FIN can overtake consumption. The reader may be done.
                let _ = p.consumed.try_send(());
                Ok(())
            }
            _ => Err(Failure::Invalid),
        }
    }
}

/// Max continuous blockage forwarding one frame, never an idle deadline.
const BLOCKED: Duration = Duration::from_secs(60);

/// Keep both directions open until both FINs. Read one frame ahead to
/// deliver a FIN even if the extension hasn't consumed the previous chunk.
async fn relay(
    mut stream: Stream,
    sink: Sink,
    mut output: mpsc::Receiver<Vec<u8>>,
    mut input: mpsc::Receiver<()>,
) -> io::Result<()> {
    let (mut rx, mut tx) = stream.split();
    let write_sink = sink.clone();
    let (committed, received) = oneshot::channel();
    let write = async {
        while let Some(bytes) = output.recv().await {
            tokio::time::timeout(BLOCKED, tx.write(&bytes)).await??;
            if bytes.is_empty() {
                // Worker control and stream IPC are independent. Local write
                // completion cannot fence revocation of the other end.
                received.await.map_err(io::Error::other)?;
                return tokio::time::timeout(BLOCKED, tx.acknowledge()).await?;
            }
            write_sink.send(Update::Frame(Frame::Consumed));
        }
        Err(io::Error::other("reset"))
    };
    let read = async move {
        let mut unread = false;
        loop {
            let bytes = rx.read().await?;
            if bytes.is_empty() {
                sink.send(Update::Fin(committed));
                return rx.receipt().await;
            }
            // A transport reset can be queued behind buffered input.
            if unread && tokio::time::timeout(BLOCKED, input.recv()).await?.is_none() {
                return Err(io::Error::other("reset"));
            }
            sink.send(Update::Frame(Frame::Data(bytes)));
            unread = true;
        }
    };
    tokio::try_join!(write, read)?;
    Ok(())
}
