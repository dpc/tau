//! Routed tool lifecycle with a fake worker and real SDK frames.

use std::time::Duration;

use tau_config::settings::Codemode;
use tau_proto::{Event, HarnessInputMessage};

use super::*;
use crate::image_tools::tests::{started, with_transport};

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
        runtime.searches.executor = Some(|_, _| Ok("result turn0search0".into()));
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
        for phase in ["success", "cancel", "disconnect"] {
            call.call_id = phase.into();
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
            if phase == "cancel" {
                runtime.searches.cancel(&call_id, handle).expect("cancel");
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
        Event::ToolErrorReported(_),
        Event::ToolErrorReported(_),
        Event::ToolResultReported(result),
        Event::ToolCancelledReported(_),
    ] = events.as_slice()
    else {
        panic!("unexpected frames {events:?}")
    };
    let mut text = String::new();
    tau_proto::write_provider_tool_result_text(
        &result.result,
        tau_proto::ProviderToolResultStatus::Success,
        &mut text,
    )
    .expect("render");
    assert_eq!(
        text,
        "adapter: native\noperation: search\n\nresult turn0search0"
    );
}
