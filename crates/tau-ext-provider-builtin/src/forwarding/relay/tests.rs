use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use tau_provider::OutboundNetworkPolicy;
use tokio::io::{copy_bidirectional, duplex};
use tokio::net::UnixListener;
use tokio::sync::Semaphore;
use tokio_tungstenite::{accept_hdr_async, client_async};

use super::super::{Destination, chatgpt};
use super::*;

const MODEL: &str = "gpt-5.6-sol";
const RAW: &str = r#"{"type":"response.create", "model":"gpt-5.6-sol", "stream":true,
 "prompt_cache_key":"a key chosen by the client","client_metadata":false,
 "input":[{"type":"message","type":"message","content":"not validated by the relay"}]}"#;
const COMPLETE: &str = r#"{"type":"response.completed", "response":{"id":"one"}}"#;

fn publisher(upstream: &Path, base_url: &str, requests: usize) -> Service {
    let profile = json!({
        "kind":"forwarded_chatgpt","credential":{"kind":"none"},
        "unix_socket":upstream,"base_url":base_url,"models":[MODEL]
    });
    let mut profiles = crate::validate_configure_settings(&BTreeMap::from([(
        "upstream.json".into(),
        profile.to_string().into_bytes(),
    )]))
    .expect("configure");
    let observations =
        crate::hydrate_profile_credentials_with(&mut profiles, |_| panic!("keyless"));
    let export = serde_json::from_value(json!({
        "protocol":"chatgpt", "models":[format!("upstream/{MODEL}")],
        "limits":{"scope":"provider_generation","concurrent_requests":1,
            "max_request_bytes":1000,"rates":[{"window":"1m","requests":requests}]}
    }))
    .expect("export");
    let (plan, _) = chatgpt::plan(
        "relay",
        export,
        &profiles,
        Some(&observations),
        Default::default(),
    )
    .expect("plan");
    Service {
        route: Destination::Native(plan.route),
        stop: watch::channel(false).0,
        pairs: Semaphore::new(1),
        secret: None,
        network: Arc::new(OutboundNetworkPolicy::from_environment(
            Default::default(),
            None,
        )),
    }
}

fn native(service: &Service) -> &Native {
    let Destination::Native(route) = &service.route else {
        panic!("native export");
    };
    route
}

#[tokio::test]
async fn nested_relays_send_raw_creates_through_both_grants() {
    timeout(Duration::from_secs(5), async {
        let sockets = tempfile::tempdir_in("/tmp").expect("socket directory");
        let root_path = sockets.path().join("backend");
        let parent_path = sockets.path().join("parent");
        let root_listener = UnixListener::bind(&root_path).expect("fake backend");
        let parent_listener = UnixListener::bind(&parent_path).expect("parent socket");
        let parent = publisher(&root_path, "http://localhost/v1", 1);
        let scope = native(&parent)
            .meter
            .lock()
            .expect("meter")
            .control("POST", "scopes", Instant::now())
            .expect("scope");
        let scope = scope["id"].as_str().expect("scope id");
        let child_url = format!("http://localhost/scopes/{scope}/v1");
        let child = publisher(&parent_path, &child_url, 2);
        let (client, relay) = duplex(8 * 1024);
        let child_task = session(relay, native(&child), &child, None);
        let parent_task = async {
            let (mut socket, _) = parent_listener.accept().await.expect("parent connection");
            let (mut bridge, relay) = duplex(8 * 1024);
            let relay = session(relay, native(&parent), &parent, Some(scope));
            tokio::join!(relay, copy_bidirectional(&mut bridge, &mut socket))
        };
        let backend_task = async {
            let (socket, _) = root_listener.accept().await.expect("backend connection");
            let mut backend = accept_hdr_async(
                socket,
                #[allow(clippy::result_large_err)]
                |req: &Request, response| {
                    assert_eq!(req.headers()["thread-id"], req.headers()["session-id"]);
                    assert!(!req.headers()["thread-id"].is_empty());
                    assert!(!req.headers().contains_key("authorization"));
                    Ok(response)
                },
            )
            .await
            .expect("backend upgrade");
            assert_eq!(
                backend.next().await.expect("create").expect("WS"),
                Message::text(RAW)
            );
            backend
                .send(Message::text(COMPLETE))
                .await
                .expect("completion");
            // A second create reaches the parent, but its cap prevents
            // dispatch.
            assert!(!matches!(backend.next().await, Some(Ok(Message::Text(_)))));
        };
        let client_task = async {
            let (mut client, _) = client_async("ws://localhost/v1/codex/responses", client)
                .await
                .expect("no client upgrade IDs");
            client.send(Message::text(RAW)).await.expect("create");
            assert_eq!(
                client.next().await.expect("completion").expect("WS"),
                Message::text(COMPLETE)
            );
            client
                .send(Message::text(RAW))
                .await
                .expect("another create");
            let event = client
                .next()
                .await
                .expect("error")
                .expect("WS")
                .into_text()
                .expect("text");
            let event: Value = serde_json::from_str(&event).expect("JSON error");
            assert_eq!(event["error"]["code"], "rate_limit_exceeded");
        };
        let _ = tokio::join!(client_task, backend_task, child_task, parent_task);
        for (service, attempts) in [(&child, 2), (&parent, 1)] {
            let usage = native(service)
                .meter
                .lock()
                .expect("meter")
                .control("GET", "usage", Instant::now())
                .expect("usage");
            assert_eq!(usage["totals"]["upstream_attempts"], attempts);
        }
    })
    .await
    .expect("nested relay finished");
}
