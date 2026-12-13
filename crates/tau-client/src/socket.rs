//! Blocking, live-only named sockets. Run these operations on worker threads,
//! never on the Configure, dispatch or manual receive loop. Obtain the client
//! during runtime Configure and let workers wait for activation. A delayed
//! harness activation can hold this initial wait until disconnect; the
//! ten-second setup budget starts after activation. Keep a watch alive for the
//! lifetime of its attachments. Drop or close an owner to revoke
//! its descendants. There is no retry or resumption after a reset.
use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Instant;

use tau_proto::ExtensionName;
use tau_proto::socket::*;
pub use tau_proto::socket::{Change, Registration};

use crate::ClientHandle;
use crate::writer_thread::WriterCommand;
mod stream;
pub use stream::Stream;

/// One connection's independent bounded lane. Never perform I/O under this
/// lock.
#[derive(Default)]
pub(crate) struct Hub {
    /// Do not keep the writer alive from the reader or writer receiver.
    commands: Weak<SyncSender<WriterCommand>>,
    /// Shared endpoint state and outbound FIFO.
    state: Mutex<State>,
    /// Wake blocked application workers on state transitions.
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// Runtime Configure advertised socket support.
    supported: bool,
    /// Local Ready was flushed.
    ready: bool,
    /// The first socket worker has submitted a private activation probe.
    probing: bool,
    /// The harness processed the probe after global activation.
    active: bool,
    /// Terminal transport failure or shutdown.
    closed: bool,
    /// Last connection-local correlation number.
    serial: u64,
    /// Local application-owned endpoints, including pending setup.
    slots: HashMap<u64, Slot>,
    /// At most 512 frames; each stream may spend only one send credit.
    queue: VecDeque<Request>,
}

#[derive(Default)]
struct Slot {
    /// Assigned identity after setup; zero for watches.
    ready: Option<u64>,
    /// Terminal error, wins over buffered input.
    failure: Option<Failure>,
    /// Subscription updates or pending offers.
    notices: VecDeque<Notice>,
    /// Unconsumed suffix of the sole permitted inbound chunk.
    bytes: VecDeque<u8>,
    /// Available outbound window.
    credit: bool,
    /// Peer has finished sending.
    eof: bool,
    /// Local write half was closed.
    finished: bool,
}

impl Hub {
    pub(crate) fn new(commands: &Arc<SyncSender<WriterCommand>>) -> Self {
        Self {
            commands: Arc::downgrade(commands),
            ..Self::default()
        }
    }

    /// An occupied command slot already guarantees a writer turn.
    fn wake(&self) {
        if let Some(commands) = self.commands.upgrade() {
            let _ = commands.try_send(WriterCommand::DetachedReady);
        }
    }

    pub(crate) fn configure(&self, config: &tau_proto::Configure) {
        self.state.lock().expect("socket lock").supported =
            config.purpose.is_runtime() && supported(config.harness_protocol_version);
    }

    pub(crate) fn activate(&self) {
        self.state.lock().expect("socket lock").ready = true;
        self.changed.notify_all();
    }

    pub(crate) fn shutdown(&self) {
        let mut state = self.state.lock().expect("socket lock");
        state.closed = true;
        state.queue.clear();
        self.changed.notify_all();
    }

    pub(crate) fn pop(&self) -> Option<Request> {
        self.state.lock().expect("socket lock").queue.pop_front()
    }

    pub(crate) fn deliver(&self, delivery: Delivery) {
        let mut state = self.state.lock().expect("socket lock");
        if delivery.endpoint == 0 && delivery.notice == Notice::Active {
            state.active = true;
            self.changed.notify_all();
            return;
        }
        let Some(slot) = state.slots.get_mut(&delivery.endpoint) else {
            return;
        };
        if slot.failure.is_some() {
            return;
        }
        match delivery.notice {
            Notice::Ready(id) => {
                slot.ready = Some(id);
                slot.credit = true;
            }
            Notice::Closed(reason) => slot.failure = Some(reason),
            Notice::Canceled(id) => slot
                .notices
                .retain(|n| !matches!(n, Notice::Offer(i) if *i==id)),
            n @ (Notice::Discovery(_) | Notice::Offer(_)) => {
                if slot.notices.len() >= 64 {
                    slot.failure = Some(Failure::Limit);
                    slot.notices.clear();
                    state.enqueue(delivery.endpoint, Op::Close);
                    self.wake();
                } else {
                    if matches!(n, Notice::Discovery(Change::Snapshot(_))) {
                        slot.ready = Some(0);
                    }
                    slot.notices.push_back(n);
                }
            }
            Notice::Stream(Frame::Data(bytes)) if slot.bytes.is_empty() && bytes.len() <= CHUNK => {
                slot.bytes = bytes.into()
            }
            Notice::Stream(Frame::Fin) => slot.eof = true,
            Notice::Stream(Frame::Consumed) => slot.credit = true,
            _ => slot.failure = Some(Failure::Invalid),
        }
        self.changed.notify_all();
    }
}

/// Cloneable entry point bound to one configured connection.
#[derive(Clone)]
pub struct Sockets(ClientHandle);

impl ClientHandle {
    /// Obtain a socket client after runtime Configure. Returns `Unsupported`
    /// when the harness did not advertise this protocol revision.
    pub fn sockets(&self) -> io::Result<Sockets> {
        if !self.sockets.state.lock().expect("socket lock").supported {
            return Err(ErrorKind::Unsupported.into());
        }
        Ok(Sockets(self.clone()))
    }
}

impl Sockets {
    /// Export an exact service name with up to 4096 bytes of public metadata.
    pub fn listen_named(&self, name: &str, descriptor: &[u8]) -> io::Result<Listener> {
        if name.len() > 128 || descriptor.len() > DESCRIPTOR {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.setup(Op::Listen {
            name: name.to_owned(),
            descriptor: descriptor.to_vec(),
        })
        .map(Listener)
    }

    /// Subscribe to one exact service and publisher, even if currently absent.
    pub fn watch(&self, publisher: ExtensionName, name: &str) -> io::Result<Watch> {
        if name.len() > 128 {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.setup(Op::Watch {
            publisher,
            name: name.to_owned(),
        })
        .map(Watch)
    }

    fn setup(&self, op: Op) -> io::Result<Endpoint> {
        let hub = &self.0.sockets;
        let state = hub.state.lock().expect("socket lock");
        let (mut state, _) = hub
            .changed
            .wait_timeout_while(state, SETUP, |s| !s.closed && !s.ready)
            .expect("socket lock");
        if state.closed {
            return Err(ErrorKind::ConnectionReset.into());
        }
        if !state.ready {
            return Err(ErrorKind::TimedOut.into());
        }
        if !state.probing {
            state.probing = true;
            state.enqueue(0, Op::Activate);
            hub.wake();
        }
        let mut state = hub
            .changed
            .wait_while(state, |s| !s.closed && !s.active)
            .expect("socket lock");
        if state.closed {
            return Err(ErrorKind::ConnectionReset.into());
        }
        let deadline = Instant::now() + SETUP;
        if let Op::Attach { watch, .. } = &op {
            let owner = state.slots.get(watch).ok_or(ErrorKind::ConnectionReset)?;
            if let Some(reason) = owner.failure {
                return Err(error(reason));
            }
        }
        if state.slots.len() >= 128 || state.queue.len() >= 128 {
            return Err(ErrorKind::WouldBlock.into());
        }
        state.serial = state
            .serial
            .checked_add(1)
            .expect("socket handle exhausted");
        let id = state.serial;
        state.slots.insert(id, Slot::default());
        state.queue.push_back(Request { endpoint: id, op });
        drop(state);
        let mut endpoint = Endpoint {
            client: self.clone(),
            id,
            identity: 0,
        };
        hub.wake();
        endpoint.identity =
            endpoint.wait(Some(deadline), |slot| Ok(slot.ready.map(|v| (v, None))))?;
        Ok(endpoint)
    }
}

struct Endpoint {
    /// Owning connection.
    client: Sockets,
    /// Local correlation key.
    id: u64,
    /// Broker identity established by setup.
    identity: u64,
}

impl Endpoint {
    /// Commit a local transition and its optional wire output atomically.
    fn wait<T>(
        &self,
        deadline: Option<Instant>,
        mut step: impl FnMut(&mut Slot) -> io::Result<Option<(T, Option<Op>)>>,
    ) -> io::Result<T> {
        let handle = &self.client.0;
        let hub = &handle.sockets;
        let mut state = hub.state.lock().expect("socket lock");
        loop {
            if state.closed {
                return Err(ErrorKind::ConnectionReset.into());
            }
            let slot = state
                .slots
                .get_mut(&self.id)
                .ok_or(ErrorKind::ConnectionReset)?;
            if let Some(failure) = slot.failure {
                return Err(error(failure));
            }
            if let Some((value, op)) = step(slot)? {
                if let Some(op) = op {
                    let ok = state.enqueue(self.id, op);
                    drop(state);
                    hub.wake();
                    if !ok {
                        hub.changed.notify_all();
                        return Err(ErrorKind::ConnectionReset.into());
                    }
                }
                return Ok(value);
            }
            state = if let Some(deadline) = deadline {
                let remaining = deadline
                    .checked_duration_since(Instant::now())
                    .ok_or(ErrorKind::TimedOut)?;
                hub.changed
                    .wait_timeout(state, remaining)
                    .expect("socket lock")
                    .0
            } else {
                hub.changed.wait(state).expect("socket lock")
            };
        }
    }

    fn next(&self) -> io::Result<Notice> {
        self.wait(None, |s| Ok(s.notices.pop_front().map(|n| (n, None))))
    }

    fn close(&self) {
        let handle = &self.client.0;
        let hub = &handle.sockets;
        let mut state = hub.state.lock().expect("socket lock");
        if state.slots.remove(&self.id).is_some() && !state.closed {
            state.enqueue(self.id, Op::Close);
            drop(state);
            hub.wake();
            hub.changed.notify_all();
        }
    }
}

impl State {
    fn enqueue(&mut self, endpoint: u64, op: Op) -> bool {
        if self.queue.len() >= 512 {
            self.queue.clear();
            self.closed = true;
            self.queue.push_back(Request {
                endpoint: 0,
                op: Op::CloseAll,
            });
            return false;
        }
        self.queue.push_back(Request { endpoint, op });
        true
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.close();
    }
}

fn error(failure: Failure) -> io::Error {
    let kind = match failure {
        Failure::Timeout => ErrorKind::TimedOut,
        Failure::Duplicate => ErrorKind::AddrInUse,
        Failure::Invalid => ErrorKind::InvalidInput,
        Failure::Stale => ErrorKind::NotFound,
        Failure::Reset => ErrorKind::ConnectionReset,
        Failure::Limit => ErrorKind::WouldBlock,
    };
    io::Error::new(kind, format!("named socket: {failure:?}"))
}

/// Registration owner. Closing withdraws the service and resets its streams.
pub struct Listener(Endpoint);
impl Listener {
    /// Wait for an offer and confirm it with the broker before returning.
    pub fn accept(&self) -> io::Result<Stream> {
        loop {
            let Notice::Offer(offer) = self.0.next()? else {
                return Err(ErrorKind::InvalidData.into());
            };
            match self.0.client.setup(Op::Accept { offer }) {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                result => return result.map(|e| Stream(Arc::new(e))),
            }
        }
    }
    /// Interrupt accept and withdraw the service.
    pub fn close(&self) {
        self.0.close();
    }
}

/// Exact subscription, including the initial snapshot.
pub struct Watch(Endpoint);
impl Watch {
    /// Block until the next observation. Resubscribe after an error.
    pub fn recv(&self) -> io::Result<Change> {
        let Notice::Discovery(change) = self.0.next()? else {
            return Err(ErrorKind::InvalidData.into());
        };
        Ok(change)
    }
    /// Attach to a particular observed generation. A replacement never matches.
    pub fn attach(&self, registration: u64) -> io::Result<Attachment> {
        self.0
            .client
            .setup(Op::Attach {
                watch: self.0.id,
                registration,
            })
            .map(Attachment)
    }
    /// Interrupt receive and cancel all dependent attachments.
    pub fn close(&self) {
        self.0.close();
    }
}

/// Reusable connection to one service lifetime.
pub struct Attachment(Endpoint);
impl Attachment {
    /// Open a fresh stream, waiting at most ten seconds for acceptance.
    pub fn open(&self) -> io::Result<Stream> {
        self.0
            .client
            .setup(Op::Open {
                attachment: self.0.identity,
            })
            .map(|e| Stream(Arc::new(e)))
    }
    /// Cancel dependent streams and pending opens, preserving the listener.
    pub fn close(&self) {
        self.0.close();
    }
}
