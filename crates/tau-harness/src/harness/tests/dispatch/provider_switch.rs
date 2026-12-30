//! Provider switching is tested at dispatch without live upstream requests.

use std::collections::BTreeMap;

use tau_config::settings::BuiltinComponentIdentity;
use tau_proto::ModelId;

use super::*;

/// Publish synthetic private aliases on the quiet provider, attaching the same
/// configured-component and frozen-profile facts as real supervised startup.
fn install_private_aliases(h: &mut Harness) -> (ModelId, ModelId) {
    let original: ModelId = "test/model".into();
    let connection = h.provider_runtime.model_routes[&original].clone();
    install_aliases_on(h, connection, "test/gpt-5.6-luna".into())
}

fn install_aliases_on(
    h: &mut Harness,
    connection: tau_proto::ConnectionId,
    source: ModelId,
) -> (ModelId, ModelId) {
    let original: ModelId = "test/model".into();
    let destination: ModelId = "foreign/gpt-5.6-luna".into();
    let mut info = h.provider_runtime.model_info[&original].clone();
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    for model in [&source, &destination] {
        info.id = model.clone();
        h.provider_runtime
            .model_info
            .insert(model.clone(), info.clone());
        h.provider_runtime
            .model_routes
            .insert(model.clone(), connection.clone());
        h.provider_runtime.available_models.push(model.clone());
        h.provider_runtime
            .models_by_extension
            .entry(connection.clone())
            .or_default()
            .push(info.clone());
    }
    let mut config = crate::settings::default_config()
        .extensions
        .into_values()
        .find(|config| config.component == Some(BuiltinComponentIdentity::Provider))
        .expect("built-in provider config");
    let extension = h.extensions.entries.get_mut(&connection).expect("provider");
    config.name = extension.name.to_string();
    extension.supervised_config = Some(config);
    h.config.provider_settings_snapshots.insert(
        extension.name.to_string(),
        BTreeMap::from([
            (
                "test.json".to_owned(),
                br#"{"kind":"chatgpt","credential":{"identity":"account-a","slot":"oauth"}}"#
                    .to_vec(),
            ),
            (
                "base.json".to_owned(),
                br#"{"kind":"chatgpt","credential":{"identity":"base","slot":"oauth"}}"#.to_vec(),
            ),
            (
                "foreign.json".to_owned(),
                br#"{"inherits":"base","credential":{"identity":"account-b","slot":"oauth"}}"#
                    .to_vec(),
            ),
        ]),
    );
    (source, destination)
}

/// A name/tag cannot grant private replay authority; only matching published
/// routes in one known component with matching frozen wire settings qualify.
#[test]
fn provider_switch_private_alias_compatibility_requires_frozen_route_authority() {
    for invalid in [
        "none",
        "external",
        "other-owner",
        "ambiguous-source",
        "ambiguous-destination",
        "missing-source",
        "missing-parent",
        "removed-source",
        "public-source",
        "public-destination",
        "other-model",
        "different-responses-mode",
    ] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
        let (source, destination) = if invalid == "other-model" {
            let owner = h.provider_runtime.model_routes[&ModelId::from("test/model")].clone();
            install_aliases_on(&mut h, owner, "test/gpt-5.6-sol".into())
        } else {
            install_private_aliases(&mut h)
        };
        let connection = h.provider_runtime.model_routes[&destination].clone();
        let extension = h.extensions.entries.get_mut(&connection).expect("provider");
        let settings = h
            .config
            .provider_settings_snapshots
            .get_mut(extension.name.as_str())
            .expect("settings");
        match invalid {
            "external" => {
                extension
                    .supervised_config
                    .as_mut()
                    .expect("config")
                    .component = None
            }
            "other-owner" => {
                h.provider_runtime
                    .model_routes
                    .insert(source.clone(), crate::test_connection_id("other"));
            }
            "ambiguous-source" | "ambiguous-destination" => {
                let model = if invalid == "ambiguous-source" {
                    &source
                } else {
                    &destination
                };
                h.provider_runtime.models_by_extension.insert(
                    crate::test_connection_id("duplicate-publisher"),
                    vec![h.provider_runtime.model_info[model].clone()],
                );
            }
            "missing-parent" => {
                settings.remove("base.json");
            }
            "missing-source" => {
                settings.remove("test.json");
            }
            "removed-source" => {
                h.provider_runtime.model_routes.remove(&source);
            }
            "public-source" => {
                settings.insert(
                    "test.json".to_owned(),
                    br#"{"kind":"responses","tags":["shell:chatgpt"]}"#.to_vec(),
                );
            }
            "public-destination" => {
                settings.insert(
                    "foreign.json".to_owned(),
                    br#"{"kind":"responses","tags":["shell:chatgpt"]}"#.to_vec(),
                );
            }
            "different-responses-mode" => {
                let info = h
                    .provider_runtime
                    .model_info
                    .get_mut(&source)
                    .expect("source metadata");
                info.supports_parallel_tool_calls = !info.supports_parallel_tool_calls;
            }
            "other-model" | "none" => {}
            _ => unreachable!(),
        }
        assert_eq!(
            h.compatible_provider_replay_sources(&destination)
                .contains(&source),
            invalid == "none",
            "{invalid}",
        );
        h.shutdown().expect("shutdown");
    }
}

/// The actual selection/dispatch path accepts account-only continuation without
/// changing opaque bytes; a destination terminal rejection keeps that history
/// available for switching back, while incompatible selection preserves the
/// model.
#[test]
fn provider_switch_private_alias_dispatch_and_rejection_preserve_opaque_history() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let (source, destination) = install_private_aliases(&mut h);
    assert!(
        h.compatible_provider_replay_sources(&source)
            .contains(&destination)
    );
    let cid = ensure_test_user_agent(&mut h);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .model_override = Some(source.clone());
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(&agent_id),
    );
    let prompt = read_nth_prompt_created(&h, 0);
    let raw =
        r#"{ "z":1e+02, "encrypted_content":"synthetic\u0020prefix", "type" : "compaction" }"#;
    let replacement = ContextItem::Compaction(
        tau_proto::OpaqueProviderItem::from_raw_json(raw).expect("opaque replacement"),
    );
    let mut response = provider_text_response(&prompt.agent_prompt_id, prompt.agent_id, "unused");
    response.output_items = vec![replacement.clone()];
    h.handle_provider_response_finished(response)
        .expect("compact");
    let requests = request_count(&h);

    // The published unrelated model is rejected before changing the override.
    let incompatible: ModelId = "foreign/model".into();
    let mut info = h.provider_runtime.model_info[&destination].clone();
    info.id = incompatible.clone();
    h.provider_runtime
        .model_info
        .insert(incompatible.clone(), info);
    h.provider_runtime.model_routes.insert(
        incompatible.clone(),
        h.provider_runtime.model_routes[&destination].clone(),
    );
    h.provider_runtime
        .available_models
        .push(incompatible.clone());
    let clears_before_rejection = h.provider_runtime.cache_refresh_clear_count;
    h.handle_ui_agent_model_select(
        crate::harness::harness_connection_id(),
        tau_proto::UiAgentModelSelect {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id.clone()),
            model: incompatible,
        },
    )
    .expect("incompatible selection handled");
    assert_eq!(
        h.provider_runtime.cache_refresh_clear_count,
        clears_before_rejection
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .model_override,
        Some(source.clone())
    );
    for model in [destination.clone(), source.clone()] {
        let clears_before_selection = h.provider_runtime.cache_refresh_clear_count;
        h.handle_ui_agent_model_select(
            crate::harness::harness_connection_id(),
            tau_proto::UiAgentModelSelect {
                session_id: test_session_id("s1"),
                target_agent_id: Some(agent_id.clone()),
                model: model.clone(),
            },
        )
        .expect("select account");
        assert_eq!(
            h.provider_runtime.cache_refresh_clear_count,
            clears_before_selection + 1
        );
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .identity
                .model_override,
            Some(model.clone())
        );
        let index = request_count(&h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("continue".to_owned()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, index);
        assert_eq!(prompt.model, model);
        assert!(prompt.context.flatten().contains(&replacement));
        let mut rejected =
            provider_text_response(&prompt.agent_prompt_id, prompt.agent_id, "unused");
        rejected.output_items.clear();
        rejected.stop_reason = tau_proto::ProviderStopReason::Error;
        h.handle_provider_response_finished(rejected)
            .expect("remote rejection");
        assert_eq!(
            request_count(&h),
            index + 1,
            "no stripping or automatic resend"
        );
    }
    assert_eq!(request_count(&h), requests + 2);
    let tree = h
        .session_runtime
        .agent_store
        .agent(&agent_id)
        .expect("tree");
    assert!(
        crate::prompt::assemble_prompt_context_from(tree, tree.head())
            .context
            .flatten()
            .contains(&replacement)
    );
    h.shutdown().expect("shutdown");
}

/// Selects a synthetic second provider on the existing quiet test route.
fn select_foreign_provider(h: &mut Harness, cid: &AgentId) {
    let source: tau_proto::ModelId = "test/model".into();
    let destination: tau_proto::ModelId = "foreign/model".into();
    let mut info = h.provider_runtime.model_info[&source].clone();
    info.id = destination.clone();
    h.provider_runtime
        .model_info
        .insert(destination.clone(), info);
    h.provider_runtime.model_routes.insert(
        destination.clone(),
        h.provider_runtime.model_routes[&source].clone(),
    );
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(cid)
        .expect("agent")
        .identity
        .model_override = Some(destination);
}

/// Counts actual materializations, not selection acknowledgements.
fn request_count(h: &Harness) -> usize {
    event_log_events(h)
        .iter()
        .filter(|event| matches!(event, Event::AgentPromptCreated(_)))
        .count()
}

/// The dispatch boundary must refuse an incompatible native replacement before
/// materializing or delivering another paid request, leaving the prefix intact.
#[test]
fn provider_switch_dispatch_refuses_opaque_compaction_before_provider_request() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(&agent_id),
    );
    let prompt = read_nth_prompt_created(&h, 0);
    let replacement = ContextItem::Compaction(
        tau_proto::OpaqueProviderItem::from_raw_json(
            r#"{ "type": "compaction", "encrypted_content": "synthetic" }"#,
        )
        .expect("opaque replacement"),
    );
    let mut response = provider_text_response(&prompt.agent_prompt_id, prompt.agent_id, "unused");
    response.output_items = vec![replacement.clone()];
    h.handle_provider_response_finished(response)
        .expect("compact");
    let requests = request_count(&h);
    select_foreign_provider(&mut h, &cid);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("continue elsewhere".to_owned()))
        .expect("activation handled");
    assert_eq!(request_count(&h), requests);
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event, Event::HarnessNotice(notice) if notice.message.contains("Cannot switch provider")
    )));
    let tree = h
        .session_runtime
        .agent_store
        .agent(&agent_id)
        .expect("tree");
    assert!(
        crate::prompt::assemble_prompt_context_from(tree, tree.head())
            .context
            .flatten()
            .contains(&replacement)
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .in_flight_prompt
            .is_none()
    );
    h.shutdown().expect("shutdown");
}

/// Ordinary dispatch must actually send the portable projection and publish a
/// UI-only diagnostic once, rather than merely testing a conversion helper.
#[test]
fn provider_switch_dispatch_warns_once_and_sends_portable_history() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("first".to_owned()))
        .expect("dispatch");
    let first = read_nth_prompt_created(&h, 0);
    let mut response =
        provider_text_response(&first.agent_prompt_id, first.agent_id, "portable answer");
    response.output_items.insert(
        0,
        ContextItem::Reasoning(
            tau_proto::OpaqueProviderItem::from_raw_json(
                r#"{ "type": "reasoning", "encrypted_content": "synthetic" }"#,
            )
            .expect("reasoning"),
        ),
    );
    h.handle_provider_response_finished(response)
        .expect("finish");
    select_foreign_provider(&mut h, &cid);
    for _ in 0..2 {
        let index = request_count(&h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("continue".to_owned()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, index);
        assert!(
            !prompt
                .context
                .flatten_iter()
                .any(|item| matches!(item, ContextItem::Reasoning(_)))
        );
        assert!(
            serde_json::to_string(&prompt.context)
                .expect("context")
                .contains("portable answer")
        );
        h.handle_provider_response_finished(provider_text_response(
            &prompt.agent_prompt_id,
            prompt.agent_id,
            "continued",
        ))
        .expect("finish");
    }
    let warnings = event_log_events(&h)
        .into_iter()
        .filter(|event| {
            matches!(
                event, Event::HarnessNotice(notice)
                    if notice.message.contains("continuation is best effort")
                        && notice.purpose == tau_proto::NoticePurpose::Diagnostic
            )
        })
        .count();
    assert_eq!(warnings, 1);
    h.shutdown().expect("shutdown");
}

/// Custom model-aware fragments follow the effective model across switches.
#[test]
fn custom_prompt_fragment_follows_effective_model_switches() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path().join("state")).expect("start");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    let original: ModelId = "test/model".into();
    let owner = h.provider_runtime.model_routes[&original].clone();
    let metadata = h.provider_runtime.model_info[&original].clone();
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("selected role")
        .prompt_fragments
        .push(tau_config::settings::RolePromptFragment {
            section: None,
            name: "example.model-context".to_owned(),
            priority: tau_proto::PromptPriority::new(900),
            text: r#"{{#if (array_contains model.tags "example:backend")~}}
{{#if (regex_match model.name "^example-model(-[0-9]+)?$")~}}
Example model context.
{{/if~}}
{{/if~}}"#
                .into(),
        });

    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("selected role")
        .prompt_fragments
        .push(tau_config::settings::RolePromptFragment {
            name: "example.tail".into(),
            section: Some(tau_proto::PromptSection::Epilogue),
            priority: tau_proto::PromptPriority::new(0),
            text: "Provider suffix.".into(),
        });
    let cases = [
        (
            "first-account/example-model-12",
            Some("example:backend"),
            true,
        ),
        ("second-account/example-model-12", None, false),
        (
            "second-account/example-model-preview",
            Some("example:backend"),
            false,
        ),
        (
            "second-account/example-model",
            Some("example:backend"),
            true,
        ),
        ("miko/gpt-6.2-astra", Some("backend:codex"), false),
        (
            "first-account/example-model-12",
            Some("example:backend"),
            true,
        ),
    ];
    for (name, tag, expected) in cases {
        let model: ModelId = name.into();
        let mut info = metadata.clone();
        info.id = model.clone();
        if let Some(tag) = tag {
            info.tags.push(tau_proto::ModelTag::new(tag));
        }
        h.provider_runtime.model_info.insert(model.clone(), info);
        h.provider_runtime
            .model_routes
            .insert(model.clone(), owner.clone());
        if !h.provider_runtime.available_models.contains(&model) {
            h.provider_runtime.available_models.push(model.clone());
        }
        h.handle_ui_agent_model_select(
            crate::harness::harness_connection_id(),
            tau_proto::UiAgentModelSelect {
                session_id: test_session_id("s1"),
                target_agent_id: Some(agent_id.clone()),
                model: model.clone(),
            },
        )
        .expect("select model");

        let index = request_count(&h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("continue".to_owned()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, index);
        assert_eq!(prompt.model, model);
        let (prefix, tail) = prompt
            .system_prompt
            .split_at(prompt.reusable_system_prompt_bytes.expect("stock boundary"));
        assert!(tail.contains("Provider suffix."));
        assert!(!prefix.contains("Provider suffix."));
        assert_eq!(prefix.contains("Example model context."), expected);
        assert_eq!(
            prompt
                .system_prompt
                .matches("Example model context.")
                .count(),
            usize::from(expected),
            "{name}"
        );
        if tag == Some("backend:codex") {
            assert!(
                !prompt
                    .system_prompt
                    .contains("## Follow-through and verification")
            );
        }
        h.handle_provider_response_finished(provider_text_response(
            &prompt.agent_prompt_id,
            prompt.agent_id,
            "continued",
        ))
        .expect("finish");
    }
    h.shutdown().expect("shutdown");
}

fn park_switch(h: &mut Harness, names: &[tau_proto::EventName]) -> Arc<Mutex<Vec<RoutedFrame>>> {
    let interceptor = connect_test_tool(h, "switch-owner");
    h.handle_extension_event(
        "switch-owner",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: names.iter().cloned().map(EventSelector::Exact).collect(),
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register");
    interceptor
}

fn pass_switch(h: &mut Harness, frames: &Mutex<Vec<RoutedFrame>>) {
    frames.lock().expect("interceptor").clear();
    h.handle_extension_event(
        "switch-owner",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass");
}

fn reasoning(label: &str) -> ContextItem {
    ContextItem::Reasoning(
        tau_proto::OpaqueProviderItem::from_raw_json(format!(
            r#"{{"type":"reasoning","encrypted_content":"{label}"}}"#
        ))
        .expect("reasoning"),
    )
}

#[test]
fn provider_switch_alias_removed_during_dispatch() {
    for private in [false, true] {
        check_alias_removed(private);
    }
}

fn check_alias_removed(private: bool) {
    use tau_proto::EventName;
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let frames = connect_ready_configured_extension(
        &mut h,
        "accounts",
        "accounts",
        tau_proto::ClientKind::Provider,
    );
    let owner = crate::test_connection_id("accounts");
    let (a, b) = install_aliases_on(&mut h, owner.clone(), "test/gpt-5.6-luna".into());
    let cid = ensure_test_user_agent(&mut h);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .model_override = Some(a.clone());
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("first".into()))
        .expect("dispatch");
    let first = read_nth_prompt_created(&h, 0);
    let mut response = provider_text_response(&first.agent_prompt_id, first.agent_id, "portable");
    if private {
        response.output_items.insert(0, reasoning("a"));
    }
    h.handle_provider_response_finished(response)
        .expect("finish");
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .model_override = Some(b.clone());
    h.extensions
        .entries
        .get_mut(&owner)
        .expect("provider")
        .peer_capabilities
        .insert(tau_proto::PeerCapability::ProviderAttemptAdmission);
    // Queue the declaration behind the checkpoint. A nested outer-turn
    // intercept then queues prompt-start behind that declaration, so the
    // alias is valid during projection but missing at prompt-start commit.
    let gate = park_switch(
        &mut h,
        &[
            EventName::AGENT_INFERENCE_DISPATCH_STARTED,
            EventName::AGENT_OUTER_TURN_STARTED,
            EventName::AGENT_PROMPT_STARTED,
        ],
    );
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("next".into()))
        .expect("dispatch");
    let preparation = frames
        .lock()
        .expect("frames")
        .iter()
        .find_map(|frame| match peel_inner_event(&frame.frame) {
            Some(Event::AgentProviderAttemptPrepareRequested(request)) => Some(request.clone()),
            _ => None,
        })
        .expect("preparation");
    h.handle_extension_event_inner(
        &owner,
        Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
            provider: b.provider.clone(),
            profile_epoch: 1,
        }),
    )
    .expect("profile");
    for stage in [
        tau_proto::ProviderAttemptAdmissionStage::Prepared,
        tau_proto::ProviderAttemptAdmissionStage::Ready,
    ] {
        super::provider_retry::report_admission(&mut h, &owner, &preparation, 1, stage);
    }
    assert!(matches!(
        intercepted_payload(&gate).0,
        Event::AgentInferenceDispatchStarted(_)
    ));
    h.handle_extension_event(
        &owner,
        TestProtocolItem::Event(Event::ProviderModelsDeclared(
            tau_proto::ProviderModelsDeclared {
                models: vec![h.provider_runtime.model_info[&b].clone()],
            },
        )),
    )
    .expect("declaration");
    pass_switch(&mut h, &gate);
    assert!(matches!(
        intercepted_payload(&gate).0,
        Event::AgentOuterTurnStarted(_)
    ));
    assert!(h.compatible_provider_replay_sources(&b).contains(&a));
    pass_switch(&mut h, &gate);
    assert!(matches!(
        intercepted_payload(&gate).0,
        Event::AgentPromptStarted(_)
    ));
    assert!(!h.provider_runtime.model_routes.contains_key(&a));
    assert_eq!(h.provider_runtime.model_routes[&b], owner);
    pass_switch(&mut h, &gate);
    let id = &preparation.agent_prompt_id;
    let mut executions = 0;
    let mut releases = 0;
    for frame in frames.lock().expect("frames").iter() {
        match peel_inner_event(&frame.frame) {
            Some(Event::AgentProviderAttemptExecuteRequested(execute)) => {
                assert_eq!(execute.admission_id, preparation.admission_id);
                assert_eq!(context_text_count(&execute.prompt, "portable"), 1);
                executions += 1;
            }
            Some(Event::AgentProviderAttemptReleaseRequested(release))
                if release.admission_id == preparation.admission_id =>
            {
                releases += 1
            }
            _ => {}
        }
    }
    assert_eq!(executions, usize::from(!private));
    assert_eq!(releases, usize::from(private));
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::AgentPromptStarted(start) if start.agent_prompt_id == *id)
        ),
        usize::from(!private)
    );
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::ProviderResponseFinished(r) if r.agent_prompt_id == *id && r.stop_reason == tau_proto::ProviderStopReason::Error)
        ),
        usize::from(private)
    );
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let tree = h.session_runtime.agent_store.agent(&agent).expect("tree");
    assert_eq!(
        crate::prompt::assemble_prompt_context_from(tree, tree.head())
            .context
            .flatten()
            .contains(&reasoning("a")),
        private
    );
    h.shutdown().expect("shutdown");
}

/// Failed deliveries neither consume the first omission warning nor reset
/// suppression for the last destination that actually accepted a request.
#[test]
fn provider_switch_warnings_follow_delivered_requests() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    select_foreign_provider(&mut h, &cid);
    let gate = park_switch(&mut h, &[tau_proto::EventName::AGENT_PROMPT_CREATED]);
    let a: ModelId = "test/model".into();
    let b: ModelId = "foreign/model".into();
    enum Delivery {
        Success,
        StaleRoute,
        MissingSink,
    }
    use Delivery::*;
    for (model, delivery, warnings) in [
        (&a, Success, 0),
        (&b, StaleRoute, 0),
        (&b, MissingSink, 0),
        (&b, Success, 1),
        (&a, Success, 2),
        (&b, StaleRoute, 2),
        (&b, MissingSink, 2),
        (&a, Success, 2),
    ] {
        h.agent_runtime
            .agent_registry
            .agents
            .get_mut(&cid)
            .expect("agent")
            .identity
            .model_override = Some(model.clone());
        let route = h.provider_runtime.model_routes[model].clone();
        if matches!(delivery, MissingSink) {
            h.provider_runtime
                .model_routes
                .insert(model.clone(), crate::test_connection_id("missing-provider"));
        }
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("continue".into()))
            .expect("dispatch");
        let Event::AgentPromptCreated(prompt) = intercepted_payload(&gate).0 else {
            panic!("expected prompt")
        };
        assert_eq!(&prompt.model, model);
        let id = &prompt.agent_prompt_id;
        assert!(!h.provider_runtime.pending_prompts.contains_key(id));
        if matches!(delivery, Success) {
            pass_switch(&mut h, &gate);
            assert!(h.provider_runtime.pending_prompts.contains_key(id));
            if model == &a && 0 < warnings {
                let items = prompt.context.flatten();
                assert!(items.contains(&reasoning("a")));
                assert!(!items.contains(&reasoning("b")));
            }
            let mut response = provider_text_response(id, prompt.agent_id, "answer");
            response
                .output_items
                .insert(0, reasoning(if model == &a { "a" } else { "b" }));
            h.handle_provider_response_finished(response)
                .expect("finish");
        } else {
            if matches!(delivery, StaleRoute) {
                h.provider_runtime
                    .model_routes
                    .remove(model)
                    .expect("route");
            }
            pass_switch(&mut h, &gate);
            assert!(!h.provider_runtime.pending_prompts.contains_key(id));
            assert_eq!(
                event_log_count(
                    &h,
                    |e| matches!(e, Event::ProviderResponseFinished(r) if r.agent_prompt_id == *id && r.stop_reason == tau_proto::ProviderStopReason::Error)
                ),
                1
            );
            h.provider_runtime.model_routes.insert(model.clone(), route);
        }
        assert_eq!(
            event_log_count(
                &h,
                |e| matches!(e, Event::HarnessNotice(n) if n.message.contains("continuation is best effort"))
            ),
            warnings
        );
    }
    h.shutdown().expect("shutdown");
}
