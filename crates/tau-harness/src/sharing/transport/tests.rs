use super::*;
use crate::blob_store::BlobStore;

fn keys(n: u8, group: u8, others: &[u8]) -> Arc<Credentials> {
    let key = |i| iroh::SecretKey::from_bytes(&[i; 32]);
    Arc::new(Credentials {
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

async fn raw(link: &Link, header: &[u8]) -> Vec<u8> {
    let (mut tx, mut rx) = link.connection.open_bi().await.expect("request");
    tx.write_all(header).await.expect("write");
    tx.finish().expect("finish");
    rx.read_to_end(33).await.unwrap_or_default()
}

#[tokio::test]
async fn sharing_authenticated_discovery() {
    timeout(Duration::from_secs(10), exercise())
        .await
        .expect("loopback deadline");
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
    assert_eq!(raw(&link, &[0, 99]).await, [UNSUPPORTED]);
    assert!(raw(&link, &[0, 1, 2]).await.is_empty());
    assert!(raw(&link, &[0; 100]).await.is_empty());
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
    let response = raw(&link, &header).await;
    assert_eq!(response[0], HAVE);
    assert_ne!(response[1..], header[35..]);
    // Neither a query nor a proof for another stream authorizes a GET.
    let mut get = header.clone();
    get[..2].copy_from_slice(&GET.to_be_bytes());
    assert_eq!(raw(&link, &get).await, [MISS]);
    get[35..].copy_from_slice(query.request(&r.secret, GET, 0).as_bytes());
    assert_eq!(raw(&link, &get).await, [MISS]);
    let target = tempfile::tempdir().expect("target");
    let limited = Catalog::new(
        target.path().to_owned(),
        tau_proto::BlobSize::new(1).expect("limit"),
    );
    assert!(
        limited
            .fetch(fleet.clone(), descriptor.key.clone())
            .await
            .is_err()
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
        Err(FetchError::Unavailable)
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
    assert_eq!(raw(&fresh, &header).await, [MISS]);

    // A failed authentication invalidates a negative, not a verified hit.
    let mixed = group(vec![c.addr(), b.addr()]);
    assert!(matches!(mixed.locate(r).await, Ok(Some(_))));
    assert!(mixed.locate(absent).await.is_err());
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
