use super::*;

/// Exercise the daemon's default harness filter and plain stderr format.
pub(super) fn markers(run: impl FnOnce()) -> Vec<String> {
    let log = tempfile::NamedTempFile::new().expect("tracing sink");
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("tau_harness=info,tau_cli=info,warn")
        .with_writer(log.reopen().expect("open sink"))
        .with_ansi(false)
        .finish();
    tracing::subscriber::with_default(subscriber, run);
    path_std_fs::read_to_string(log.path())
        .expect("read trace")
        .lines()
        .filter(|line| line.contains("tau_harness::invalid_tool_call"))
        .map(|line| {
            let (timestamp, token) = line
                .split_once("  INFO tau_harness::invalid_tool_call: ")
                .expect(line);
            assert!(timestamp.ends_with('Z'), "{line}");
            token.to_owned()
        })
        .collect()
}

#[test]
fn invalid_tool_call_markers_exclude_repaired_and_ephemeral_declarations() {
    for ephemeral in [false, true] {
        let td = TempDir::new().expect("test directory");
        let mut h = if ephemeral {
            quiet_provider_harness_ephemeral(td.path())
        } else {
            quiet_provider_harness(td.path())
        }
        .expect("harness");
        h.config.accepted_harness_settings.startup.codemode =
            path_tau_config_settings::Codemode::Disabled.into();
        connect_ready_configured_extension(
            &mut h,
            "fixture",
            "fixture",
            tau_proto::ClientKind::Tool,
        );
        let mut tool = shared_test_tool_spec("private_tool");
        tool.parameters =
            Some(serde_json::json!({"type":"object", "properties":{"count":{"type":"integer"}}}));
        h.tool_routing
            .registry
            .register(&crate::test_connection_id("fixture"), tool);
        let cid = ensure_test_user_agent(&mut h);
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("fixture".into()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        let response = |id, name, count| {
            provider_tool_response(
                &prompt,
                id,
                name,
                tau_proto::json_to_cbor(&serde_json::json!({"count":count})),
            )
        };
        let mut calls = response("private_id", "private_tool", "private_value");
        calls
            .output_items
            .extend(response("unknown", "private_name", "1").output_items);
        calls
            .output_items
            .extend(response("repaired", "private_tool", "2").output_items);
        let rows = markers(|| {
            h.handle_provider_response_finished(calls)
                .expect("dispatch calls")
        });
        if ephemeral {
            assert!(rows.is_empty());
        } else {
            let call = h
                .persisted_tool_call_ref(&cid, &"private_id".into())
                .expect("declaration");
            let id = call.declaration;
            assert_eq!(
                rows,
                [
                    format!("invalid_tool_call_v1:outer:traditional:schema:{id}:0"),
                    format!("invalid_tool_call_v1:outer:traditional:absent_from_snapshot:{id}:1")
                ]
            );
        }
        h.shutdown().expect("shutdown");
    }
}
