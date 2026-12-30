//! Credential-free xAI compact fixture and malformed-output oracles.

use super::*;

/// Complete provider item, including syntax that reserialization would lose.
pub(crate) const RAW_ITEM: &str =
    r#"{"type":"compaction","id":"cmp_1","encrypted_content":"sealed","extra\u005fkey":1.2300}"#;

/// Parse an opaque replacement with adjacent metadata and usage.
pub(crate) fn parsed_fixture() -> Success {
    let raw = format!(
        r#"{{"object":"response.compaction","id":"cmp_1","future":true,"output":[{{"type":"future_metadata","payload":"ignored"}},{RAW_ITEM},{{"type":"future_notice"}}],"usage":{{"input_tokens":12000,"input_tokens_details":{{"cached_tokens":300}},"output_tokens":800}}}}"#
    );
    parse(raw.as_bytes()).unwrap_or_else(|_| panic!("valid compact response"))
}

/// Exactly one opaque item retains provider JSON syntax and usage.
#[test]
fn compact_response_preserves_one_opaque_item_and_usage() {
    let success = parsed_fixture();
    let ContextItem::Compaction(item) = success.output else {
        panic!("opaque compaction item");
    };
    assert_eq!(item.raw_json(), RAW_ITEM);
    assert_eq!(success.response_id.as_deref(), Some("cmp_1"));
    let usage = success.usage.expect("usage");
    assert_eq!(usage.prompt_sent_tokens, 12000);
    assert_eq!(usage.prompt_cached_tokens, 300);
    assert_eq!(usage.response_received_tokens, 800);
}

/// Only a complete identified envelope can supply accounting. The replacement
/// is independently validated, including when cancellation wins over rejection.
#[test]
fn rejected_compact_output_preserves_only_valid_envelope_accounting() {
    for output in [
        "",
        r#","output":{}"#,
        r#","output":[]"#,
        r#","output":[{"type":"message","id":"msg_1"}]"#,
        r#","output":[{"type":"compaction","id":"cmp_1"}]"#,
        r#","output":[{"type":"compaction","id":"other","encrypted_content":"x"}]"#,
        r#","output":[{"type":"compaction","id":"cmp_1","encrypted_content":"x"},{"type":"message"}]"#,
    ] {
        for (usage, expected) in [
            ("", None),
            (
                r#","usage":{"input_tokens":0,"output_tokens":0,"input_tokens_details":{"cached_tokens":"bad"}}"#,
                None,
            ),
            (
                r#","usage":{"input_tokens":0,"output_tokens":0,"input_tokens_details":[]}"#,
                None,
            ),
            (
                r#","usage":{"input_tokens":0,"output_tokens":0,"input_tokens_details":{"cached_tokens":null}}"#,
                Some((0, 0)),
            ),
            (r#","usage":{"input_tokens":3,"output_tokens":"bad"}"#, None),
            (
                r#","usage":{"input_tokens":0,"output_tokens":0}"#,
                Some((0, 0)),
            ),
            (
                r#","usage":{"input_tokens":120,"output_tokens":9}"#,
                Some((120, 9)),
            ),
        ] {
            let response =
                format!(r#"{{"object":"response.compaction","id":"cmp_1"{output}{usage}}}"#);
            let rejected = parse(response.as_bytes()).err().expect("reject output");
            let Outcome::Canceled {
                dispatched: true,
                accounting,
            } = classify(Err(Failure::Rejected(rejected)), true, true)
            else {
                panic!("canceled rejection")
            };
            assert_eq!(accounting.provider_response_id.as_deref(), Some("cmp_1"));
            assert_eq!(
                accounting
                    .usage
                    .map(|u| (u.prompt_sent_tokens, u.response_received_tokens)),
                expected
            );
        }
    }
    for invalid in [
        r#"{"object":"response","id":"cmp_1","usage":{"input_tokens":1,"output_tokens":2}}"#,
        r#"{"object":"response.compaction","id":"","usage":{"input_tokens":1,"output_tokens":2}}"#,
        r#"{"object":"response.compaction","id":"cmp_1","usage":{"input_tokens":1,"output_tokens":2}"#,
    ] {
        let accounting = parse(invalid.as_bytes()).err().expect("reject envelope");
        assert!(accounting.usage.is_none());
        assert!(accounting.provider_response_id.is_none());
    }
}

/// A stalled HTTP phase observes cancellation instead of waiting for the
/// five-minute absolute deadline or keeping provider output alive.
#[test]
fn stalled_unary_receive_observes_cancellation() {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut checks = 0;
    let result = runtime.block_on(wait(
        std::future::pending::<()>(),
        Instant::now() + Duration::from_secs(5),
        &mut || {
            checks += 1;
            true
        },
    ));
    assert!(result.is_err());
    assert_eq!(checks, 1);
}

/// Final cancellation after a fully parsed provider item still discards the
/// output; the wire may be paid, but the transaction cannot install it.
#[test]
fn final_cancellation_wins_after_successful_parse() {
    let success = parse(br#"{"object":"response.compaction","id":"cmp_1","output":[{"type":"compaction","id":"cmp_1","encrypted_content":"sealed"}],"usage":{"input_tokens":120,"input_tokens_details":{"cached_tokens":23},"output_tokens":9}}"#)
        .unwrap_or_else(|_| panic!("valid item"));
    let Outcome::Canceled {
        dispatched: true,
        accounting,
    } = classify(Ok(success), true, true)
    else {
        panic!("cancellation wins")
    };
    let usage = accounting.usage.expect("paid attempt");
    assert_eq!(
        (
            usage.prompt_sent_tokens,
            usage.prompt_cached_tokens,
            usage.response_received_tokens
        ),
        (120, 23, 9)
    );
    assert!(matches!(
        classify(Err(Failure::Terminal), true, false),
        Outcome::Canceled {
            dispatched: false,
            ..
        }
    ));
}

/// An absolute deadline before semantic acceptance is retryable, but sticky
/// cancellation still wins and unknown failure attribution never authorizes
/// another paid request.
#[test]
fn pre_output_deadline_is_retryable_without_overriding_cancellation() {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let failure = runtime
        .block_on(wait(
            std::future::pending::<()>(),
            Instant::now() + Duration::from_millis(5),
            &mut || false,
        ))
        .expect_err("absolute deadline");
    assert!(
        matches!(classify(Err(failure), false, true), Outcome::Retryable {
        decision, dispatched: true,
    } if decision.class == RetryClass::Transport)
    );
    assert!(matches!(
        classify(
            Err(Failure::Transient(RetryDecision::new(
                RetryClass::Transport
            ))),
            true,
            true
        ),
        Outcome::Canceled {
            dispatched: true,
            ..
        }
    ));
    assert!(matches!(
        classify(Err(Failure::Terminal), false, true),
        Outcome::Failed {
            dispatched: true,
            ..
        }
    ));
}
