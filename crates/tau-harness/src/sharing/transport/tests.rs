use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::blob_store::BlobStore;

fn keys(n: u8, group: u8, others: &[u8]) -> Arc<Credentials> {
    let key = |i| iroh::SecretKey::from_bytes(&[i; 32]);
    Arc::new(Credentials {
        ca_root: key(77).public(),
        certificate: iroh_ca_dpc::issue(&key(77), key(n).public(), "host", 0, u64::MAX)
            .expect("issue"),
        validity: 0..u64::MAX,
        clock: Default::default(),
        identity: key(n),
        group: zeroize::Zeroizing::new([group; 32]),
        peers: others.iter().map(|&i| key(i).public()).collect(),
    })
}

async fn local(c: &Credentials) -> Endpoint {
    let endpoint = bind(c.identity.clone()).await.expect("loopback");
    assert!(endpoint.addr().ip_addrs().all(|a| a.ip().is_loopback()));
    endpoint
}

async fn raw(link: &Link, header: &[u8]) -> std::result::Result<Vec<u8>, ReadToEndError> {
    let (mut tx, mut rx) = link.connection.open_bi().await.expect("request");
    tx.write_all(header).await.expect("write");
    tx.finish().expect("finish");
    rx.read_to_end(33).await
}

#[tokio::test]
async fn sharing_authenticated_discovery() {
    timeout(Duration::from_secs(10), exercise())
        .await
        .expect("loopback deadline");
}

#[tokio::test]
async fn sharing_requires_both_endpoint_certificates() {
    let temp = tempfile::tempdir().expect("root");
    let catalog = Catalog::new(
        temp.path().to_owned(),
        tau_proto::BlobLimits::default().stored_bytes,
    );
    let client = keys(1, 9, &[2]);
    let server = keys(2, 9, &[1]);
    let a = local(&client).await;
    let b = local(&server).await;
    let missing = Reference {
        kind: blobs::KIND,
        secret: [0; 32],
    };
    for caller in [true, false] {
        let id = if caller { a.id() } else { b.id() };
        let issue = |root, subject, end| {
            iroh_ca_dpc::issue(
                &iroh::SecretKey::from_bytes(&[root; 32]),
                subject,
                "host",
                0,
                end,
            )
            .expect("issue")
        };
        for cert in [
            vec![],
            issue(77, keys(3, 9, &[]).identity.public(), u64::MAX),
            issue(88, id, u64::MAX),
            issue(77, id, 1),
        ] {
            let mut dial = keys(1, 9, &[2]);
            let mut listen = keys(2, 9, &[1]);
            let bad = if caller { &mut dial } else { &mut listen };
            Arc::get_mut(bad).expect("unique").certificate = cert;
            let service = tokio::spawn(accept(
                b.clone(),
                listen,
                catalog.clone(),
                Default::default(),
            ));
            let fleet = Arc::new(Fleet::new(a.clone(), dial, std::iter::once(b.addr())));
            assert!(fleet.locate(missing).await.is_err());
            service.abort();
            let _ = service.await;
        }
    }
    // An authenticated connection cannot outlive its peer certificate.
    // Keep the server on real time; advance only the client's validity clock.
    let mut server = server;
    let mut client = client;
    let now = ValidityClock::default().now().expect("clock");
    let end = now + Duration::from_hours(24).as_secs();
    let simulated = Arc::new(AtomicU64::new(now));
    Arc::get_mut(&mut client).expect("unique").clock.simulated = Some(simulated.clone());
    let server_credentials = Arc::get_mut(&mut server).expect("unique");
    server_credentials.validity.end = end;
    server_credentials.certificate = iroh_ca_dpc::issue(
        &iroh::SecretKey::from_bytes(&[77; 32]),
        b.id(),
        "host",
        0,
        end,
    )
    .expect("issue");
    let service = tokio::spawn(accept(b.clone(), server, catalog, Default::default()));
    let fleet = Arc::new(Fleet::new(a.clone(), client, std::iter::once(b.addr())));
    assert!(matches!(fleet.locate(missing).await, Ok(None)));
    let link = fleet.peers[0]
        .cached
        .lock()
        .await
        .clone()
        .expect("cached link after successful lookup");
    assert!(link.connection.close_reason().is_none());
    simulated.store(end + 1, Ordering::Relaxed);
    assert!(matches!(
        timeout(Duration::from_secs(6), link.connection.closed())
            .await
            .expect("expiry"),
        iroh::endpoint::ConnectionError::LocallyClosed,
    ));
    assert!(matches!(
        fleet.locate(missing).await,
        Err(FetchError::PeerAuth)
    ));
    service.abort();
    tokio::join!(a.close(), b.close());
}

async fn exercise() {
    let client = keys(1, 9, &[2, 3]);
    let server = keys(2, 9, &[1]);
    let wrong = keys(3, 8, &[1]);
    let a = local(&client).await;
    let b = local(&server).await;
    let c = local(&wrong).await;
    let temp = tempfile::tempdir().expect("valid sharing fixture");
    let mut store = BlobStore::new(temp.path());
    let (_, descriptor) =
        crate::blob_store::put_fixture(&mut store, "owner", "conn", b"original", 1);
    let r = blobs::reference(&descriptor.key);
    let absent = Reference {
        secret: [55; 32],
        ..r
    };
    let catalog = Catalog::new(
        temp.path().to_owned(),
        tau_proto::BlobLimits::default().stored_bytes,
    );
    let good = tokio::spawn(accept(
        b.clone(),
        server,
        catalog.clone(),
        Default::default(),
    ));
    let denied = tokio::spawn(accept(c.clone(), wrong, catalog, Default::default()));
    let group = |peers: Vec<EndpointAddr>| {
        Arc::new(Fleet::new(a.clone(), client.clone(), peers.into_iter()))
    };
    let fleet = group(vec![b.addr()]);
    let (link, _) = fleet
        .locate(r)
        .await
        .expect("known")
        .expect("positive proof");
    assert!(matches!(fleet.locate(absent).await, Ok(None)));
    assert!(fleet.locate(Reference { kind: 4, ..r }).await.is_err());
    assert_eq!(
        raw(&link, &[0, 99]).await.expect("unsupported reply"),
        [UNSUPPORTED]
    );
    assert!(
        raw(&link, &[0, 1, 2])
            .await
            .expect("truncated request must reach clean EOF")
            .is_empty()
    );
    assert!(
        raw(&link, &[0; 100])
            .await
            .expect("oversized request must reach clean EOF")
            .is_empty()
    );
    let (next, _) = fleet.locate(r).await.expect("known").expect("positive");
    assert!(Arc::ptr_eq(&link, &next));
    // A valid query replayed on another TLS session cannot prove possession.
    let query = Query {
        binding: link.binding,
        nonce: [4; 32],
        kind: r.kind,
    };
    let mut header = vec![0, 1, r.kind];
    header.extend(query.nonce);
    header.extend(query.tag(&r.secret, 0).as_bytes());
    let response = raw(&link, &header).await.expect("proof reply");
    assert_eq!(response.len(), 33);
    assert_eq!(response[0], HAVE);
    assert_ne!(response[1..], header[35..]);
    // Neither a query nor a proof for another stream authorizes a GET.
    let mut get = header.clone();
    get[..2].copy_from_slice(&GET.to_be_bytes());
    assert_eq!(raw(&link, &get).await.expect("GET reply"), [MISS]);
    get[35..].copy_from_slice(query.request(&r.secret, GET, 0).as_bytes());
    assert_eq!(raw(&link, &get).await.expect("GET reply"), [MISS]);
    let target = tempfile::tempdir().expect("target");
    let limited = Catalog::new(
        target.path().to_owned(),
        tau_proto::BlobSize::new(1).expect("limit"),
    );
    assert_eq!(
        limited.fetch(fleet.clone(), descriptor.key.clone()).await,
        Err(FetchError::SizeLimit)
    );
    assert!(!target.path().join("blobs").exists());
    let destination = Catalog::new(
        target.path().to_owned(),
        tau_proto::BlobLimits::default().stored_bytes,
    );
    let mut reader = BlobStore::new(target.path());
    let (_, other) = crate::blob_store::put_fixture(&mut reader, "owner", "conn", b"other", 1);
    reader
        .lookup("reader", other.key, true)
        .expect("unrelated reader");
    destination
        .assert_receive_backpressure(fleet.clone(), descriptor.key.clone())
        .await;
    assert_eq!(
        destination
            .clone()
            .fetch(fleet.clone(), descriptor.key.clone())
            .await,
        Err(FetchError::CacheBusy)
    );
    reader.disconnect("reader");
    crate::blob_store::put_fixture(&mut reader, "owner", "conn", b"original", 1);
    reader
        .lookup("reader", descriptor.key.clone(), true)
        .expect("same reader");
    assert_eq!(
        destination
            .fetch(fleet.clone(), descriptor.key.clone())
            .await,
        Ok(true)
    );
    link.connection.close(0u32.into(), b"");
    let (fresh, _) = fleet.locate(r).await.expect("reconnect").expect("positive");
    assert_ne!(fresh.binding, link.binding);
    assert_eq!(raw(&fresh, &header).await.expect("replay reply"), [MISS]);

    // A failed authentication invalidates a negative, not a verified hit.
    let mixed = group(vec![c.addr(), b.addr()]);
    assert!(matches!(mixed.locate(r).await, Ok(Some(_))));
    assert!(matches!(
        mixed.locate(absent).await,
        Err(FetchError::PeerAuth)
    ));
    assert!(group(vec![c.addr()]).locate(r).await.is_err());
    let outsider = keys(4, 9, &[2]);
    let d = local(&outsider).await;
    let unlisted = Arc::new(Fleet::new(d.clone(), outsider, std::iter::once(b.addr())));
    assert!(unlisted.locate(r).await.is_err());
    good.abort();
    denied.abort();
    tokio::join!(a.close(), b.close(), c.close(), d.close());
}

/// Worker subprocesses exchange ephemeral loopback ports in a private
/// fixture only. No DNS, external discovery or relay.
pub(super) async fn addresses(
    root: &std::path::Path,
    endpoint: &Endpoint,
    c: &Credentials,
) -> Vec<EndpointAddr> {
    let Some(dir) = root.parent().filter(|p| p.join("exchange").exists()) else {
        return c.peers.iter().copied().map(EndpointAddr::from).collect();
    };
    let path = |id: iroh::EndpointId| dir.join(id.to_string());
    std::fs::write(
        path(c.identity.public()),
        endpoint.bound_sockets()[0].port().to_string(),
    )
    .expect("valid sharing fixture");
    let mut peers = Vec::new();
    for id in &c.peers {
        let port = loop {
            if let Some(port) = std::fs::read_to_string(path(*id))
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
            {
                break port;
            }
            sleep(Duration::from_millis(10)).await;
        };
        peers.push(EndpointAddr::from(*id).with_ip_addr(([127, 0, 0, 1], port).into()));
    }
    std::fs::write(root.join("bound"), []).expect("valid sharing fixture");
    peers
}

#[tokio::test]
async fn sharing_saturated_short_calls_report_busy() {
    let client = keys(1, 9, &[2]);
    let server = keys(2, 9, &[1]);
    let a = local(&client).await;
    let b = local(&server).await;
    let fleet = Arc::new(Fleet::new(a.clone(), client, std::iter::once(b.addr())));
    let temp = tempfile::tempdir().expect("tempdir");
    let (_, descriptor) = crate::blob_store::put_fixture(
        &mut BlobStore::new(temp.path()),
        "owner",
        "conn",
        b"original",
        1,
    );
    let catalog = Catalog::new(
        temp.path().into(),
        tau_proto::BlobLimits::default().stored_bytes,
    );
    let service = Server {
        catalog: catalog.clone(),
        broker: Default::default(),
        calls: Arc::new(Semaphore::new(32)),
        live: Live::new(32),
    };
    let responder = async {
        let link = admit(b.accept().await.expect("peer"), server)
            .await
            .expect("authenticate");
        // Reject one Locate. Let the next Locate through, then reject GET.
        for saturated in [true, false, true] {
            let (tx, rx) = link.connection.accept_bi().await.expect("stream");
            let _permits = saturated.then(|| service.calls.try_acquire_many(32).expect("saturate"));
            service
                .clone()
                .dispatch(link.binding, link.live.clone(), rx, tx)
                .await;
        }
        link
    };
    let caller = async {
        assert_eq!(
            catalog
                .clone()
                .fetch(fleet.clone(), descriptor.key.clone())
                .await,
            Err(FetchError::LookupBusy)
        );
        assert_eq!(
            catalog.fetch(fleet, descriptor.key).await,
            Err(FetchError::TransferBusy)
        );
    };
    timeout(AUTH, async { tokio::join!(responder, caller) })
        .await
        .expect("RPC timeout");
    tokio::join!(a.close(), b.close());
}

#[tokio::test]
async fn sharing_attach_waits_only_after_local_miss() -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    use crate::sharing::broker::{ATTACH, LISTEN, SETUP};

    let client = keys(1, 9, &[2]);
    let server = keys(2, 9, &[1]);
    let a = local(&client).await;
    let b = local(&server).await;
    let temp = tempfile::tempdir()?;
    let catalog = Catalog::new(
        temp.path().into(),
        tau_proto::BlobLimits::default().stored_bytes,
    );
    let publisher = Arc::new(Broker::default());
    let service = tokio::spawn(accept(b.clone(), server, catalog, publisher.clone()));
    let (network, ready) = watch::channel(None);
    let job = |broker: Arc<Broker>, op| {
        let (client, stream) = UnixStream::pair().expect("IPC pair");
        let ready = ready.clone();
        let task = tokio::spawn(async move { broker.job(stream, [1; 32], op, ready).await });
        (client, task)
    };
    let (mut listen, _listener) = job(publisher.clone(), LISTEN);
    let mut bearer = [0; 32];
    listen.read_exact(&mut bearer).await?;
    let (mut near, local_job) = job(publisher, ATTACH);
    near.write_all(&bearer).await?;
    timeout(AUTH, near.read_exact(&mut [0; 32])).await??;
    drop(near);
    local_job.await.expect("local attach")?;

    let broker = Broker::default();
    let pending = async || {
        let (mut client, stream) = UnixStream::pair().expect("IPC pair");
        client.write_all(&bearer).await.expect("write bearer");
        stream.readable().await.expect("readable bearer");
        let mut job = Box::pin(broker.job(stream, [2; 32], ATTACH, ready.clone()));
        // Drive the already-readable request to the readiness wait.
        tokio::select! {
            biased;
            result = &mut job => panic!("early response: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        (client, job)
    };
    let (cancelled, job) = pending().await;
    drop(cancelled);
    timeout(AUTH, job).await??;

    tokio::time::pause();
    let (_idle, job) = pending().await;
    assert_eq!(
        timeout(SETUP + Duration::from_secs(1), job)
            .await
            .expect("setup must terminate")
            .expect_err("setup deadline")
            .kind(),
        std::io::ErrorKind::TimedOut
    );
    tokio::time::resume();

    let (mut remote, job) = pending().await;
    network.send_replace(Some(Arc::new(Fleet::new(
        a.clone(),
        client,
        std::iter::once(b.addr()),
    ))));
    let receive = async move {
        remote.read_exact(&mut [0; 32]).await?;
        Ok::<_, std::io::Error>(())
    };
    timeout(SETUP, async { tokio::try_join!(job, receive) }).await??;
    service.abort();
    tokio::join!(a.close(), b.close());
    Ok(())
}
