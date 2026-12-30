//! Cooperative same-UID IPC. Startup waits only for local admission;
//! the monitor owns recovery, independently of the harness loop.
use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::Duration;
use std::{io, thread};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::runtime::{Builder as RuntimeBuilder, Handle};
use tokio::sync::{oneshot, watch};
use tokio::time::{sleep, timeout};

use super::{Credentials, Plan};
use crate::runtime_dir;

pub(super) const LAUNCH: &str = "TAU_PRIVATE_SHARING_LAUNCH";
pub(super) const START: Duration = Duration::from_secs(5);
pub(super) const VERSION: &[u8] = b"tau/share/local/3";

/// Drop to withdraw this harness's authority, including during recovery.
pub(crate) struct Lease {
    /// Harness-local grants, independent of worker membership.
    pub(crate) publishers: std::collections::BTreeSet<tau_proto::ExtensionName>,
    /// Exact configured instances allowed to attach.
    pub(crate) connectors: std::collections::BTreeSet<tau_proto::ExtensionName>,
    _stop: oneshot::Sender<()>,
    pub(crate) runtime: Handle,
    // Each new control link gets an independent, unguessable generation.
    pub(crate) generation: watch::Receiver<Option<[u8; 32]>>,
    pub(crate) socket: PathBuf,
}

impl Lease {
    pub(super) fn fetch_once(&self, key: &tau_proto::BlobKey) -> io::Result<()> {
        let alive = AtomicBool::new(true);
        match self
            .runtime
            .block_on(self.client().fetch_detailed(key, &alive))
        {
            Ok(true) => Ok(()),
            Ok(false) => Err(io::Error::other(tau_proto::BlobError::NotFound)),
            Err(error) => Err(io::Error::other(error)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Mode {
    Full = 0,
    Fetch = 6,
}

struct Monitor {
    mode: Mode,
    root: PathBuf,
    socket: PathBuf,
    launch: String,
    policy: blake3::Hash,
}

pub(super) fn socket_path(runtime: &Path, root: &Path) -> PathBuf {
    let id = blake3::hash(root.as_os_str().as_encoded_bytes()).to_hex();
    runtime.join(format!("share-{}", &id[..24]))
}

// Publish the expected address by digest, not a redirectable path. The
// session runtime mask must also cover the worker. Bind each Join MAC to
// the current incarnation so a stale lock snapshot cannot admit a lease.
fn publish_claim(file: &File, socket: &Path) -> io::Result<()> {
    let mut record = [0; 64];
    record[32..].copy_from_slice(&rand::random::<[u8; 32]>());
    record[..32].copy_from_slice(blake3::hash(socket.as_os_str().as_encoded_bytes()).as_bytes());
    file.write_all_at(&record, 0)
}

pub(super) fn admission(
    file: &File,
    socket: &Path,
    policy: blake3::Hash,
) -> io::Result<blake3::Hash> {
    let mut record = [0; 64];
    file.read_exact_at(&mut record, 0)?;
    if record[..32] != *blake3::hash(socket.as_os_str().as_encoded_bytes()).as_bytes() {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "sharing worker uses a different harness runtime directory",
        ));
    }
    Ok(blake3::keyed_hash(policy.as_bytes(), &record))
}

pub(super) fn policy(
    root: &Path,
    limits: tau_proto::BlobLimits,
    credentials: &Credentials,
) -> blake3::Hash {
    let mut h = blake3::Hasher::new_keyed(&credentials.group);
    h.update(VERSION);
    h.update(credentials.identity.public().as_bytes());
    h.update(credentials.ca_root.as_bytes());
    h.update(blake3::hash(&credentials.certificate).as_bytes());
    h.update(&limits.stored_bytes.get().to_be_bytes());
    h.update(&limits.expanded_bytes.get().to_be_bytes());
    h.update(blake3::hash(root.as_os_str().as_encoded_bytes()).as_bytes());
    for id in &credentials.peers {
        h.update(id.as_bytes());
    }
    h.finalize()
}

impl Plan {
    pub(crate) fn join(self, root: &Path, limits: tau_proto::BlobLimits) -> io::Result<Lease> {
        self.start(root, &runtime_dir::prepare_harnesses_dir()?, limits)
    }

    pub(super) fn start(
        self,
        root: &Path,
        runtime: &Path,
        limits: tau_proto::BlobLimits,
    ) -> io::Result<Lease> {
        self.start_for(root, runtime, limits, Mode::Full)
    }

    pub(super) fn start_for(
        self,
        root: &Path,
        runtime: &Path,
        limits: tau_proto::BlobLimits,
        mode: Mode,
    ) -> io::Result<Lease> {
        let root = root.canonicalize()?;
        let socket = socket_path(runtime, &root);
        runtime_dir::validate_socket_path(&socket)?;
        let s = self.settings;
        // Only public settings and credential paths cross exec. The worker
        // reopens credentials; a rotated snapshot cannot admit this lease.
        // Use native bytes for the paths that determine local admission.
        let launch = serde_json::to_string(&(
            root.as_os_str().as_bytes(),
            runtime.as_os_str().as_bytes(),
            limits,
            serde_json::json!({
                "ca_root":s.ca_root,"certificate_file":s.certificate_file,
                "identity_file":s.identity_file,"group_key_file":s.group_key_file,"members":s.members
            }),
        ))?;
        let monitor = Monitor {
            mode,
            policy: policy(&root, limits, &self.credentials),
            root,
            socket: socket.clone(),
            launch,
        };
        let (stop, mut done) = oneshot::channel();
        let (publish, generation) = watch::channel(None);
        let (started, ready) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("tau-sharing".into())
            .spawn(move || {
                let Ok(rt) = RuntimeBuilder::new_current_thread().enable_all().build() else {
                    return;
                };
                rt.block_on(async {
                    tokio::select! {
                        biased;
                        _ = &mut done => {},
                        _ = monitor.run(started, publish) => {},
                    }
                });
            })?;
        let runtime = ready
            .recv_timeout(START + Duration::from_secs(1))
            .map_err(|_| io::Error::other("sharing monitor failed"))??;
        Ok(Lease {
            publishers: s.socket_publish,
            connectors: s.socket_connect,
            _stop: stop,
            runtime,
            generation,
            socket,
        })
    }
}

impl Monitor {
    async fn run(
        &self,
        started: mpsc::SyncSender<io::Result<Handle>>,
        publish: watch::Sender<Option<[u8; 32]>>,
    ) {
        let mut first = Some(started);
        let mut pause = Duration::from_millis(100);
        loop {
            let mut conflict = None;
            match timeout(START, self.acquire(&mut conflict)).await.unwrap_or_else(|_| {
                if let Some(error)=conflict{return Err(error)}
                Err(io::Error::other(
                    "sharing worker startup timed out; check identity, root and runtime directory",
                ))
            }) {
                Ok((mut stream, id)) => {
                    publish.send_replace(Some(id));
                    if let Some(signal) = first.take() {
                        let _ = signal.send(Ok(Handle::current()));
                    }
                    // No application traffic shares this control stream.
                    let _ = stream.read_u8().await;
                    publish.send_replace(None);
                    if self.mode == Mode::Fetch {
                        // Keep the runtime driving the outstanding client
                        // until its owner drops the lease; never re-elect.
                        return std::future::pending().await;
                    }
                    pause = Duration::from_millis(100);
                }
                Err(e) => {
                    if let Some(signal) = first.take() {
                        let _ = signal.send(Err(e));
                        return;
                    }
                }
            }
            sleep(pause).await;
            pause = (pause * 2).min(START);
        }
    }

    async fn acquire(
        &self,
        conflict: &mut Option<io::Error>,
    ) -> io::Result<(UnixStream, [u8; 32])> {
        let mut spawned = false;
        let path = self.root.join(".sharing.lock");
        loop {
            let claim = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)?;
            runtime_dir::validate_claim_file(&claim, &path)?;
            *conflict = None;
            match claim.try_lock() {
                Ok(()) => {
                    if spawned {
                        return Err(io::Error::other("sharing worker exited before admission"));
                    }
                    publish_claim(&claim, &self.socket)?;
                    self.spawn(claim)?;
                    spawned = true;
                }
                Err(TryLockError::WouldBlock) => {
                    // Last-lease teardown can race a pending local admission.
                    // Retry the election on EOF/reset, never a policy conflict.
                    let Ok(stream) = UnixStream::connect(&self.socket).await else {
                        // The old record can survive a crash. Until a bind
                        // succeeds, it can only inform timeout diagnostics.
                        *conflict = admission(&claim, &self.socket, self.policy)
                            .err()
                            .filter(|e| e.kind() == io::ErrorKind::AddrInUse);
                        sleep(Duration::from_millis(25)).await;
                        continue;
                    };
                    check_uid(&stream)?;
                    // Publication precedes bind. Never present a MAC based
                    // on metadata observed before connecting to this worker.
                    let key = admission(&claim, &self.socket, self.policy)?;
                    match self.join(stream, key, spawned, &claim).await {
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::UnexpectedEof
                                    | io::ErrorKind::ConnectionReset
                                    | io::ErrorKind::BrokenPipe
                                    | io::ErrorKind::NotFound
                                    | io::ErrorKind::ConnectionRefused
                            ) => {}
                        other => return other,
                    }
                }
                Err(TryLockError::Error(e)) => return Err(e),
            }
            sleep(Duration::from_millis(25)).await;
        }
    }

    async fn join(
        &self,
        mut stream: UnixStream,
        key: blake3::Hash,
        spawned: bool,
        claim: &File,
    ) -> io::Result<(UnixStream, [u8; 32])> {
        async fn request(stream: &mut UnixStream, mode: Mode, key: blake3::Hash) -> io::Result<u8> {
            stream.write_all(VERSION).await?;
            stream.write_u8(mode as u8).await?;
            stream.write_all(key.as_bytes()).await?;
            stream.read_u8().await
        }
        let mut status = request(&mut stream, self.mode, key).await?;
        if self.mode == Mode::Fetch && !spawned && status == 1 {
            // Legacy local/3 rejects unknown ops with 1. Only extend an
            // existing worker: reuse the original incarnation-bound MAC.
            stream = UnixStream::connect(&self.socket).await?;
            check_uid(&stream)?;
            // A replacement worker must first see a fetch-only join.
            if admission(claim, &self.socket, self.policy)? != key {
                return Err(io::ErrorKind::ConnectionReset.into());
            }
            status = request(&mut stream, Mode::Full, key).await?;
        }
        if status != 0 {
            return Err(io::Error::other("incompatible sharing worker policy"));
        }
        let mut id = [0; 32];
        stream.read_exact(&mut id).await?;
        Ok((stream, id))
    }

    fn spawn(&self, claim: File) -> io::Result<()> {
        let mut command = Command::new(std::env::current_exe()?);
        #[cfg(not(test))]
        command.env_clear().arg("__tau-sharing-worker");
        #[cfg(test)]
        command
            .args(["--exact", "sharing::tests::sharing_child"])
            .env(
                "TAU_TEST_IDENTITY_ROOT",
                self.root.parent().expect("test root").join("claims"),
            );
        // stdin transfers the same locked open file description atomically
        // through exec. No pipes to the parent and no session stdio.
        let mut child = command
            .env(LAUNCH, &self.launch)
            .current_dir("/")
            .stdin(Stdio::from(claim))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        thread::Builder::new()
            .name("tau-sharing-reap".into())
            .spawn(move || {
                let _ = child.wait();
            })?;
        Ok(())
    }
}

pub(super) fn check_uid(stream: &UnixStream) -> io::Result<()> {
    if stream.peer_cred()?.uid() != runtime_dir::current_euid() {
        return Err(io::Error::other("unexpected sharing peer uid"));
    }
    Ok(())
}
