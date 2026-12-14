//! Exercise the keyless profile through the real finite-attempt worker.
use std::os::unix::net::UnixListener;
use std::path::Path;

use serde_json::{Value, json};
use tungstenite::handshake::server::Request;

use super::*;

fn settings(socket: &Path) -> Value {
    json!({"kind":"forwarded_chatgpt","credential":{"kind":"none"},
        "unix_socket":socket, "base_url":"http://localhost/scopes/abc-1/v1",
        "models":["gpt-5.6-sol"]})
}

#[test]
fn forwarded_chatgpt_rejects_nonlocal_or_credentialed_settings() {
    for (key, value) in [
        ("unix_socket", json!("relative")),
        ("base_url", json!("http://other/v1")),
        ("base_url", json!("http://localhost/scopes/../v1")),
        ("models", json!(["unknown"])),
        ("models", json!(["gpt-5.6-sol", "gpt-5.6-sol"])),
        ("lite_models", json!(["gpt-5.6-terra"])),
        ("lite_models", json!(["gpt-5.6-sol", "gpt-5.6-sol"])),
        ("credential", json!({"kind":"oauth","identity":"example"})),
        ("responses_lite_compatibility", json!(true)),
    ] {
        let mut profile = settings(Path::new("/local/socket"));
        profile[key] = value;
        assert!(
            parse_settings_profile(&ProviderName::new("bench"), profile.to_string().as_bytes())
                .is_err(),
            "{key}"
        );
    }
}

#[test]
fn forwarded_chatgpt_negotiates_catalog_and_backend_per_model() {
    let mut profile = settings(Path::new("/local/socket"));
    profile["models"] = json!([
        "gpt-5.6-sol",
        "gpt-5.6-terra",
        "gpt-6.2-sol",
        "gpt-5.3-codex"
    ]);
    let name = ProviderName::new("bench");
    profile["lite_models"] = json!(["gpt-5.3-codex"]);
    assert!(parse_settings_profile(&name, profile.to_string().as_bytes()).is_err());
    profile["lite_models"] = json!(["gpt-5.6-sol", "gpt-6.2-sol"]);
    let (profile, _) =
        parse_settings_profile(&name, profile.to_string().as_bytes()).expect("profile");
    let mut profiles = BuiltinProviderProfiles::default();
    profiles.providers.insert(name.clone(), profile);
    for rules in [
        json!(false),
        json!(true),
        json!([{"model":"bench/gpt-5.*","mode":"exclusive"}]),
    ] {
        profiles.apply_codemode(&serde_json::from_value(rules.clone()).expect("policy"));
        let BuiltinProviderProfile::ForwardedChatgpt(profile) = &profiles.providers[&name] else {
            panic!("profile")
        };
        let models = models_for_profiles(&profiles);
        assert_eq!(models.len(), 4);
        for model in models {
            let lite = (rules == true
                || (rules.is_array() && model.id.model.as_str().starts_with("gpt-5.")))
                && matches!(model.id.model.as_str(), "gpt-5.6-sol" | "gpt-6.2-sol");
            assert_eq!(model.supports_parallel_tool_calls, !lite);
            assert!(model.hosted_tool_capabilities.is_empty());
            assert_eq!(
                profile
                    .config(&model.id)
                    .expect("config")
                    .mode()
                    .is_lite_compatibility(),
                lite
            );
        }
    }
}

#[test]
fn forwarded_chatgpt_chains_native_turns_on_one_keyless_unix_socket() {
    let root = tempfile::tempdir_in("/tmp").expect("root");
    let path = root.path().join("ws");
    let listener = UnixListener::bind(&path).expect("listen");
    let name = ProviderName::new("bench");
    let (profile, credential) =
        parse_settings_profile(&name, settings(&path).to_string().as_bytes()).expect("profile");
    let mut profiles = BuiltinProviderProfiles::default();
    profiles.providers.insert(name.clone(), profile);
    profiles.credentials.insert(name, credential);
    assert!(hydrate_profile_credentials_with(&mut profiles, |_| panic!("secret read")).is_empty());
    let models = models_for_profiles(&profiles);
    assert_eq!(models.len(), 1);
    assert!(models[0].hosted_tool_capabilities.is_empty());
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("timeout");
        let mut key = String::new();
        let mut socket = tungstenite::accept_hdr(
            stream,
            #[allow(clippy::result_large_err)]
            |req: &Request, response| {
                assert_eq!(req.uri().path(), "/scopes/abc-1/v1/codex/responses");
                assert!(!req.headers().contains_key("authorization"));
                assert!(!req.headers().contains_key("chatgpt-account-id"));
                key = req.headers()["thread-id"].to_str().expect("id").to_owned();
                assert_eq!(req.headers()["session-id"], key);
                Ok(response)
            },
        )
        .expect("upgrade");
        for index in 1..=2 {
            let frame = loop {
                let msg = socket.read().expect("request");
                if msg.is_text() {
                    break msg;
                }
            };
            let body: Value = serde_json::from_str(frame.to_text().expect("text")).expect("JSON");
            assert_eq!(body["type"], "response.create");
            assert_eq!(body["model"], "gpt-5.6-sol");
            assert_eq!(body["prompt_cache_key"], key);
            if index == 2 {
                assert_eq!(body["previous_response_id"], "resp_1");
            }
            for event in [
                json!({"type":"response.output_text.delta","delta":"reply"}),
                json!({"type":"response.completed","response":{"id":format!("resp_{index}"),"usage":{"input_tokens":3,"output_tokens":1}}}),
            ] {
                socket
                    .send(tungstenite::Message::Text(event.to_string().into()))
                    .expect("event");
            }
        }
    });
    let mut runtime =
        finite_attempt::FiniteProvider::start(profiles, 1, production_prompt_executor());
    let mut created = prompt();
    created.model = models[0].id.clone();
    for index in 1..=2 {
        created.agent_prompt_id = format!("bench-{index}").parse().expect("id");
        runtime.execute_first(created.clone());
        let outcome = runtime.await_outcome(&created.agent_prompt_id);
        let Event::ProviderResponseFinishedReported(report) = outcome else {
            panic!("unexpected outcome: {outcome:?}");
        };
        assert_eq!(
            report.stop_reason,
            ProviderStopReason::EndTurn,
            "{:?}",
            report.error
        );
        assert_eq!(report.provider_response_id, Some(format!("resp_{index}")));
        assert!(report.usage.is_some());
        created
            .context
            .blocks
            .push(tau_proto::ContextBlock::AssistantResponse(
                tau_proto::AssistantResponseBlock {
                    provider_response_id: report.provider_response_id,
                    backend: report.backend,
                    output_items: report.output_items,
                    usage: report.usage,
                },
            ));
        created
            .context
            .blocks
            .push(prompt().context.blocks.remove(0));
    }
    runtime.finish();
    server.join().expect("publisher");
}
