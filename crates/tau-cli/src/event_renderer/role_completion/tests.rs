use super::{RoleCompletionDetails, role_setting_value_completions};

/// Role completion labels retain model and effort but omit unrelated role
/// metadata, which would crowd the terminal completion row without changing
/// the selected role.
#[test]
fn role_completion_labels_keep_only_model_and_effort() {
    let details = RoleCompletionDetails::from_description(
        "model=codex-dpcpw/gpt-5.5, effort=xhigh, verbosity=medium, thinking-summary=off, service-tier=fast, inference-compaction=disabled, compactions=eager=160000, tools=read_only, enable-tools=web_search",
    );

    assert_eq!(
        details.completion_description(false),
        "codex-dpcpw/gpt-5.5 e=xhigh"
    );
}

/// Role model completion exposes both retained provider aliases and concrete
/// routes without resolving either in the CLI, while preserving
/// reset/filtering.
#[test]
fn role_model_completion_includes_aliases_and_raw_providers() {
    let models = vec!["current/model".into(), "first/model".into()];
    let choices = super::role_command_completions(&[], &models, &["assistant", "model", ""]);
    assert_eq!(
        choices
            .iter()
            .map(|choice| choice.value.as_str())
            .collect::<Vec<_>>(),
        ["reset", "current/model", "first/model"]
    );
    let filtered = super::role_command_completions(&[], &models, &["assistant", "model", "curr"]);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].value, "current/model");
}

/// `:role <name>` completion appends free-form role descriptions after its
/// compact model and effort summary instead of parsing that user text as
/// settings.
#[test]
fn role_details_append_configured_role_description() {
    let details = RoleCompletionDetails::from_role_info(&tau_proto::HarnessRoleInfo {
        name: "deep".to_owned(),
        description:
            "model=codex-dpcpw/gpt-5.5, effort=xhigh, verbosity=medium, thinking-summary=off"
                .to_owned(),
        role_description: Some("Investigate deeply, no rush = thorough".to_owned()),
        details: None,
    });

    assert_eq!(
        details.completion_description(false),
        "codex-dpcpw/gpt-5.5 e=xhigh — Investigate deeply, no rush = thorough"
    );
}

/// Structured role metadata remains authoritative for the model and effort
/// displayed beside each compact `:role` completion candidate.
#[test]
fn role_details_prefer_structured_fields_over_description_text() {
    let details = RoleCompletionDetails::from_role_info(&tau_proto::HarnessRoleInfo {
        name: "deep".to_owned(),
        description: "free-form text, not parsed as settings".to_owned(),
        role_description: None,
        details: Some(tau_proto::HarnessRoleDetails {
            configured_model: None,
            inference_compaction: None,
            compactions: Vec::new(),
            model: Some("provider/model".into()),
            params: tau_proto::ModelParams {
                effort: tau_proto::ReasoningSelection::native(
                    tau_proto::NativeReasoningEffort::High,
                ),
                verbosity: tau_proto::Verbosity::Low,
                thinking_summary: tau_proto::ThinkingSummary::Concise,
                service_tier: Some(tau_proto::ServiceTier::Fast),
            },
            tools: Some(vec![tau_proto::ToolName::new("read")]),
            enable_tool_groups: vec![tau_proto::ToolGroupName::new("pim")],
            disable_tool_groups: vec![tau_proto::ToolGroupName::new("shell")],
            enable_tools: vec![tau_proto::ToolName::new("web_search")],
            disable_tools: vec![tau_proto::ToolName::new("shell")],
        }),
    });

    assert_eq!(
        details.completion_description(false),
        "provider/model e=0.75→high"
    );
}

/// `:new` completion omits verbosity, thinking-summary, and verbose compaction
/// policies while retaining the inference-compaction setting that can affect
/// agent creation.
#[test]
fn new_agent_completion_hides_verbose_role_settings() {
    let details = RoleCompletionDetails::from_role_info(&tau_proto::HarnessRoleInfo {
        name: "deferred".to_owned(),
        description: String::new(),
        role_description: None,
        details: Some(tau_proto::HarnessRoleDetails {
            model: Some("provider/model".parse().expect("qualified model id")),
            inference_compaction: Some("disabled".to_owned()),
            compactions: vec![
                "eager=160000@outer_turn_finished[done]".to_owned(),
                "fallback=provider_default@before_inference[*]".to_owned(),
            ],
            ..tau_proto::HarnessRoleDetails::default()
        }),
    });

    assert_eq!(
        details.completion_description(false),
        "provider/model e=provider_default"
    );
    assert_eq!(
        details.completion_description(true),
        "provider/model e=provider_default inference-compaction=disabled"
    );
}

#[test]
fn role_details_structured_role_without_model_renders_as_no_model() {
    let details = RoleCompletionDetails::from_role_info(&tau_proto::HarnessRoleInfo {
        name: "none".to_owned(),
        description: "free-form fallback text".to_owned(),
        role_description: None,
        details: Some(tau_proto::HarnessRoleDetails::default()),
    });

    assert_eq!(details.completion_description(false), "no model");
    assert_eq!(details.current_description("effort"), "unset");
    assert_eq!(details.current_description("model"), "unset");
}

/// Every role-setting completion must expose the current value from the same
/// parsed detail field, including tool policy and compaction controls.
#[test]
fn role_details_report_every_current_field() {
    let details = RoleCompletionDetails::from_description(
        "model=model-sentinel, effort=effort-sentinel, verbosity=verbosity-sentinel, thinking-summary=thinking-sentinel, service-tier=tier-sentinel, tools=tools-sentinel, enable-tool-groups=enable-groups-sentinel, disable-tool-groups=disable-groups-sentinel, enable-tools=enable-tools-sentinel, disable-tools=disable-tools-sentinel, inference-compaction=inference-sentinel, compactions=compactions-sentinel",
    );

    for (field, expected) in [
        ("model", "model-sentinel"),
        ("effort", "effort-sentinel"),
        ("verbosity", "verbosity-sentinel"),
        ("thinking-summary", "thinking-sentinel"),
        ("service-tier", "tier-sentinel"),
        ("tools", "tools-sentinel"),
        ("enable-tool-groups", "enable-groups-sentinel"),
        ("disable-tool-groups", "disable-groups-sentinel"),
        ("enable-tools", "enable-tools-sentinel"),
        ("disable-tools", "disable-tools-sentinel"),
        ("inference-compaction", "inference-sentinel"),
        ("compactions", "compactions-sentinel"),
    ] {
        assert_eq!(details.current_description(field), expected, "{field}");
    }
    assert_eq!(details.current_description("unknown"), "unset");
}

/// Every offered role-setting value must retain its schema order, a meaningful
/// description, and its normal completion filtering behavior.
#[test]
fn role_setting_values_have_descriptions_and_filtering() {
    for (setting, values, needle, filtered_values) in [
        ("model", &["reset"][..], "res", &["reset"][..]),
        ("tools", &["reset"][..], "res", &["reset"][..]),
        ("enable-tool-groups", &["reset"][..], "res", &["reset"][..]),
        ("disable-tool-groups", &["reset"][..], "res", &["reset"][..]),
        ("enable-tools", &["reset"][..], "res", &["reset"][..]),
        ("disable-tools", &["reset"][..], "res", &["reset"][..]),
        (
            "effort",
            &[
                "reset",
                "provider_default",
                "disabled",
                "0.0",
                "0.25",
                "0.5",
                "0.75",
                "1.0",
                "increase:0.25",
                "decrease:0.25",
            ][..],
            "crease",
            &["increase:0.25", "decrease:0.25"][..],
        ),
        (
            "verbosity",
            &["reset", "low", "medium", "high"][..],
            "med",
            &["medium"][..],
        ),
        (
            "thinking-summary",
            &["reset", "off", "auto", "concise", "detailed"][..],
            "tail",
            &["detailed"][..],
        ),
        (
            "service-tier",
            &["reset", "fast", "flex"][..],
            "lex",
            &["flex"][..],
        ),
    ] {
        let completions = role_setting_value_completions(setting, "");
        assert_eq!(
            completions
                .iter()
                .map(|item| item.value.as_str())
                .collect::<Vec<_>>(),
            values,
            "{setting} value order"
        );
        for item in &completions {
            assert!(
                !item.description.trim().is_empty()
                    && !matches!(
                        item.description.trim().to_ascii_lowercase().as_str(),
                        "item" | "value" | "setting" | "command"
                    ),
                "{setting}={} needs a specific description",
                item.value
            );
        }
        assert_eq!(
            role_setting_value_completions(setting, needle)
                .iter()
                .map(|item| item.value.as_str())
                .collect::<Vec<_>>(),
            filtered_values,
            "{setting} filter {needle:?}"
        );
    }
}

/// Ensures `:role ... effort` completion explains the portable maximum without
/// coupling the role command to one model's native vocabulary.
#[test]
fn role_effort_completions_include_portable_maximum() {
    let items = role_setting_value_completions("effort", "1.0");

    assert_eq!(items.len(), 1);
    assert_eq!(items[0].value, "1.0");
    assert_eq!(items[0].description, "maximum portable reasoning intensity");
}
