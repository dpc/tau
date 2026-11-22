use std::path as path_std_path;
use std::time::Duration;

use super::*;

/// Every agent address accepts the same lossless duration representation; MAX
/// must not be narrowed to milliseconds or lose precision in the tool parser.
#[test]
fn message_delivery_advice_parses_all_agent_routes_and_rejects_invalid_duration() {
    for recipient in [
        "worker",
        "&local/@worker",
        "&local",
        "&remote",
        "&remote/@worker",
    ] {
        for delay in [
            None,
            Some(Duration::ZERO),
            Some(Duration::from_nanos(123)),
            Some(Duration::MAX),
        ] {
            let mut call = message_call(recipient, "body");
            let CborValue::Map(entries) = &mut call.arguments else {
                unreachable!()
            };
            entries.push((
                CborValue::Text("delivery_delay".into()),
                CborValue::serialized(&delay).expect("duration"),
            ));
            assert_eq!(
                parse_message_args(&call.arguments)
                    .expect("advice")
                    .delivery_delay,
                delay
            );
        }
    }
    for value in [
        CborValue::Bool(true),
        CborValue::Integer((-1).into()),
        tau_proto::json_to_cbor(&serde_json::json!({"secs":-1,"nanos":0})),
    ] {
        let mut call = message_call("worker", "body");
        let CborValue::Map(entries) = &mut call.arguments else {
            unreachable!()
        };
        entries.push((CborValue::Text("delivery_delay".into()), value));
        assert!(parse_message_args(&call.arguments).is_err());
    }
}

/// Native validation diagnostics share the semantic payload constructor; the
/// shared renderer must not turn rejected arguments into model-visible headers.
#[test]
fn native_validation_explanations_render_without_argument_echoes() {
    let arguments = CborValue::Map(vec![
        (CborValue::Text("prompt".into()), CborValue::Bool(false)),
        (CborValue::Text("query".into()), CborValue::Bool(false)),
        (
            CborValue::Text("tool_call_id".into()),
            CborValue::Bool(false),
        ),
        (CborValue::Text("agent_id".into()), CborValue::Bool(false)),
        (
            CborValue::Text("private".into()),
            CborValue::Text("do not echo\n\u{1b}".into()),
        ),
    ]);
    let diagnostics = [
        parse_delegate_args(&arguments).expect_err("delegate error"),
        parse_discovery_args(&arguments, false)
            .err()
            .expect("session list error"),
        parse_discovery_args(&arguments, true)
            .err()
            .expect("agent list error"),
        parse_cancel_args(&arguments).expect_err("cancel error"),
        parse_compaction_args(AGENT_COMPACT_TOOL_NAME, &arguments).expect_err("compact error"),
    ];
    for diagnostic in diagnostics {
        let details = error_output(diagnostic.clone()).expect("explanation");
        let mut text = String::new();
        tau_proto::write_provider_tool_result_text(
            &details,
            tau_proto::ProviderToolResultStatus::Error {
                message: "invalid-arguments",
            },
            &mut text,
        )
        .expect("shared renderer");
        assert_eq!(text, format!("error: invalid-arguments\n\n{diagnostic}"));
        assert!(!text.contains("do not echo"));
        let output = tau_proto::ToolOutput::from_cbor(&details).expect("explicit diagnostic");
        assert!(output.headers().is_empty());
        assert!(output.machine_data().is_none());
    }
}

/// Retried release must expose retained receipt authority and no new append,
/// without a payload or a false claim that the original worker is still live.
#[test]
fn retained_release_receipt_is_payload_free() {
    let response =
        tau_proto::ToolResponse::from_cbor(&message_release::already_delivered_receipt());
    assert!(response.body.is_empty());
    assert_eq!(
        response.render(),
        "status: already_delivered\nreceipt: retained\nnew_message: false"
    );
}

/// The handler-bound parser retains the human diagnostic while redacting the
/// rejected status arguments from durable error details.
#[test]
fn status_errors_redact_rejected_arguments() {
    let arguments = CborValue::Map(vec![
        (
            CborValue::Text("state".to_owned()),
            CborValue::Text("working".to_owned()),
        ),
        (
            CborValue::Text("task_name".to_owned()),
            CborValue::Text(String::new()),
        ),
    ]);
    let (message, details) = status::parse_tool_args(&arguments).expect_err("invalid title");
    assert_eq!(message, "status task_name must not be empty");
    assert_eq!(details, None);
    assert!(!message.contains("working"));
}

/// The status parser lowers every model-reportable state to its matching
/// protocol phase while canonicalizing titles and rejecting internal variants.
#[test]
fn status_arguments_are_closed_and_canonical() {
    let arguments = |state: &str| {
        CborValue::Map(vec![
            (
                CborValue::Text("state".to_owned()),
                CborValue::Text(state.to_owned()),
            ),
            (
                CborValue::Text("task_name".to_owned()),
                CborValue::Text("  trace lifecycle  ".to_owned()),
            ),
        ])
    };

    for (state, phase) in [
        ("working", tau_proto::AgentWorkStatusPhase::Working),
        ("done", tau_proto::AgentWorkStatusPhase::Done),
        ("blocked", tau_proto::AgentWorkStatusPhase::Blocked),
        ("waiting", tau_proto::AgentWorkStatusPhase::Waiting),
    ] {
        let report = parse_status_args(&arguments(state)).expect("model-reportable state");
        assert_eq!(report.phase(), phase, "{state}");
        assert_eq!(report.title(), "trace lifecycle", "{state}");
    }

    for state in ["unknown", "Working", "idle"] {
        assert!(parse_status_args(&arguments(state)).is_err());
    }

    let legacy_title = CborValue::Map(vec![
        (
            CborValue::Text("state".to_owned()),
            CborValue::Text("working".to_owned()),
        ),
        (
            CborValue::Text("title".to_owned()),
            CborValue::Text("trace lifecycle".to_owned()),
        ),
    ]);
    assert_eq!(
        parse_status_args(&legacy_title).expect_err("legacy title must be rejected"),
        "unknown status argument `title`"
    );
}

/// The status parser enforces the exact UTF-8 byte and single-line title
/// contract.
#[test]
fn status_title_validation_uses_utf8_bytes() {
    let make = |title: String| {
        CborValue::Map(vec![
            (
                CborValue::Text("state".to_owned()),
                CborValue::Text("done".to_owned()),
            ),
            (
                CborValue::Text("task_name".to_owned()),
                CborValue::Text(title),
            ),
        ])
    };
    assert!(parse_status_args(&make("é".repeat(80))).is_ok());
    assert!(parse_status_args(&make(format!("{}a", "é".repeat(80)))).is_err());
    for title in [
        "",
        " \t ",
        "two\nlines",
        "control\u{7f}",
        "line\u{2028}separator",
        "paragraph\u{2029}separator",
    ] {
        assert!(parse_status_args(&make(title.to_owned())).is_err());
    }
}

/// Status calls must expose both the requested state and canonical title in the
/// generic display descriptor instead of degrading to a bare lifecycle row.
#[test]
fn status_initial_display_exposes_state_and_title() {
    let call = AgentToolCall {
        call_ref: None,
        id: ToolCallId::from("status-call"),
        name: ToolName::new(STATUS_TOOL_NAME),
        tool_type: ToolType::Function,
        arguments: CborValue::Map(vec![
            (
                CborValue::Text("state".to_owned()),
                CborValue::Text("blocked".to_owned()),
            ),
            (
                CborValue::Text("task_name".to_owned()),
                CborValue::Text("  waiting for maintainer input  ".to_owned()),
            ),
        ]),
    };

    let display = BuiltinState::default()
        .initial_display(&call)
        .expect("valid status display");

    assert_eq!(display.args, "blocked: waiting for maintainer input");
    assert_eq!(display.status, ToolUseStatus::InProgress);
    assert_eq!(display.status_text, tau_proto::PROGRESS_INDICATOR_TEXT);
}

/// Hidden repository verification sub-skills must remain exact-query loadable
/// through the same selection, bounded read, and body extraction path as the
/// model-visible `skill` tool.
#[test]
fn hidden_repository_tool_verification_skills_load_by_exact_query() {
    const PREFIX: &str = "tau-tool-verification-";
    let skills_dir = path_std_path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".agents/skills");
    let loaded = tau_skills::load_skills_from_skill_dirs(&[tau_skills::SkillDir {
        path: skills_dir,
        add_to_prompt_by_default: true,
        source_precedence: None,
    }]);
    assert!(loaded.diagnostics.is_empty());
    let focused: Vec<_> = loaded
        .skills
        .into_iter()
        .filter(|skill| skill.name.starts_with(PREFIX))
        .collect();
    assert!(!focused.is_empty(), "expected focused verification skills");
    let skills: Vec<InternalSkill> = focused
        .into_iter()
        .map(|skill| {
            assert!(
                !skill.disable_model_invocation,
                "{} must remain exact-query loadable",
                skill.name
            );
            InternalSkill {
                name: skill.name.into_string(),
                description: skill.description,
                source: InternalSkillSource::File(skill.file_path),
            }
        })
        .collect();

    for skill in &skills {
        let outcome = search_skill_query_for_test(&skills, &skill.name, false);
        assert_eq!(outcome.auto_load_name.as_deref(), Some(skill.name.as_str()));
        let selected = skills
            .iter()
            .find(|candidate| Some(candidate.name.as_str()) == outcome.auto_load_name.as_deref())
            .expect("exact-query selection");
        let read = read_skill_source_prefix(&selected.source, MAX_SKILL_CONTENT_BYTES)
            .expect("bounded exact-name skill read");
        let prepared = read
            .prepare_for_invocation()
            .expect("prepare exact-name skill");
        assert!(prepared.model_body.contains("# Tau Tool Verification"));
    }
}

#[test]
fn skill_prefix_search_lists_only_suffixed_names() {
    let skills: Vec<_> = [
        "multipart-review",
        "multipart-review-coordinator",
        "multipart-review-worker",
        "multipart-reviewing",
        "intro-to-multipart-review-workflow",
        "unrelated",
    ]
    .into_iter()
    .map(|name| InternalSkill {
        name: name.to_owned(),
        description: "Mentions multipart-review-worker.".to_owned(),
        source: InternalSkillSource::BuiltIn {
            content: "Mentions multipart-review-coordinator.".into(),
        },
    })
    .collect();

    for (query, search_content) in [
        ("multipart-review-", false),
        ("multipart-review-*", false),
        ("  MULTIPART-REVIEW-*  ", true),
    ] {
        let arguments = skill_query_arguments(query, search_content);
        let parsed = extract_skill_search_query(&arguments).expect("valid prefix");
        let search_content = parsed
            .extract_search_content(&arguments)
            .expect("valid search scope");
        let outcome = search_discovered_skills(&skills, &parsed, search_content);
        assert_eq!(outcome.auto_load_name, None, "{query:?}");
        assert_eq!(outcome.total_matches, 2, "{query:?}");
        assert_eq!(
            outcome
                .hits
                .iter()
                .map(|hit| hit.name.as_str())
                .collect::<Vec<_>>(),
            ["multipart-review-coordinator", "multipart-review-worker"],
            "{query:?}"
        );
        let (result, display) = skill_search_result(&parsed, search_content, outcome);
        assert_eq!(cbor_map_bool(&result, "search_content"), Some(false));
        assert_eq!(
            display.expect("search result display").args,
            "multipart-review-"
        );
        let call = AgentToolCall {
            call_ref: None,
            id: ToolCallId::from("skill-call"),
            name: ToolName::new(SKILL_TOOL_NAME),
            tool_type: ToolType::Function,
            arguments,
        };
        let display = BuiltinState::default()
            .initial_display(&call)
            .expect("initial search display");
        assert_eq!(display.args, "multipart-review-");
    }

    let query = SkillSearchQuery::parse("multipart-review-worker-").expect("valid empty prefix");
    let outcome = search_discovered_skills(&skills, &query, false);
    assert_eq!(outcome.total_matches, 0);
    assert_eq!(outcome.auto_load_name, None);
    let (result, _) = skill_search_result(&query, false, outcome);
    let guidance = cbor_map_text(&result, "output").expect("guidance payload");
    assert!(guidance.contains("shorter prefix"));
    assert!(!guidance.contains("search_content"));
}

#[test]
fn skill_search_autoloads_exact_names_and_unique_hits() {
    let skills: Vec<_> = ["multipart-review", "multipart-review-worker"]
        .into_iter()
        .map(|name| InternalSkill {
            name: name.to_owned(),
            description: "Review workflows.".to_owned(),
            source: InternalSkillSource::BuiltIn {
                content: "Review instructions.".into(),
            },
        })
        .collect();

    for (query, expected_matches, expected_autoload) in [
        ("multipart-review", 2, Some("multipart-review")),
        ("  MULTIPART-REVIEW  ", 2, Some("multipart-review")),
        ("multipart-review?", 2, None),
        ("multipart*worker", 2, None),
        ("multipart-review-", 1, Some("multipart-review-worker")),
        ("worker", 1, Some("multipart-review-worker")),
    ] {
        let outcome = search_skill_query_for_test(&skills, query, false);
        assert_eq!(outcome.total_matches, expected_matches, "{query:?}");
        assert_eq!(
            outcome.auto_load_name.as_deref(),
            expected_autoload,
            "{query:?}"
        );
    }
}

fn search_skill_query_for_test(
    skills: &[InternalSkill],
    query: &str,
    search_content: bool,
) -> SkillSearchOutcome {
    let arguments = skill_query_arguments(query, search_content);
    let query = extract_skill_search_query(&arguments).expect("valid query");
    let search_content = query
        .extract_search_content(&arguments)
        .expect("valid search scope");
    search_discovered_skills(skills, &query, search_content)
}

#[test]
fn incomplete_skill_content_search_never_autoloads_a_partial_match() {
    let skills = [
        InternalSkill {
            name: "one".into(),
            description: String::new(),
            source: InternalSkillSource::BuiltIn {
                content: "rareword".into(),
            },
        },
        InternalSkill {
            name: "two".into(),
            description: String::new(),
            source: InternalSkillSource::File("/dev/null/deleted.md".into()),
        },
    ];
    let outcome = search_skill_query_for_test(&skills, "rareword", true);
    assert_eq!(outcome.total_matches, 1);
    assert!(outcome.incomplete.is_some());
    assert!(outcome.auto_load_name.is_none());
}

fn skill_query_arguments(query: &str, search_content: bool) -> CborValue {
    CborValue::Map(vec![
        (
            CborValue::Text("query".to_owned()),
            CborValue::Text(query.to_owned()),
        ),
        (
            CborValue::Text("search_content".to_owned()),
            CborValue::Bool(search_content),
        ),
    ])
}

/// Exercises model search and bounded loading against the real packaged guide,
/// rather than the same-named core embedded copy. The companion harness test
/// establishes that discovery selects this immutable file.
#[test]
#[ignore = "requires the separately installed Slack guide in SLACK_TEST_SKILL_PATH"]
fn installed_slack_guide_search_and_load() {
    installed_guide_search_and_load(
        "slack",
        "conversation policies",
        "existing agent inventories do not hot-reload",
        "The guide grants no tools",
    );
}

/// Verifies model search and lazy loading against the producer-owned Zulip
/// Markdown rather than a same-named core embedded guide.
#[test]
#[ignore = "requires the separately installed Zulip guide in ZULIP_TEST_SKILL_PATH"]
fn installed_zulip_guide_search_and_load() {
    installed_guide_search_and_load(
        "zulip",
        "event queues",
        "permanently retires attachment read handles",
        "loading the guide grants no tools",
    );
}

/// Shares the model consumer oracle between separately packaged bridge guides.
#[test]
#[ignore = "requires seven separately installed extension guides"]
fn installed_remaining_extension_guides_search_and_load() {
    for (extension, description, content) in [
        ("xmpp", "trusted extension boundary", "# XMPP bridge"),
        (
            "rostra",
            "mnemonic and state management",
            "# Tau std-rostra extension self-knowledge",
        ),
        ("swarm", "Iroh endpoint pinning", "# Tau Swarm"),
        (
            "github-standalone",
            "receiver designation",
            "# Standalone GitHub bridge",
        ),
        (
            "discord",
            "tool authority",
            "# Tau Discord bridge self-knowledge",
        ),
        (
            "telegram",
            "gateway-client mode",
            "# Tau std-telegram extension self-knowledge",
        ),
        ("pim", "Google Calendar OAuth", "# PIM: email and calendars"),
    ] {
        installed_guide_search_and_load(extension, description, content, content);
    }
}

/// Shares the model consumer oracle between separately packaged bridge guides.
fn installed_guide_search_and_load(
    extension: &str,
    description_query: &str,
    content_query: &str,
    body_needle: &str,
) {
    let name = format!("tau-self-knowledge-ext-{extension}");
    let path = std::fs::canonicalize(
        std::env::var_os(format!(
            "{}_TEST_SKILL_PATH",
            extension.to_uppercase().replace('-', "_")
        ))
        .expect("set installed guide path"),
    )
    .expect("canonical installed guide");
    let markdown = std::fs::read_to_string(&path).expect("installed guide");
    let (skill, diagnostics) = tau_skills::load_skill_from_content(&markdown, &path);
    assert!(diagnostics.is_empty());
    let skill = skill.expect("valid packaged frontmatter");
    assert_eq!(skill.name.as_str(), name);
    let skills = vec![InternalSkill {
        name: skill.name.into_string(),
        description: skill.description,
        source: InternalSkillSource::File(path),
    }];
    for (query, content) in [
        (name.as_str(), false),
        (description_query, false),
        (content_query, true),
    ] {
        let outcome = search_skill_query_for_test(&skills, query, content);
        assert_eq!(
            outcome.auto_load_name.as_deref(),
            Some(skills[0].name.as_str())
        );
        assert!(outcome.warnings.is_empty());
        assert!(outcome.frontmatter_warnings.is_empty());
    }
    let read = read_skill_source_prefix(&skills[0].source, MAX_SKILL_CONTENT_BYTES)
        .expect("bounded packaged guide read");
    let prepared = read
        .prepare_for_invocation()
        .expect("prepare packaged guide");
    assert!(!prepared.truncated);
    assert!(prepared.model_body.contains(body_needle));
    assert!(!prepared.model_body.starts_with("---"));
}

/// Exact skill loading filters maintenance comments from the returned
/// model-facing body without changing the source text used by content search.
#[test]
fn exact_skill_loading_filters_comments_but_content_search_keeps_them() {
    let read = tau_skills::LoadedSkillContent {
        raw: "---\nname: demo\ndescription: demo\n---\nvisible\n<!-- searchable note -->\nend"
            .to_owned(),
        truncated: false,
        total_bytes: 0,
    };

    let prepared = read
        .clone()
        .prepare_for_invocation()
        .expect("prepared content");
    assert!(prepared.body.contains("searchable note"));
    assert_eq!(prepared.model_body, "visible\nend");
    assert_eq!(prepared.raw, read.raw);
    assert!(read.raw.contains("<!-- searchable note -->"));
}

/// Model exact/autoload and content search keep sampled eligibility while
/// reading edited bodies, including raw recovery and diagnostics for non-hits.
#[test]
fn context_live_skill_body_recovery_does_not_resample_visibility() {
    let source = InternalSkillSource::BuiltIn {
        content: "---\nonly-roles: []\n---\nLIVE NEEDLE".into(),
    };
    let mut skills = vec![InternalSkill {
        name: "frozen-visible".to_owned(),
        description: "sampled description".to_owned(),
        source,
    }];
    for query in ["frozen-visible", "sampled"] {
        let outcome = search_skill_query_for_test(&skills, query, false);
        assert_eq!(outcome.auto_load_name.as_deref(), Some("frozen-visible"));
    }
    let outcome = search_skill_query_for_test(&skills, "needle", true);
    assert_eq!(outcome.auto_load_name.as_deref(), Some("frozen-visible"));
    let raw = "---\ninvalid: [\nRAW NEEDLE";
    skills[0].source = InternalSkillSource::BuiltIn {
        content: raw.into(),
    };
    for (query, hits) in [("needle", 1), ("absent", 0)] {
        let outcome = search_skill_query_for_test(&skills, query, true);
        assert_eq!(outcome.total_matches, hits);
        assert_eq!(outcome.frontmatter_warnings.len(), 1);
    }
    let prepared = read_skill_source_prefix(&skills[0].source, MAX_SKILL_CONTENT_BYTES)
        .expect("bounded read")
        .prepare_for_invocation()
        .expect("raw recovery");
    assert_eq!(prepared.model_body, raw);
    assert!(prepared.frontmatter_warning.is_some());
    skills[0].source = InternalSkillSource::BuiltIn {
        content: "---\nname: [bad]\ndescription: live\nuser-invocable: maybe\n---\nSCALAR NEEDLE"
            .into(),
    };
    let outcome = search_skill_query_for_test(&skills, "needle", true);
    assert_eq!(outcome.auto_load_name.as_deref(), Some("frozen-visible"));
    assert!(
        outcome
            .frontmatter_warnings
            .iter()
            .any(|(_, warning)| warning.contains("user-invocable"))
    );
    let prepared = read_skill_source_prefix(&skills[0].source, MAX_SKILL_CONTENT_BYTES)
        .expect("read")
        .prepare_for_invocation()
        .expect("scalar recovery");
    assert_eq!(prepared.model_body, "SCALAR NEEDLE");
    assert!(
        prepared
            .frontmatter_warning
            .expect("warning")
            .contains("user-invocable")
    );
}

fn cbor_map_text<'a>(value: &'a CborValue, key: &str) -> Option<&'a str> {
    if key == "output"
        && tau_proto::cbor_text_field(value, "kind").as_deref() == Some("tool_output")
    {
        return match tau_proto::cbor_field(value, "body")? {
            CborValue::Text(text) => Some(text),
            _ => None,
        };
    }
    let CborValue::Map(entries) = value else {
        return None;
    };
    entries.iter().find_map(|(entry_key, entry_value)| {
        matches!(entry_key, CborValue::Text(text) if text == key)
            .then_some(entry_value)
            .and_then(|value| match value {
                CborValue::Text(text) => Some(text.as_str()),
                _ => None,
            })
    })
}

fn cbor_map_bool(value: &CborValue, key: &str) -> Option<bool> {
    let CborValue::Map(entries) = value else {
        return None;
    };
    entries.iter().find_map(|(entry_key, entry_value)| {
        matches!(entry_key, CborValue::Text(text) if text == key)
            .then_some(entry_value)
            .and_then(|value| match value {
                CborValue::Bool(value) => Some(*value),
                _ => None,
            })
    })
}

fn cbor_map_u64(value: &CborValue, key: &str) -> Option<u64> {
    let CborValue::Map(entries) = value else {
        return None;
    };
    entries.iter().find_map(|(entry_key, entry_value)| {
        matches!(entry_key, CborValue::Text(text) if text == key)
            .then_some(entry_value)
            .and_then(|value| match value {
                CborValue::Integer(value) => u64::try_from(*value).ok(),
                _ => None,
            })
    })
}

fn wait_args_exact(call_id: &str) -> CborValue {
    CborValue::Map(vec![(
        CborValue::Text("tool_call_id".to_owned()),
        CborValue::Text(call_id.to_owned()),
    )])
}

fn wait_call(target_call_id: &str) -> AgentToolCall {
    AgentToolCall {
        call_ref: None,
        id: "wait-call".into(),
        name: ToolName::new(WAIT_TOOL_NAME),
        tool_type: ToolType::Function,
        arguments: wait_args_exact(target_call_id),
    }
}

fn message_call(recipient_id: &str, message: &str) -> AgentToolCall {
    AgentToolCall {
        call_ref: None,
        id: "message-call".into(),
        name: ToolName::new(MESSAGE_TOOL_NAME),
        tool_type: ToolType::Function,
        arguments: CborValue::Map(vec![
            (
                CborValue::Text("recipient_id".to_owned()),
                CborValue::Text(recipient_id.to_owned()),
            ),
            (
                CborValue::Text("message".to_owned()),
                CborValue::Text(message.to_owned()),
            ),
        ]),
    }
}

/// The local agent-start parser requires nonempty text prompt and role fields
/// rather than silently selecting defaults or accepting unusable work.
#[test]
fn agent_start_parser_requires_nonempty_text_prompt_and_role() {
    let arguments = |prompt: Option<CborValue>, role: Option<CborValue>| {
        let mut entries = Vec::new();
        if let Some(prompt) = prompt {
            entries.push((CborValue::Text("prompt".to_owned()), prompt));
        }
        if let Some(role) = role {
            entries.push((CborValue::Text("role".to_owned()), role));
        }
        CborValue::Map(entries)
    };

    for (field, value) in [
        ("prompt", None),
        ("prompt", Some(CborValue::Integer(1.into()))),
        ("prompt", Some(CborValue::Text(" \t ".to_owned()))),
        ("role", None),
        ("role", Some(CborValue::Integer(1.into()))),
        ("role", Some(CborValue::Text(" \t ".to_owned()))),
    ] {
        let (prompt, role) = if field == "prompt" {
            (value, Some(CborValue::Text("engineer".to_owned())))
        } else {
            (
                Some(CborValue::Text("Review this change".to_owned())),
                value,
            )
        };
        assert!(
            parse_delegate_args(&arguments(prompt, role)).is_err(),
            "{field} must be nonempty text"
        );
    }

    for role in ["engineer", "reviewer"] {
        let parsed = parse_delegate_args(&arguments(
            Some(CborValue::Text("Review this change".to_owned())),
            Some(CborValue::Text(role.to_owned())),
        ))
        .expect("explicit prompt and role");
        assert_eq!(parsed.prompt, "Review this change");
        assert_eq!(parsed.role, role);
    }
}

/// The public `agent_start` path must not turn its prompt or role into the
/// child display name; only the child's own later `status` may set its task
/// title.
#[test]
fn agent_start_request_omits_display_name_source() {
    let request = delegate_start_request(
        "delegate-0".to_owned(),
        "engineer_parent",
        ToolCallId::from("call-0"),
        ToolUseStats::for_text("Review the change"),
        DelegateArgs {
            prompt: "Review the change".to_owned(),
            role: "reviewer".to_owned(),
        },
    );

    assert_eq!(request.task_name, None);
    assert_eq!(request.role.as_deref(), Some("reviewer"));
    assert_eq!(request.tool_call_id.as_deref(), Some("call-0"));
    let bootstrap = delegate_bootstrap_prefix("engineer_parent");
    assert_eq!(
        request.trusted_internal_spans,
        vec![tau_proto::TrustedInternalSpan {
            authority: tau_proto::ContextAuthority::System,
            envelope: Some(tau_proto::SemanticEnvelope::AgentContext),
            start: 0,
            end: u32::try_from(bootstrap.len()).expect("fixture prefix fits u32"),
        }]
    );
    assert_eq!(
        &request.instruction[..bootstrap.len()],
        bootstrap,
        "the durable trusted span covers bootstrap prose but not the delegated task"
    );
}

/// The local agent-watch parser requires an object with nonempty textual target
/// id and boolean enable field before handing topology intent to the harness.
#[test]
fn agent_watch_args_require_non_empty_agent_id_and_bool_enable() {
    let args = CborValue::Map(vec![
        (
            CborValue::Text("agent_id".to_owned()),
            CborValue::Text("agent-a".to_owned()),
        ),
        (CborValue::Text("enable".to_owned()), CborValue::Bool(true)),
    ]);
    let parsed = parse_agent_watch_args(&args).expect("valid watch args");
    assert_eq!(parsed.agent_id.as_str(), "agent-a");
    assert!(parsed.enable);

    for arguments in [
        CborValue::Map(vec![(
            CborValue::Text("enable".to_owned()),
            CborValue::Bool(true),
        )]),
        CborValue::Map(vec![(
            CborValue::Text("agent_id".to_owned()),
            CborValue::Text("agent-a".to_owned()),
        )]),
        CborValue::Integer(1.into()),
        CborValue::Map(vec![
            (
                CborValue::Text("agent_id".to_owned()),
                CborValue::Integer(1.into()),
            ),
            (CborValue::Text("enable".to_owned()), CborValue::Bool(true)),
        ]),
    ] {
        assert!(
            parse_agent_watch_args(&arguments).is_err(),
            "required fields must have their documented types"
        );
    }

    let err = parse_agent_watch_args(&CborValue::Map(vec![
        (
            CborValue::Text("agent_id".to_owned()),
            CborValue::Text("".to_owned()),
        ),
        (CborValue::Text("enable".to_owned()), CborValue::Bool(true)),
    ]))
    .expect_err("empty agent_id should fail");
    assert_eq!(err, "`agent_id` must not be empty");

    let err = parse_agent_watch_args(&CborValue::Map(vec![
        (
            CborValue::Text("agent_id".to_owned()),
            CborValue::Text("agent-a".to_owned()),
        ),
        (
            CborValue::Text("enable".to_owned()),
            CborValue::Text("true".to_owned()),
        ),
    ]))
    .expect_err("non-bool enable should fail");
    assert_eq!(err, "`enable` must be a boolean");

    let err = parse_agent_watch_args(&CborValue::Map(vec![
        (
            CborValue::Text("agent_id".to_owned()),
            CborValue::Text("../agent-a".to_owned()),
        ),
        (CborValue::Text("enable".to_owned()), CborValue::Bool(false)),
    ]))
    .expect_err("invalid agent_id should fail");
    assert!(err.starts_with("invalid `agent_id`:"));
}

/// Invalid agent watch display args should still expose whitelisted safe fields
/// but must not echo arbitrary or unsafe strings from malformed tool calls.
#[test]
fn agent_watch_display_args_falls_back_to_safe_fields() {
    let missing_agent = CborValue::Map(vec![(
        CborValue::Text("enable".to_owned()),
        CborValue::Bool(true),
    )]);
    let missing_enable = CborValue::Map(vec![(
        CborValue::Text("agent_id".to_owned()),
        CborValue::Text("agent-a".to_owned()),
    )]);
    let unsafe_agent = CborValue::Map(vec![
        (
            CborValue::Text("agent_id".to_owned()),
            CborValue::Text("../agent-a".to_owned()),
        ),
        (CborValue::Text("enable".to_owned()), CborValue::Bool(false)),
    ]);
    let unsafe_enable = CborValue::Map(vec![
        (
            CborValue::Text("agent_id".to_owned()),
            CborValue::Text("agent-a".to_owned()),
        ),
        (
            CborValue::Text("enable".to_owned()),
            CborValue::Text("false".to_owned()),
        ),
    ]);

    assert_eq!(agent_watch_display_args(&missing_agent), "watch");
    assert_eq!(agent_watch_display_args(&missing_enable), "agent-a");
    assert_eq!(agent_watch_display_args(&unsafe_agent), "unwatch");
    assert_eq!(agent_watch_display_args(&unsafe_enable), "agent-a");
}

/// Enabling or re-enabling through the actual tool-result formatter includes
/// the sanitized current snapshot exactly once and never model-input framing.
#[test]
fn agent_watch_enable_result_includes_safe_current_snapshot() {
    let result = tau_proto::ToolResponse::from_cbor(&agent_watch_enabled_result(
        "agent-a",
        Some("retrying (throttle, attempt 50, next retry about 60s)"),
    ))
    .render();
    assert_eq!(
        result,
        "provider_status: retrying (throttle, attempt 50, next retry about 60s)"
    );
    assert_eq!(result.matches("provider_status:").count(), 1);
    assert!(!result.contains("[tau-internal]"));
    assert_eq!(
        tau_proto::ToolResponse::from_cbor(&agent_watch_enabled_result("agent-a", None)).render(),
        ""
    );
}

#[derive(Default)]
struct RecordingAgentWatchFinisher {
    success: Option<RecordedAgentWatchSuccess>,
    error: Option<RecordedAgentWatchError>,
}

struct RecordedAgentWatchSuccess {
    conversation_id: AgentId,
    call_id: ToolCallId,
    tool_name: ToolName,
    tool_type: ToolType,
    result: CborValue,
    display: Option<ToolUseState>,
}

struct RecordedAgentWatchError {
    conversation_id: AgentId,
    call_id: ToolCallId,
    tool_name: ToolName,
    tool_type: ToolType,
    message: String,
    details: Option<CborValue>,
    display: Option<ToolUseState>,
}

impl AgentWatchFinisher for RecordingAgentWatchFinisher {
    fn finish_agent_watch_success(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        result: CborValue,
        display: Option<ToolUseState>,
    ) {
        self.success = Some(RecordedAgentWatchSuccess {
            conversation_id: conversation_id.clone(),
            call_id,
            tool_name,
            tool_type,
            result,
            display,
        });
    }

    fn finish_agent_watch_error(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        message: String,
        details: Option<CborValue>,
        display: Option<ToolUseState>,
    ) {
        self.error = Some(RecordedAgentWatchError {
            conversation_id: conversation_id.clone(),
            call_id,
            tool_name,
            tool_type,
            message,
            details,
            display,
        });
    }
}

/// Ensures the production success finisher path attaches final display
/// metadata, so the completed transcript row keeps the compact `watch <agent>`
/// summary.
#[test]
fn finish_agent_watch_success_passes_informative_display() {
    let args = CborValue::Map(vec![
        (
            CborValue::Text("agent_id".to_owned()),
            CborValue::Text("agent-a".to_owned()),
        ),
        (CborValue::Text("enable".to_owned()), CborValue::Bool(true)),
    ]);
    let mut finisher = RecordingAgentWatchFinisher::default();

    finish_agent_watch_success(
        &mut finisher,
        &AgentId::parse("parent-cid").expect("valid agent id"),
        ToolCallId::from("call-1"),
        ToolName::new(AGENT_WATCH_TOOL_NAME),
        ToolType::Function,
        &args,
        agent_watch_enabled_result("agent-a", None),
    );

    let call = finisher.success.expect("finish call recorded");
    let display = call.display.expect("informative display is attached");
    assert_eq!(call.conversation_id.as_str(), "parent-cid");
    assert_eq!(call.call_id.as_str(), "call-1");
    assert_eq!(call.tool_name.as_str(), AGENT_WATCH_TOOL_NAME);
    assert_eq!(call.tool_type, ToolType::Function);
    assert_eq!(call.result, agent_watch_enabled_result("agent-a", None));
    assert_eq!(display.args, "watch agent-a");
    assert_eq!(display.status, ToolUseStatus::Success);
    assert_eq!(display.status_text, "ok");
}

/// Ensures the production error finisher path attaches sanitized final display
/// metadata, preventing completed error rows from degrading to bare
/// `agent_watch` entries.
#[test]
fn finish_agent_watch_error_passes_informative_display() {
    let args = CborValue::Map(vec![
        (
            CborValue::Text("agent_id".to_owned()),
            CborValue::Text("agent-missing".to_owned()),
        ),
        (CborValue::Text("enable".to_owned()), CborValue::Bool(false)),
    ]);
    let mut finisher = RecordingAgentWatchFinisher::default();

    finish_agent_watch_error(
        &mut finisher,
        &AgentId::parse("parent-cid").expect("valid agent id"),
        ToolCallId::from("call-1"),
        ToolName::new(AGENT_WATCH_TOOL_NAME),
        ToolType::Function,
        &args,
        "unknown agent: `agent-missing`".to_owned(),
    );

    let call = finisher.error.expect("finish call recorded");
    let display = call.display.expect("informative display is attached");
    assert_eq!(call.conversation_id.as_str(), "parent-cid");
    assert_eq!(call.call_id.as_str(), "call-1");
    assert_eq!(call.tool_name.as_str(), AGENT_WATCH_TOOL_NAME);
    assert_eq!(call.tool_type, ToolType::Function);
    assert_eq!(call.message, "unknown-agent");
    assert_eq!(call.details, None);
    assert_eq!(display.args, "unwatch agent-missing");
    assert_eq!(display.status, ToolUseStatus::Error);
    assert_eq!(display.status_text, "unknown agent: `agent-missing`");
}

/// Ensures the message tool rejects the removed `user` recipient rather than
/// treating that reserved value as an ordinary agent identifier.
#[test]
fn message_recipient_parser_rejects_user() {
    let current: tau_proto::SessionId = "session-a"
        .parse::<tau_proto::SessionId>()
        .expect("known-safe SessionId must be valid");

    let error = match parse_message_recipient("user", &current) {
        Err(error) => error,
        Ok(_) => panic!("user must be unsupported"),
    };
    assert_eq!(error, "unsupported message recipient: `user`");
}

/// Every optional-marker spelling of an exact current-session address must
/// remain local, while plain ids must not become ambiguous session addresses.
#[test]
fn message_recipient_parser_recognizes_local_and_current_session_agents() {
    let current: tau_proto::SessionId = "session-a"
        .parse::<tau_proto::SessionId>()
        .expect("known-safe SessionId must be valid");

    assert!(matches!(
        parse_message_recipient("agent_a", &current),
        Ok(MessageRecipientAddress::LocalAgent(agent)) if agent.as_str() == "agent_a"
    ));
    for address in [
        "session-a/agent_b",
        "session-a/@agent_b",
        "&session-a/agent_b",
        "&session-a/@agent_b",
    ] {
        assert!(
            matches!(
                parse_message_recipient(address, &current),
                Ok(MessageRecipientAddress::LocalAgent(agent)) if agent.as_str() == "agent_b"
            ),
            "{address}"
        );
    }
    assert!(matches!(
        parse_message_recipient("session-b", &current),
        Ok(MessageRecipientAddress::LocalAgent(agent)) if agent.as_str() == "session-b"
    ));
}

/// Ensures external message addresses require exactly one slash and a valid
/// right-hand agent id, preventing ambiguous `session/agent/extra` parsing.
#[test]
fn message_recipient_parser_validates_external_address_grammar() {
    let current: tau_proto::SessionId = "session-a"
        .parse::<tau_proto::SessionId>()
        .expect("known-safe SessionId must be valid");

    for address in [
        "session-b/agent_b",
        "session-b/@agent_b",
        "&session-b/agent_b",
        "&session-b/@agent_b",
        "&tau-h20vjn/coordinator-Qvba",
    ] {
        let expected = address.strip_prefix('&').unwrap_or(address);
        let (session, agent) = expected.split_once('/').expect("exact address");
        let agent = agent.strip_prefix('@').unwrap_or(agent);
        match parse_message_recipient(address, &current).expect("valid other-session recipient") {
            MessageRecipientAddress::OtherSession {
                session_id,
                recipient: tau_proto::ExternalAgentMessageRecipient::Exact(agent_id),
            } => {
                assert_eq!(session_id.as_str(), session);
                assert_eq!(agent_id.as_str(), agent);
            }
            _ => panic!("expected other-session recipient for {address}"),
        }
    }
    assert!(matches!(
        parse_message_recipient("&session-b", &current),
        Ok(MessageRecipientAddress::OtherSession {
            recipient: tau_proto::ExternalAgentMessageRecipient::BareEntrypoint,
            ..
        })
    ));
    assert!(matches!(
        parse_message_recipient("&session-b/@agent_b", &current),
        Ok(MessageRecipientAddress::OtherSession {
            recipient: tau_proto::ExternalAgentMessageRecipient::Exact(agent),
            ..
        }) if agent.as_str() == "agent_b"
    ));
    assert!(matches!(
        parse_message_recipient("&session-a", &current),
        Ok(MessageRecipientAddress::LocalSession)
    ));
    for session_prefix in ["", "&"] {
        for agent_prefix in ["", "@"] {
            for (session, agent) in [
                ("", "agent_b"),
                ("bad session", "agent_b"),
                ("&&session-b", "agent_b"),
                ("session-b", ""),
                ("session-b", "@@agent_b"),
                ("session-b", "bad agent"),
                ("session-b", "agent/extra"),
                ("session-b/extra", "agent_b"),
            ] {
                let address = format!("{session_prefix}{session}/{agent_prefix}{agent}");
                assert!(
                    parse_message_recipient(&address, &current).is_err(),
                    "{address}"
                );
            }
        }
    }
    for address in ["&", "&&session-b", "&bad session", "@agent_b"] {
        assert!(
            parse_message_recipient(address, &current).is_err(),
            "{address}"
        );
    }
}

/// Running display resolves source names without requiring source start events
/// to have been delivered to the built-in tool handler.
#[test]
fn wait_initial_display_uses_tracked_target_tool_name() {
    // Regression for provider-owned running display: the wait tool should
    // show the logical source tool name, not the opaque target call id.
    let state = BuiltinState::default();

    let display = state
        .initial_display_with_timeout(&wait_call("shell-call"), None, &|target| {
            (target == "shell-call").then(|| ToolName::new("shell_command"))
        })
        .expect("wait display");

    assert_eq!(display.args, "shell_command");
    assert_eq!(display.status, ToolUseStatus::InProgress);
}

/// Plural wait display keeps request order and resolves tracked tool names
/// without exposing opaque call IDs for unknown targets.
#[test]
fn wait_initial_display_shows_plural_targets_in_request_order() {
    let state = BuiltinState::default();
    let display = state
        .initial_display_with_timeout(
            &AgentToolCall {
                call_ref: None,
                id: "wait-call".into(),
                name: ToolName::new(WAIT_TOOL_NAME),
                tool_type: ToolType::Function,
                arguments: CborValue::Map(vec![(
                    CborValue::Text("tool_call_ids".to_owned()),
                    CborValue::Array(vec![
                        CborValue::Text("call-b".to_owned()),
                        CborValue::Text("call-unknown".to_owned()),
                        CborValue::Text("call-a".to_owned()),
                    ]),
                )]),
            },
            None,
            &|target| match target {
                "call-a" => Some(ToolName::new("shell")),
                "call-b" => Some(ToolName::new("workdir")),
                _ => None,
            },
        )
        .expect("plural wait display");
    assert_eq!(display.args, "workdir, tool, shell");
}

/// Wait modes always expose a concise target label, while activating-input
/// waits retain their normalized timeout for renderer-side duration projection.
#[test]
fn wait_initial_display_shows_normalized_input_timeout() {
    let state = BuiltinState::default();
    let timeout_call = |minutes: i64| AgentToolCall {
        call_ref: None,
        id: "wait-call".into(),
        name: ToolName::new(WAIT_TOOL_NAME),
        tool_type: ToolType::Function,
        arguments: CborValue::Map(vec![(
            CborValue::Text("timeout_minutes".to_owned()),
            CborValue::Integer(minutes.into()),
        )]),
    };

    assert_eq!(
        state
            .initial_display(&timeout_call(7))
            .expect("wait display")
            .args,
        "7m"
    );
    assert_eq!(
        state
            .initial_display(&timeout_call(1))
            .expect("one-minute wait display")
            .args,
        "1m"
    );
    assert_eq!(
        state
            .initial_display(&timeout_call(1_000_000))
            .expect("capped wait display")
            .args,
        "1440m"
    );
    assert_eq!(
        state
            .initial_display(&AgentToolCall {
                call_ref: None,
                id: "wait-call".into(),
                name: ToolName::new(WAIT_TOOL_NAME),
                tool_type: ToolType::Function,
                arguments: CborValue::Map(Vec::new()),
            })
            .expect("argument-free wait display")
            .args,
        "background"
    );
    let invalid = CborValue::Map(vec![
        (
            CborValue::Text("tool_call_id".to_owned()),
            CborValue::Text("other-call".to_owned()),
        ),
        (
            CborValue::Text("timeout_minutes".to_owned()),
            CborValue::Integer(7.into()),
        ),
    ]);
    assert_eq!(
        state.wait_initial_display_args(&invalid, None, &|_| None),
        ""
    );
}

/// Large plural waits keep a bounded target preview and report the omitted
/// count so one tool row cannot be dominated by target labels.
#[test]
fn wait_initial_display_bounds_plural_target_names() {
    let state = BuiltinState::default();
    let arguments = CborValue::Map(vec![(
        CborValue::Text("tool_call_ids".to_owned()),
        CborValue::Array(
            (0..6)
                .map(|index| CborValue::Text(format!("call-{index}")))
                .collect(),
        ),
    )]);

    assert_eq!(
        state.wait_initial_display_args(&arguments, None, &|target| {
            Some(ToolName::new(target.replace("call-", "tool_")))
        }),
        "tool_0, tool_1, tool_2, tool_3, +2"
    );
}

/// The message tool progress display must keep an agent recipient inline and
/// put the delivered text in the rich payload, so UIs can show it even when the
/// separate message event scrolls by.
#[test]
fn message_initial_display_includes_message_payload() {
    let state = BuiltinState::default();

    let display = state
        .initial_display(&message_call("agent-a", "please check this"))
        .expect("message display");

    assert_eq!(display.args, "agent-a");
    assert_eq!(display.status, ToolUseStatus::InProgress);
    assert_eq!(display.stats, ToolUseStats::for_text("please check this"));
    assert_eq!(
        display.payload,
        Some(ToolUsePayload::Text {
            text: "please check this".to_owned(),
        })
    );
}

#[derive(Default)]
struct RecordingMessageToolFinisher {
    success: Option<RecordedMessageToolSuccess>,
    error: Option<RecordedMessageToolError>,
}

struct RecordedMessageToolSuccess {
    conversation_id: AgentId,
    call_id: ToolCallId,
    tool_name: ToolName,
    tool_type: ToolType,
    result: CborValue,
    display: Option<ToolUseState>,
}

struct RecordedMessageToolError {
    conversation_id: AgentId,
    call_id: ToolCallId,
    tool_name: ToolName,
    tool_type: ToolType,
    message: String,
    details: Option<CborValue>,
    display: Option<ToolUseState>,
}

impl MessageToolFinisher for RecordingMessageToolFinisher {
    fn finish_message_success(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        result: CborValue,
        display: Option<ToolUseState>,
    ) {
        self.success = Some(RecordedMessageToolSuccess {
            conversation_id: conversation_id.clone(),
            call_id,
            tool_name,
            tool_type,
            result,
            display,
        });
    }

    fn finish_message_error(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        message: String,
        details: Option<CborValue>,
        display: Option<ToolUseState>,
    ) {
        self.error = Some(RecordedMessageToolError {
            conversation_id: conversation_id.clone(),
            call_id,
            tool_name,
            tool_type,
            message,
            details,
            display,
        });
    }
}

/// The production success finisher attaches the recipient but no repeated body
/// to the final compact message-tool display.
#[test]
fn finish_message_success_passes_recipient_display_without_message_payload() {
    let call = message_call("agent-a", "please check this");
    let mut finisher = RecordingMessageToolFinisher::default();

    finish_message_success(
        &mut finisher,
        &AgentId::parse("parent-cid").expect("valid agent id"),
        call.id.clone(),
        call.name.clone(),
        call.tool_type,
        &call.arguments,
        tau_proto::AgentMessageId::parse("message-1").expect("valid message id"),
    );

    let call = finisher.success.expect("finish call recorded");
    let display = call.display.expect("recipient display is attached");
    assert_eq!(call.conversation_id.as_str(), "parent-cid");
    assert_eq!(call.call_id.as_str(), "message-call");
    assert_eq!(call.tool_name.as_str(), MESSAGE_TOOL_NAME);
    assert_eq!(call.tool_type, ToolType::Function);
    assert_eq!(
        tau_proto::ToolResponse::from_cbor(&call.result).render(),
        "msg_id: message-1"
    );
    assert_eq!(display.args, "agent-a");
    assert_eq!(display.status, ToolUseStatus::Success);
    assert_eq!(display.status_text, "ok");
    assert_eq!(display.stats, ToolUseStats::for_text("please check this"));
    assert_eq!(display.payload, None);
}

/// The production error finisher preserves both malformed details and a usable
/// recipient label, without putting the attempted message body in the display.
#[test]
fn finish_message_error_passes_recipient_display_without_message_payload() {
    let arguments = CborValue::Map(vec![
        (
            CborValue::Text("recipient_id".to_owned()),
            CborValue::Text("agent-a".to_owned()),
        ),
        (
            CborValue::Text("message".to_owned()),
            CborValue::Integer(1.into()),
        ),
    ]);
    let mut finisher = RecordingMessageToolFinisher::default();

    finish_message_error(
        &mut finisher,
        &AgentId::parse("parent-cid").expect("valid agent id"),
        ToolCallId::from("message-call"),
        ToolName::new(MESSAGE_TOOL_NAME),
        ToolType::Function,
        &arguments,
        "`message` must be a string".to_owned(),
    );

    let call = finisher.error.expect("finish call recorded");
    let display = call.display.expect("recipient display is attached");
    assert_eq!(call.conversation_id.as_str(), "parent-cid");
    assert_eq!(call.call_id.as_str(), "message-call");
    assert_eq!(call.tool_name.as_str(), MESSAGE_TOOL_NAME);
    assert_eq!(call.tool_type, ToolType::Function);
    assert_eq!(call.message, "invalid-message-body");
    assert_eq!(
        call.details,
        Some(
            tau_proto::ToolOutput::new()
                .body("`message` must be a string")
                .into_cbor()
                .expect("valid message diagnostic")
        )
    );
    assert_eq!(display.args, "agent-a");
    assert_eq!(display.status, ToolUseStatus::Error);
    assert_eq!(display.status_text, "`message` must be a string");
    assert_eq!(display.stats, ToolUseStats::default());
    assert_eq!(display.payload, None);
}

/// Rejected addresses need an actionable error identity, not repeated arguments
/// or an otherwise empty generic rejection receipt.
#[test]
fn unsupported_message_recipient_has_specific_header_only_error() {
    let mut finisher = RecordingMessageToolFinisher::default();
    finish_message_error(
        &mut finisher,
        &AgentId::parse("parent").expect("agent"),
        "rejected-message".into(),
        ToolName::new(MESSAGE_TOOL_NAME),
        ToolType::Function,
        &CborValue::Map(Vec::new()),
        "unsupported message recipient: `user`".to_owned(),
    );
    let error = finisher.error.expect("error");
    let mut text = String::new();
    tau_proto::write_provider_tool_result_text(
        error.details.as_ref().unwrap_or(&CborValue::Null),
        tau_proto::ProviderToolResultStatus::Error {
            message: &error.message,
        },
        &mut text,
    )
    .expect("render");
    assert_eq!(text, "error: unsupported-message-recipient");
}

/// Pending and terminal headers count UTF-8 body bytes and logical lines, not
/// recipient or encoded arguments, and never repeat the body on completion.
#[test]
fn message_display_counts_multiline_unicode_body() {
    let call = message_call("&session/@agent-a", "héllo\n世界\n");
    let expected = ToolUseStats {
        lines: Some(2),
        bytes: Some(14),
        matches: None,
    };
    let pending = BuiltinState::default()
        .initial_display(&call)
        .expect("message display");
    let success = message_success_display(&call.arguments);
    let error = message_error_display(&call.arguments, "delivery failed");
    for display in [pending, success.clone(), error.clone()] {
        assert_eq!(display.args, "&session/@agent-a");
        assert_eq!(display.stats, expected);
    }
    assert_eq!(success.payload, None);
    assert_eq!(error.payload, None);
}

/// Incomplete or malformed arguments have no fabricated body size.
#[test]
fn message_display_omits_stats_without_text_body() {
    for arguments in [
        CborValue::Map(Vec::new()),
        CborValue::Map(vec![(
            CborValue::Text("message".to_owned()),
            CborValue::Integer(1.into()),
        )]),
    ] {
        let mut call = message_call("agent-a", "unused");
        call.arguments = arguments;
        let pending = BuiltinState::default()
            .initial_display(&call)
            .expect("message display");
        assert_eq!(pending.stats, ToolUseStats::default());
        assert_eq!(
            message_success_display(&call.arguments).stats,
            ToolUseStats::default()
        );
        assert_eq!(
            message_error_display(&call.arguments, "invalid").stats,
            ToolUseStats::default()
        );
    }
}

/// A valid recipient remains visible when other message arguments are missing,
/// empty, or the wrong type, while validation continues to reject those calls.
#[test]
fn message_error_display_keeps_recipient_when_message_is_invalid() {
    let invalid_arguments = [
        CborValue::Map(vec![(
            CborValue::Text("recipient_id".to_owned()),
            CborValue::Text("agent-a".to_owned()),
        )]),
        CborValue::Map(vec![
            (
                CborValue::Text("recipient_id".to_owned()),
                CborValue::Text("agent-a".to_owned()),
            ),
            (
                CborValue::Text("message".to_owned()),
                CborValue::Integer(1.into()),
            ),
        ]),
        CborValue::Map(vec![
            (
                CborValue::Text("recipient_id".to_owned()),
                CborValue::Text("agent-a".to_owned()),
            ),
            (
                CborValue::Text("message".to_owned()),
                CborValue::Text("   ".to_owned()),
            ),
        ]),
    ];

    for arguments in invalid_arguments {
        assert!(parse_message_args(&arguments).is_err());
        assert_eq!(
            message_error_display(&arguments, "invalid message").args,
            "agent-a"
        );
    }
}

/// The advertised delay is bounded integer seconds, with zero as immediate
/// rather than a disarm operation. Invalid inputs must never arm a timer.
#[test]
fn cancellation_timeout_validates_units_default_and_range() {
    assert_eq!(parse_cancel_timeout(&CborValue::Map(Vec::new())), Ok(0));
    for value in [0u64, 30, 31_536_000] {
        let args = CborValue::Map(vec![(
            CborValue::Text("timeout".into()),
            CborValue::Integer(value.into()),
        )]);
        assert_eq!(parse_cancel_timeout(&args), Ok(value));
    }
    for value in [
        CborValue::Integer((-1).into()),
        CborValue::Integer(31_536_001u64.into()),
        CborValue::Integer(u64::MAX.into()),
        CborValue::Float(1.5),
        CborValue::Text("30".into()),
        CborValue::Null,
    ] {
        assert!(
            parse_cancel_timeout(&CborValue::Map(vec![(
                CborValue::Text("timeout".into()),
                value
            )]))
            .is_err()
        );
    }
}

/// Ensures whitespace-only cancellation targets are rejected as empty rather
/// than being published as impossible tool ids.
#[test]
fn cancel_args_reject_whitespace_only_tool_call_id() {
    let args = CborValue::Map(vec![(
        CborValue::Text("tool_call_id".to_owned()),
        CborValue::Text(" \n\t ".to_owned()),
    )]);

    let err = parse_cancel_args(&args).expect_err("whitespace id should fail");

    assert_eq!(err, "`tool_call_id` must not be empty");
}

/// Agent-start results are routing metadata only: the child response travels
/// through watch notifications, so legacy child output and `agent_id` stay out.
#[test]
fn delegate_result_includes_only_sub_agent_id() {
    // `agent_start` no longer returns the sub-agent's first final text as tool
    // output. That content is delivered through the unified `agent_watch`
    // notification path, while the tool result keeps routing metadata.
    let value = delegate_result_value("engineer_parent", "engineer_child");

    assert_eq!(cbor_map_text(&value, "self_agent_id"), None);
    assert_eq!(
        cbor_map_text(&value, "sub_agent_id"),
        Some("engineer_child")
    );
    assert_eq!(cbor_map_text(&value, "agent_id"), None);
    assert_eq!(cbor_map_text(&value, "output"), None);
}

#[derive(Default)]
struct RecordingAgentStartFinisher {
    call: Option<RecordedAgentStartFinish>,
}

struct RecordedAgentStartFinish {
    conversation_id: AgentId,
    call_id: ToolCallId,
    tool_name: ToolName,
    tool_type: ToolType,
    result: CborValue,
    display: Option<ToolUseState>,
}

impl AgentStartSuccessFinisher for RecordingAgentStartFinisher {
    fn finish_agent_start_success(
        &mut self,
        conversation_id: &AgentId,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: ToolType,
        result: CborValue,
        display: Option<ToolUseState>,
    ) {
        self.call = Some(RecordedAgentStartFinish {
            conversation_id: conversation_id.clone(),
            call_id,
            tool_name,
            tool_type,
            result,
            display,
        });
    }
}

/// Ensures the production completion helper wires the informative display into
/// the actual finish call, preventing regressions where `agent_start` silently
/// returns to an unadorned `None` display.
#[test]
fn finish_agent_start_success_passes_informative_display() {
    let mut finisher = RecordingAgentStartFinisher::default();
    finish_agent_start_success(
        &mut finisher,
        &AgentId::parse("parent-cid").expect("valid agent id"),
        ToolCallId::from("call-1"),
        ToolName::new(AGENT_START_TOOL_NAME),
        ToolType::Function,
        AgentStartSuccess {
            self_agent_id: "engineer_parent",
            agent_id: "engineer_child",
            display: agent_start_display("engineer", "first\nsecond"),
        },
    );
    let call = finisher.call.expect("finish call recorded");
    let display = call.display.expect("informative display is attached");

    assert_eq!(call.conversation_id.as_str(), "parent-cid");
    assert_eq!(call.call_id.as_str(), "call-1");
    assert_eq!(call.tool_name.as_str(), AGENT_START_TOOL_NAME);
    assert_eq!(call.tool_type, ToolType::Function);
    assert_eq!(cbor_map_text(&call.result, "self_agent_id"), None);
    assert_eq!(
        cbor_map_text(&call.result, "sub_agent_id"),
        Some("engineer_child")
    );
    assert_eq!(display.args, "engineer");
    assert_eq!(display.stats.lines, Some(2));
    assert_eq!(display.stats.bytes, Some(12));
    assert_eq!(display.info_chips, vec!["@engineer_child"]);
    assert_eq!(display.status, ToolUseStatus::Success);
    assert_eq!(display.status_text, "ok");
    assert_eq!(
        display.payload,
        Some(ToolUsePayload::Text {
            text: "first\nsecond".to_owned()
        })
    );
}

/// Full-mode delegation preserves submitted intent across success and
/// rejection; terminal messages and review releases retain their body-free
/// policies.
#[test]
fn delegation_intent_and_body_free_message_ui_samples() {
    let pending = agent_start_display("reviewer", "Review the parser.\nCheck malformed input.");
    let success = agent_start_success_display("reviewer-demo", pending.clone());
    let error = agent_start_error_display(pending.clone(), "role unavailable");
    assert_eq!(success.payload, pending.payload);
    assert_eq!(error.payload, pending.payload);
    assert_eq!(error.args, "reviewer");
    assert_eq!(error.status, ToolUseStatus::Error);
    assert!(pending.info_chips.is_empty());
    let arguments = CborValue::Map(vec![
        (
            CborValue::Text("recipient_id".into()),
            CborValue::Text("reviewer-demo".to_owned()),
        ),
        (
            CborValue::Text("message".into()),
            CborValue::Text("Review the parser.".to_owned()),
        ),
    ]);
    let message = tau_harness::message_tool_display(&arguments);
    assert!(message.payload.is_none());
    let reference = tau_proto::PeerMessageReviewReference {
        main_agent_id: "main-demo".parse().expect("agent"),
        durable_event_seq: 42,
    };
    let release = tau_harness::peer_review_release_display(&reference);
    assert!(release.payload.is_none());
    if let Ok(directory) = std::env::var("TAU_TOOL_UI_FIXTURE_DIR") {
        std::fs::write(path_std_path::Path::new(&directory).join("harness-tools.json"),
            serde_json::to_vec_pretty(&serde_json::json!([
                {"case":"delegation-pending", "tool_name":"agent_start", "display":pending},
                {"case":"delegation-started", "tool_name":"agent_start", "display":success},
                {"case":"delegation-rejected", "tool_name":"agent_start", "display":error},
                {"case":"message-terminal-intentionally-unchanged", "tool_name":"message", "display":message},
                {"case":"review-release-reference", "tool_name":"message_release", "display":release},
            ])).expect("serialize samples")).expect("write samples");
    }
}

/// Ensures truncated skill searches keep pagination details in structured
/// result metadata instead of duplicating them in the successful outcome label.
#[test]
fn truncated_skill_search_uses_standard_success_status() {
    let hits = (0..50)
        .map(|index| SkillSearchHit {
            matched_terms: 1,
            matched_fields: vec!["name".to_owned()],
            name: format!("common-{index}"),
            description: String::new(),
        })
        .collect();
    let (result, display) = skill_search_result(
        &SkillSearchQuery::parse("common").expect("valid query"),
        false,
        SkillSearchOutcome {
            incomplete: None,
            frontmatter_warnings: Vec::new(),
            hits,
            total_matches: 56,
            truncated: true,
            auto_load_name: None,
            warnings: Vec::new(),
        },
    );
    let display = display.expect("skill search display");

    assert_eq!(display.status, ToolUseStatus::Success);
    assert_eq!(display.status_text, "ok");
    assert_eq!(display.stats.matches, Some(50));
    assert_eq!(cbor_map_u64(&result, "total_matches"), Some(56));
    assert_eq!(cbor_map_bool(&result, "truncated"), Some(true));
}

/// Empty skill searches preserve their structured content-search choice and
/// suggest searching file content only when that branch has not run yet.
#[test]
fn skill_search_guidance_matches_content_search_branch() {
    for (search_content, suggests_content_search) in [(false, true), (true, false)] {
        let (result, _) = skill_search_result(
            &SkillSearchQuery::parse("missing").expect("valid query"),
            search_content,
            SkillSearchOutcome {
                incomplete: None,
                frontmatter_warnings: Vec::new(),
                hits: Vec::new(),
                total_matches: 0,
                truncated: false,
                auto_load_name: None,
                warnings: Vec::new(),
            },
        );

        assert_eq!(cbor_map_bool(&result, "search_content"), None);
        let guidance = cbor_map_text(&result, "output").expect("guidance payload");
        assert_eq!(
            tau_proto::ToolResponse::from_cbor(&result).render(),
            guidance
        );
        assert!(guidance.contains("No skills matched"));
        assert_eq!(
            guidance.contains("search_content: true"),
            suggests_content_search
        );
    }
}

/// Query normalization rejects punctuation-only input without echoing it and
/// preserves hyphenated exact skill names as one advertised search term.
#[test]
fn skill_query_rejects_whitespace_without_echoing_raw_input() {
    for raw_query in ["  \n\t  ", "?!.,"] {
        let args = CborValue::Map(vec![(
            CborValue::Text("query".to_owned()),
            CborValue::Text(raw_query.to_owned()),
        )]);

        let err = extract_skill_search_query(&args).expect_err("empty normalized query");

        assert_eq!(err, "query must include at least one non-empty term");
        assert!(!err.contains(raw_query));
    }
    let args = CborValue::Map(vec![(
        CborValue::Text("query".to_owned()),
        CborValue::Text("tau-tool-verification".to_owned()),
    )]);
    assert_eq!(
        extract_skill_search_query(&args)
            .expect("hyphenated exact name")
            .terms,
        vec!["tau-tool-verification"]
    );
}

/// Ensures the self tool accepts only the empty object so a provider cannot
/// smuggle target authority through unknown arguments.
#[test]
fn compact_arguments_are_strictly_empty() {
    assert_eq!(
        parse_compaction_args(COMPACT_TOOL_NAME, &CborValue::Map(Vec::new())),
        Ok(None)
    );
    assert!(
        parse_compaction_args(
            COMPACT_TOOL_NAME,
            &CborValue::Map(vec![(
                CborValue::Text("agent_id".to_owned()),
                CborValue::Text("other".to_owned())
            )])
        )
        .is_err()
    );
}

/// Ensures cross-agent authority requires one syntactically safe non-empty
/// target and rejects every extra field.
#[test]
fn agent_compact_arguments_require_only_agent_id() {
    let valid = CborValue::Map(vec![(
        CborValue::Text("agent_id".to_owned()),
        CborValue::Text("other-agent".to_owned()),
    )]);
    assert_eq!(
        parse_compaction_args(AGENT_COMPACT_TOOL_NAME, &valid),
        Ok(Some(
            tau_proto::AgentId::parse("other-agent").expect("valid agent id")
        ))
    );
    assert!(parse_compaction_args(AGENT_COMPACT_TOOL_NAME, &CborValue::Map(Vec::new())).is_err());
    let extra = CborValue::Map(vec![
        (
            CborValue::Text("agent_id".to_owned()),
            CborValue::Text("other-agent".to_owned()),
        ),
        (CborValue::Text("force".to_owned()), CborValue::Bool(true)),
    ]);
    assert!(parse_compaction_args(AGENT_COMPACT_TOOL_NAME, &extra).is_err());
}

/// Discovery parsing rejects disallowed filters and invalid numeric bounds,
/// while defaulting omitted or oversized limits to the public result cap.
#[test]
fn discovery_arguments_are_strict_and_bounded() {
    let valid = CborValue::Map(vec![
        (
            CborValue::Text("query".to_owned()),
            CborValue::Text("peer".to_owned()),
        ),
        (
            CborValue::Text("limit".to_owned()),
            CborValue::Integer(500_u64.into()),
        ),
    ]);
    let parsed = parse_discovery_args(&valid, false).expect("valid session filters");
    assert_eq!(parsed.query.as_deref(), Some("peer"));
    assert_eq!(parsed.limit, DISCOVERY_MAX_RESULTS);
    for (label, arguments) in [
        ("zero", CborValue::Integer(0.into())),
        ("negative", CborValue::Integer((-1).into())),
        ("non-integer", CborValue::Text("1".to_owned())),
    ] {
        let arguments = CborValue::Map(vec![(CborValue::Text("limit".to_owned()), arguments)]);
        assert!(
            parse_discovery_args(&arguments, false).is_err(),
            "{label} limit must be rejected"
        );
    }
    for arguments in [
        CborValue::Map(Vec::new()),
        CborValue::Map(vec![(
            CborValue::Text("limit".to_owned()),
            CborValue::Integer(500_u64.into()),
        )]),
    ] {
        assert_eq!(
            parse_discovery_args(&arguments, false)
                .expect("omitted or oversized limit")
                .limit,
            DISCOVERY_MAX_RESULTS
        );
    }
    for state in ["restored_unavailable", "stopped"] {
        let parsed = parse_discovery_args(
            &CborValue::Map(vec![(
                CborValue::Text("state".to_owned()),
                CborValue::Text(state.to_owned()),
            )]),
            true,
        )
        .expect("advertised agent state");
        assert_eq!(parsed.state, InternalAgentState::parse(state));
    }
    assert!(
        parse_discovery_args(
            &CborValue::Map(vec![(
                CborValue::Text("state".to_owned()),
                CborValue::Text("sleeping".to_owned()),
            )]),
            true,
        )
        .is_err()
    );
    for filter in ["role", "group", "state"] {
        assert!(
            parse_discovery_args(
                &CborValue::Map(vec![(
                    CborValue::Text(filter.to_owned()),
                    CborValue::Text("x".to_owned()),
                )]),
                false,
            )
            .is_err(),
            "session discovery must reject agent-only {filter} filter"
        );
    }
    assert!(
        parse_discovery_args(
            &CborValue::Map(vec![(
                CborValue::Text("agent_id".to_owned()),
                CborValue::Text("secret".to_owned()),
            )]),
            true,
        )
        .is_err()
    );
    for filter in ["query", "role", "group", "state"] {
        assert!(
            parse_discovery_args(
                &CborValue::Map(vec![(
                    CborValue::Text(filter.to_owned()),
                    CborValue::Text("x".repeat(257)),
                )]),
                true,
            )
            .is_err(),
            "{filter} must have a byte bound"
        );
    }
    for filter in ["query", "role", "group"] {
        assert!(
            parse_discovery_args(
                &CborValue::Map(vec![(
                    CborValue::Text(filter.to_owned()),
                    CborValue::Text("x".repeat(256)),
                )]),
                true,
            )
            .is_ok(),
            "{filter} must accept its exact byte bound"
        );
    }
}
