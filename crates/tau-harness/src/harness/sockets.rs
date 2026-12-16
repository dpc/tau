//! Live-only socket graph. The harness loop serializes discovery cuts, setup,
//! stream transitions and teardown. Connection IDs are unique per launch.
use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use tau_proto::socket::*;
use tau_proto::{ConnectionId, ExtensionName, HarnessOutputMessage};

mod shared;
pub(crate) use shared::SocketUpdate;
use shared::{Context, Shared};

use super::Harness;
use crate::extension::ExtensionState;

/// Connection generation plus never-reused local handle.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct Key(ConnectionId, u64);

/// Exact service selector, with no fallback or wildcard matching.
#[derive(Clone, PartialEq, Eq)]
struct Selector(ExtensionName, String);

/// Acyclic ownership edges. Each confirmed stream also has a symmetric peer.
enum Node {
    Shared(Box<Shared>),
    Listener(Selector, Registration),
    Watch(Selector),
    Attachment {
        id: u64,
        watch: Key,
        listener: Key,
    },
    Pending {
        offer: u64,
        attachment: Key,
        listener: Key,
        deadline: Instant,
    },
    Stream {
        attachment: Key,
        peer: Key,
        credit: bool,
        finished: bool,
    },
}

impl Node {
    fn depends_on(&self, parent: &Key) -> bool {
        match self {
            Self::Shared(node) => node.parent.as_ref() == Some(parent),
            Self::Attachment {
                watch, listener, ..
            } => watch == parent || listener == parent,
            Self::Pending { attachment, .. } => attachment == parent,
            Self::Stream {
                attachment, peer, ..
            } => attachment == parent || peer == parent,
            _ => false,
        }
    }
}

/// Bounded endpoint graph and emissions from one serialized transition.
#[derive(Default)]
pub(super) struct Broker {
    /// Last issued registration, attachment or offer number.
    serial: u64,
    /// At most 128 endpoints per connection and 1024 across this harness.
    nodes: HashMap<Key, Node>,
    /// Drained before handling another command, including disconnects.
    output: VecDeque<(ConnectionId, Delivery)>,
}

impl Broker {
    fn issue(&mut self) -> u64 {
        self.serial = self
            .serial
            .checked_add(1)
            .expect("socket identity exhausted");
        self.serial
    }

    fn send(&mut self, key: &Key, notice: Notice) {
        self.output.push_back((
            key.0.clone(),
            Delivery {
                endpoint: key.1,
                notice,
            },
        ));
    }

    fn announce(&mut self, selector: &Selector, change: Change) {
        for (key, node) in &self.nodes {
            if matches!(node,Node::Watch(s) if s == selector) {
                self.output.push_back((
                    key.0.clone(),
                    Delivery {
                        endpoint: key.1,
                        notice: Notice::Discovery(change.clone()),
                    },
                ));
            }
        }
    }

    fn lookup(&self, selector: &Selector) -> Option<(&Key, &Registration)> {
        self.nodes.iter().find_map(|(k, n)| match n {
            Node::Listener(s, r) if s == selector => Some((k, r)),
            _ => None,
        })
    }

    fn close(&mut self, key: &Key, failure: Failure) {
        let Some(node) = self.nodes.remove(key) else {
            return;
        };
        // Once both FINs are in the FIFO, an unconfirmed drain may
        // fail wait_closed, but must not discard buffered inbound data.
        if matches!(&node,Node::Shared(n) if n.draining()) {
            self.send(key, Notice::Drained(false));
        } else {
            self.send(key, Notice::Closed(failure));
        }
        match node {
            Node::Listener(s, r) => self.announce(&s, Change::Withdrawn(r.id)),
            Node::Pending {
                listener, offer, ..
            } => self.send(&listener, Notice::Canceled(offer)),
            _ => {}
        }
        let children: Vec<_> = self
            .nodes
            .iter()
            .filter(|(_, n)| n.depends_on(key))
            .map(|(k, _)| k.clone())
            .collect();
        for child in children {
            self.close(&child, Failure::Reset);
        }
    }

    pub(super) fn disconnect(&mut self, source: &ConnectionId) {
        let owned: Vec<_> = self
            .nodes
            .keys()
            .filter(|k| &k.0 == source)
            .cloned()
            .collect();
        for key in owned {
            self.close(&key, Failure::Reset);
        }
        self.output.retain(|(target, _)| target != source);
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.nodes
            .values()
            .filter_map(|node| match node {
                Node::Pending { deadline, .. } => Some(*deadline),
                _ => None,
            })
            .min()
    }

    fn expire(&mut self, now: Instant) {
        let expired: Vec<_> = self
            .nodes
            .iter()
            .filter(|(_, n)| matches!(n, Node::Pending{deadline,..} if *deadline <= now))
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            self.close(&key, Failure::Timeout);
        }
    }

    fn apply(
        &mut self,
        key: Key,
        publisher: ExtensionName,
        op: Op,
        now: Instant,
        ctx: Context<'_>,
    ) {
        self.expire(now);
        match op {
            Op::Activate => self.send(&key, Notice::Active),
            Op::CloseAll => self.disconnect(&key.0),
            Op::Reject { offer } => self.reject(&key, offer),
            Op::Close if matches!(self.nodes.get(&key),Some(Node::Shared(n)) if n.draining()) => {}
            Op::Close => self.close(&key, Failure::Reset),
            Op::Stream(frame) => {
                if self.forward(&key, frame).is_err() {
                    self.close(&key, Failure::Invalid);
                }
            }
            _ if self.nodes.contains_key(&key) => self.close(&key, Failure::Duplicate),
            _ => {
                if let Err(reason) = self.setup(&key, publisher, op, now, ctx) {
                    self.send(&key, Notice::Closed(reason));
                }
            }
        }
    }

    fn setup(
        &mut self,
        key: &Key,
        publisher: ExtensionName,
        op: Op,
        now: Instant,
        ctx: Context<'_>,
    ) -> Result<(), Failure> {
        if self.nodes.len() >= 1024 || self.nodes.keys().filter(|k| k.0 == key.0).count() >= 128 {
            return Err(Failure::Limit);
        }
        let id = self.issue();
        let node = match op {
            Op::Listen { name, descriptor } => {
                let selector = selector(publisher, name)?;
                if descriptor.len() > DESCRIPTOR {
                    return Err(Failure::Invalid);
                }
                if self.lookup(&selector).is_some() {
                    return Err(Failure::Duplicate);
                }
                let registration = Registration { id, descriptor };
                self.send(key, Notice::Ready(id));
                self.announce(&selector, Change::Available(registration.clone()));
                Node::Listener(selector, registration)
            }
            Op::Watch { publisher, name } => {
                let selector = selector(publisher, name)?;
                let current = self.lookup(&selector).map(|(_, r)| r.clone());
                self.send(key, Notice::Discovery(Change::Snapshot(current)));
                Node::Watch(selector)
            }
            Op::Attach {
                watch,
                registration,
            } => {
                let watch = Key(key.0.clone(), watch);
                let Some(Node::Watch(s)) = self.nodes.get(&watch) else {
                    return Err(Failure::Stale);
                };
                let (listener, _) = self
                    .lookup(s)
                    .filter(|(_, r)| r.id == registration)
                    .ok_or(Failure::Stale)?;
                let listener = listener.clone();
                self.send(key, Notice::Ready(id));
                Node::Attachment {
                    id,
                    watch,
                    listener,
                }
            }
            Op::Open { attachment } => match self.open_shared(key, attachment, id, &ctx) {
                Some(node) => node?,
                None => self.offer(key, attachment, id, now)?,
            },
            Op::Accept { offer } => match self.accept_shared(key, offer, id, &ctx) {
                Some(node) => node?,
                None => self.accept(key, offer)?,
            },
            Op::ListenCapability | Op::AttachCapability(_) => ctx.start(key, id, &publisher, op)?,

            _ => return Err(Failure::Invalid),
        };
        self.nodes.insert(key.clone(), node);
        Ok(())
    }

    fn offer(&mut self, key: &Key, id: u64, offer: u64, now: Instant) -> Result<Node, Failure> {
        let (attachment, listener) = self
            .nodes
            .iter()
            .find_map(|(k, n)| match n {
                Node::Attachment {
                    id: live, listener, ..
                } if *live == id && k.0 == key.0 => Some((k.clone(), listener.clone())),
                _ => None,
            })
            .ok_or(Failure::Stale)?;
        if self
            .nodes
            .values()
            .filter(|n| matches!(n,Node::Pending{listener:l,..} if l.0==listener.0))
            .count()
            >= 32
        {
            return Err(Failure::Limit);
        }
        self.send(&listener, Notice::Offer(offer));
        Ok(Node::Pending {
            offer,
            attachment,
            listener,
            deadline: now + SETUP,
        })
    }

    fn accept(&mut self, key: &Key, offer: u64) -> Result<Node, Failure> {
        let (caller, attachment) = self
            .nodes
            .iter()
            .find_map(|(k, n)| match n {
                Node::Pending {
                    offer: live,
                    attachment,
                    listener,
                    ..
                } if *live == offer && listener.0 == key.0 => Some((k.clone(), attachment.clone())),
                _ => None,
            })
            .ok_or(Failure::Stale)?;
        let end = |peer| Node::Stream {
            attachment: attachment.clone(),
            peer,
            credit: true,
            finished: false,
        };
        self.nodes.insert(caller.clone(), end(key.clone()));
        self.send(&caller, Notice::Ready(offer));
        self.send(key, Notice::Ready(offer));
        Ok(end(caller))
    }

    fn forward(&mut self, key: &Key, frame: Frame) -> Result<(), Failure> {
        if let Some(Node::Shared(node)) = self.nodes.get_mut(key) {
            return node.forward(frame);
        }
        let Some(Node::Stream {
            peer,
            credit,
            finished,
            ..
        }) = self.nodes.get_mut(key)
        else {
            return Err(Failure::Invalid);
        };
        let peer = peer.clone();
        match &frame {
            Frame::Data(bytes) if *credit && !*finished && (1..=CHUNK).contains(&bytes.len()) => {
                *credit = false
            }
            Frame::Fin if !*finished => *finished = true,
            Frame::Consumed => {
                let Some(Node::Stream { credit, .. }) = self.nodes.get_mut(&peer) else {
                    return Err(Failure::Invalid);
                };
                if *credit {
                    return Err(Failure::Invalid);
                }
                *credit = true;
            }
            _ => return Err(Failure::Invalid),
        }
        if frame == Frame::Fin
            && matches!(
                self.nodes.get(&peer),
                Some(Node::Stream { finished: true, .. })
            )
        {
            self.nodes.remove(key);
            self.nodes.remove(&peer);
        }
        self.send(&peer, Notice::Stream(frame));
        Ok(())
    }
}

fn selector(publisher: ExtensionName, name: String) -> Result<Selector, Failure> {
    if !(1..=128).contains(&name.len())
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(Failure::Invalid);
    }
    Ok(Selector(publisher, name))
}

impl Harness {
    pub(super) fn socket_request(&mut self, source: &ConnectionId, request: Request) {
        let Some(entry) = self.extensions.entries.get(source) else {
            return;
        };
        if self.ui_runtime.shutdown_requested
            || entry.state != ExtensionState::Ready
            || !supported(self.runtime_io.bus.protocol_version(source))
        {
            return;
        }
        let capable = capabilities_supported(self.runtime_io.bus.protocol_version(source));
        if !capable
            && matches!(
                request.op,
                Op::ListenCapability | Op::AttachCapability(_) | Op::Reject { .. }
            )
        {
            self.runtime_io.sockets.send(
                &Key(source.clone(), request.endpoint),
                Notice::Closed(Failure::Invalid),
            );
            self.flush_sockets();
            return;
        }
        self.runtime_io.sockets.apply(
            Key(source.clone(), request.endpoint),
            entry.name.clone(),
            request.op,
            Instant::now(),
            Context {
                lease: self.runtime_io.sharing.as_ref(),
                tx: &self.runtime_io.tx,
            },
        );
        self.flush_sockets();
    }

    pub(super) fn expire_sockets(&mut self, now: Instant) {
        self.runtime_io.sockets.expire(now);
        self.flush_sockets();
    }

    pub(super) fn flush_sockets(&mut self) {
        let mut stalled = Vec::new();
        while let Some((target, delivery)) = self.runtime_io.sockets.output.pop_front() {
            // Aggregate exhaustion says nothing about this particular target.
            // Release the largest retained queue before admitting more frames,
            // including cancellation notices resulting from its retirement.
            if let Some(lagging) = self.runtime_io.event_log.relieve_socket_pressure()
                && let Some(connection) =
                    self.runtime_io.bus.connection_for_delivery_target(lagging)
            {
                let owner = connection.id.clone();
                self.runtime_io.sockets.disconnect(&owner);
                let skip = owner == target;
                stalled.push(owner);
                if skip {
                    continue;
                }
            }
            if !self
                .runtime_io
                .bus
                .send_to(
                    &target,
                    None,
                    HarnessOutputMessage::Socket(Box::new(delivery)),
                )
                .is_ok_and(|r| r.delivered_to.contains(&target))
            {
                self.runtime_io.sockets.disconnect(&target);
                stalled.push(target);
            }
        }
        for target in stalled {
            self.handle_disconnect(&target);
        }
    }
}
