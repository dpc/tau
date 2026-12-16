//! Socket Locate and Attach prove the bearer independently. Open carries
//! only a private random handle valid on this link while Attach is live.
use std::io;

use iroh::endpoint::{RecvStream, SendStream};
use tokio::sync::OwnedSemaphorePermit;

use super::*;
use crate::sharing::broker::{Id, Route, Scope};

pub(super) const KIND: u8 = 2;
pub(super) const ATTACH: u16 = 3;
pub(super) const OPEN: u16 = 4;

fn reference(token: &Id) -> Reference {
    Reference {
        kind: KIND,
        secret: blake3::derive_key("tau/share/1/socket", token),
    }
}

fn unavailable<T>(_: T) -> io::Error {
    io::Error::other("socket unavailable")
}

/// Clones authorize opens but cannot keep the control stream alive.
#[derive(Clone)]
pub(in crate::sharing) struct Remote {
    link: Arc<Link>,
    handle: Id,
}

/// Owned only by the IPC attachment job.
pub(in crate::sharing) struct Control {
    _permit: OwnedSemaphorePermit,
    _tx: SendStream,
    rx: RecvStream,
}

impl Control {
    pub(in crate::sharing) async fn closed(mut self) {
        let _ = self.rx.read(&mut [0]).await;
    }
}

impl Fleet {
    pub(in crate::sharing) async fn attach(
        self: &Arc<Self>,
        token: Id,
    ) -> io::Result<(Remote, Control)> {
        let r = reference(&token);
        let (link, query) = self
            .locate(r)
            .await
            .map_err(unavailable)?
            .ok_or_else(|| unavailable(()))?;
        let permit = link
            .live
            .controls
            .clone()
            .try_acquire_owned()
            .map_err(unavailable)?;
        let (mut tx, mut rx) = link.connection.open_bi().await.map_err(unavailable)?;
        let mut header = ATTACH.to_be_bytes().to_vec();
        header.push(KIND);
        header.extend(query.nonce);
        header.extend(query.request(&r.secret, ATTACH, tx.id().index()).as_bytes());
        tx.write_all(&header).await.map_err(unavailable)?;
        let mut reply = [0; 33];
        rx.read_exact(&mut reply).await.map_err(unavailable)?;
        if reply[0] != HAVE {
            return Err(unavailable(()));
        }
        Ok((
            Remote {
                link,
                handle: reply[1..].try_into().map_err(unavailable)?,
            },
            Control {
                _tx: tx,
                rx,
                _permit: permit,
            },
        ))
    }
}

impl Remote {
    pub(in crate::sharing) async fn open(
        &self,
    ) -> io::Result<(RecvStream, SendStream, OwnedSemaphorePermit)> {
        let permit = self
            .link
            .live
            .opens
            .clone()
            .try_acquire_owned()
            .map_err(unavailable)?;
        let (mut tx, mut rx) = self.link.connection.open_bi().await.map_err(unavailable)?;
        let mut header = OPEN.to_be_bytes().to_vec();
        header.extend(self.handle);
        tx.write_all(&header).await.map_err(unavailable)?;
        let mut status = [0];
        rx.read_exact(&mut status).await.map_err(unavailable)?;
        if status != [0] {
            return Err(unavailable(()));
        }
        Ok((rx, tx, permit))
    }
}

pub(super) async fn locate(
    broker: &Broker,
    q: Query,
    proof: &[u8],
    tx: &mut SendStream,
) -> Result<()> {
    let matched = broker.find(|id| verify(q.tag(&reference(id).secret, 0), proof).is_ok());
    let reply = if let Some((id, _)) = matched {
        let mut reply = vec![HAVE];
        reply.extend(q.tag(&reference(&id).secret, 1).as_bytes());
        reply
    } else {
        vec![MISS]
    };
    tx.write_all(&reply).await.map_err(|_| ())
}

pub(super) async fn serve(
    broker: Arc<Broker>,
    binding: Id,
    method: u16,
    mut rx: RecvStream,
    mut tx: SendStream,
) -> Result<()> {
    let scope = Scope::Link(binding);
    if method == OPEN {
        let mut id = [0; 32];
        timeout(AUTH, rx.read_exact(&mut id))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        let a = broker.attachment(scope, id).ok_or(())?;
        return a.bridge(&broker, rx, tx).await.map_err(|_| ());
    }
    let mut body = [0; 65];
    timeout(AUTH, rx.read_exact(&mut body))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    if body[0] != KIND {
        return Err(());
    }
    let query = Query {
        binding,
        kind: KIND,
        nonce: body[1..33].try_into().map_err(|_| ())?,
    };
    let (_, local) = broker
        .find(|id| {
            let expected = query.request(&reference(id).secret, ATTACH, tx.id().index());
            verify(expected, &body[33..]).is_ok()
        })
        .ok_or(())?;
    let publisher = local.publisher.clone();
    let (id, _guard) = broker.attach(scope, Route::Local(local));
    let mut reply = vec![HAVE];
    reply.extend(id);
    timeout(AUTH, tx.write_all(&reply))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    let mut byte = [0];
    tokio::select! {
        _=publisher.closed()=>{},
        _=rx.read(&mut byte)=>{},
    }
    Ok(())
}
