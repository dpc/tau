//! Local authority. No named-service discovery and no network fallback
//! on the responder path. Dropping a control future removes its entry
//! synchronously; consumers hold only revocable copies.
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;

use super::transport::{Control, Fleet, Remote};

pub(super) type Id = [u8; 32];
pub(super) const SETUP: Duration = Duration::from_secs(16);
pub(super) const LISTEN: u8 = 2;
pub(super) const ATTACH: u8 = 3;
pub(super) const OPEN: u8 = 4;
pub(super) const CLAIM: u8 = 5;

/// Never alias a lease-local handle with a network handle.
#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(super) enum Scope {
    Lease(Id),
    Link(Id),
}

/// Publisher notification queue. Closing its receiver revokes all routes.
pub(super) type Publisher = mpsc::Sender<Id>;
type Offers = Mutex<HashMap<(Id, Id), oneshot::Sender<UnixStream>>>;

#[derive(Clone)]
pub(super) struct Local {
    owner: Id,
    pub(super) publisher: Publisher,
}

#[derive(Clone)]
pub(super) enum Route {
    Local(Local),
    Remote(Remote),
}

#[derive(Clone)]
pub(super) struct Attachment {
    route: Route,
    revoked: watch::Receiver<()>,
}

#[derive(Default)]
pub(super) struct Broker {
    /// Random bearer → local publisher.
    publishers: Mutex<HashMap<Id, Local>>,
    /// Private handles bound to the caller's exact generation.
    attachments: Mutex<HashMap<(Scope, Id), Attachment>>,
    /// Single-use callbacks, removed even on setup cancellation.
    offers: Offers,
}

struct Entry<'a, K: Eq + std::hash::Hash, V>(&'a Mutex<HashMap<K, V>>, K);

impl<K: Eq + std::hash::Hash, V> Drop for Entry<'_, K, V> {
    fn drop(&mut self) {
        self.0.lock().expect("registry").remove(&self.1);
    }
}

fn register<K: Eq + std::hash::Hash + Copy, V>(
    map: &Mutex<HashMap<K, V>>,
    key: K,
    value: V,
) -> Entry<'_, K, V> {
    // All insertions use fresh 256-bit random keys.
    map.lock().expect("registry").insert(key, value);
    Entry(map, key)
}

impl Broker {
    /// Resolve a keyed proof against only live local publishers.
    pub(super) fn find(&self, matches: impl Fn(&Id) -> bool) -> Option<(Id, Local)> {
        self.publishers
            .lock()
            .expect("registry")
            .iter()
            .find(|(key, _)| matches(key))
            .map(|(k, v)| (*k, v.clone()))
    }

    /// Return a scoped opaque handle and its non-cloneable revocation guard.
    pub(super) fn attach(&self, scope: Scope, route: Route) -> (Id, impl Sized + '_) {
        let id = rand::random();
        let (cancel, revoked) = watch::channel(());
        let entry = register(
            &self.attachments,
            (scope, id),
            Attachment { route, revoked },
        );
        (id, (entry, cancel))
    }

    /// Check exact ownership again for every open.
    pub(super) fn attachment(&self, scope: Scope, id: Id) -> Option<Attachment> {
        self.attachments
            .lock()
            .expect("registry")
            .get(&(scope, id))
            .cloned()
    }

    async fn listen(&self, mut stream: UnixStream, owner: Id) -> io::Result<()> {
        let token = rand::random();
        let (publisher, mut queue) = mpsc::channel(16);
        let _entry = register(&self.publishers, token, Local { owner, publisher });
        stream.write_all(&token).await?;
        loop {
            tokio::select! {
                biased;
                _=stream.read_u8()=>return Ok(()),
                Some(id)=queue.recv()=>timeout(SETUP,stream.write_all(&id)).await??,
            }
        }
    }

    async fn resolve(
        &self,
        token: Id,
        mut ready: watch::Receiver<Option<Arc<Fleet>>>,
    ) -> io::Result<(Route, Option<Control>)> {
        let local = self
            .publishers
            .lock()
            .expect("registry")
            .get(&token)
            .cloned();
        if let Some(p) = local {
            return Ok((Route::Local(p), None));
        }
        let fleet = ready
            .wait_for(Option::is_some)
            .await
            .map_err(|_| io::Error::other("offline"))?
            .clone()
            .expect("ready fleet");
        fleet
            .attach(token)
            .await
            .map(|(r, c)| (Route::Remote(r), Some(c)))
    }

    /// Handle one private IPC job under its lease cancellation guard.
    pub(super) async fn job(
        &self,
        mut stream: UnixStream,
        owner: Id,
        op: u8,
        ready: watch::Receiver<Option<Arc<Fleet>>>,
    ) -> io::Result<()> {
        if op == LISTEN {
            return self.listen(stream, owner).await;
        }
        let mut id = [0; 32];
        timeout(SETUP, stream.read_exact(&mut id)).await??;
        match op {
            CLAIM => {
                if let Some(reply) = self.offers.lock().expect("registry").remove(&(owner, id)) {
                    let _ = reply.send(stream);
                }
            }
            ATTACH => {
                let (route, control) = tokio::select! {
                    _=stream.read_u8()=>return Ok(()),
                    result=timeout(SETUP,self.resolve(id,ready))=>result??,
                };
                let (handle, _guard) = self.attach(Scope::Lease(owner), route.clone());
                stream.write_all(&handle).await?;
                tokio::select! {
                    _=stream.read_u8()=>{},
                    _=route.closed(control)=>{},
                }
            }
            OPEN => {
                if let Some(a) = self.attachment(Scope::Lease(owner), id) {
                    let (rx, tx) = stream.into_split();
                    a.bridge(self, rx, tx).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl Route {
    async fn closed(self, control: Option<Control>) {
        match self {
            Self::Local(p) => p.publisher.closed().await,
            Self::Remote(_) => control.expect("remote control").closed().await,
        }
    }
}

impl Attachment {
    /// Exactly one publisher claim or WAN Open. No retry after an
    /// ambiguous outcome. Control cancellation interrupts both pumps.
    pub(super) async fn bridge(
        mut self,
        broker: &Broker,
        mut rx: impl AsyncRead + Unpin,
        mut tx: impl AsyncWrite + Unpin,
    ) -> io::Result<()> {
        let work = async {
            match self.route {
                Route::Local(local) => {
                    let claim = async {
                        let id = rand::random();
                        let (send, receive) = oneshot::channel();
                        let _entry = register(&broker.offers, (local.owner, id), send);
                        local
                            .publisher
                            .try_send(id)
                            .map_err(|_| io::Error::other("busy"))?;
                        let mut stream = receive.await.map_err(io::Error::other)?;
                        stream.write_u8(0).await?;
                        if stream.read_u8().await? != 0 {
                            return Err(io::Error::other("rejected"));
                        }
                        Ok(stream.into_split())
                    };
                    let (reader, writer) = setup(&mut rx, claim).await?;
                    relay(rx, &mut tx, reader, writer).await
                }
                Route::Remote(remote) => {
                    let (reader, writer, _permit) = setup(&mut rx, remote.open()).await?;
                    relay(rx, &mut tx, reader, writer).await
                }
            }
        };
        tokio::select! {
            biased;
            _=self.revoked.changed()=>Ok(()),
            result=work=>result,
        }
    }
}

async fn setup<T>(
    rx: &mut (impl AsyncRead + Unpin),
    work: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    tokio::select! {
        biased;
        _=rx.read_u8()=>Err(io::Error::other("cancelled")),
        result=timeout(SETUP,work)=>result?,
    }
}

// FIN is an end-to-end frame. The first transport EOF, including
// dropped QUIC send halves, tears down BOTH pumps. Endpoints keep both
// directions open until both FINs, or drop the stream to reset.
async fn relay(
    mut a: impl AsyncRead + Unpin,
    b: &mut (impl AsyncWrite + Unpin),
    mut c: impl AsyncRead + Unpin,
    mut d: impl AsyncWrite + Unpin,
) -> io::Result<()> {
    timeout(SETUP, b.write_u8(0)).await??;
    tokio::select! {
        r = pump(&mut a,&mut d) => r?,
        r = pump(&mut c,b) => r?,
    };
    Ok(())
}

// A cancelled opener can have EOF queued behind a full outbound buffer.
// Limit continuous write blockage, not idle time or total stream lifetime.
async fn pump(
    from: &mut (impl AsyncRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
) -> io::Result<()> {
    let mut buf = vec![0; 8192];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        timeout(Duration::from_secs(60), to.write_all(&buf[..n])).await??;
    }
}
