//! The election claim lives on stdin until process exit. Network binding
//! and all network work are subordinate to local control leases.
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rustix::io::Errno;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::runtime::Builder as RuntimeBuilder;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until, timeout};

use super::broker::Broker;
use super::{Credentials, lease, transport, validate_credentials};

/// Private executable entry. Requires the inherited lifetime claim.
#[doc(hidden)]
pub fn run_sharing_worker() -> io::Result<()> {
    rustix::process::setsid()?;
    let launch = std::env::var(lease::LAUNCH).map_err(|_| io::Error::other("missing launch"))?;
    let (root, runtime, limits, settings): (
        Vec<u8>,
        Vec<u8>,
        tau_proto::BlobLimits,
        tau_config::settings::Sharing,
    ) = serde_json::from_str(&launch)?;
    let root = PathBuf::from(OsString::from_vec(root));
    let runtime = PathBuf::from(OsString::from_vec(runtime));
    let claim = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let expected = fs::symlink_metadata(root.join(".sharing.lock"))?;
    let actual = claim.metadata()?;
    if !actual.is_file() || actual.dev() != expected.dev() || actual.ino() != expected.ino() {
        return Err(io::Error::other("invalid sharing claim"));
    }
    claim.try_lock()?;
    let credentials = Arc::new(validate_credentials(&settings)?);
    let _identity_claim =
        crate::runtime_dir::claim_sharing_identity(credentials.identity.public().as_bytes())?;
    let policy = lease::policy(&root, limits, &credentials);
    let path = lease::socket_path(&runtime, &root);
    let policy = lease::admission(&claim, &path, policy)?;
    if let Ok(meta) = path.symlink_metadata() {
        if !meta.file_type().is_socket() || meta.uid() != crate::runtime_dir::current_euid() {
            return Err(io::Error::other("unexpected sharing socket path"));
        }
        fs::remove_file(&path)?;
    }
    let rt = RuntimeBuilder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = rt.block_on(async {
        let listener = UnixListener::bind(&path)?;
        serve(
            async || listener.accept().await.map(|(stream, _)| stream),
            credentials,
            policy,
            transport::Catalog::new(root, limits.stored_bytes),
        )
        .await
    });
    rt.shutdown_background();
    let _ = fs::remove_file(path);
    result
}

enum Request {
    Socket([u8; 32], u8),
    Join(lease::Mode),
    Fetch([u8; 32], tau_proto::BlobKey),
}

async fn handshake(
    mut stream: UnixStream,
    policy: blake3::Hash,
) -> io::Result<(UnixStream, Request)> {
    lease::check_uid(&stream)?;
    let mut header = [0; lease::VERSION.len()];
    stream.read_exact(&mut header).await?;
    if header != lease::VERSION {
        return Err(io::Error::other("bad version"));
    }
    let op = stream.read_u8().await?;
    let mut key = [0; 32];
    stream.read_exact(&mut key).await?;
    let request = match op {
        super::broker::LISTEN..=super::broker::CLAIM => Request::Socket(key, op),
        op if op == lease::Mode::Full as u8 && policy == blake3::Hash::from_bytes(key) => {
            Request::Join(lease::Mode::Full)
        }
        op if op == lease::Mode::Fetch as u8 => {
            if policy != blake3::Hash::from_bytes(key) {
                // Distinct from an old worker's unknown-operation reply.
                stream.write_u8(2).await?;
                return Err(io::Error::other("incompatible lease"));
            }
            Request::Join(lease::Mode::Fetch)
        }
        1 => {
            let mut bytes = [0; 24];
            stream.read_exact(&mut bytes).await?;
            let invalid = || io::Error::other("invalid key");
            let blob =
                tau_proto::BlobKey::parse(std::str::from_utf8(&bytes).map_err(|_| invalid())?)
                    .map_err(|_| invalid())?;
            Request::Fetch(key, blob)
        }
        _ => {
            stream.write_u8(1).await?;
            return Err(io::Error::other("incompatible lease"));
        }
    };
    Ok((stream, request))
}

pub(super) async fn serve(
    mut accept: impl AsyncFnMut() -> io::Result<UnixStream>,
    credentials: Arc<Credentials>,
    policy: blake3::Hash,
    catalog: Arc<transport::Catalog>,
) -> io::Result<()> {
    let mut pending = JoinSet::new();
    let mut leases = JoinSet::new();
    let mut transfers = JoinSet::new();
    let mut controls = JoinSet::new();
    let mut opens = JoinSet::new();
    let mut claims = JoinSet::new();
    let broker = Arc::new(Broker::default());
    let mut active: HashMap<_, watch::Sender<()>> = HashMap::new();
    let mut full = HashSet::new();
    let (serve_peers, inbound) = watch::channel(false);
    let (network, ready) = watch::channel(None);
    let mut router = std::pin::pin!(transport::run(
        credentials,
        catalog.clone(),
        broker.clone(),
        network,
        inbound
    ));
    let startup = sleep(lease::START);
    tokio::pin!(startup);
    let mut retry_at = None;
    loop {
        tokio::select! {
            biased;
            closed = leases.join_next(), if !leases.is_empty() => {
                let id = closed.expect("lease task").map_err(io::Error::other)?;
                active.remove(&id);
                if full.remove(&id) && full.is_empty() { serve_peers.send_replace(false); }
                if active.is_empty() { return Ok(()); }
            }
            _ = &mut startup, if active.is_empty() => return Ok(()),
            _ = &mut router, if !active.is_empty() => return Err(io::Error::other("sharing network stopped")),
            _ = transfers.join_next(), if !transfers.is_empty() => {},
            _ = controls.join_next(), if !controls.is_empty() => {},
            _ = opens.join_next(), if !opens.is_empty() => {},
            _ = claims.join_next(), if !claims.is_empty() => {},
            Some(result) = pending.join_next(), if !pending.is_empty() => {
                let Ok(Ok(Ok((stream, request)))) = result else { continue; };
                match request {
                    Request::Socket(id, op) => {
                        // Controls can live indefinitely. An Open needs a
                        // separate short Claim callback even at capacity.
                        let jobs = match op {
                            super::broker::OPEN => &mut opens,
                            super::broker::CLAIM => &mut claims,
                            _ => &mut controls,
                        };
                        if !full.contains(&id) || jobs.len() >= 64 { continue; }
                        let Some(owner) = active.get(&id) else { continue; };
                        let mut revoked = owner.subscribe();
                        let fleet = ready.clone();
                        let broker = broker.clone();
                        jobs.spawn(async move {
                            tokio::select! {
                                biased;
                                _ = revoked.changed() => {},
                                _ = broker.job(stream, id, op, fleet) => {},
                            }
                        });
                    }
                    Request::Join(mode) => {
                        if leases.len() >= 1024 { continue; }
                        let id = rand::random::<[u8; 32]>();
                        let (cancel, _) = watch::channel(());
                        active.insert(id, cancel);
                        if mode == lease::Mode::Full && full.insert(id) && full.len() == 1 {
                            serve_peers.send_replace(true);
                        }
                        leases.spawn(hold(stream, id));
                    }
                    Request::Fetch(id, key) => {
                        if transfers.len() >= 64 { continue; }
                        let Some(owner) = active.get(&id) else { continue; };
                        let mut revoked = owner.subscribe();
                        let fleet = ready.clone();
                        let catalog=catalog.clone();
                        transfers.spawn(async move {
                            tokio::select! {
                                biased;
                                _ = revoked.changed() => {},
                                _ = timeout(super::TRANSFER,fetch(stream, fleet, catalog, key)) => {},
                            }
                        });
                    }
                }
            }
            incoming = async {
                if let Some(deadline) = retry_at {
                    sleep_until(deadline).await;
                }
                accept().await
            }, if pending.len() < 32 => {
                // Descriptor pressure must not tear down existing streams
                // or delay lease revocation. Only pause new accepts.
                let stream = match incoming {
                    Ok(stream) => stream,
                    Err(e) if matches!(Errno::from_io_error(&e), Some(Errno::MFILE | Errno::NFILE)) => {
                        retry_at = Some(Instant::now() + Duration::from_millis(100));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                retry_at = None;
                pending.spawn(timeout(Duration::from_secs(2), handshake(stream, policy)));
            }
        }
    }
}

async fn hold(mut stream: UnixStream, id: [u8; 32]) -> [u8; 32] {
    if matches!(
        timeout(Duration::from_secs(2), async {
            stream.write_u8(0).await?;
            stream.write_all(&id).await
        })
        .await,
        Ok(Ok(()))
    ) {
        let _ = stream.read_u8().await;
    }
    id
}

async fn fetch(
    mut stream: UnixStream,
    mut ready: watch::Receiver<Option<Arc<transport::Fleet>>>,
    catalog: Arc<transport::Catalog>,
    key: tau_proto::BlobKey,
) {
    let fleet = tokio::select! {
        _ = stream.read_u8() => return,
        result = ready.wait_for(Option::is_some) => {
            let Ok(fleet) = result else {return};
            fleet.clone().expect("ready fleet")
        }
    };
    let status = tokio::select! {
        _ = stream.read_u8() => return,
        result = catalog.fetch(fleet,key) => match result {
            Ok(true) => 0,
            Ok(false) => 1,
            Err(error) => error as u8,
        },
    };
    let _ = stream.write_u8(status).await;
}
