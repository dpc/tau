use std::fmt::Write as _;

use serde_json::{Value, json};

use super::*;

fn choice(delta: Value, reason: Value) -> Value {
    json!({"choices": [{"index":0, "delta":delta, "finish_reason":reason}]})
}

fn call() -> Value {
    json!({"index":0, "id":"call-a","type":"function","function":{"name":"shell","arguments":"{\"cmd\":\"true\"}"}})
}

fn tools(calls: &[Value]) -> Value {
    json!({"tool_calls":calls})
}

fn attempt(events: &[Value], tail: &str) -> AttemptOutcome {
    run_stream(events, tail, false, &mut |_| {})
}

fn run_stream(
    events: &[Value],
    tail: &str,
    compact: bool,
    update: &mut impl FnMut(AttemptUpdate<'_>),
) -> AttemptOutcome {
    let mut body = String::new();
    for event in events {
        let _ = write!(&mut body, "data: {event}\n\n");
    }
    body.push_str(tail);
    let server = spawn_sse_server(body);
    let mut configured = provider();
    configured.base_url = format!("http://{}/v1", server.address());
    let mut resolved = resolved_provider(&configured);
    let mut created = prompt();
    if compact {
        created.operation = tau_proto::PromptOperation::StandaloneCompaction;
        created
            .context
            .blocks
            .push(tau_proto::ContextBlock::UserInput(
                tau_proto::UserInputBlock {
                    items: vec![ContextItem::CompactionTrigger],
                },
            ));
        resolved.local_summary_compaction = LocalSummaryCompactionConfig::default_for(8192);
    }
    let outcome = run_attempt(
        &created,
        &resolved,
        &configured.models[0],
        false,
        update,
        &mut || false,
        &tau_provider::OutboundNetworkPolicy::from_environment(BTreeMap::new(), None),
    );
    server.finish();
    outcome
}

const DONE: &str = "data: [DONE]\n\n";

fn assert_protocol_error(outcome: AttemptOutcome) {
    assert!(
        matches!(
            outcome,
            AttemptOutcome::Terminal(AttemptFailure {
                stop_reason: ProviderStopReason::Error,
                failure_kind: None,
                ..
            })
        ),
        "{outcome:?}"
    );
}

#[test]
fn finish_is_final_but_allows_identical_repeats_and_accounting() {
    let reasons = ["stop", "tool_calls", "length"];
    for first in reasons {
        for second in reasons {
            let events = [
                choice(tools(&[call()]), json!(first)),
                choice(
                    json!({"role":"assistant","content":"","reasoning":null,"tool_calls":[],"extra":1}),
                    json!(second),
                ),
                choice(json!({"tool_calls":null}), Value::Null),
                json!({"choices":[], "usage":{"completion_tokens":9}}),
            ];
            let outcome = attempt(&events, DONE);
            if first != second {
                assert_protocol_error(outcome);
                continue;
            }
            let AttemptOutcome::Completed(success) = outcome else {
                panic!("{outcome:?}")
            };
            assert_eq!(
                success
                    .usage
                    .expect("trailing usage")
                    .response_received_tokens,
                9
            );
            assert_eq!(success.output_items.len(), 1);
        }
    }
}

#[test]
fn late_output_neither_mutates_nor_reaches_progress() {
    for (reason, late) in [
        ("stop", tools(&[call()])),
        ("stop", json!({"content":"<thi"})),
        ("length", json!({"content":" "})),
        ("length", json!({"reasoning":"late"})),
        ("length", json!({"thinking":" "})),
        ("length", json!({"reasoning_content":"late"})),
        ("tool_calls", tools(&[json!({"index":0,"id":"other"})])),
        (
            "tool_calls",
            tools(&[json!({"index":0,"function":{"name":"other"}})]),
        ),
        (
            "tool_calls",
            tools(&[json!({"index":0,"function":{"arguments":"more"}})]),
        ),
        (
            "tool_calls",
            tools(&[json!({"index":1,"function":{"name":"late"}})]),
        ),
        ("tool_calls", tools(&[json!({})])),
    ] {
        let delta = if reason == "tool_calls" {
            tools(&[call()])
        } else {
            json!({"content":"done"})
        };
        let first = choice(delta, json!(reason));
        let last = choice(late, Value::Null);
        let mut state = StreamState::new();
        apply_event(&mut state, &first, &mut |_| {}).expect("accepted event");
        let accepted = state.output_items();
        assert!(apply_event(&mut state, &last, &mut |_| panic!("late progress")).is_err());
        assert_eq!(state.output_items(), accepted);
        assert!(state.pending_content.is_empty());
        assert_protocol_error(run_stream(&[first, last], DONE, false, &mut |update| {
            if let AttemptUpdate::Progress(progress) = update {
                let items = progress.state.output_items();
                assert!(items.is_empty() || items == accepted);
            }
        }));
    }

    let outcome = attempt(
        &[
            choice(json!({"content":"done"}), json!("stop")),
            json!({"error":{"code":429},"choices":[{"delta":{"content":"late"}}]}),
        ],
        DONE,
    );
    assert!(
        matches!(outcome,AttemptOutcome::Retryable{decision,..} if decision.class == RetryClass::Throttle)
    );
}

#[test]
fn bare_eof_requires_completion_but_preserves_accounting() {
    for delta in [
        tools(&[call()]),
        tools(&[json!({"index":0,"function":{"name":"shell","arguments":"{"}})]),
        json!({"content":"partial"}),
        json!({}),
    ] {
        let tail = format!("data: {}", choice(delta.clone(), Value::Null));
        let outcome = attempt(
            &[json!({"id":"response","usage":{"completion_tokens":7}})],
            &tail,
        );
        let AttemptOutcome::Retryable {
            decision,
            progress,
            accounting,
            ..
        } = outcome
        else {
            panic!("{outcome:?}")
        };
        assert_eq!(decision.class, RetryClass::Transport);
        assert_eq!(progress == SemanticProgress::Parsed, delta != json!({}));
        assert_eq!(accounting.provider_response_id.as_deref(), Some("response"));
        assert_eq!(
            accounting
                .usage
                .expect("retained usage")
                .response_received_tokens,
            7
        );
    }
    for tail in ["", "data: {bad"] {
        let AttemptOutcome::Retryable { decision, .. } = attempt(&[], tail) else {
            panic!("retry expected")
        };
        assert_eq!(
            decision.class,
            if tail.is_empty() {
                RetryClass::Transport
            } else {
                RetryClass::Unknown
            }
        );
    }
}

#[test]
fn either_done_or_known_finish_suffices_for_ordinary_streams() {
    for event in [
        choice(tools(&[call()]), Value::Null),
        json!({"choices":[{"delta":tools(&[call()])}]}),
    ] {
        for tail in [DONE, "data: [DONE]"] {
            assert!(matches!(
                attempt(std::slice::from_ref(&event), tail),
                AttemptOutcome::Completed(_)
            ));
        }
        assert!(
            matches!(attempt(&[event],""),AttemptOutcome::Retryable{decision,..} if decision.class == RetryClass::Transport)
        );
    }
    for reason in ["stop", "length", "tool_calls"] {
        let tail = format!("data: {}", choice(tools(&[call()]), json!(reason)));
        assert!(matches!(attempt(&[], &tail), AttemptOutcome::Completed(_)));
    }
    let outcome = run_stream(
        &[choice(json!({"content":"unfinished"}), Value::Null)],
        "",
        true,
        &mut |_| {},
    );
    let AttemptOutcome::Terminal(failure) = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(
        failure.failure_kind,
        Some(tau_proto::ProviderFailureKind::RequestRejected)
    );
    assert!(failure.message.contains("required stop terminal"));
}

#[test]
fn ambiguous_or_conflicting_call_fragments_reject_the_batch() {
    let other = json!({"index":1,"function":{"name":"other"}});
    let implicit = json!({"function":{"arguments":"more"}});
    for calls in [
        vec![call(), json!({"index":0,"id":"other"})],
        vec![call(), json!({"index":0,"function":{"name":"other"}})],
        vec![call(), other.clone(), implicit.clone()],
        vec![implicit, other],
    ] {
        let events: Vec<_> = calls
            .into_iter()
            .map(|call| choice(tools(&[call]), Value::Null))
            .collect();
        assert_protocol_error(attempt(&events, DONE));
    }
    for index in [json!(-1), json!("0"), json!({}), json!(1e30)] {
        assert_protocol_error(attempt(
            &[choice(
                tools(&[json!({"index":index,"function":{"name":"shell"}})]),
                Value::Null,
            )],
            DONE,
        ));
    }
}

#[test]
fn split_call_identity_is_atomic_and_does_not_renew_idle_on_repeats() {
    let start = choice(
        tools(&[json!({"index":1}), json!({"function":{"arguments":"{ "}})]),
        Value::Null,
    );
    let named = choice(
        tools(&[json!({"index":0,"function":{"name":"shell"}})]),
        Value::Null,
    );
    let mut state = StreamState::new();
    for event in [&start, &named] {
        apply_event(&mut state, event, &mut |_| {}).expect("accepted event");
    }
    let generation = state.semantic_progress_generation;
    let conflict = choice(
        tools(&[json!({"index":0,"id":"wrong","function":{"name":"other","arguments":"more"}})]),
        Value::Null,
    );
    assert!(apply_event(&mut state, &conflict, &mut |_| {}).is_err());
    assert!(state.tool_call_at_mut(0).id.is_empty());
    assert_eq!(state.tool_call_at_mut(0).arguments, "{ ");
    let repeated = choice(
        tools(&[json!({"index":null,"id":"right","function":{"name":"shell"}})]),
        Value::Null,
    );
    for _ in 0..2 {
        apply_event(&mut state, &repeated, &mut |_| {}).expect("accepted event");
    }
    assert_eq!(state.semantic_progress_generation, generation);
    let end = choice(
        tools(&[json!({"function":{"arguments":"}"}})]),
        json!("tool_calls"),
    );
    let outcome = attempt(&[start, named, repeated.clone(), repeated, end], DONE);
    let AttemptOutcome::Completed(success) = outcome else {
        panic!("{outcome:?}")
    };
    let [ContextItem::ToolCall(item)] = success.output_items.as_slice() else {
        panic!("one call")
    };
    assert_eq!(item.raw_arguments_json.as_deref(), Some("{ }"));
}

#[test]
fn unnamed_calls_cannot_silently_disappear_or_release_siblings() {
    for partial in [
        json!({"index":1,"id":"only"}),
        json!({"index":1,"function":{"arguments":"{}"}}),
    ] {
        for calls in [vec![partial.clone()], vec![call(), partial]] {
            for reason in [json!("stop"), json!("tool_calls"), Value::Null] {
                assert_protocol_error(attempt(&[choice(tools(&calls), reason)], DONE));
            }
            let outcome = attempt(&[choice(tools(&calls), json!("length"))], DONE);
            assert!(
                matches!(outcome,AttemptOutcome::Completed(success) if success.length_cut_off_unnamed_tool)
            );
        }
    }
    let empty = choice(tools(&[json!({})]), json!("stop"));
    assert!(
        matches!(attempt(&[empty],DONE),AttemptOutcome::Retryable{decision,..} if decision.class == RetryClass::Unknown)
    );
}

#[test]
fn malformed_core_delta_cannot_commit_a_valid_prefix() {
    let prefix = choice(json!({"content":"prefix"}), Value::Null);
    for delta in [
        json!(42),
        json!({"content":42}),
        json!({"tool_calls":{}}),
        tools(&[json!("bad")]),
        tools(&[json!({"id":false})]),
        tools(&[json!({"function":[]})]),
        tools(&[json!({"function":{"name":1}})]),
        tools(&[json!({"function":{"arguments":{}}})]),
    ] {
        let outcome = attempt(&[prefix.clone(), choice(delta, json!("stop"))], DONE);
        assert!(
            matches!(&outcome, AttemptOutcome::Terminal(failure) if failure.progress == SemanticProgress::Parsed)
        );
        assert_protocol_error(outcome);
    }
    let compatible = json!({"content":null,"tool_calls":[{"id":null,"function":{"arguments":null,"name":null}}],"extra":42});
    assert!(matches!(
        attempt(&[prefix, choice(compatible, json!("stop"))], DONE),
        AttemptOutcome::Completed(_)
    ));
}

#[test]
fn terminal_error_preserves_only_the_latest_usage() {
    for (usage, expected) in [
        (json!({"completion_tokens":5}), Some(5)),
        (Value::Null, None),
    ] {
        let outcome = attempt(
            &[
                json!({"usage":{"completion_tokens":3}}),
                json!({"usage":usage,"error":{"code":"context_length_exceeded"}}),
            ],
            DONE,
        );
        let AttemptOutcome::Terminal(failure) = outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(
            failure.accounting.usage.map(|u| u.response_received_tokens),
            expected
        );
    }
}
