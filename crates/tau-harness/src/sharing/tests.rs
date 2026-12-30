use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::mpsc;
use std::time::Duration;

use tau_config::settings::{HarnessSettings, Sharing, standard_state_dir};
use tokio::net::UnixListener;

use super::*;
use crate::blob_worker::BlobWorker;

fn install(path: &Path, bytes: &str) -> io::Result<()> {
    fs::write(path, bytes)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o400))?;
    Ok(())
}

fn ca() -> SecretKey {
    SecretKey::from_bytes(&[77; 32])
}

fn certify(root: &Path, id: EndpointId, name: &str) -> io::Result<()> {
    let cert = iroh_ca_dpc::issue(&ca(), id, name, 0, u64::MAX).expect("issue");
    let hex: String = cert.iter().map(|b| format!("{b:02x}")).collect();
    fs::write(root.join("cert"), format!("{hex}\n"))
}

// RFC 8032 test 1.
const SEED: &str = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
const PUBLIC: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";

#[test]
fn sharing_checks_opened_agenix_target_and_exact_encoding() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let key = temp.path().join("identity");
    let link = temp.path().join("current");
    symlink(&key, &link)?;
    assert!(sharing_public_id(&link).is_err());
    assert!(sharing_public_id(temp.path()).is_err());
    for bad in [
        SEED.to_uppercase(),
        format!("{SEED}\n\n"),
        format!("{SEED}\r\n"),
        SEED[..63].into(),
        "g".repeat(64),
    ] {
        install(&key, &bad)?;
        let err = sharing_public_id(&link)
            .expect_err("invalid encoding")
            .to_string();
        assert!(!err.contains(&bad));
        fs::remove_file(&key)?;
    }
    install(&key, &format!("{SEED}\n"))?;
    assert_eq!(sharing_public_id(&link)?, PUBLIC);
    fs::set_permissions(&key, fs::Permissions::from_mode(0o440))?;
    assert!(sharing_public_id(&link).is_err());
    Ok(())
}

#[test]
fn sharing_only_reads_credentials_for_standard_local_persistent_root() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = standard_state_dir().expect("state root");
    let mut startup = HarnessSettings::built_in().startup;
    assert!(validate_startup(&startup, &root, false)?.is_none());
    let identity = temp.path().join("identity");
    let group = temp.path().join("group");
    let peer = SecretKey::from_bytes(&[1; 32]).public().to_string();
    startup.sharing = Some(Sharing {
        socket_publish: Default::default(),
        socket_connect: Default::default(),
        ca_root: ca().public().to_string(),
        certificate_file: temp.path().join("cert"),
        identity_file: identity.clone(),
        group_key_file: group.clone(),
        members: [peer, PUBLIC.to_owned()].into(),
    });
    assert!(validate_startup(&startup, temp.path(), false)?.is_none());
    assert!(validate_startup(&startup, &root, true)?.is_none());
    startup.use_forwarded_blobs = true;
    assert!(validate_startup(&startup, &root, false)?.is_none());
    startup.use_forwarded_blobs = false;
    let check = |startup: &HarnessStartup| validate_startup(startup, &root, false);
    assert!(check(&startup).is_err());
    install(&identity, SEED)?;
    assert!(check(&startup).is_err());
    install(&group, SEED)?;
    assert!(check(&startup).is_err());
    fs::remove_file(&group)?;
    install(&group, &"42".repeat(32))?;
    assert!(check(&startup).is_err());
    certify(
        temp.path(),
        SecretKey::from_bytes(&[1; 32]).public(),
        "peer",
    )?;
    assert!(check(&startup).is_err());
    certify(temp.path(), PUBLIC.parse().expect("id"), "local")?;
    check(&startup)?;
    let members = &mut startup.sharing.as_mut().expect("configured").members;
    members.remove(PUBLIC);
    members.insert(SecretKey::from_bytes(&[2; 32]).public().to_string());
    assert!(check(&startup).is_err());
    startup.sharing.as_mut().expect("configured").members = [PUBLIC.into(), "00".repeat(32)].into();
    assert!(check(&startup).is_err());
    Ok(())
}

fn plan(root: &Path, own: u8) -> io::Result<Plan> {
    let settings = Sharing {
        socket_publish: Default::default(),
        socket_connect: Default::default(),
        ca_root: ca().public().to_string(),
        certificate_file: root.join("cert"),
        identity_file: root.join("id"),
        group_key_file: root.join("group"),
        members: [own, 3 - own]
            .map(|n| SecretKey::from_bytes(&[n; 32]).public().to_string())
            .into(),
    };
    Ok(Plan {
        credentials: validate_credentials(&settings)?,
        settings,
    })
}

#[test]
fn sharing_child() -> io::Result<()> {
    if std::env::var_os(lease::LAUNCH).is_some() {
        run_sharing_worker()?;
    }
    Ok(())
}

#[test]
fn sharing_worker_admits_canonical_native_paths() -> io::Result<()> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let tmp = tempfile::tempdir_in("/tmp")?;
    let state = tmp.path().join(OsStr::from_bytes(b"state-\xff"));
    let runtime = tmp.path().join(OsStr::from_bytes(b"run-\xfe"));
    let alias = tmp.path().join("alias");
    fs::create_dir(&state)?;
    fs::create_dir(&runtime)?;
    symlink(&state, &alias)?;
    certify(tmp.path(), SecretKey::from_bytes(&[1; 32]).public(), "host")?;
    install(&tmp.path().join("id"), &"01".repeat(32))?;
    install(&tmp.path().join("group"), &"42".repeat(32))?;

    let join = |root| plan(tmp.path(), 1)?.start(root, &runtime, Default::default());
    let through_alias = join(&alias)?;
    let direct = join(&state)?;
    assert_eq!(through_alias.socket, direct.socket);
    assert_eq!(direct.socket.parent(), Some(runtime.as_path()));
    assert!(direct.socket.exists());
    assert!(through_alias.generation.borrow().is_some());
    assert!(direct.generation.borrow().is_some());
    Ok(())
}

#[test]
fn sharing_first_parent() -> io::Result<()> {
    let Some(root) = std::env::var_os("TAU_TEST_FIRST_PARENT") else {
        return Ok(());
    };
    let root = Path::new(&root);
    let _lease = plan(root, 1)?.start(root, root, Default::default())?;
    fs::write(root.join("ready"), [])?;
    std::thread::sleep(Duration::from_secs(20));
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn eventually(mut check: impl FnMut() -> bool) {
    use std::time::Instant;

    let deadline = Instant::now() + Duration::from_secs(8);
    while !check() {
        assert!(Instant::now() < deadline, "sharing transition timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn sharing_election_lease_loss_and_recovery() -> io::Result<()> {
    use std::os::unix::net::UnixStream;
    use std::process::Command;

    use rustix::process::{Pid, Signal, kill_process};
    use tokio::net::UnixStream as AsyncUnixStream;
    use tokio::runtime::Builder as RuntimeBuilder;
    let tmp = tempfile::tempdir_in("/tmp")?;
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    for (n, root) in [(1, &a), (2, &b)] {
        fs::create_dir(root)?;
        certify(root, SecretKey::from_bytes(&[n; 32]).public(), "host")?;
        install(&root.join("id"), &format!("{n:02x}").repeat(32))?;
        install(&root.join("group"), &"42".repeat(32))?;
    }
    let mut first = Command::new(std::env::current_exe()?)
        .args(["--exact", "sharing::tests::sharing_first_parent"])
        .env("TAU_TEST_FIRST_PARENT", &a)
        .spawn()?;
    eventually(|| a.join("ready").exists());
    let second = plan(&a, 1)?.start(&a, &a, Default::default())?;
    let original = second.generation.borrow().expect("lease");
    let socket = second.socket.clone();
    let pid = || -> io::Result<Pid> {
        let stream = UnixStream::connect(&socket)?;
        let stream = RuntimeBuilder::new_current_thread()
            .enable_io()
            .build()?
            .block_on(async {
                stream.set_nonblocking(true)?;
                AsyncUnixStream::from_std(stream)
            })?;
        Ok(Pid::from_raw(stream.peer_cred()?.pid().expect("linux pid")).expect("worker pid"))
    };
    let old = pid()?;
    first.kill()?;
    first.wait()?;
    let third = plan(&a, 1)?.start(&a, &a, Default::default())?;
    assert_eq!(pid()?, old);
    let id = SecretKey::from_bytes(&[1; 32]).public();
    certify(&a, id, "reissued")?;
    assert!(plan(&a, 1)?.start(&a, &a, Default::default()).is_err());
    certify(&a, id, "host")?;
    let limits = tau_proto::BlobLimits {
        stored_bytes: tau_proto::BlobSize::new(1024).expect("small"),
        ..Default::default()
    };
    assert!(plan(&a, 1)?.start(&a, &a, limits).is_err());
    let conflict = plan(&a, 1)?
        .start(&a, &b, Default::default())
        .err()
        .expect("different runtime");
    assert_eq!(conflict.kind(), io::ErrorKind::AddrInUse);

    // A new standard root and a fresh agenix generation must not start a
    // second endpoint with the same identity, even at a different runtime.
    let clone = tmp.path().join("clone");
    fs::create_dir(&clone)?;
    fs::copy(a.join("cert"), clone.join("cert"))?;
    fs::copy(a.join("group"), clone.join("group"))?;
    fs::hard_link(a.join("id"), clone.join("id"))?;
    assert!(
        plan(&clone, 1)?
            .start(&clone, &b, Default::default())
            .is_err()
    );
    fs::remove_file(clone.join("id"))?;
    fs::copy(a.join("id"), clone.join("id"))?;
    assert!(
        plan(&clone, 1)?
            .start(&clone, &b, Default::default())
            .is_err()
    );

    let (one, two) = std::thread::scope(|s| {
        let join = || plan(&b, 2)?.start(&b, &a, Default::default());
        let x = s.spawn(join);
        (join(), x.join().expect("concurrent startup"))
    });
    let (one, two) = (one?, two?);
    assert_eq!(one.socket, two.socket);
    assert_ne!(*one.generation.borrow(), *two.generation.borrow());
    kill_process(old, Signal::Kill)?;
    eventually(|| second.generation.borrow().is_some_and(|id| id != original));
    assert_ne!(pid()?, old);
    // A late data request cannot borrow a successor control lease.
    {
        use std::io::Write;
        let mut late = UnixStream::connect(&socket)?;
        late.set_read_timeout(Some(Duration::from_secs(2)))?;
        late.write_all(lease::VERSION)?;
        late.write_all(&[1])?;
        late.write_all(&original)?;
        late.write_all(b"0123456789abcdef01234567")?;
        assert_eq!(late.read(&mut [0])?, 0);
    }
    drop((second, third));
    eventually(|| !socket.exists());
    let other = one.socket.clone();
    assert!(other.exists());
    drop((one, two));
    eventually(|| !other.exists());
    Ok(())
}

/// Start two real, network-isolated worker subprocesses under sibling roots.
#[cfg(target_os = "linux")]
pub(crate) fn loopback_pair(a: &Path, b: &Path) -> io::Result<(Lease, Lease)> {
    fs::write(a.parent().expect("test root").join("exchange"), [])?;
    let keys = [
        SecretKey::from_bytes(&rand::random()),
        SecretKey::from_bytes(&rand::random()),
    ];
    let launch = |root: &Path, index: usize| -> io::Result<Lease> {
        fs::create_dir_all(root)?;
        let settings = Sharing {
            socket_publish: Default::default(),
            socket_connect: Default::default(),
            ca_root: ca().public().to_string(),
            certificate_file: root.join("cert"),
            identity_file: root.join("id"),
            group_key_file: root.join("group"),
            members: keys.iter().map(|k| k.public().to_string()).collect(),
        };
        install(
            &settings.identity_file,
            &blake3::Hash::from_bytes(keys[index].to_bytes()).to_hex(),
        )?;
        certify(root, keys[index].public(), "host")?;
        install(&settings.group_key_file, &"42".repeat(32))?;
        Plan {
            credentials: validate_credentials(&settings)?,
            settings,
        }
        .start(root, root, Default::default())
    };
    let producer = launch(a, 0)?;
    let consumer = launch(b, 1)?;
    eventually(|| a.join("bound").exists() && b.join("bound").exists());
    Ok((producer, consumer))
}

/// Complete a real worker lookup after the stub observes its local miss.
async fn fetch_reply(
    status: u8,
    open: bool,
    publish: bool,
) -> io::Result<Result<tau_proto::BlobValue, tau_proto::BlobError>> {
    use tau_proto::{BlobDescriptor, BlobIdentity, BlobOp, BlobRequest};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use crate::event::{HarnessCommand, HarnessEvent};

    let root = tempfile::tempdir_in("/tmp")?;
    let socket = root.path().join("stub");
    let listener = UnixListener::bind(&socket)?;
    let (tx, rx) = mpsc::channel();
    let mut worker = BlobWorker::start(root.path(), tx).expect("worker");
    let bytes = b"concurrent";
    let key =
        BlobDescriptor::from_bytes(bytes, BlobIdentity::metadata(None, None).expect("identity"))
            .expect("descriptor")
            .key;
    let request = BlobRequest {
        expected_session_id: "session".parse().expect("session"),
        request_id: "request".parse().expect("id"),
        op: if open {
            BlobOp::Open { key }
        } else {
            BlobOp::Stat { key }
        },
    };
    worker
        .submit_live(
            "owner".into(),
            crate::test_connection_id("reader"),
            request,
            Some(client::fixture(socket)),
        )
        .expect("submit");
    let deadline = Duration::from_secs(3);
    tokio::time::timeout(deadline, async {
        let (mut stream, _) = listener.accept().await?;
        stream
            .read_exact(&mut [0; lease::VERSION.len() + 1 + 32 + 24])
            .await?;
        if publish {
            use crate::blob_store::BlobStore;
            let mut store = BlobStore::new(root.path());
            crate::blob_store::put_fixture(&mut store, "owner", "writer", bytes, 1);
        }
        stream.write_u8(status).await
    })
    .await??;
    let event = tokio::task::spawn_blocking(move || rx.recv_timeout(deadline))
        .await?
        .expect("completion");
    let HarnessEvent::Command(HarnessCommand::BlobCompleted(completed)) = event else {
        panic!("blob completion")
    };
    Ok(completed.result.result)
}

#[tokio::test]
async fn sharing_fetch_local_publication_wins() -> io::Result<()> {
    use tau_proto::BlobValue;
    for status in [0, 1, 2, 3, fetch_error::FetchError::CacheBusy as u8] {
        assert!(matches!(
            fetch_reply(status, false, true).await?,
            Ok(BlobValue::Descriptor(_))
        ));
        assert!(matches!(
            fetch_reply(status, true, true).await?,
            Ok(BlobValue::Opened { .. })
        ));
    }
    Ok(())
}

#[tokio::test]
async fn sharing_fetch_absence_requires_complete_negative() -> io::Result<()> {
    use tau_proto::BlobError;
    for status in [
        3,
        0,
        1,
        2,
        fetch_error::FetchError::TransferMiss as u8,
        fetch_error::FetchError::CacheBusy as u8,
        u8::MAX,
    ] {
        for open in [true, false] {
            let expected = match (status, open) {
                (1, true) => BlobError::NotFound,
                (3, _) => BlobError::Busy,
                _ => BlobError::Unavailable,
            };
            assert_eq!(
                fetch_reply(status, open, false).await?,
                Err(expected),
                "{status} {open}"
            );
        }
    }
    Ok(())
}

/// A stalled IPC reply must neither hold the FIFO nor outlive its caller.
#[tokio::test]
async fn sharing_disconnect_cancels_stalled_fetch() -> io::Result<()> {
    use tau_proto::{BlobOp, BlobRequest, BlobValue};
    use tokio::io::AsyncReadExt;
    use tokio::time::{Duration, timeout};

    use crate::event::{HarnessCommand, HarnessEvent};
    let root = tempfile::tempdir_in("/tmp")?;
    let socket = root.path().join("stub");
    let listener = UnixListener::bind(&socket)?;
    let (tx, rx) = mpsc::channel();
    let mut worker = BlobWorker::start(root.path(), tx).expect("worker");
    let caller = crate::test_connection_id("reader");
    let request = |op| BlobRequest {
        expected_session_id: "session".parse().expect("session"),
        request_id: "request".parse().expect("id"),
        op,
    };
    let client = client::fixture(socket);
    worker
        .submit_live(
            "owner".into(),
            caller.clone(),
            request(BlobOp::Stat {
                key: tau_proto::BlobKey::parse("123456789012345678901234").expect("key"),
            }),
            Some(client),
        )
        .expect("submit");
    let deadline = Duration::from_secs(3);
    let (mut stream, _) = timeout(deadline, listener.accept())
        .await
        .expect("started")?;
    timeout(
        deadline,
        stream.read_exact(&mut [0; lease::VERSION.len() + 1 + 32 + 24]),
    )
    .await
    .expect("handshake")?;
    worker
        .submit(
            "other".into(),
            crate::test_connection_id("other"),
            request(BlobOp::Available),
        )
        .expect("local");
    let HarnessEvent::Command(HarnessCommand::BlobCompleted(completed)) =
        rx.recv_timeout(deadline).expect("local completion")
    else {
        panic!("completion")
    };
    assert_eq!(completed.result.result, Ok(BlobValue::Done));
    worker.disconnect(&caller);
    assert_eq!(
        timeout(deadline, stream.read(&mut [0]))
            .await
            .expect("client closed")?,
        0
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sharing_socket_broker() -> io::Result<()> {
    use std::time::Duration;

    use client::sockets::*;
    use tokio::time::timeout;

    async fn connect(listener: &mut Listener, opener: &Opener) -> io::Result<(Stream, Stream)> {
        tokio::try_join!(
            async { listener.next().await?.claim().await?.accept().await },
            opener.open()
        )
    }

    let dir = tempfile::tempdir_in("/tmp")?;
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    let (producer, consumer) = loopback_pair(&a, &b)?;
    let key = |root: &Path| sharing_public_id(&root.join("id"));
    let settings = Sharing {
        socket_publish: Default::default(),
        socket_connect: Default::default(),
        ca_root: ca().public().to_string(),
        certificate_file: a.join("cert"),
        identity_file: a.join("id"),
        group_key_file: a.join("group"),
        members: [key(&a)?, key(&b)?].into(),
    };
    let sibling = Plan {
        credentials: validate_credentials(&settings)?,
        settings,
    }
    .start(&a, &a, Default::default())?;

    timeout(Duration::from_secs(12), async {
        let (token, mut listener) = producer.client().listen().await?;
        assert!(consumer.client().attach([0; 32]).await.is_err());
        let (local, near) = sibling.client().attach(token).await?;
        let (remote, far) = consumer.client().attach(token).await?;
        // No publisher event until Open. The one offer completes this open.
        let (mut backend, mut client) = connect(&mut listener, &far).await?;
        let (mut accept, mut socket) = connect(&mut listener, &near).await?;
        let (mut read, mut write) = client.split();
        let (mut input, mut output) = backend.split();
        let bytes = (0..8192).map(|n| n as u8).collect::<Vec<_>>();
        tokio::try_join!(
            async {
                for _ in 0..256 {
                    write.write(&bytes).await?;
                }
                write.write(&[]).await
            },
            async {
                for _ in 0..256 {
                    assert_eq!(input.read().await?, bytes)
                }
                assert!(input.read().await?.is_empty());
                output.write(b"after FIN").await
            }
        )?;
        assert_eq!(read.read().await?, b"after FIN");
        drop(remote);
        assert!(read.read().await.is_err());
        assert!(input.read().await.is_err());
        assert!(far.open().await.is_err());
        socket.split().1.write(b"still live").await?;
        assert_eq!(accept.split().0.read().await?, b"still live");

        // A backpressured publisher cannot prevent another Open or
        // block revocation of its own attachment.
        let (stalled, other) = consumer.client().attach(token).await?;
        let (mut sender, _idle) = connect(&mut listener, &other).await?;
        let flood = tokio::spawn(async move {
            let (_, mut writer) = sender.split();
            while writer.write(&[42; 8192]).await.is_ok() {}
        });
        let (mut second, mut receiver) = connect(&mut listener, &other).await?;
        second.split().1.write(b"independent").await?;
        assert_eq!(receiver.split().0.read().await?, b"independent");
        drop(stalled);
        flood.await.expect("flood task");
        assert!(receiver.split().0.read().await.is_err());

        // Cancellation after claim, before acceptance, does not retry.
        let (remote, far) = consumer.client().attach(token).await?;
        let open = tokio::spawn(async move { far.open().await });
        let mut pending = listener.next().await?.claim().await?;
        open.abort();
        let _ = open.await;
        pending.cancelled().await;

        // Saturate lifetime controls on the link, then on the worker.
        // Both routes must still have Open and short Claim capacity.
        let mut controls = Vec::new();
        let (active, wide) = consumer.client().attach(token).await?;
        controls.push(active);
        while let Ok((control, _)) = consumer.client().attach(token).await {
            controls.push(control);
            assert!(controls.len() < 64);
        }
        while let Ok((control, _)) = sibling.client().attach(token).await {
            controls.push(control);
            assert!(controls.len() < 150);
        }
        let (_service, _client) = connect(&mut listener, &wide).await?;
        let (_service, _client) = connect(&mut listener, &near).await?;

        // Lease loss revokes even if the publisher IPC is still held.
        drop(producer);
        tokio::join!(local.closed(), remote.closed());
        assert!(listener.next().await.is_err());
        assert!(socket.split().0.read().await.is_err());
        assert!(near.open().await.is_err());
        assert!(consumer.client().attach(token).await.is_err());
        Ok::<(), io::Error>(())
    })
    .await?
}

#[cfg(target_os = "linux")]
#[test]
fn standalone_sharing_cold_and_warm_fetch_only() -> io::Result<()> {
    use std::sync::atomic::AtomicBool;

    use crate::blob_store::{BlobStore, put_fixture};
    let tmp = tempfile::tempdir_in("/tmp")?;
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    fs::write(tmp.path().join("exchange"), [])?;
    for (n, root) in [(1, &a), (2, &b)] {
        fs::create_dir(root)?;
        certify(root, SecretKey::from_bytes(&[n; 32]).public(), "host")?;
        install(&root.join("id"), &format!("{n:02x}").repeat(32))?;
        install(&root.join("group"), &"42".repeat(32))?;
    }
    let mut source = BlobStore::new(&a);
    let (_, first) = put_fixture(&mut source, "owner", "conn", b"first", 1);
    let (_, second) = put_fixture(&mut source, "owner", "conn", b"second", 2);
    let (_, damaged) = put_fixture(&mut source, "owner", "conn", b"damaged", 3);
    let digest = damaged.identity.digest(b"damaged").to_hex();
    fs::remove_file(a.join("blobs/blake3").join(digest.as_str()).join("data"))?;
    let missing = tau_proto::BlobKey::parse("123456789012345678901234").expect("key");
    let download = || plan(&b, 2)?.start_for(&b, &b, Default::default(), lease::Mode::Fetch);
    let cold = download()?;
    // The fixture withholds the Fleet until the peer binds.
    let producer = std::thread::scope(|s| -> io::Result<_> {
        let fetch = s.spawn(|| cold.fetch_once(&first.key));
        std::thread::sleep(Duration::from_millis(100));
        let producer = plan(&a, 1)?.start(&a, &a, Default::default())?;
        fetch.join().expect("cold fetch")?;
        Ok(producer)
    })?;
    assert_eq!(
        crate::download_local_blob(&b, first.key)
            .expect("published")
            .1,
        b"first"
    );
    // Locate sees valid metadata; GET fails on the missing payload. Check
    // that the one-byte failure survives the peer and worker boundaries.
    let diagnostic = cold
        .fetch_once(&damaged.key)
        .expect_err("damaged peer copy")
        .to_string();
    assert_eq!(
        diagnostic,
        "peer could not serve the blob transfer (busy or local store error)"
    );
    assert_eq!(
        crate::download_local_blob(&b, damaged.key),
        Err(tau_proto::BlobError::NotFound)
    );
    assert!(cold.runtime.block_on(cold.client().listen()).is_err());
    let probe = || {
        producer
            .runtime
            .block_on(producer.client().fetch(&missing, &AtomicBool::new(true)))
    };
    assert_eq!(probe(), Err(tau_proto::BlobError::Unavailable));
    let full = plan(&b, 2)?.start(&b, &b, Default::default())?;
    eventually(|| probe() == Ok(false));
    download()?.fetch_once(&second.key)?;
    assert_eq!(
        crate::download_local_blob(&b, second.key)
            .expect("published")
            .1,
        b"second"
    );
    drop(full);
    eventually(|| probe() == Err(tau_proto::BlobError::Unavailable));
    assert_eq!(
        cold.fetch_once(&missing).expect_err("negative").to_string(),
        tau_proto::BlobError::NotFound.to_string()
    );
    let socket = cold.socket.clone();
    drop(cold);
    eventually(|| !socket.exists());
    Ok(())
}

#[tokio::test]
async fn standalone_sharing_existing_legacy_worker() -> io::Result<()> {
    legacy_worker(false).await?;
    legacy_worker(true).await
}

async fn legacy_worker(replaced: bool) -> io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let tmp = tempfile::tempdir_in("/tmp")?;
    let canonical = tmp.path().canonicalize()?;
    let root = canonical.as_path();
    certify(root, SecretKey::from_bytes(&[1; 32]).public(), "host")?;
    install(&root.join("id"), &"01".repeat(32))?;
    install(&root.join("group"), &"42".repeat(32))?;
    let socket = lease::socket_path(root, root);
    let listener = UnixListener::bind(&socket)?;
    let claim = fs::File::create(root.join(".sharing.lock"))?;
    claim.set_permissions(fs::Permissions::from_mode(0o600))?;
    claim.lock()?;
    let mut record = [42; 64];
    record[..32].copy_from_slice(blake3::hash(socket.as_os_str().as_encoded_bytes()).as_bytes());
    use std::os::unix::fs::FileExt;
    claim.write_all_at(&record, 0)?;
    let plan = plan(root, 1)?;
    let task = tokio::task::spawn_blocking({
        let root = root.to_owned();
        move || plan.start_for(&root, &root, Default::default(), lease::Mode::Fetch)
    });
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut mac = None;
        for op in [6, if replaced { 6 } else { 0 }] {
            let (mut control, _) = listener.accept().await?;
            let mut version = [0; lease::VERSION.len()];
            control.read_exact(&mut version).await?;
            assert_eq!(version, lease::VERSION);
            assert_eq!(control.read_u8().await?, op);
            let mut key = [0; 32];
            control.read_exact(&mut key).await?;
            if mac.is_none() {
                mac = Some(key);
                if replaced {
                    record[63] += 1;
                    claim.write_all_at(&record, 0)?;
                }
                control.write_u8(1).await?;
                if replaced {
                    // The stale fallback connection must close without a
                    // full Join. Only the next fetch Join may use the new MAC.
                    let (mut stale, _) = listener.accept().await?;
                    assert_eq!(stale.read(&mut [0]).await?, 0);
                }
            } else {
                assert_eq!(mac != Some(key), replaced);
                control.write_u8(0).await?;
                control.write_all(&[7; 32]).await?;
                let lease = task.await??;
                assert_eq!(*lease.generation.borrow(), Some([7; 32]));
                let fetch = tokio::task::spawn_blocking(move || {
                    let key = tau_proto::BlobKey::parse("123456789012345678901234").expect("key");
                    lease.fetch_once(&key)
                });
                // A legacy or overloaded worker may accept a request and
                // close without a result. That's neither a miss nor a timeout.
                let (mut request, _) = listener.accept().await?;
                request
                    .read_exact(&mut [0; lease::VERSION.len() + 1 + 32 + 24])
                    .await?;
                drop(request);
                assert_eq!(
                    fetch.await?.expect_err("missing reply").to_string(),
                    "local sharing worker closed the connection before replying"
                );
                break;
            }
        }
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn sharing_accept_pressure_preserves_lease_and_listener() -> io::Result<()> {
    use std::time::Instant as StdInstant;

    use rustix::io::Errno;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;
    use tokio::sync::mpsc as async_mpsc;
    use tokio::time::{Instant, timeout};

    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    certify(root, SecretKey::from_bytes(&[1; 32]).public(), "host")?;
    install(&root.join("id"), &"01".repeat(32))?;
    install(&root.join("group"), &"42".repeat(32))?;
    let (send, mut incoming) = async_mpsc::channel(2);
    let policy = blake3::hash(b"policy");
    let worker = worker::serve(
        async || incoming.recv().await.expect("incoming"),
        plan(root, 1)?.credentials.into(),
        policy,
        transport::Catalog::new(
            root.to_owned(),
            tau_proto::BlobLimits::default().stored_bytes,
        ),
    );
    let request = async |op, key: [u8; 32]| {
        let (mut client, stream) = UnixStream::pair()?;
        send.try_send(Ok(stream)).expect("inject accept result");
        client.write_all(lease::VERSION).await?;
        client.write_u8(op).await?;
        client.write_all(&key).await?;
        Ok::<_, io::Error>(client)
    };
    let client = async {
        let mut lease = request(lease::Mode::Full as u8, *policy.as_bytes()).await?;
        assert_eq!(lease.read_u8().await?, 0);
        let mut id = [0; 32];
        lease.read_exact(&mut id).await?;
        let mut publisher = request(broker::LISTEN, id).await?;
        let mut bearer = [0; 32];
        publisher.read_exact(&mut bearer).await?;

        let start = Instant::now();
        send.try_send(Err(Errno::MFILE.into()))
            .expect("inject accept result");
        let mut attach = request(broker::ATTACH, id).await?;
        attach.write_all(&bearer).await?;
        attach.read_exact(&mut [0; 32]).await?;
        assert!(start.elapsed() >= Duration::from_millis(100));
        tokio::time::pause();
        send.try_send(Err(Errno::NFILE.into()))
            .expect("inject accept result");
        while send.capacity() < 2 {
            tokio::task::yield_now().await;
        }
        drop(lease);
        // Keep the clock frozen while driving real Unix I/O: shutdown
        // must finish before the accept timer can fire.
        let wall = StdInstant::now();
        loop {
            tokio::select! {
                result = publisher.read_u8() => {
                    result.expect_err("listener retired");
                    break;
                }
                _ = tokio::task::yield_now() => assert!(wall.elapsed() < Duration::from_secs(5)),
            }
        }
        Ok::<_, io::Error>(())
    };
    timeout(Duration::from_secs(5), async {
        tokio::try_join!(worker, client)
    })
    .await??;
    Ok(())
}
