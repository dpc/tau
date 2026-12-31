//! Private, versioned endpoint-to-endpoint RPC. Only the dialer initiates
//! calls; QUIC stream boundaries + FIN frame the fixed-size Locate request.
use std::ops::Range;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use iroh::endpoint::{Connection, Incoming, QuicTransportConfig, ReadToEndError, presets};
use iroh::{Endpoint, EndpointAddr};
use tokio::sync::{Mutex, Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use super::Credentials;
use super::fetch_error::FetchError;
mod blobs;
mod sockets;
pub(super) use sockets::{Control, Remote};

use super::broker::Broker;
// Leave eight streams for short RPCs even at full live occupancy.
// Each class gets independent admission so idle controls cannot crowd
// out the very Open calls they authorize.
const STREAMS: u32 = 24;
const SLOTS: usize = 8;

#[derive(Clone)]
struct Live {
    controls: Arc<Semaphore>,
    opens: Arc<Semaphore>,
}

impl Live {
    fn new(slots: usize) -> Self {
        Self {
            controls: Arc::new(Semaphore::new(slots)),
            opens: Arc::new(Semaphore::new(slots)),
        }
    }
    fn slots(&self, method: u16) -> &Semaphore {
        if method == sockets::ATTACH {
            &self.controls
        } else {
            &self.opens
        }
    }
}

pub(super) use blobs::Catalog;
const GET: u16 = 2;

const ALPN: &[u8] = b"tau/share/2";
const AUTH: Duration = Duration::from_secs(8);
const LOOKUP: Duration = super::TRANSFER;
const LOCATE: u16 = 1;
const MISS: u8 = 0;
const HAVE: u8 = 1;
const UNSUPPORTED: u8 = 2;
const BUSY: u8 = 3;

/// Failures, including partial negative evidence, never imply absence.
type Result<T> = std::result::Result<T, ()>;

#[derive(Clone, Copy)]
pub(super) struct Reference {
    pub kind: u8,
    /// Domain-separated digest of the exact reference bytes.
    pub secret: [u8; 32],
}

#[derive(Clone, Default)]
pub(super) struct ValidityClock {
    /// When set in a test, this endpoint and its links share a simulated Unix
    /// time.
    #[cfg(test)]
    simulated: Option<Arc<atomic::AtomicU64>>,
}

impl ValidityClock {
    fn now(&self) -> Result<u64> {
        #[cfg(test)]
        if let Some(now) = &self.simulated {
            return Ok(now.load(atomic::Ordering::Relaxed));
        }
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .map_err(|_| ())
    }

    fn valid(&self, interval: &Range<u64>) -> bool {
        self.now().is_ok_and(|now| interval.contains(&now))
    }
}

// Enforce expiry even for idle controls and long-lived socket streams.
async fn expire(connection: Connection, interval: Range<u64>, clock: ValidityClock) {
    while clock.valid(&interval) {
        tokio::select! {
            _ = connection.closed() => return,
            _ = sleep(Duration::from_secs(1)) => {}
        }
    }
    connection.close(0u32.into(), b"certificate expired");
}

pub(super) struct Link {
    /// Intersection of the two certified lifetimes.
    validity: Range<u64>,
    /// Time source shared by authentication and ongoing validity checks.
    clock: ValidityClock,
    /// Dropping the link cancels its expiry task.
    expiry: JoinSet<()>,
    connection: Connection,
    live: Live,
    binding: [u8; 32],
}

impl Link {
    fn pinned(connection: Connection, c: &Credentials, initiator: bool) -> Result<Self> {
        let peer = connection.remote_id();
        if connection.alpn() != ALPN || !c.peers.contains(&peer) {
            return Err(());
        }
        let own = c.identity.public();
        let ids = if initiator { [own, peer] } else { [peer, own] };
        let mut context = [0; 64];
        context[..32].copy_from_slice(ids[0].as_bytes());
        context[32..].copy_from_slice(ids[1].as_bytes());
        let mut binding = [0; 32];
        connection
            .export_keying_material(&mut binding, b"EXPORTER-tau/share/2", &context)
            .map_err(|_| ())?;
        Ok(Self {
            connection,
            live: Live::new(SLOTS),
            validity: c.validity.clone(),
            #[cfg(not(test))]
            clock: ValidityClock {},
            #[cfg(test)]
            clock: c.clock.clone(),
            expiry: JoinSet::new(),
            binding,
        })
    }

    fn proof(&self, c: &Credentials, role: u8) -> blake3::Hash {
        let mut mac = blake3::Hasher::new_keyed(&c.group);
        mac.update(&[role]).update(&self.binding).finalize()
    }

    async fn authenticate(&mut self, c: &Credentials, caller: bool) -> Result<()> {
        if !self.is_valid() {
            return Err(());
        }
        let (mut tx, mut rx) = if caller {
            self.connection.open_bi().await.map_err(|_| ())?
        } else {
            self.connection.accept_bi().await.map_err(|_| ())?
        };
        let send = async {
            tx.write_all(self.proof(c, u8::from(!caller)).as_bytes())
                .await
                .map_err(|_| ())?;
            tx.write_all(&c.certificate).await.map_err(|_| ())?;
            tx.finish().map_err(|_| ())
        };
        let check = async {
            let bytes = rx
                .read_to_end(32 + iroh_ca_dpc::MAX_CERT_LEN)
                .await
                .map_err(|_| ())?;
            let (proof, cert) = bytes.split_at_checked(32).ok_or(())?;
            verify(self.proof(c, u8::from(caller)), proof)?;
            iroh_ca_dpc::verify_at(
                cert,
                c.ca_root,
                self.connection.remote_id(),
                self.clock.now()?,
            )
            .map_err(|_| ())
        };
        let peer = if caller {
            send.await?;
            check.await?
        } else {
            let peer = check.await?;
            send.await?;
            peer
        };
        self.validity.start = self.validity.start.max(peer.valid_from());
        self.validity.end = self.validity.end.min(peer.expires());
        if !self.is_valid() {
            return Err(());
        }
        self.expiry.spawn(expire(
            self.connection.clone(),
            self.validity.clone(),
            self.clock.clone(),
        ));
        Ok(())
    }

    fn is_valid(&self) -> bool {
        self.clock.valid(&self.validity)
    }

    async fn open_bi(&self) -> Result<(iroh::endpoint::SendStream, iroh::endpoint::RecvStream)> {
        let stream = self.connection.open_bi().await.map_err(|_| ())?;
        self.is_valid().then_some(stream).ok_or(())
    }

    async fn probe(&self, r: Reference) -> std::result::Result<Option<Query>, FetchError> {
        let (mut tx, mut rx) = self
            .open_bi()
            .await
            .map_err(|()| FetchError::LookupExchange)?;
        let query = Query {
            binding: self.binding,
            nonce: rand::random(),
            kind: r.kind,
        };
        let mut header = Vec::with_capacity(67);
        header.extend(LOCATE.to_be_bytes());
        header.push(r.kind);
        header.extend(query.nonce);
        header.extend(query.tag(&r.secret, 0).as_bytes());
        tx.write_all(&header)
            .await
            .map_err(|_| FetchError::LookupExchange)?;
        tx.finish().map_err(|_| FetchError::LookupExchange)?;
        let reply = rx.read_to_end(33).await.map_err(|error| match error {
            ReadToEndError::TooLong => FetchError::LookupReply,
            ReadToEndError::Read(_) => FetchError::LookupExchange,
        })?;
        match reply.as_slice() {
            [MISS] => Ok(None),
            [HAVE, proof @ ..] => verify(query.tag(&r.secret, 1), proof)
                .map(|()| Some(query))
                .map_err(|()| FetchError::LookupReply),
            [BUSY] => Err(FetchError::LookupBusy),
            _ => Err(FetchError::LookupReply),
        }
    }
}

fn verify(expected: blake3::Hash, bytes: &[u8]) -> Result<()> {
    let received = blake3::Hash::from_bytes(bytes.try_into().map_err(|_| ())?);
    (received == expected).then_some(()).ok_or(())
}

struct Query {
    binding: [u8; 32],
    nonce: [u8; 32],
    kind: u8,
}

impl Query {
    fn tag(&self, secret: &[u8; 32], role: u8) -> blake3::Hash {
        let mut mac = blake3::Hasher::new_keyed(secret);
        mac.update(b"tau/share/2/locate")
            .update(&[role, self.kind])
            .update(&self.binding)
            .update(&self.nonce)
            .finalize()
    }

    // Only dialer-initiated bidirectional streams participate. Their
    // indices are unique within this exporter binding.
    fn request(&self, secret: &[u8; 32], method: u16, stream: u64) -> blake3::Hash {
        let mut mac = blake3::Hasher::new_keyed(secret);
        mac.update(b"tau/share/2/request")
            .update(&method.to_be_bytes())
            .update(&stream.to_be_bytes())
            .update(&[self.kind])
            .update(&self.binding)
            .update(&self.nonce)
            .finalize()
    }

    async fn answer(
        binding: [u8; 32],
        request: &[u8],
        catalog: Arc<Catalog>,
        broker: Arc<Broker>,
        tx: &mut iroh::endpoint::SendStream,
    ) -> Result<()> {
        let [hi, lo, body @ ..] = request else {
            return Err(());
        };
        let method = u16::from_be_bytes([*hi, *lo]);
        if !matches!(method, LOCATE | GET) {
            return tx.write_all(&[UNSUPPORTED]).await.map_err(|_| ());
        }
        if body.len() != 65 {
            return Err(());
        }
        let query = Self {
            binding,
            kind: body[0],
            nonce: body[1..33].try_into().map_err(|_| ())?,
        };
        if query.kind == sockets::KIND && method == LOCATE {
            return sockets::locate(&broker, query, &body[33..], tx).await;
        }
        if query.kind != blobs::KIND {
            return tx.write_all(&[UNSUPPORTED]).await.map_err(|_| ());
        }
        catalog.answer(query, method, &body[33..], tx).await
    }
}

struct Peer {
    address: EndpointAddr,
    cached: Mutex<Option<Arc<Link>>>,
}

pub(super) struct Fleet {
    endpoint: Endpoint,
    credentials: Arc<Credentials>,
    peers: Vec<Peer>,
}

impl Fleet {
    fn new(
        endpoint: Endpoint,
        credentials: Arc<Credentials>,
        addresses: impl Iterator<Item = EndpointAddr>,
    ) -> Self {
        let peers = addresses
            .map(|address| Peer {
                address,
                cached: Mutex::new(None),
            })
            .collect();
        Self {
            endpoint,
            credentials,
            peers,
        }
    }

    async fn connect(&self, peer: &Peer) -> std::result::Result<Arc<Link>, FetchError> {
        let mut cache = peer.cached.lock().await;
        if let Some(link) = cache
            .as_ref()
            .filter(|l| l.connection.close_reason().is_none() && l.is_valid())
        {
            return Ok(link.clone());
        }
        let c = self
            .endpoint
            .connect(peer.address.clone(), ALPN)
            .await
            .map_err(|_| FetchError::PeerConnection)?;
        let mut link =
            Link::pinned(c, &self.credentials, true).map_err(|()| FetchError::PeerAuth)?;
        link.authenticate(&self.credentials, true)
            .await
            .map_err(|()| FetchError::PeerAuth)?;
        let link = Arc::new(link);
        *cache = Some(link.clone());
        Ok(link)
    }

    async fn locate(
        self: &Arc<Self>,
        r: Reference,
    ) -> std::result::Result<Option<(Arc<Link>, Query)>, FetchError> {
        let mut pending = JoinSet::new();
        for index in 0..self.peers.len() {
            let fleet = self.clone();
            pending.spawn(timeout(LOOKUP, async move {
                let link = timeout(AUTH, fleet.connect(&fleet.peers[index]))
                    .await
                    .map_err(|_| FetchError::PeerConnectionTimeout)??;
                Ok(link.probe(r).await?.map(|q| (link, q)))
            }));
        }
        if pending.is_empty() {
            return Err(FetchError::NoPeers);
        }
        // Retain one failed peer's reason, but keep looking for a positive.
        let mut failure = None;
        while let Some(result) = pending.join_next().await {
            let error = match result {
                Ok(Ok(Ok(Some(link)))) => return Ok(Some(link)),
                Ok(Ok(Ok(None))) => continue,
                Ok(Ok(Err(error))) => error,
                Ok(Err(_)) => FetchError::Deadline,
                Err(_) => FetchError::TaskFailed,
            };
            failure.get_or_insert(error);
        }
        failure.map_or(Ok(None), Err)
    }
}

async fn admit(incoming: Incoming, c: Arc<Credentials>) -> Result<Link> {
    let connection = incoming.await.map_err(|_| ())?;
    let mut link = Link::pinned(connection, &c, false)?;
    link.authenticate(&c, false).await?;
    Ok(link)
}

#[derive(Clone)]
struct Server {
    catalog: Arc<Catalog>,
    broker: Arc<Broker>,
    calls: Arc<Semaphore>,
    live: Live,
}

impl Server {
    async fn dispatch(
        self,
        binding: [u8; 32],
        slots: Live,
        mut rx: iroh::endpoint::RecvStream,
        mut tx: iroh::endpoint::SendStream,
    ) {
        let mut head = [0; 2];
        if !matches!(timeout(AUTH, rx.read_exact(&mut head)).await, Ok(Ok(_))) {
            return;
        }
        let method = u16::from_be_bytes(head);
        if matches!(method, sockets::ATTACH | sockets::OPEN) {
            let Ok(_worker) = self.live.slots(method).try_acquire() else {
                return;
            };
            let Ok(_link) = slots.slots(method).try_acquire() else {
                return;
            };
            let _ = sockets::serve(self.broker, binding, method, rx, tx).await;
        } else {
            let Ok(_permit) = self.calls.try_acquire() else {
                // Drain the fixed request through FIN before replying: an
                // early STOP_SENDING can hide BUSY from the caller.
                if matches!(method, LOCATE | GET) {
                    let _ = timeout(AUTH, async {
                        let Ok(body) = rx.read_to_end(65).await else {
                            return;
                        };
                        if body.len() == 65
                            && (body[0] == blobs::KIND
                                || (method == LOCATE && body[0] == sockets::KIND))
                            && tx.write_all(&[BUSY]).await.is_ok()
                        {
                            let _ = tx.finish();
                        }
                    })
                    .await;
                }
                return;
            };
            let _ = timeout(super::TRANSFER, async {
                let Ok(rest) = rx.read_to_end(65).await else {
                    return;
                };
                let mut header = head.to_vec();
                header.extend(rest);
                if Query::answer(binding, &header, self.catalog, self.broker, &mut tx)
                    .await
                    .is_ok()
                {
                    let _ = tx.finish();
                }
            })
            .await;
        }
    }
}

async fn serve(link: Link, server: Server) {
    let mut calls = JoinSet::new();
    loop {
        tokio::select! {
            _ = calls.join_next(), if !calls.is_empty() => {},
            _ = link.connection.closed() => return,
            opened = link.connection.accept_bi(), if calls.len() < STREAMS as usize => {
                let Ok((tx, rx)) = opened else { return; };
                if !link.is_valid() {return;}
                calls.spawn(server.clone().dispatch(link.binding,link.live.clone(),rx,tx));
            }
        }
    }
}

async fn accept(
    endpoint: Endpoint,
    credentials: Arc<Credentials>,
    catalog: Arc<Catalog>,
    broker: Arc<Broker>,
) {
    let mut pending = JoinSet::new();
    let mut sessions = JoinSet::new();
    let server = Server {
        catalog,
        broker,
        calls: Arc::new(Semaphore::new(32)),
        live: Live::new(32),
    };
    loop {
        tokio::select! {
            _ = sessions.join_next(), if !sessions.is_empty() => {},
            Some(result) = pending.join_next(), if !pending.is_empty() => {
                if let Ok(Ok(Ok(link))) = result && sessions.len() < 32 {
                    sessions.spawn(serve(link,server.clone()));
                }
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { return; };
                if pending.len() >= 16 { incoming.ignore(); continue; }
                pending.spawn(timeout(AUTH, admit(incoming, credentials.clone())));
            }
        }
    }
}

async fn bind(identity: iroh::SecretKey) -> Result<Endpoint> {
    #[cfg(not(test))]
    let builder = Endpoint::builder(presets::N0);
    #[cfg(test)]
    let builder = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .map_err(|_| ())?
        .relay_mode(iroh::RelayMode::Disabled);
    // Cap in-flight data even before the remote authenticates.
    let transport = QuicTransportConfig::builder()
        .max_concurrent_uni_streams(0u32.into())
        .max_concurrent_bidi_streams(STREAMS.into())
        .datagram_receive_buffer_size(None)
        .stream_receive_window((256u32 * 1024).into())
        .receive_window((STREAMS * 256 * 1024).into())
        .send_window(1024 * 1024)
        .build();
    builder
        .transport_config(transport)
        .secret_key(identity)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .map_err(|_| ())
}

/// Never make local admission depend on network availability.
pub(super) async fn run(
    c: Arc<Credentials>,
    catalog: Arc<Catalog>,
    broker: Arc<Broker>,
    ready: watch::Sender<Option<Arc<Fleet>>>,
    mut inbound: watch::Receiver<bool>,
) {
    loop {
        if let Ok(endpoint) = bind(c.identity.clone()).await {
            #[cfg(not(test))]
            let peers = c.peers.iter().copied().map(EndpointAddr::from);
            #[cfg(test)]
            let peers = tests::addresses(&catalog.root, &endpoint, &c)
                .await
                .into_iter();
            ready.send_replace(Some(Arc::new(Fleet::new(
                endpoint.clone(),
                c.clone(),
                peers,
            ))));
            // Keep the outbound fleet through transitions, but drop the
            // entire inbound task tree when the last full lease closes.
            loop {
                let enabled = *inbound.borrow_and_update();
                tokio::select! {
                    biased;
                    changed = inbound.changed() => if changed.is_err() {return},
                    _ = accept(endpoint.clone(), c.clone(), catalog.clone(), broker.clone()), if enabled => break,
                    incoming = endpoint.accept(), if !enabled => match incoming {
                        Some(incoming) => incoming.refuse(),
                        None => break,
                    }
                }
            }
            ready.send_replace(None);
        }
        sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests;
