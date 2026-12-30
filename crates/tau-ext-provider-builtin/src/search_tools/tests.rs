//! Routed tool lifecycle with a fake worker and real SDK frames.

use std::time::Duration;

use tau_config::settings::Codemode;
use tau_proto::{Event, HarnessInputMessage};

use super::*;
use crate::image_tools::tests::{started, with_transport};

#[test]
fn search_status_preserves_fitting_labels_and_truncates_at_complete_boundaries() {
    use tau_provider_codex::search::Command;

    let label = |query| {
        SearchDisplay::new(&Command::Query(query))
            .state(ToolUseStatus::InProgress, "")
            .args
    };
    for bytes in 62..=64 {
        for suffix in ['x', 'y'] {
            let query = format!("{}{suffix}", "q".repeat(bytes - 1));
            assert_eq!(label(query.clone()), query);
        }
    }
    assert_eq!(label("q".repeat(65)), format!("{}…", "q".repeat(61)));
    let prefix = "q".repeat(60);
    assert_eq!(label(format!("{prefix}éab")), format!("{prefix}éab"));
    assert_eq!(label(format!("{prefix}éabc")), format!("{prefix}…"));
    let prefix = "q".repeat(56);
    assert_eq!(label(format!("{prefix}\n")), format!("{prefix}\\u{{000A}}"));
    assert_eq!(label(format!("{prefix}\nx")), format!("{prefix}…"));
}

#[test]
fn standalone_search_rejections_explain_the_constraint_before_loading_credentials() {
    let cases = [
        (
            serde_json::json!({"query": "é".repeat(2049)}),
            None,
            "query must be at most 4096 UTF-8 bytes",
        ),
        (
            serde_json::json!({"open": "expected-ref", "find": "   "}),
            None,
            "find must not be empty or whitespace-only",
        ),
        (
            serde_json::json!({"open": "sensitive-ref", "click": 2}),
            Some(vec!["example.org".into()]),
            "domain-restricted searches accept only query",
        ),
        (
            serde_json::json!({"query": "valid"}),
            Some(vec![]),
            "domain-restricted searches require a nonempty domain allowlist",
        ),
    ];
    let frames = with_transport(|handle, waker| {
        let mut runtime = crate::tests::observation_test_runtime();
        runtime.worker_waker = Some(waker);
        runtime.images.tools.session = Some("session".parse().expect("session"));
        runtime.load_prompt_profiles = |_| panic!("rejected calls must never load credentials");
        runtime.searches.executor =
            Some(|_, _| panic!("rejected calls must never reach transport"));
        let provider = ProviderName::new("personal");
        let mut call = started();
        call.tool_name = StandaloneSearch::tool_name(&provider);
        runtime
            .searches
            .declarations
            .insert(call.tool_name.clone(), provider);
        call.invocation_policy.standalone_search = Some(Box::new(StandaloneSearch {
            model: "personal/gpt-6-sol".into(),
            access: tau_proto::ProviderWebSearchAccess::Cached,
            context_size: None,
        }));
        for (i, (args, domains, _)) in cases.iter().enumerate() {
            call.call_id = format!("invalid-{i}").into();
            call.arguments = tau_proto::json_to_cbor(args);
            call.invocation_policy
                .allowed_web_domains
                .clone_from(domains);
            runtime
                .handle_event(Event::ToolStarted(call.clone()), handle)
                .expect("rejected call");
        }
        assert!(runtime.searches.calls.is_empty());
        assert!(runtime.worker_rx.try_recv().is_err());
    });
    let events = frames.iter().filter_map(|frame| match frame {
        HarnessInputMessage::Emit(emit) => Some(emit.event.as_ref()),
        _ => None,
    });
    assert_eq!(events.clone().count(), cases.len());
    for (event, (_, _, diagnostic)) in events.zip(cases) {
        let Event::ToolErrorReported(error) = event else {
            panic!("unexpected event {event:?}");
        };
        assert_eq!(error.message, "invalid-arguments");
        let mut text = String::new();
        tau_proto::write_provider_tool_result_text(
            error.details.as_ref().expect("diagnostic"),
            tau_proto::ProviderToolResultStatus::Error {
                message: &error.message,
            },
            &mut text,
        )
        .expect("render");
        assert_eq!(text, format!("error: invalid-arguments\n\n{diagnostic}"));
    }
}

fn profiles() -> BuiltinProviderProfiles {
    let mut profiles = BuiltinProviderProfiles::default();
    let mut profile = crate::ChatGptProfile::default();
    profile.auth.access_token = "synthetic".into();
    profiles.providers.insert(
        ProviderName::new("personal"),
        BuiltinProviderProfile::Chatgpt(profile),
    );
    profiles
}

/// Only routed starts with matching hidden authority reach the selected
/// profile. Duplicate starts, cancellation and disconnect never resend work.
#[test]
fn standalone_search_live_owner_and_cancellation() {
    let frames = with_transport(|handle, waker| {
        let mut profiles = profiles();
        assert!(declarations(&profiles).is_empty());
        profiles.apply_codemode(&Codemode::ExecOnly.into());
        let [registration]: [_; 1] = declarations(&profiles)
            .try_into()
            .expect("one scoped search");
        let mut runtime = crate::tests::observation_test_runtime();
        runtime.configuration.codemode = Codemode::ExecOnly.into();
        runtime.worker_waker = Some(waker);
        runtime.images.tools.session = Some("session".parse().expect("session"));
        let mut call = started();
        call.arguments = tau_proto::json_to_cbor(&serde_json::json!({"query":"two words"}));
        call.tool_name = registration.tool.name;
        runtime.searches.declarations.insert(
            call.tool_name.clone(),
            registration.tool.provider_scope.expect("scope"),
        );
        runtime.searches.executor = Some(|request, _| {
            if matches!(
                request.command(),
                tau_provider_codex::search::Command::Find { .. }
            ) {
                return Err("native search timed out");
            }
            Ok("résult\nturn0search0".into())
        });
        runtime.load_prompt_profiles = |_| panic!("no credentials for unbound calls");
        runtime
            .handle_event(Event::ToolStarted(call.clone()), handle)
            .expect("unbound rejected");
        call.invocation_policy.standalone_search = Some(Box::new(StandaloneSearch {
            model: "other/gpt-6-sol".into(),
            access: tau_proto::ProviderWebSearchAccess::Cached,
            context_size: None,
        }));
        call.call_id = "other".into();
        runtime
            .handle_event(Event::ToolStarted(call.clone()), handle)
            .expect("other account rejected");
        call.invocation_policy
            .standalone_search
            .as_mut()
            .expect("binding")
            .model = "personal/gpt-6-sol".into();
        runtime.load_prompt_profiles = |provider| {
            assert_eq!(provider, Some(&ProviderName::new("personal")));
            self::profiles()
        };
        call.call_id = "invalid".into();
        call.arguments = tau_proto::json_to_cbor(&serde_json::json!({
            "open":"turn0search0", "lineno":2, "click":3,
        }));
        runtime
            .handle_event(Event::ToolStarted(call.clone()), handle)
            .expect("ambiguous command rejected");

        for (phase, args) in [
            (
                "query",
                serde_json::json!({"query": format!("π\n\u{202e}{}", "é".repeat(80))}),
            ),
            (
                "open",
                serde_json::json!({"open": "https://user:password@example.org/private?token=secret", "lineno": 42}),
            ),
            (
                "find",
                serde_json::json!({"open": "turn0search0", "find": "a needle"}),
            ),
            (
                "click",
                serde_json::json!({"open": "turn0search0", "click": 7}),
            ),
            ("disconnect", serde_json::json!({"open": "turn0search0"})),
        ] {
            call.call_id = phase.into();
            call.arguments = tau_proto::json_to_cbor(&args);
            for _ in 0..2 {
                runtime
                    .handle_event(Event::ToolStarted(call.clone()), handle)
                    .expect("start");
            }
            let WorkerMessage::SearchFinished { call_id, result } = runtime
                .worker_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("worker")
            else {
                panic!("unexpected worker")
            };
            if phase == "click" {
                for _ in 0..2 {
                    runtime.searches.cancel(&call_id, handle).expect("cancel");
                }
            }
            if phase == "disconnect" {
                runtime.begin_input_shutdown();
            }
            runtime
                .searches
                .finish(call_id, result, handle)
                .expect("finish");
            assert!(runtime.searches.calls.is_empty());
            assert!(runtime.worker_rx.try_recv().is_err());
        }
    });
    let events = frames
        .iter()
        .filter_map(|frame| match frame {
            HarnessInputMessage::Emit(emit) => Some(emit.event.as_ref()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let [
        Event::ToolErrorReported(unbound),
        Event::ToolErrorReported(wrong_account),
        Event::ToolErrorReported(invalid),
        Event::ToolProgressReported(query_progress),
        Event::ToolResultReported(query),
        Event::ToolProgressReported(open_progress),
        Event::ToolResultReported(open),
        Event::ToolProgressReported(find_progress),
        Event::ToolErrorReported(find),
        Event::ToolProgressReported(click_progress),
        Event::ToolCancelledReported(click),
        Event::ToolProgressReported(disconnect_progress),
    ] = events.as_slice()
    else {
        panic!("unexpected frames {events:?}")
    };
    for error in [unbound, wrong_account, invalid] {
        assert!(error.display.is_none());
    }
    for (progress, mode) in [
        (query_progress, "query"),
        (open_progress, "open"),
        (find_progress, "find"),
        (click_progress, "click"),
        (disconnect_progress, "open"),
    ] {
        assert!(progress.message.is_none() && progress.progress.is_none());
        let display = progress.display.as_ref().expect("pending row");
        assert_eq!(display.mode, mode);
        assert_eq!(display.status, ToolUseStatus::InProgress);
        assert!(display.stats.is_empty());
    }

    let query_args = &query_progress.display.as_ref().expect("pending row").args;
    assert!(query_args.starts_with("π\\u{000A}\\u{202E}é"));
    assert!(query_args.ends_with('…'));
    assert!(query_args.len() <= 64);
    assert_eq!(
        open_progress.display.as_ref().expect("pending row").args,
        "example.org line 42"
    );
    assert_eq!(
        find_progress.display.as_ref().expect("pending row").args,
        "a needle in turn0search0"
    );
    assert_eq!(
        click_progress.display.as_ref().expect("pending row").args,
        "turn0search0 link 7"
    );
    assert_eq!(
        disconnect_progress
            .display
            .as_ref()
            .expect("pending row")
            .args,
        "turn0search0"
    );

    for (progress, id, terminal, status, text) in [
        (
            query_progress,
            &query.call_id,
            &query.display,
            ToolUseStatus::Success,
            "ok",
        ),
        (
            open_progress,
            &open.call_id,
            &open.display,
            ToolUseStatus::Success,
            "ok",
        ),
        (
            find_progress,
            &find.call_id,
            &find.display,
            ToolUseStatus::Error,
            "",
        ),
        (
            click_progress,
            &click.call_id,
            &click.display,
            ToolUseStatus::Warning,
            "cancelled",
        ),
    ] {
        assert_eq!(&progress.call_id, id);
        let start = progress.display.as_ref().expect("pending row");
        let end = terminal.as_ref().expect("terminal row");
        assert_eq!(
            (end.mode.as_str(), end.args.as_str()),
            (start.mode.as_str(), start.args.as_str())
        );
        assert_eq!((end.status, end.status_text.as_str()), (status, text));
        assert!(end.payload.is_none());
        if status == ToolUseStatus::Success {
            assert_eq!(end.stats.lines, Some(2));
            assert_eq!(end.stats.bytes, Some(20));
        } else {
            assert!(end.stats.is_empty());
        }
    }
    assert_eq!(find.message, "native search timed out");
    let mut text = String::new();
    tau_proto::write_provider_tool_result_text(
        &query.result,
        tau_proto::ProviderToolResultStatus::Success,
        &mut text,
    )
    .expect("render");
    assert_eq!(
        text,
        "adapter: native\noperation: search\n\nrésult\nturn0search0"
    );
}
