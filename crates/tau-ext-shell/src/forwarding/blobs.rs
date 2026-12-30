//! Project the shell's ordinary configured-extension Blob authority, without
//! exporting a session selector, UI discovery, or any other shell transfer.
use std::collections::HashMap;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use std::{fs, thread};

use tau_client::blob_socket::{Stream, Transfer};
use tau_client::{BlobClient, ClientError, ClientResult};
use tau_proto::{BlobError, BlobOp, BlobRequestId, BlobResult, BlobValue, SessionId};

use super::endpoint::{Endpoint, admit};
use crate::{Output, OutputInner};

/// Main loop owns endpoint lifetime and routes replies even after withdrawal.
#[derive(Default)]
pub(crate) struct Projection {
    /// Live socket and its private temporary directory.
    endpoint: Option<(Endpoint, PathBuf)>,
    /// Bounded correlation table shared with relay threads.
    router: Arc<Mutex<Router>>,
}

#[derive(Default)]
struct Router {
    /// Bound by SessionStarted, never by the local socket caller.
    session: Option<SessionId>,
    /// Only this generation may start new operations.
    generation: Option<Arc<()>>,
    /// Detached send and insertion share the same lock as result lookup.
    pending: HashMap<BlobRequestId, Pending>,
}

struct Pending {
    /// For orphaned Begin/Open replies, including delivery racing timeout.
    authority: Authority,
    /// One reply; dropped by a timed out worker.
    tx: mpsc::Sender<Reply>,
}

#[derive(Clone)]
struct Authority {
    /// Existing extension writer.
    client: BlobClient,
    /// Immutable session selected by the shell.
    session: SessionId,
}

struct Reply {
    /// Directed outcome only.
    result: Result<BlobValue, BlobError>,
    /// Follows an admitted handle from the input loop into its worker.
    grant: Option<Grant>,
}

struct Grant {
    /// Exact upstream authority used at admission.
    authority: Authority,
    /// Taken only on confirmed terminal success.
    transfer: Option<Transfer>,
}

impl Drop for Grant {
    fn drop(&mut self) {
        if let Some(transfer) = self.transfer.take() {
            let _ = self
                .authority
                .client
                .start_request(self.authority.session.clone(), transfer.release());
        }
    }
}

impl Projection {
    /// Make the accepted session available to this shell's workers.
    pub(crate) fn bind(&self, session: SessionId) {
        self.router.lock().expect("blob router").session = Some(session);
    }

    /// Preserve the listener across unrelated configuration changes.
    pub(crate) fn configure(
        &mut self,
        tx: &Output,
        enabled: bool,
    ) -> ClientResult<Option<PathBuf>> {
        if !enabled {
            self.stop();
            return Ok(None);
        }
        if let Some((_, root)) = &self.endpoint {
            return Ok(Some(root.join("blob")));
        }
        let client = match &tx.inner {
            OutputInner::Client(handle) => BlobClient::new(handle.clone()),
            #[cfg(test)]
            OutputInner::Channel(_) => return Err(ClientError::handler("no blob client")),
        };
        let error = |e: std::io::Error| ClientError::handler(e.to_string());
        let temp = super::private_directory().map_err(error)?;
        let path = temp.path().join("blob");
        let router = self.router.clone();
        let generation = Arc::new(());
        let active = generation.clone();
        let endpoint = Endpoint::listen(&path, "blob-listener", move |listener, stopped| {
            let live = admit(listener, stopped, 20, |socket| {
                let socket = Arc::new(socket);
                let live = Arc::downgrade(&socket);
                let client = client.clone();
                let router = router.clone();
                let generation = generation.clone();
                thread::Builder::new()
                    .name("blob-relay".into())
                    .spawn(move || {
                        serve(&socket, &router, &generation, client);
                    })
                    .ok()?;
                Some(live)
            });
            for socket in live {
                let _ = socket.shutdown(Shutdown::Both);
            }
        })
        .map_err(error)?;
        self.router.lock().expect("blob router").generation = Some(active);
        self.endpoint = Some((endpoint, temp.keep()));
        Ok(Some(path))
    }

    /// Stop admission and interrupt every live stream.
    pub(crate) fn stop(&mut self) {
        self.router.lock().expect("blob router").generation = None;
        if let Some((endpoint, root)) = self.endpoint.take() {
            drop(endpoint);
            let _ = fs::remove_dir(root);
        }
    }

    /// Return unrelated replies to the native shell transfer manager.
    pub(crate) fn route(&self, result: BlobResult) -> Option<BlobResult> {
        let pending = self
            .router
            .lock()
            .expect("blob router")
            .pending
            .remove(&result.request_id);
        let Some(Pending { authority, tx }) = pending else {
            return Some(result);
        };
        let grant = result
            .result
            .as_ref()
            .ok()
            .and_then(Transfer::granted)
            .map(|transfer| Grant {
                authority,
                transfer: Some(transfer),
            });
        let _ = tx.send(Reply {
            result: result.result,
            grant,
        });
        None
    }
}

impl Drop for Projection {
    fn drop(&mut self) {
        self.stop();
        self.router.lock().expect("blob router").pending.clear();
    }
}

impl Router {
    fn submit(
        &mut self,
        generation: &Arc<()>,
        client: &BlobClient,
        op: BlobOp,
    ) -> Result<mpsc::Receiver<Reply>, BlobError> {
        if !self
            .generation
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, generation))
        {
            return Err(BlobError::Unavailable);
        }
        if self.pending.len() >= 20 {
            return Err(BlobError::Busy);
        }
        let session = self.session.clone().ok_or(BlobError::Unavailable)?;
        let id = client
            .start_request(session.clone(), op)
            .map_err(|error| match error {
                // BlobClient checks the complete frame bound before admission,
                // so Overloaded here means the FIFO refused to enqueue the RPC.
                ClientError::Overloaded => BlobError::Busy,
                _ => BlobError::Unavailable,
            })?;
        let (tx, rx) = mpsc::channel();
        self.pending.insert(
            id,
            Pending {
                authority: Authority {
                    client: client.clone(),
                    session,
                },
                tx,
            },
        );
        Ok(rx)
    }
}

fn serve(socket: &UnixStream, router: &Mutex<Router>, generation: &Arc<()>, client: BlobClient) {
    let stream = Stream::new(socket);
    let mut grant: Option<Grant> = None;
    let deadline = Instant::now() + Duration::from_secs(120);
    while let Ok(op) = stream.request() {
        if Instant::now() >= deadline
            || matches!(op, BlobOp::List { .. })
            || Transfer::required(&op).as_ref() != grant.as_ref().and_then(|g| g.transfer.as_ref())
        {
            let _ = stream.reply(&Err(BlobError::Permission));
            return;
        }
        let pending = router
            .lock()
            .expect("blob router")
            .submit(generation, &client, op);
        let rx = match pending {
            Ok(rx) => rx,
            Err(error) => {
                // Busy preserves a live transfer just like upstream contention.
                if stream.reply(&Err(error)).is_err() || error != BlobError::Busy || grant.is_none()
                {
                    return;
                }
                continue;
            }
        };
        let Ok(reply) = rx.recv_timeout(tau_client::blob_socket::REPLY_TIMEOUT) else {
            return;
        };
        match &reply.result {
            Ok(BlobValue::Done | BlobValue::Descriptor(_)) => {
                if let Some(grant) = grant.as_mut() {
                    grant.transfer.take();
                }
                grant = None;
            }
            Ok(BlobValue::Upload { .. } | BlobValue::Opened { .. }) => grant = reply.grant,
            _ => {}
        }
        if stream.reply(&reply.result).is_err() || grant.is_none() {
            break;
        }
    }
}

#[cfg(test)]
mod tests;
