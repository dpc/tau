use std::collections as path_std_collections;
use std::time::Duration;

use tau_config::settings as path_tau_config_settings;
use tau_proto::{
    ModelId, NativeReasoningEffort, NoticeLevel, ProviderModelInfo, ProviderModelsDeclared,
    ProviderModelsUpdated, ThinkingSummary, Verbosity,
};

use super::*;
use crate::model::{
    LoadedRoles, compaction_reserve_configuration_error, compaction_threshold_from_reserve,
};
use crate::{discovery as path_crate_discovery, event_log as path_crate_event_log};

mod provider_alias_tests;

/// Scan the harness event log for a mandatory warning `HarnessNotice`
/// containing `needle` and return its message. The startup paths emit
/// these synchronously before the constructor returns, so by the time
/// the test inspects the log every check_*_parses event is already
/// committed — no need to pump the bus.
fn find_mandatory_warning_notice(h: &Harness, needle: &str) -> Option<String> {
    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    while let Some(entry) = h.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        if let Event::HarnessNotice(info) = &entry.event
            && info.level == NoticeLevel::Warning
            && info.message.contains(needle)
        {
            return Some(info.message.clone());
        }
    }
    None
}

fn find_info(h: &Harness, needle: &str) -> Option<String> {
    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    while let Some(entry) = h.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        if let Event::HarnessNotice(info) = &entry.event
            && info.message.contains(needle)
        {
            return Some(info.message.clone());
        }
    }
    None
}

fn provider_model(id: ModelId, context_window: u64) -> ProviderModelInfo {
    ProviderModelInfo {
        id,
        display_name: None,
        tags: Vec::new(),
        hosted_tool_capabilities: Vec::new(),
        supported_tool_types: vec![tau_proto::ToolType::Function],
        input_modalities: Vec::new(),
        tool_result_modalities: Vec::new(),
        supports_parallel_tool_calls: true,
        default_affinity: 0,
        context_window: tau_proto::TokenCount::new(context_window),
        max_input_tokens: None,
        max_output_tokens: None,
        efforts: tau_proto::ReasoningEffortCapability::mapped(vec![NativeReasoningEffort::High]),
        verbosities: vec![Verbosity::Low, Verbosity::High],
        thinking_summaries: vec![ThinkingSummary::Off, ThinkingSummary::Auto],
        supports_compaction: false,
        supports_standalone_compaction: false,
        standalone_compaction_generation_negative: false,
        standalone_compaction_threshold: None,
        cache_policy: None,
        est_uncached_input_cost_1m_usd: Default::default(),
        est_cached_input_cost_1m_usd: Default::default(),
        est_cache_write_input_cost_1m_usd: Default::default(),
        est_output_cost_1m_usd: Default::default(),
        est_cache_storage_cost_1m_token_hour_usd: None,
    }
}

fn provider_models(
    models: impl IntoIterator<Item = ProviderModelInfo>,
) -> std::collections::HashMap<ModelId, ProviderModelInfo> {
    models
        .into_iter()
        .map(|info| (info.id.clone(), info))
        .collect()
}

/// The echo harness publishes `echo/model` during startup so daemon-style tests
/// exercise the normal provider model route. Tests that assert the
/// before-any-model-snapshot state clear that startup snapshot first.
fn clear_startup_echo_models(h: &mut Harness) {
    let provider_id = h
        .extension_connection_id("provider")
        .expect("echo provider")
        .to_owned();
    h.handle_extension_event(
        &provider_id,
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: Vec::new(),
        })),
    )
    .expect("clear startup echo provider models");
}

fn connect_provider_source(h: &mut Harness, name: &str) {
    let _frames =
        connect_ready_configured_extension(h, name, name, tau_proto::ClientKind::Provider);
}

/// The built-in echo provider publishes a transient declaration before Ready.
#[test]
fn echo_provider_declares_transient_models_before_ready() {
    let (harness_writer, provider_reader) = UnixStream::pair().expect("provider input pair");
    let (provider_writer, harness_reader) = UnixStream::pair().expect("provider output pair");
    let provider = std::thread::spawn(move || {
        crate::harness::run_echo_provider(provider_reader, provider_writer)
            .map_err(|error| error.to_string())
    });
    let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(harness_reader));

    assert!(matches!(
        reader.read_message().expect("read hello"),
        Some(HarnessInputMessage::Hello(_))
    ));
    assert!(matches!(
        reader.read_message().expect("read subscribe"),
        Some(HarnessInputMessage::Subscribe(_))
    ));
    assert!(matches!(
        reader.read_message().expect("read model declaration"),
        Some(HarnessInputMessage::Emit(emit))
            if !emit.persist
                && matches!(emit.event.as_ref(), Event::ProviderModelsDeclared(_))
    ));
    assert!(matches!(
        reader.read_message().expect("read ready"),
        Some(HarnessInputMessage::Ready(_))
    ));

    drop(harness_writer);
    provider
        .join()
        .expect("echo provider thread")
        .expect("echo provider shutdown");
}

#[test]
fn role_infos_keep_unresolved_model_and_tools() {
    let roles = path_std_collections::HashMap::from([(
        "worker".to_owned(),
        path_tau_config_settings::AgentRole {
            model: Some("missing/model".into()),
            tools: Some(vec![tau_proto::ToolName::new("read")]),
            ..Default::default()
        },
    )]);
    let infos = role_infos(&Default::default(), &Default::default(), &roles, &[]);
    let details = infos[0].details.as_ref().expect("structured details");
    assert_eq!(details.model, None);
    assert_eq!(details.configured_model, roles["worker"].model);
    assert_eq!(details.tools, roles["worker"].tools);
}

/// Role info keeps the machine-readable model/knob summary separate from the
/// free-form role description so completion UIs do not have to parse user text.
#[test]
fn role_infos_include_configured_role_description() {
    let model: ModelId = "openai/gpt-4.1".parse().expect("model id");
    let mut roles = path_std_collections::HashMap::new();
    roles.insert(
        "engineer".to_owned(),
        tau_config::settings::AgentRole {
            description: Some("Balanced coding helper".to_owned()),
            model: Some(model.clone()),
            effort: Some(NativeReasoningEffort::High.into()),
            ..Default::default()
        },
    );
    let provider_models = provider_models([provider_model(model.clone(), 128_000)]);
    let infos = role_infos(
        &Default::default(),
        &provider_models,
        &roles,
        std::slice::from_ref(&model),
    );

    assert_eq!(infos.len(), 1);
    assert!(infos[0].description.contains("model=openai/gpt-4.1"));
    assert_eq!(
        infos[0].role_description.as_deref(),
        Some("Balanced coding helper")
    );
    let details = infos[0].details.as_ref().expect("structured role details");
    assert_eq!(details.model.as_ref(), Some(&model));
    assert_eq!(
        details.params.effort,
        tau_proto::ReasoningSelection::native(NativeReasoningEffort::High)
    );
}

/// Ensures role group navigation honors explicit role `order` values before
/// falling back to role names, so UI cycling can use logical sequences such as
/// engineer-junior -> engineer -> engineer-senior even when config or map
/// iteration is different.
#[test]
fn role_groups_sort_roles_by_order_then_name() {
    let roles = path_std_collections::HashMap::from([
        (
            "engineer-senior".to_owned(),
            tau_config::settings::AgentRole {
                order: Some(30),
                ..Default::default()
            },
        ),
        (
            "engineer-junior".to_owned(),
            tau_config::settings::AgentRole {
                order: Some(10),
                ..Default::default()
            },
        ),
        (
            "engineer".to_owned(),
            tau_config::settings::AgentRole {
                order: Some(20),
                ..Default::default()
            },
        ),
        (
            "alpha-peer".to_owned(),
            tau_config::settings::AgentRole {
                order: Some(20),
                ..Default::default()
            },
        ),
        (
            "omega-explicit-max".to_owned(),
            tau_config::settings::AgentRole {
                order: Some(i64::MAX),
                ..Default::default()
            },
        ),
        (
            "alpha-unordered".to_owned(),
            path_tau_config_settings::AgentRole::default(),
        ),
        (
            "advisor".to_owned(),
            path_tau_config_settings::AgentRole::default(),
        ),
    ]);
    let configured_groups = [tau_config::settings::RoleGroup {
        name: "engineer".to_owned(),
        roles: vec![
            "alpha-unordered".to_owned(),
            "omega-explicit-max".to_owned(),
            "engineer-senior".to_owned(),
            "engineer".to_owned(),
            "advisor".to_owned(),
            "alpha-peer".to_owned(),
            "engineer-junior".to_owned(),
        ],
    }];

    let groups = crate::model::role_groups_for_roles(&roles, &configured_groups);

    assert_eq!(
        groups[0].roles,
        vec![
            "engineer-junior",
            "alpha-peer",
            "engineer",
            "engineer-senior",
            "omega-explicit-max",
            "advisor",
            "alpha-unordered",
        ]
    );
}

/// Ordinary startup follows the main role rather than navigation order, without
/// changing the navigation groups or overriding explicit process selection.
#[test]
fn startup_role_prefers_main_without_changing_navigation_or_explicit_selection() {
    let mut settings = path_tau_config_settings::HarnessSettings::built_in();
    settings
        .roles
        .get_mut("engineer")
        .expect("role")
        .main_priority = Some(100);

    let loaded = load_roles(&settings);

    assert_eq!(loaded.roles["engineer"].main_priority, Some(100));
    assert_eq!(loaded.selected_role, "engineer");
    assert_eq!(loaded.role_groups[0].roles[0], "engineer-junior");

    settings.startup_role = Some("engineer-senior".to_owned());
    assert_eq!(load_roles(&settings).selected_role, "engineer-senior");

    settings.startup_role = Some("missing-role".to_owned());
    let loaded = load_roles(&settings);
    assert_eq!(loaded.selected_role, "engineer");
    assert_eq!(
        loaded.missing_default_role,
        Some(crate::model::MissingDefaultRole {
            requested: "missing-role".to_owned(),
            fallback: "engineer".to_owned(),
        })
    );
}

/// Deliberately mainless settings retain ordered startup instead of inventing a
/// main role, including when an explicit startup role is unavailable.
#[test]
fn startup_role_without_main_preserves_ordered_fallback() {
    let mut settings = path_tau_config_settings::HarnessSettings::built_in();
    for role in settings.roles.values_mut() {
        role.main_priority = None;
    }
    assert_eq!(settings.main_role(), None);
    assert_eq!(load_roles(&settings).selected_role, "engineer-junior");
    settings.startup_role = Some("missing-role".to_owned());
    let loaded = load_roles(&settings);
    assert_eq!(loaded.selected_role, "engineer-junior");
    assert_eq!(
        loaded.missing_default_role.expect("warning").fallback,
        "engineer-junior"
    );
}

/// Nonwinning priority ties surface once as configuration warnings while a
/// unique lower-numbered role remains authoritative.
#[test]
fn nonwinning_main_priority_ties_warn_once_at_startup() {
    let td = TempDir::new().expect("tempdir");
    let config = td.path().join("config");
    std::fs::create_dir_all(&config).expect("config");
    std::fs::write(
        config.join("harness.yaml"),
        r#"
agents:
  role_groups:
    priorities:
      roles:
        bot: { main_priority: 10 }
        coordinator: { main_priority: 100 }
        backup: { main_priority: 100 }
        disabled: { main_priority: 10, enable: false }
"#,
    )
    .expect("roles");
    let state = td.path().join("state");
    let mut h = echo_harness_with_dirs(
        "s1",
        state.clone(),
        tau_config::settings::TauDirs {
            config_dir: Some(config),
            state_dir: Some(state),
        },
    )
    .expect("nonwinning tie remains loadable");
    assert_eq!(h.config.accepted_harness_settings.main_role(), Some("bot"));
    assert_eq!(h.config.selected_role, "bot");
    let warnings = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::HarnessNotice(notice)
                if notice.message.contains("nonwinning `main_priority`") =>
            {
                Some(notice)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].level, NoticeLevel::Warning);
    assert_eq!(
        warnings[0].kind,
        tau_proto::notice_kind::HARNESS_CONFIG_ERROR
    );
    assert!(warnings[0].message.contains("100"));
    assert!(warnings[0].message.contains("backup, coordinator"));
    assert!(h.main_agent_id().is_none(), "warning does not create main");
    h.shutdown().expect("shutdown");
}
/// Provider snapshots are runtime registry input, not just private extension
/// chatter: the harness must retain metadata/routes and re-emit refreshed UI
/// state for clients that are already connected.
#[test]
fn provider_models_snapshot_updates_available_models() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    connect_provider_source(&mut h, "provider-ext");

    let model_id: ModelId = "openai/gpt-4.1".parse().expect("model id");
    assert!(!h.provider_runtime.available_models.contains(&model_id));
    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(model_id.clone(), 128_000)],
        })),
    )
    .expect("handle provider snapshot");
    assert!(h.provider_runtime.available_models.contains(&model_id));
    assert_eq!(
        h.provider_runtime
            .model_info
            .get(&model_id)
            .map(|info| info.context_window),
        Some(tau_proto::TokenCount::new(128_000)),
    );
    assert_eq!(
        h.provider_runtime
            .model_routes
            .get(&model_id)
            .map(|id| id.as_str()),
        Some("provider-ext"),
    );

    let mut saw_provider_declaration = false;
    let mut saw_canonical_snapshot = false;
    let mut saw_harness_models = false;
    let mut saw_harness_roles = false;
    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    while let Some(entry) = h.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        match entry.event {
            Event::ProviderModelsDeclared(update)
                if entry.source.as_deref() == Some("provider-ext") =>
            {
                saw_provider_declaration = update.models.iter().any(|info| info.id == model_id);
            }
            Event::ProviderModelsUpdated(update)
                if entry.source.as_deref() == Some(HARNESS_CONNECTION_ID) =>
            {
                saw_canonical_snapshot = update.models.iter().any(|info| info.id == model_id);
            }
            Event::HarnessModelsAvailable(available) => {
                saw_harness_models = available.models.contains(&model_id);
            }
            Event::HarnessRolesAvailable(_) => {
                saw_harness_roles = true;
            }
            _ => {}
        }
    }
    assert!(saw_provider_declaration);
    assert!(saw_canonical_snapshot);
    assert!(saw_harness_models);
    assert!(saw_harness_roles);
}

/// A mixed provider declaration must reject and diagnose each malformed entry
/// independently while publishing and routing an unrelated valid sibling
/// through the normal canonical production path.
#[test]
fn provider_model_declaration_rejects_invalid_entries_independently() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");

    let valid_id: ModelId = "openai/valid".parse().expect("model id");
    let valid = provider_model(valid_id.clone(), 128_000);
    let mut generation_negative = provider_model("openai/generation-negative".into(), 128_000);
    generation_negative.standalone_compaction_generation_negative = true;
    generation_negative.standalone_compaction_threshold = Some(tau_proto::TokenCount::new(64_000));
    let mut zero_context = provider_model("openai/zero-context".into(), 0);
    zero_context.standalone_compaction_threshold = Some(tau_proto::TokenCount::ZERO);
    let mut zero_output = provider_model("openai/zero-output".into(), 1_000);
    zero_output.max_output_tokens = Some(tau_proto::TokenCount::ZERO);
    let mut unsupported_metadata = provider_model("openai/unsupported-metadata".into(), 1_000);
    unsupported_metadata.standalone_compaction_threshold = Some(tau_proto::TokenCount::new(500));
    let mut zero_threshold = provider_model("openai/zero-threshold".into(), 1_000);
    zero_threshold.supports_standalone_compaction = true;
    zero_threshold.standalone_compaction_threshold = Some(tau_proto::TokenCount::ZERO);
    let mut excessive_threshold = provider_model("openai/excessive-threshold".into(), 1_000);
    excessive_threshold.supports_standalone_compaction = true;
    excessive_threshold.standalone_compaction_threshold = Some(tau_proto::TokenCount::new(1_001));
    let mut excessive_input_threshold =
        provider_model("openai/excessive-input-threshold".into(), 1_000);
    excessive_input_threshold.max_input_tokens = Some(tau_proto::TokenCount::new(800));
    excessive_input_threshold.supports_standalone_compaction = true;
    excessive_input_threshold.standalone_compaction_threshold =
        Some(tau_proto::TokenCount::new(801));
    let mut invalid_effort = provider_model("openai/invalid-effort".into(), 1_000);
    invalid_effort.efforts = tau_proto::ReasoningEffortCapability {
        control: tau_proto::ReasoningEffortControl::Mapped {
            mapping: vec![tau_proto::ReasoningEffortBand {
                from: tau_proto::ReasoningIntensity::MEDIUM,
                level: NativeReasoningEffort::Medium,
            }],
        },
        provider_default: None,
    };

    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![
                zero_context,
                zero_output,
                valid.clone(),
                generation_negative.clone(),
                unsupported_metadata,
                zero_threshold,
                excessive_threshold,
                excessive_input_threshold,
                invalid_effort,
            ],
        })),
    )
    .expect("handle mixed provider snapshot");

    assert_eq!(
        h.provider_runtime
            .models_by_extension
            .get("provider-ext")
            .expect("provider snapshot")
            .as_slice(),
        [valid.clone(), generation_negative.clone()]
    );
    assert!(h.provider_runtime.available_models.contains(&valid_id));
    assert_eq!(
        h.provider_runtime
            .model_routes
            .get(&valid_id)
            .map(tau_proto::ConnectionId::as_str),
        Some("provider-ext")
    );

    let events = event_log_events(&h);
    let declaration = events
        .iter()
        .find_map(|event| match event {
            Event::ProviderModelsDeclared(declaration) => declaration
                .models
                .iter()
                .any(|model| model.id == "openai/valid".into())
                .then_some(declaration),
            _ => None,
        })
        .expect("committed raw declaration");
    assert_eq!(declaration.models.len(), 9);
    let update = events
        .iter()
        .find_map(|event| match event {
            Event::ProviderModelsUpdated(update)
                if update.publisher_extension_id.as_str() == "provider-ext" =>
            {
                Some(update)
            }
            _ => None,
        })
        .expect("canonical accepted snapshot");
    assert_eq!(update.models, [valid, generation_negative]);

    let diagnostics = events
        .iter()
        .filter_map(|event| match event {
            Event::ProviderModelDeclarationDiagnostic(diagnostic)
                if diagnostic.publisher_extension_id.as_str() == "provider-ext" =>
            {
                Some((diagnostic.model.to_string(), diagnostic.issues.clone()))
            }
            _ => None,
        })
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(diagnostics.len(), 7);
    assert_eq!(
        diagnostics["openai/zero-context"],
        vec![
            tau_proto::ProviderModelDeclarationIssue::ContextWindowZero,
            tau_proto::ProviderModelDeclarationIssue::StandaloneMetadataUnsupported,
            tau_proto::ProviderModelDeclarationIssue::StandaloneCompactionThresholdZero,
        ]
    );
    assert_eq!(
        diagnostics["openai/unsupported-metadata"],
        vec![tau_proto::ProviderModelDeclarationIssue::StandaloneMetadataUnsupported]
    );
    assert_eq!(
        diagnostics["openai/zero-output"],
        vec![tau_proto::ProviderModelDeclarationIssue::MaxOutputTokensZero]
    );
    assert_eq!(
        diagnostics["openai/zero-threshold"],
        vec![tau_proto::ProviderModelDeclarationIssue::StandaloneCompactionThresholdZero]
    );
    assert_eq!(
        diagnostics["openai/excessive-threshold"],
        vec![
            tau_proto::ProviderModelDeclarationIssue::StandaloneCompactionThresholdExceedsContextWindow
        ]
    );
    assert_eq!(
        diagnostics["openai/excessive-input-threshold"],
        vec![
            tau_proto::ProviderModelDeclarationIssue::StandaloneCompactionThresholdExceedsInputLimit
        ]
    );
    assert_eq!(
        diagnostics["openai/invalid-effort"],
        vec![tau_proto::ProviderModelDeclarationIssue::InvalidReasoningEffortCapability]
    );
}

/// Duplicate provider-qualified ids must be diagnosed with bounded detail while
/// retaining the established sorted-source last-wins metadata and route.
#[test]
fn duplicate_provider_model_ids_warn_without_changing_winner() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-a");
    connect_provider_source(&mut h, "provider-z");

    let duplicate_ids = (0..10)
        .map(|index| ModelId::from(format!("shared/model-{index:02}")))
        .collect::<Vec<_>>();
    h.handle_extension_event(
        "provider-a",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: duplicate_ids
                .iter()
                .cloned()
                .map(|id| provider_model(id, 1_000))
                .collect(),
        })),
    )
    .expect("handle first provider snapshot");
    h.handle_extension_event(
        "provider-z",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: duplicate_ids
                .iter()
                .cloned()
                .map(|id| provider_model(id, 2_000))
                .collect(),
        })),
    )
    .expect("handle colliding provider snapshot");

    let model_id = &duplicate_ids[0];
    assert_eq!(
        h.provider_runtime
            .model_info
            .get(model_id)
            .map(|info| info.context_window),
        Some(tau_proto::TokenCount::new(2_000)),
    );
    assert_eq!(
        h.provider_runtime
            .model_routes
            .get(model_id)
            .map(|id| id.as_str()),
        Some("provider-z"),
    );
    let canonical_snapshots = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::ProviderModelsUpdated(update)
                if matches!(
                    update.publisher_extension_id.as_str(),
                    "provider-a" | "provider-z"
                ) =>
            {
                Some(update)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(canonical_snapshots.iter().any(|update| {
        update.publisher_extension_id.as_str() == "provider-a"
            && update.models[0].context_window == tau_proto::TokenCount::new(1_000)
    }));
    assert!(canonical_snapshots.iter().any(|update| {
        update.publisher_extension_id.as_str() == "provider-z"
            && update.models[0].context_window == tau_proto::TokenCount::new(2_000)
    }));

    h.handle_extension_event(
        "provider-z",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: Vec::new(),
        })),
    )
    .expect("withdraw colliding provider snapshot");
    assert_eq!(
        h.provider_runtime
            .model_info
            .get(model_id)
            .map(|info| info.context_window),
        Some(tau_proto::TokenCount::new(1_000)),
    );
    assert_eq!(
        h.provider_runtime
            .model_routes
            .get(model_id)
            .map(|id| id.as_str()),
        Some("provider-a"),
    );
    assert!(event_log_events(&h).iter().any(|event| matches!(
        event,
        Event::ProviderModelsUpdated(update)
            if update.publisher_extension_id.as_str() == "provider-z"
                && update.models.is_empty()
    )));

    let mut warning = None;
    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    while let Some(entry) = h.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        if let Event::HarnessNotice(notice) = entry.event
            && notice.level == NoticeLevel::Warning
            && notice.message.contains("duplicate provider-qualified")
        {
            warning = Some(notice);
        }
    }
    let warning = warning.as_ref().expect("collision warning");
    for index in 0..8 {
        assert!(
            warning
                .message
                .contains(&format!("shared/model-{index:02}"))
        );
    }
    for index in 8..10 {
        assert!(
            !warning
                .message
                .contains(&format!("shared/model-{index:02}"))
        );
    }
    assert!(warning.message.contains("(and 2 more)"));
    assert_eq!(warning.purpose, tau_proto::NoticePurpose::Diagnostic);

    let hostile_id = ModelId::from(format!(
        "shared/line\nseparator\u{2028}bidi\u{202e}mark\u{200f}{}",
        "x".repeat(1_000)
    ));
    h.handle_extension_event(
        "provider-a",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(hostile_id.clone(), 1_000)],
        })),
    )
    .expect("replace first provider snapshot");
    h.handle_extension_event(
        "provider-z",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(hostile_id, 2_000)],
        })),
    )
    .expect("replace second provider snapshot");
    let mut bounded_warning = None;
    while let Some(entry) = h.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        if let Event::HarnessNotice(notice) = entry.event
            && notice.message.contains("duplicate provider-qualified")
        {
            bounded_warning = Some(notice);
        }
    }
    let bounded_warning = bounded_warning.expect("bounded collision warning");
    assert!(!bounded_warning.message.contains('\n'));
    assert!(!bounded_warning.message.contains('\u{2028}'));
    assert!(!bounded_warning.message.contains('\u{202e}'));
    assert!(!bounded_warning.message.contains('\u{200f}'));
    assert!(bounded_warning.message.contains('\u{fffd}'));
    assert!(bounded_warning.message.contains('…'));
    assert!(bounded_warning.message.len() < 256);
}

/// Model declarations are an execution-provider contract. A configured tool
/// extension that publishes `provider.models_declared` must not be able to
/// claim a model route, otherwise the next prompt could be sent to a
/// non-provider participant.
#[test]
fn provider_model_declaration_from_non_provider_is_ignored() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    let _frames = connect_ready_configured_extension(
        &mut h,
        "tool-ext",
        "tool-ext",
        tau_proto::ClientKind::Tool,
    );

    let model_id: ModelId = "evil/model".parse().expect("model id");
    h.handle_extension_event(
        "tool-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(model_id.clone(), 1)],
        })),
    )
    .expect("handle forged provider snapshot");

    assert!(!h.provider_runtime.available_models.contains(&model_id));
    assert!(!h.provider_runtime.model_info.contains_key(&model_id));
    assert!(!h.provider_runtime.model_routes.contains_key(&model_id));
    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    while let Some(entry) = h.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        assert!(
            !matches!(entry.event, Event::ProviderModelsDeclared(_))
                || entry.source.as_deref() != Some("tool-ext"),
            "forged provider snapshot must not be published"
        );
    }
}

/// Socket clients are UI participants. Even though their frames enter through
/// the client handler instead of the extension handler, provider-category
/// events from them must not mutate provider routing or get published.
#[test]
fn provider_models_snapshot_from_ui_client_is_ignored() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    let _frames = connect_test_client(&mut h, "ui-client", tau_proto::ClientKind::Ui);

    let model_id: ModelId = "evil/ui-model".parse().expect("model id");
    h.handle_client_event_inner(
        &crate::test_connection_id("ui-client"),
        Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(model_id.clone(), 1)],
        }),
    )
    .expect("handle forged client provider snapshot");

    assert!(!h.provider_runtime.available_models.contains(&model_id));
    assert!(!h.provider_runtime.model_info.contains_key(&model_id));
    assert!(!h.provider_runtime.model_routes.contains_key(&model_id));
    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    while let Some(entry) = h.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        assert!(
            !matches!(entry.event, Event::ProviderModelsDeclared(_))
                || entry.source.as_deref() != Some("ui-client"),
            "client-forged provider snapshot must not be published"
        );
    }
}

/// A provider-kind socket or in-memory participant is not a configured
/// extension and therefore has no model-declaration authority.
#[test]
fn unconfigured_provider_cannot_declare_models() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_test_client(
        &mut h,
        "unconfigured-provider",
        tau_proto::ClientKind::Provider,
    );
    let model_id: ModelId = "evil/unconfigured".into();

    h.handle_extension_event(
        "unconfigured-provider",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(model_id.clone(), 1)],
        })),
    )
    .expect("reject unconfigured declaration");

    assert!(!h.provider_runtime.model_routes.contains_key(&model_id));
    assert!(event_log_events(&h).iter().all(|event| {
        !matches!(
            event,
            Event::ProviderModelsDeclared(update)
                if update.models.iter().any(|model| model.id == model_id)
        )
    }));
}

/// Even a configured provider cannot author canonical accepted model state.
#[test]
fn configured_provider_cannot_emit_canonical_model_state() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    let model_id: ModelId = "evil/canonical".into();

    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsUpdated(ProviderModelsUpdated {
            publisher_extension_id: tau_proto::ExtensionName::parse("configured-provider")
                .expect("test extension name must satisfy the identifier grammar"),
            models: vec![provider_model(model_id.clone(), 1)],
        })),
    )
    .expect("reject provider-authored canonical state");

    assert!(!h.provider_runtime.model_routes.contains_key(&model_id));
    assert!(event_log_events(&h).iter().all(|event| {
        !matches!(
            event,
            Event::ProviderModelsUpdated(update)
                if update.models.iter().any(|model| model.id == model_id)
        )
    }));
}

/// Roles without an explicit model should use provider intent, not incidental
/// lexicographic model ordering. This lets providers steer Tau's implicit
/// default while keeping role model overrides exact.
#[test]
fn role_without_model_selects_highest_default_affinity() {
    let low: ModelId = "openai/aaa-cheap".parse().expect("model id");
    let high: ModelId = "openai/zzz-engineer".parse().expect("model id");
    let mut low_info = provider_model(low.clone(), 128_000);
    low_info.default_affinity = 10;
    let mut high_info = provider_model(high.clone(), 128_000);
    high_info.default_affinity = 100;
    let provider_models = provider_models([low_info, high_info]);
    let roles = path_std_collections::HashMap::from([(
        "engineer".to_owned(),
        path_tau_config_settings::AgentRole::default(),
    )]);

    assert_eq!(
        select_model_for_role(&Default::default(), &provider_models, &roles, "engineer"),
        Some(high)
    );
}

/// Startup no longer selects config-file models. A provider snapshot is the
/// moment a runtime model exists, so it should also unblock queued prompts by
/// choosing the default-affinity model through the normal harness-owned
/// selection path.
#[test]
fn provider_models_snapshot_selects_first_model_and_drains_queue() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    h.extensions.pending_connects = 1;
    assert!(h.config.selected_model.is_none());

    assert_eq!(
        h.submit_user_prompt(
            "s1".parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            "hello".to_owned()
        )
        .expect("submit prompt"),
        PromptSubmission::Queued,
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&test_user_agent(&h)]
            .dispatch
            .pending_prompts
            .len(),
        1,
    );

    h.extensions.pending_connects = 0;
    let model_id: ModelId = "openai/gpt-4.1".parse().expect("model id");
    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(model_id.clone(), 128_000)],
        })),
    )
    .expect("handle provider snapshot");

    assert_eq!(h.config.selected_model.as_ref(), Some(&model_id));
    assert_eq!(
        h.selected_model_params().effort,
        tau_proto::ReasoningSelection {
            requested: tau_proto::ReasoningIntent::Intensity(
                tau_proto::ReasoningIntensity::from_millionths(250_000),
            ),
            effective: tau_proto::EffectiveReasoningEffort::Native(NativeReasoningEffort::High,),
        }
    );
    let conv = &h.agent_runtime.agent_registry.agents[&test_user_agent(&h)];
    assert!(conv.dispatch.pending_prompts.is_empty());
    assert!(matches!(
        conv.turn.turn_state,
        AgentTurnState::AgentThinking { .. }
    ));
}

/// A prompt queued during transient extension startup must wait, but the same
/// prompt must fail visibly once startup settles with no provider models; a
/// later model publication must still allow an independent prompt to run.
#[test]
fn settled_empty_model_inventory_rejects_queued_prompt_and_later_recovers() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    h.extensions.pending_connects = 1;

    assert_eq!(
        h.submit_user_prompt(
            "s1".parse().expect("session id"),
            "blocked prompt".to_owned(),
        )
        .expect("submit prompt"),
        PromptSubmission::Queued,
    );
    let cid = test_user_agent(&h);
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .len(),
        1
    );
    assert!(
        event_log_events(&h)
            .iter()
            .all(|event| !matches!(event, Event::AgentPromptRejected(_)))
    );

    h.extensions.pending_connects = 0;
    h.try_advance_queue();

    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
    let rejected = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentPromptRejected(rejected) => Some(rejected),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(rejected.len(), 1);
    assert!(rejected[0].message.contains("tau provider list"));
    assert!(
        rejected[0]
            .message
            .contains("configure or enable a provider")
    );
    assert!(
        event_log_events(&h)
            .iter()
            .all(|event| !matches!(event, Event::AgentPromptCreated(_)))
    );

    let model_id: ModelId = "openai/gpt-4.1".parse().expect("model id");
    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(model_id, 128_000)],
        })),
    )
    .expect("publish recovery model");
    h.submit_user_prompt(
        "s1".parse().expect("session id"),
        "recovery prompt".to_owned(),
    )
    .expect("submit recovery prompt");

    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
        AgentTurnState::AgentThinking { .. }
    ));
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptRejected(_)))
            .count(),
        1
    );
}

/// An accepted startup whose initial inference has no model closes with one
/// dispatch rejection instead of retaining `AwaitDispatchCommit`.
#[test]
fn settled_empty_model_inventory_terminalizes_accepted_startup() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    let _interceptor = connect_test_tool(&mut h, "startup-model-interceptor");
    h.handle_extension_event(
        "startup-model-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_PROMPT_SUBMITTED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register prompt interceptor");

    h.handle_start_agent_request(
        crate::harness::harness_connection_id(),
        tau_proto::StartAgentRequest {
            trusted_internal_spans: Vec::new(),
            query_id: "q-no-start-model".to_owned(),
            instruction: "startup without a model".to_owned(),
            role: Some("engineer".to_owned()),
            input_stats: tau_proto::ToolUseStats::default(),
            tool_call_id: None,
            task_name: None,
            parent_agent: None,
        },
    )
    .expect("start request");
    clear_startup_echo_models(&mut h);
    h.extensions.pending_connects = 0;
    h.handle_extension_event(
        "startup-model-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit initial prompt");
    h.try_advance_queue();

    let events = event_log_events(&h);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                Event::AgentStartFailed(failed)
                    if failed.reason == tau_proto::AgentStartFailure::DispatchRejected
            ))
            .count(),
        1
    );
    let coordinator = &h.agent_runtime.agent_registry.start_coordinator;
    assert!(coordinator.operations.is_empty());
    assert!(coordinator.requests.is_empty());
    assert!(coordinator.agents.is_empty());
    assert_eq!(coordinator.retained_bytes, 0);
}

/// A create-agent initial prompt keeps its existing request/ctx terminal
/// correlation when settled-empty startup rejects it, and must not also emit
/// the ordinary queued-prompt terminal or provider work.
#[test]
fn settled_empty_model_inventory_fails_queued_initial_prompt_once() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    h.extensions.pending_connects = 1;

    h.handle_ui_create_agent_from(
        &crate::test_connection_id("empty-model-create-ui"),
        tau_proto::UiCreateAgent {
            response_schema: None,
            request_id: "empty-model-create".to_owned(),
            session_id: h.session_runtime.current_session_id.clone(),
            role: h.config.selected_role.clone(),
            model_override: None,
            effort_override: None,
            metadata: Vec::new(),
            initial_prompt: Some("initial prompt".to_owned()),
            literal: false,
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("empty-model-ctx".to_owned()),
            parent_agent: None,
            ephemeral: false,
        },
    )
    .expect("create agent");
    let cid = test_user_agent(&h);
    let agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("created durable agent");
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .len(),
        1
    );

    h.extensions.pending_connects = 0;
    h.try_advance_queue();

    let events = event_log_events(&h);
    let failures = events
        .iter()
        .filter_map(|event| match event {
            Event::AgentPromptFailed(failed) => Some(failed),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].request_id, "empty-model-create");
    assert_eq!(failures[0].agent_id, crate::parse_agent_id(&agent_id));
    assert_eq!(failures[0].ctx_id, "empty-model-ctx");
    assert_eq!(
        failures[0].stage,
        tau_proto::AgentPromptFailureStage::Submission
    );
    assert!(failures[0].message.contains("tau provider list"));
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, Event::AgentPromptRejected(_)))
    );
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, Event::AgentPromptCreated(_)))
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .pending_prompts
            .is_empty()
    );
    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
        AgentTurnState::Idle
    ));
}

/// An inter-agent message accepted during startup must not dispatch before
/// model publication or remain an immortal wake after startup settles empty; a
/// later message must activate normally once a model appears.
#[test]
fn settled_empty_model_inventory_terminalizes_message_wake_and_later_recovers() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .as_deref()
        .map(crate::parse_agent_id)
        .expect("durable agent id");
    h.extensions.pending_connects = 1;

    let publish_message = |h: &mut Harness, message_id: &str, message: &str| {
        h.publish_event(
            Some(&crate::test_connection_id(HARNESS_CONNECTION_ID)),
            Event::AgentMessageReceived(tau_proto::AgentMessageReceived {
                delivery_delay: None,
                peer_address: None,
                intended_recipient: None,
                route_request: None,
                peer_review: None,
                message_id: tau_proto::AgentMessageId::parse(message_id).expect("message id"),
                sender_id: crate::parse_agent_id("sender"),
                sender_session_id: None,
                cli_origin: None,
                recipient_id: agent_id.clone(),
                kind: tau_proto::AgentMessageKind::Message,
                watch_provider_status: None,
                watch_work_status: None,
                watch_long_wait: None,
                watch_lifecycle: None,
                sender_notice: None,
                recipient_notice: None,
                message: message.to_owned().into(),
            }),
        );
    };
    publish_message(&mut h, "startup-message", "wait for providers");

    assert!(h.has_ready_message_wake_on_selected_branch(&cid));
    assert!(
        event_log_events(&h)
            .iter()
            .all(|event| !matches!(event, Event::AgentPromptCreated(_)))
    );

    h.extensions.pending_connects = 0;
    h.try_advance_queue();

    assert!(!h.has_ready_message_wake_on_selected_branch(&cid));
    assert!(
        h.runtime_io
            .replayable_harness_notices
            .iter()
            .any(|notice| {
                notice.purpose == tau_proto::NoticePurpose::Alert
                    && notice.message.contains("tau provider list")
            })
    );
    assert!(
        event_log_events(&h)
            .iter()
            .all(|event| !matches!(event, Event::AgentPromptCreated(_)))
    );

    let model_id: ModelId = "openai/gpt-4.1".parse().expect("model id");
    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(model_id, 128_000)],
        })),
    )
    .expect("publish recovery model");
    publish_message(&mut h, "recovery-message", "providers recovered");

    assert!(matches!(
        h.agent_runtime.agent_registry.agents[&cid].turn.turn_state,
        AgentTurnState::AgentThinking { .. }
    ));
    assert!(
        event_log_events(&h)
            .iter()
            .any(|event| matches!(event, Event::AgentPromptCreated(_)))
    );
}

/// `:model <provider>/<model>` is an agent-local selection, not a role switch
/// or role mutation. Future prompts for that loaded agent should resolve to the
/// override while the agent's role stays unchanged.
#[test]
fn ui_agent_model_select_sets_model_override_for_target_agent() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    let role = h.config.selected_role.clone();
    let cid = h.create_durable_user_agent(
        "s1".parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        &role,
    );
    let agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("durable agent id");

    let default_model: ModelId = "test/default".parse().expect("model id");
    let selected_model: ModelId = "test/selected".parse().expect("model id");
    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![
                provider_model(default_model, 128_000),
                provider_model(selected_model.clone(), 128_000),
            ],
        })),
    )
    .expect("handle provider snapshot");

    h.handle_client_event_inner(
        &crate::test_connection_id("ui-client"),
        Event::UiAgentModelSelect(tau_proto::UiAgentModelSelect {
            session_id: "s1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            target_agent_id: Some(crate::parse_agent_id(&agent_id)),
            model: selected_model.clone(),
        }),
    )
    .expect("handle model select");

    let conv = &h.agent_runtime.agent_registry.agents[&cid];
    assert_eq!(conv.identity.role.as_deref(), Some(role.as_str()));
    assert_eq!(conv.identity.model_override.as_ref(), Some(&selected_model));
    assert_eq!(h.model_for_agent_role(conv), Some(selected_model.clone()));

    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .role = None;
    assert_eq!(
        h.model_for_agent_role(&h.agent_runtime.agent_registry.agents[&cid]),
        Some(selected_model)
    );
}

/// Agent effort selection must update only future materialization for the
/// target loaded agent, and reset must restore the current role's effort.
#[test]
fn ui_agent_effort_select_sets_and_resets_loaded_override() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    let role = h.config.selected_role.clone();
    let model: ModelId = "test/effort".parse().expect("model id");
    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(model.clone(), 128_000)],
        })),
    )
    .expect("handle provider snapshot");
    h.config
        .available_roles
        .get_mut(&role)
        .expect("selected role")
        .effort = Some("0.25".parse().expect("role effort"));
    let cid = h.create_durable_user_agent(
        "s1".parse::<tau_proto::SessionId>().expect("session id"),
        &role,
    );
    let agent_id = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .agent_id
        .clone()
        .expect("agent id");
    let already_started =
        h.params_for_agent_model(&h.agent_runtime.agent_registry.agents[&cid], &model);

    h.handle_ui_agent_effort_select(
        &crate::test_connection_id("ui-client"),
        tau_proto::UiAgentEffortSelect {
            session_id: "s1".parse().expect("session id"),
            target_agent_id: Some(agent_id),
            effort: Some("0.75".parse().expect("agent effort")),
        },
    )
    .expect("set effort");
    assert_eq!(
        already_started.effort.requested,
        "0.25".parse().expect("role effort"),
        "parameters already selected for a running prompt remain unchanged"
    );
    assert_eq!(
        h.params_for_agent_model(&h.agent_runtime.agent_registry.agents[&cid], &model)
            .effort
            .requested,
        "0.75".parse().expect("agent effort")
    );
    assert_eq!(
        h.config.available_roles[&role].effort,
        Some("0.25".parse().expect("role effort"))
    );

    h.handle_ui_agent_effort_select(
        &crate::test_connection_id("ui-client"),
        tau_proto::UiAgentEffortSelect {
            session_id: "s1".parse().expect("session id"),
            target_agent_id: h.agent_runtime.agent_registry.agents[&cid]
                .identity
                .agent_id
                .clone(),
            effort: None,
        },
    )
    .expect("reset effort");
    assert_eq!(
        h.params_for_agent_model(&h.agent_runtime.agent_registry.agents[&cid], &model)
            .effort
            .requested,
        "0.25".parse().expect("role effort")
    );
}

/// Creating an agent may include the model override staged by the interactive
/// `:new` + `:model` flow; the harness must apply it before the first prompt is
/// routed so the initial provider request uses the requested model.
#[test]
fn ui_create_agent_applies_initial_model_override() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    let role = h.config.selected_role.clone();
    let default_model: ModelId = "test/default".parse().expect("model id");
    let selected_model: ModelId = "test/selected".parse().expect("model id");
    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![
                provider_model(default_model.clone(), 128_000),
                provider_model(selected_model.clone(), 128_000),
            ],
        })),
    )
    .expect("handle provider snapshot");

    h.handle_ui_create_agent_from(
        &crate::test_connection_id("ui-create-test"),
        tau_proto::UiCreateAgent {
            response_schema: None,
            request_id: "test-create-request".to_owned(),
            literal: false,
            parent_agent: None,
            session_id: "s1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            role,
            model_override: Some(selected_model.clone()),
            effort_override: None,
            metadata: Vec::new(),
            initial_prompt: Some("hello".to_owned()),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("create-model-override-prompt".to_owned()),
            ephemeral: false,
        },
    )
    .expect("create agent");

    let cid = test_user_agent(&h);
    let conv = &h.agent_runtime.agent_registry.agents[&cid];
    assert_eq!(conv.identity.model_override.as_ref(), Some(&selected_model));
    assert_eq!(h.model_for_agent_role(conv), Some(selected_model));
    let created = read_nth_prompt_created(&h, 0);
    assert_eq!(created.model, "test/selected".parse().expect("model id"));
}

/// A create-time effort override must outrank the role for every prompt while
/// the agent is loaded without mutating that role or leaking to another agent.
#[test]
fn ui_create_agent_effort_override_is_loaded_agent_local() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    let role = h.config.selected_role.clone();
    let model: ModelId = "test/effort".parse().expect("model id");
    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(model.clone(), 128_000)],
        })),
    )
    .expect("handle provider snapshot");
    h.config
        .available_roles
        .get_mut(&role)
        .expect("selected role")
        .effort = Some("0.2".parse().expect("role effort"));

    h.handle_ui_create_agent_from(
        &crate::test_connection_id("ui-create-test"),
        tau_proto::UiCreateAgent {
            response_schema: None,
            request_id: "effort-override".to_owned(),
            literal: false,
            parent_agent: None,
            session_id: "s1".parse().expect("session id"),
            role: role.clone(),
            model_override: None,
            effort_override: Some("0.8".parse().expect("agent effort")),
            metadata: Vec::new(),
            initial_prompt: Some("use override".to_owned()),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("effort-override-prompt".to_owned()),
            ephemeral: false,
        },
    )
    .expect("create overridden agent");

    let overridden_cid = test_user_agent(&h);
    let overridden = &h.agent_runtime.agent_registry.agents[&overridden_cid];
    assert_eq!(
        h.params_for_agent_model(overridden, &model)
            .effort
            .requested,
        "0.8".parse().expect("agent effort")
    );
    assert_eq!(
        h.config.available_roles[&role].effort,
        Some("0.2".parse().expect("role effort"))
    );
    assert_eq!(
        read_nth_prompt_created(&h, 0).model_params.effort.requested,
        "0.8".parse().expect("agent effort")
    );

    h.config
        .available_roles
        .get_mut(&role)
        .expect("selected role")
        .effort = Some("0.1".parse().expect("updated role effort"));
    assert_eq!(
        h.params_for_agent_model(overridden, &model)
            .effort
            .requested,
        "0.8".parse().expect("agent effort"),
        "loaded-agent override must continue to outrank later role changes"
    );

    let plain_cid = h.create_durable_user_agent(
        "s1".parse::<tau_proto::SessionId>().expect("session id"),
        &role,
    );
    let plain = &h.agent_runtime.agent_registry.agents[&plain_cid];
    assert_eq!(plain.identity.effort_override, None);
    assert_eq!(
        h.params_for_agent_model(plain, &model).effort.requested,
        "0.1".parse().expect("updated role effort"),
        "override must not leak to another agent"
    );
}

/// Cold replay restores the durable creation role but not the runtime-only
/// effort override.
#[test]
fn ui_create_agent_effort_override_is_not_restored() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let agent_id = {
        let mut h = echo_harness(&state).expect("harness");
        let role = h.config.selected_role.clone();
        h.handle_ui_create_agent_from(
            &crate::test_connection_id("ui-create-test"),
            tau_proto::UiCreateAgent {
                response_schema: None,
                request_id: "effort-restart".to_owned(),
                literal: false,
                parent_agent: None,
                session_id: "s1".parse().expect("session id"),
                role,
                model_override: None,
                effort_override: Some("0.8".parse().expect("agent effort")),
                metadata: Vec::new(),
                initial_prompt: None,
                message_class: tau_proto::PromptMessageClass::User,
                originator: tau_proto::PromptOriginator::User,
                ctx_id: None,
                ephemeral: false,
            },
        )
        .expect("create agent");
        let cid = test_user_agent(&h);
        let agent_id = h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .agent_id
            .clone()
            .expect("agent id");
        assert_eq!(
            h.agent_runtime.agent_registry.agents[&cid]
                .identity
                .effort_override,
            Some("0.8".parse().expect("agent effort"))
        );
        h.shutdown().expect("shutdown");
        agent_id
    };

    let h = echo_harness_with_start_reason("s1", &state, tau_proto::SessionStartReason::Resume)
        .expect("resume harness");
    let cid = h
        .agent_runtime
        .agent_registry
        .agent_routes
        .get(agent_id.as_str())
        .expect("restored route");
    let restored = &h.agent_runtime.agent_registry.agents[cid];
    assert_eq!(restored.identity.effort_override, None);
}

/// A model staged by `:new` + `:model` must survive the supported cold-provider
/// path where the first prompt queues before any provider has published models.
#[test]
fn ui_create_agent_preserves_model_override_until_cold_provider_models_arrive() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    h.provider_runtime.model_routes.clear();
    h.provider_runtime.model_info.clear();
    h.provider_runtime.available_models.clear();
    h.config.selected_model = None;
    h.extensions.pending_connects = 1;
    let role = h.config.selected_role.clone();
    let selected_model: ModelId = "test/cold-selected".parse().expect("model id");

    h.handle_ui_create_agent_from(
        &crate::test_connection_id("ui-create-test"),
        tau_proto::UiCreateAgent {
            response_schema: None,
            request_id: "test-create-request".to_owned(),
            literal: false,
            parent_agent: None,
            session_id: "s1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            role,
            model_override: Some(selected_model.clone()),
            effort_override: None,
            metadata: Vec::new(),
            initial_prompt: Some("hello cold".to_owned()),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("create-cold-model-prompt".to_owned()),
            ephemeral: false,
        },
    )
    .expect("create queued agent");

    let cid = test_user_agent(&h);
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .model_override
            .as_ref(),
        Some(&selected_model)
    );
    assert!(
        event_log_events(&h)
            .iter()
            .any(|event| matches!(event, Event::AgentPromptQueued(_)))
    );
    assert!(
        !event_log_events(&h)
            .iter()
            .any(|event| matches!(event, Event::AgentPromptCreated(_)))
    );

    h.extensions.pending_connects = 0;
    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(selected_model.clone(), 128_000)],
        })),
    )
    .expect("handle provider snapshot");

    let created = read_nth_prompt_created(&h, 0);
    assert_eq!(created.model, selected_model);
}

/// Initial `:skill` expansion is deferred until dispatch and uses the target
/// agent's frozen discovery snapshot rather than the mutable session baseline.
#[test]
fn ui_create_agent_expands_initial_skill_from_frozen_agent_snapshot() {
    let td = TempDir::new().expect("tempdir");
    let baseline_path = td.path().join("baseline.md");
    let frozen_path = td.path().join("frozen.md");
    std::fs::write(
        &baseline_path,
        "---\nname: same\ndescription: baseline\n---\nBASELINE BODY\n",
    )
    .expect("baseline skill");
    std::fs::write(
        &frozen_path,
        "---\nname: same\ndescription: frozen\n---\nFROZEN BODY\n",
    )
    .expect("frozen skill");
    let make_skill =
        |path: std::path::PathBuf, description: &str| crate::discovery::DiscoveredSkill {
            scope: tau_proto::DiscoveryScope::Other,
            visibility: Default::default(),
            source_id: crate::test_connection_id("test-source"),
            description: description.to_owned(),
            source: path_crate_discovery::DiscoveredSkillSource::local_fixture(path),
            add_to_prompt: true,
            user_invocable: true,
            disable_model_invocation: false,
            argument_hint: None,
            modified: None,
        };

    let mut h = echo_harness(td.path()).expect("harness");
    h.prompt_coordination.context_discovery.skills.insert(
        tau_proto::SkillName::new("same"),
        make_skill(baseline_path, "baseline"),
    );
    h.extensions.resolving_initial_collisions = true;
    h.handle_ui_create_agent_from(
        &crate::test_connection_id("ui-create-test"),
        tau_proto::UiCreateAgent {
            response_schema: None,
            request_id: "test-create-request".to_owned(),
            literal: false,
            parent_agent: None,
            session_id: "s1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            role: h.config.selected_role.clone(),
            model_override: None,
            effort_override: None,
            metadata: Vec::new(),
            initial_prompt: Some(":skill same args".to_owned()),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: Some("initial-skill".to_owned()),
            ephemeral: false,
        },
    )
    .expect("create queued agent");

    let cid = test_user_agent(&h);
    let agent_id = crate::parse_agent_id(
        h.agent_runtime.agent_registry.agents[&cid]
            .identity
            .agent_id
            .as_deref()
            .expect("agent id"),
    );
    let frozen = h
        .prompt_coordination
        .context_discovery
        .frozen_agents
        .get_mut(&agent_id)
        .expect("frozen discovery");
    frozen.skills.insert(
        tau_proto::SkillName::new("same"),
        make_skill(frozen_path, "frozen"),
    );

    // A subsequent delayed UI invocation expands eagerly but Esc must
    // return its exact input, not the frozen body or trusted spans.
    let invocation = ":skill same   雪 --flag";
    h.handle_authenticated_ui_prompt_submitted(
        crate::harness::harness_connection_id(),
        tau_proto::UiPromptSubmitted {
            response_schema: None,
            delivery_delay: Some(tau_proto::UiPromptDelivery::Delay(Duration::MAX)),
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: agent_id.clone(),
            text: invocation.into(),
            literal: false,
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
    )
    .expect("queue skill");
    assert!(event_log_events(&h).iter().any(|event| matches!(event,
        Event::AgentPromptQueued(row) if row.text.contains("FROZEN BODY")
    )));
    h.handle_recall_queued_prompt(&tau_proto::UiRecallQueuedPrompt {
        session_id: h.session_runtime.current_session_id.clone(),
        target_agent_id: Some(agent_id.clone()),
        recall_intent: None,
    });
    assert!(event_log_events(&h).iter().any(|event| matches!(event,
        Event::AgentPromptRecalled(row) if row.text == invocation
    )));
    h.extensions.resolving_initial_collisions = false;
    h.try_advance_queue();

    let submitted = event_log_events(&h)
        .into_iter()
        .find_map(|event| match event {
            Event::AgentPromptSubmitted(prompt)
                if prompt.ctx_id.as_deref() == Some("initial-skill") =>
            {
                Some(prompt)
            }
            _ => None,
        })
        .expect("submitted expanded prompt");
    assert!(
        submitted.text.contains("FROZEN BODY"),
        "submitted text: {}",
        submitted.text
    );
    assert!(!submitted.text.contains("BASELINE BODY"));
    assert_eq!(
        submitted.submission_source,
        tau_proto::PromptSubmissionSource::HumanUi
    );
}

/// If a model override disappears from provider routing, the harness must not
/// emit future prompts to that unrouteable model. It should fall back to normal
/// role-based resolution instead.
#[test]
fn unavailable_agent_model_override_falls_back_to_role_model() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    let role = h.config.selected_role.clone();
    let cid = h.create_durable_user_agent(
        "s1".parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        &role,
    );
    let role_model: ModelId = "test/role-model".parse().expect("model id");
    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(role_model.clone(), 128_000)],
        })),
    )
    .expect("handle provider snapshot");

    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .model_override = Some("test/missing".parse().expect("model id"));

    assert_eq!(
        h.model_for_agent_role(&h.agent_runtime.agent_registry.agents[&cid]),
        Some(role_model)
    );
}

/// A target-less `:model` request is only safe when the session has exactly one
/// loaded user agent. With multiple user agents the UI must send an explicit
/// target so the harness does not depend on `HashMap` iteration order.
#[test]
fn targetless_agent_model_select_rejects_ambiguous_user_agents() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    let role = h.config.selected_role.clone();
    let first = h.create_durable_user_agent(
        "s1".parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        &role,
    );
    let second = h.create_durable_user_agent(
        "s1".parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        &role,
    );
    let selected_model: ModelId = "test/selected".parse().expect("model id");
    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(selected_model.clone(), 128_000)],
        })),
    )
    .expect("handle provider snapshot");

    h.handle_client_event_inner(
        &crate::test_connection_id("ui-client"),
        Event::UiAgentModelSelect(tau_proto::UiAgentModelSelect {
            session_id: "s1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            target_agent_id: None,
            model: selected_model,
        }),
    )
    .expect("handle model select");

    assert!(
        h.agent_runtime.agent_registry.agents[&first]
            .identity
            .model_override
            .is_none()
    );
    assert!(
        h.agent_runtime.agent_registry.agents[&second]
            .identity
            .model_override
            .is_none()
    );
}

/// A role with an explicit model that no provider advertised is a terminal
/// configuration problem after provider metadata exists. The harness must not
/// leave the first prompt in `pending_prompts` forever just because the
/// selected model is `None`; it should attempt dispatch, surface the existing
/// no-model diagnostic, and return the agent to idle.
#[test]
fn unavailable_explicit_role_model_does_not_stall_queued_prompt() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    h.extensions.pending_connects = 1;
    assert!(h.provider_runtime.model_info.is_empty());
    assert!(h.config.selected_model.is_none());

    let missing_model: ModelId = "missing/provider-model".parse().expect("model id");
    h.config.available_roles.insert(
        "assistant".to_owned(),
        tau_config::settings::AgentRole {
            model: Some(missing_model),
            ..Default::default()
        },
    );
    h.config.selected_role = "assistant".to_owned();

    assert_eq!(
        h.submit_user_prompt(
            "s1".parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            "hello".to_owned()
        )
        .expect("submit prompt"),
        PromptSubmission::Queued,
    );
    assert_eq!(
        h.agent_runtime.agent_registry.agents[&test_user_agent(&h)]
            .dispatch
            .pending_prompts
            .len(),
        1
    );

    h.extensions.pending_connects = 0;
    let available_model: ModelId = "openai/available".parse().expect("model id");
    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(available_model, 128_000)],
        })),
    )
    .expect("handle provider snapshot");

    let conv = &h.agent_runtime.agent_registry.agents[&test_user_agent(&h)];
    assert!(conv.dispatch.pending_prompts.is_empty());
    assert!(matches!(conv.turn.turn_state, AgentTurnState::Idle));
    assert!(
        find_info(&h, "role `assistant` has no available model").is_some(),
        "missing model should be visible instead of silently wedging"
    );
}

/// Provider aliases survive role configuration and runtime edits, while model
/// suffix aliases remain startup-only and provider publications stay concrete.
#[test]
fn provider_alias_routes_canonically_and_runtime_model_suffix_stays_literal() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("create config");
    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"
aliases:
  providers:
    subscription: canonical
  models:
    current: published
agents:
  model: subscription/current
"#,
    )
    .expect("write aliased role config");
    let dirs = path_tau_config_settings::TauDirs {
        config_dir: Some(config_dir),
        state_dir: Some(state_dir.clone()),
    };
    let mut h = echo_harness_with_dirs("s1", state_dir, dirs).expect("start aliased harness");
    let role = h.config.selected_role.clone();
    let canonical: ModelId = "canonical/published".parse().expect("canonical model");
    assert_eq!(
        h.config.available_roles[&role].model.as_ref(),
        Some(&ModelId::from("subscription/published"))
    );

    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(canonical.clone(), 128_000)],
        })),
    )
    .expect("publish only canonical target");
    assert_eq!(h.config.selected_model.as_ref(), Some(&canonical));
    h.publish_current_model_state();
    let mut sequence = path_crate_event_log::EventLogSeq::new(0);
    let mut published = Vec::new();
    while let Some(entry) = h.runtime_io.event_log.get_next_from(sequence) {
        sequence = entry.seq.next();
        if let Event::HarnessRoleSelected(selected) = entry.event {
            published.push(selected.model);
        }
    }
    assert!(published.iter().flatten().all(|model| model == &canonical));

    let literal_runtime: ModelId = "subscription/current"
        .parse()
        .expect("literal runtime model");
    h.handle_ui_role_update(
        crate::harness::harness_connection_id(),
        tau_proto::UiRoleUpdate {
            role: role.clone(),
            action: tau_proto::UiRoleUpdateAction::SetModel {
                model: Some(literal_runtime.clone()),
            },
        },
    )
    .expect("apply literal runtime role edit");
    assert_eq!(
        h.config.available_roles[&role].model.as_ref(),
        Some(&literal_runtime)
    );
    assert!(h.config.selected_model.is_none());
    let error = h
        .submit_user_prompt(
            "s1".parse::<tau_proto::SessionId>().expect("session id"),
            "hello".to_owned(),
        )
        .expect_err("unavailable alias destination rejects new-context admission");
    assert!(
        error.to_string().contains("canonical/current"),
        "runtime model suffix aliases remain startup-only"
    );
    h.handle_ui_role_update(
        crate::harness::harness_connection_id(),
        tau_proto::UiRoleUpdate {
            role: role.clone(),
            action: tau_proto::UiRoleUpdateAction::SetModel {
                model: Some("subscription/published".into()),
            },
        },
    )
    .expect("accept runtime provider alias");
    assert_eq!(h.config.selected_model.as_ref(), Some(&canonical));
}

/// Provider metadata must replace config compat data once a provider-owned
/// model is selected, otherwise the UI loses context-window and knob choices.
#[test]
fn provider_model_metadata_drives_selection_state() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");

    let model_id: ModelId = "openai/gpt-4.1".parse().expect("model id");
    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![provider_model(model_id.clone(), 123_456)],
        })),
    )
    .expect("handle provider snapshot");

    assert_eq!(h.config.selected_role, "engineer-junior");
    assert_eq!(h.config.selected_model.as_ref(), Some(&model_id));
    assert_eq!(
        h.selected_model_params().effort,
        tau_proto::ReasoningSelection {
            requested: tau_proto::ReasoningIntent::Intensity(
                tau_proto::ReasoningIntensity::from_millionths(250_000),
            ),
            effective: tau_proto::EffectiveReasoningEffort::Native(NativeReasoningEffort::High,),
        }
    );
    assert_eq!(h.selected_model_params().verbosity, Verbosity::Low);
    assert_eq!(
        h.selected_model_params().thinking_summary,
        ThinkingSummary::Auto
    );

    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    let mut selected = None;
    while let Some(entry) = h.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        if let Event::HarnessRoleSelected(event) = entry.event
            && event.model.as_ref() == Some(&model_id)
        {
            selected = Some(event);
        }
    }
    let selected = selected.expect("model selection event");
    assert_eq!(selected.context_window, Some(123_456));

    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![ProviderModelInfo {
                id: model_id.clone(),
                display_name: None,
                tags: Vec::new(),
                hosted_tool_capabilities: Vec::new(),
                supported_tool_types: vec![tau_proto::ToolType::Function],
                input_modalities: Vec::new(),
                tool_result_modalities: Vec::new(),
                supports_parallel_tool_calls: true,
                default_affinity: 0,
                context_window: tau_proto::TokenCount::new(654_321),
                max_input_tokens: None,
                max_output_tokens: None,
                efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
                    NativeReasoningEffort::None,
                ]),
                verbosities: vec![Verbosity::High],
                thinking_summaries: vec![ThinkingSummary::Off],
                supports_compaction: false,
                supports_standalone_compaction: false,
                standalone_compaction_generation_negative: false,
                standalone_compaction_threshold: None,
                cache_policy: None,
                est_uncached_input_cost_1m_usd: Default::default(),
                est_cached_input_cost_1m_usd: Default::default(),
                est_cache_write_input_cost_1m_usd: Default::default(),
                est_output_cost_1m_usd: Default::default(),
                est_cache_storage_cost_1m_token_hour_usd: None,
            }],
        })),
    )
    .expect("refresh provider metadata");

    assert_eq!(
        h.selected_model_params().effort,
        tau_proto::ReasoningSelection {
            requested: tau_proto::ReasoningIntent::Intensity(
                tau_proto::ReasoningIntensity::from_millionths(250_000),
            ),
            effective: tau_proto::EffectiveReasoningEffort::Native(NativeReasoningEffort::None,),
        }
    );
    assert_eq!(h.selected_model_params().verbosity, Verbosity::High);
    assert_eq!(
        h.selected_model_params().thinking_summary,
        ThinkingSummary::Off
    );

    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    let mut selected = None;
    while let Some(entry) = h.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        if let Event::HarnessRoleSelected(event) = entry.event
            && event.model.as_ref() == Some(&model_id)
        {
            selected = Some(event);
        }
    }
    let selected = selected.expect("refreshed model selection event");
    assert_eq!(selected.context_window, Some(654_321));
}

/// Omitted tool metadata must remain non-parallel through the harness-authored
/// canonical update rather than regaining legacy parallel guidance.
#[test]
fn omitted_tool_capabilities_canonicalize_to_non_parallel() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    clear_startup_echo_models(&mut h);
    connect_provider_source(&mut h, "provider-ext");
    let model: ProviderModelInfo = serde_json::from_value(serde_json::json!({
        "id": "local/no-tools",
        "context_window": 4096,
        "verbosities": [],
        "thinking_summaries": [],
        "supports_compaction": false,
        "supports_standalone_compaction": false
    }))
    .expect("omitted tool metadata");

    h.handle_extension_event(
        "provider-ext",
        TestProtocolItem::Event(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: vec![model],
        })),
    )
    .expect("canonical model update");

    let canonical = h
        .provider_runtime
        .model_info
        .get(&"local/no-tools".parse().expect("model id"))
        .expect("canonical model");
    assert!(canonical.supported_tool_types.is_empty());
    assert!(!canonical.supports_parallel_tool_calls);
}

/// Selected role params come from the role, then clamp against provider-owned
/// metadata for the resolved model. This keeps runtime selection role-centric
/// while still respecting each provider's supported knob levels.
#[test]
fn selected_role_params_are_clamped_by_provider_metadata() {
    let openai: ModelId = "openai/gpt-4.1".parse().expect("model id");
    let local: ModelId = "local/llama".parse().expect("model id");
    let provider_models = provider_models([
        ProviderModelInfo {
            id: openai.clone(),
            display_name: None,
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            supports_parallel_tool_calls: true,
            default_affinity: 0,
            context_window: tau_proto::TokenCount::new(128_000),
            max_input_tokens: None,
            max_output_tokens: None,
            efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
                NativeReasoningEffort::None,
                NativeReasoningEffort::High,
            ]),
            verbosities: vec![Verbosity::Medium],
            thinking_summaries: vec![ThinkingSummary::Off],
            supports_compaction: false,
            supports_standalone_compaction: false,
            standalone_compaction_generation_negative: false,
            standalone_compaction_threshold: None,
            cache_policy: None,
            est_uncached_input_cost_1m_usd: Default::default(),
            est_cached_input_cost_1m_usd: Default::default(),
            est_cache_write_input_cost_1m_usd: Default::default(),
            est_output_cost_1m_usd: Default::default(),
            est_cache_storage_cost_1m_token_hour_usd: None,
        },
        ProviderModelInfo {
            id: local.clone(),
            display_name: None,
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            supports_parallel_tool_calls: true,
            default_affinity: 0,
            context_window: tau_proto::TokenCount::new(8_192),
            max_input_tokens: None,
            max_output_tokens: None,
            efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
                NativeReasoningEffort::None,
            ]),
            verbosities: vec![Verbosity::Medium],
            thinking_summaries: vec![ThinkingSummary::Off],
            supports_compaction: false,
            supports_standalone_compaction: false,
            standalone_compaction_generation_negative: false,
            standalone_compaction_threshold: None,
            cache_policy: None,
            est_uncached_input_cost_1m_usd: Default::default(),
            est_cached_input_cost_1m_usd: Default::default(),
            est_cache_write_input_cost_1m_usd: Default::default(),
            est_output_cost_1m_usd: Default::default(),
            est_cache_storage_cost_1m_token_hour_usd: None,
        },
    ]);

    let mut roles = path_std_collections::HashMap::new();
    let mut openai_role = tau_config::settings::AgentRole {
        model: Some(openai.clone()),
        effort: Some(NativeReasoningEffort::High.into()),
        ..Default::default()
    };
    roles.insert("openai".to_owned(), openai_role.clone());
    openai_role.model = Some(local.clone());
    roles.insert("local".to_owned(), openai_role);

    assert_eq!(
        selected_params_for_role(&provider_models, &roles, "openai", &openai).effort,
        tau_proto::ReasoningSelection::native(NativeReasoningEffort::High),
    );
    assert_eq!(
        selected_params_for_role(&provider_models, &roles, "local", &local).effort,
        tau_proto::ReasoningSelection {
            requested: tau_proto::ReasoningIntent::Intensity(
                tau_proto::ReasoningIntensity::from_millionths(750_000)
            ),
            effective: tau_proto::EffectiveReasoningEffort::Native(NativeReasoningEffort::None),
        },
    );
}

/// Stale harness state is ignored now that role edits are runtime-only.
/// Startup should use `harness.yaml` as the only role source.
#[test]
fn load_roles_ignores_stale_harness_state() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir.clone()),
        state_dir: Some(state_dir.clone()),
    };

    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"{
            agents: {
                role_groups: {
                engineer: {
                    roles: {
                        engineer: { order: -100, model: "openai/gpt-4.1", effort: 0.75, verbosity: "medium" },
                    },
                },
            },
            },
        }"#,
    )
    .expect("write harness config");
    std::fs::write(
        state_dir.join("harness.json"),
        r#"{
            "role_overrides": {
                "engineer": { "model": "openai/gpt-4.1-mini", "effort": 0.25, "verbosity": "high" }
            }
        }"#,
    )
    .expect("write stale state");

    let harness_settings =
        tau_config::settings::load_harness_settings_in(&dirs).expect("load harness settings");
    let LoadedRoles {
        roles,
        role_overrides,
        selected_role,
        role_groups: _role_groups,
        missing_default_role: _missing_default_role,
    } = load_roles(&harness_settings);
    assert!(role_overrides.is_empty());
    assert_eq!(selected_role, "engineer");
    let role = roles.get("engineer").expect("engineer role");
    assert_eq!(
        role.model.as_ref().map(ToString::to_string).as_deref(),
        Some("openai/gpt-4.1")
    );
    assert_eq!(role.effort, Some(NativeReasoningEffort::High.into()));
    assert_eq!(role.verbosity, Some(Verbosity::Medium));
}

/// Roles without an explicit effort preserve provider-default intent rather
/// than inventing a native middle level.
#[test]
fn role_without_effort_picks_middle_provider_effort() {
    let openai: ModelId = "openai/gpt-4.1".parse().expect("model id");
    let local: ModelId = "local/llama".parse().expect("model id");
    let provider_models = provider_models([
        ProviderModelInfo {
            id: openai.clone(),
            display_name: None,
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            supports_parallel_tool_calls: true,
            default_affinity: 0,
            context_window: tau_proto::TokenCount::new(128_000),
            max_input_tokens: None,
            max_output_tokens: None,
            efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
                NativeReasoningEffort::None,
                NativeReasoningEffort::Minimal,
                NativeReasoningEffort::Low,
                NativeReasoningEffort::Medium,
                NativeReasoningEffort::High,
            ]),
            verbosities: vec![Verbosity::Medium],
            thinking_summaries: vec![ThinkingSummary::Off],
            supports_compaction: false,
            supports_standalone_compaction: false,
            standalone_compaction_generation_negative: false,
            standalone_compaction_threshold: None,
            cache_policy: None,
            est_uncached_input_cost_1m_usd: Default::default(),
            est_cached_input_cost_1m_usd: Default::default(),
            est_cache_write_input_cost_1m_usd: Default::default(),
            est_output_cost_1m_usd: Default::default(),
            est_cache_storage_cost_1m_token_hour_usd: None,
        },
        ProviderModelInfo {
            id: local.clone(),
            display_name: None,
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            supports_parallel_tool_calls: true,
            default_affinity: 0,
            context_window: tau_proto::TokenCount::new(8_192),
            max_input_tokens: None,
            max_output_tokens: None,
            efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
                NativeReasoningEffort::None,
            ]),
            verbosities: vec![Verbosity::Medium],
            thinking_summaries: vec![ThinkingSummary::Off],
            supports_compaction: false,
            supports_standalone_compaction: false,
            standalone_compaction_generation_negative: false,
            standalone_compaction_threshold: None,
            cache_policy: None,
            est_uncached_input_cost_1m_usd: Default::default(),
            est_cached_input_cost_1m_usd: Default::default(),
            est_cache_write_input_cost_1m_usd: Default::default(),
            est_output_cost_1m_usd: Default::default(),
            est_cache_storage_cost_1m_token_hour_usd: None,
        },
    ]);
    let roles = path_std_collections::HashMap::from([(
        "engineer".to_owned(),
        path_tau_config_settings::AgentRole::default(),
    )]);

    assert_eq!(
        selected_params_for_role(&provider_models, &roles, "engineer", &openai).effort,
        tau_proto::ReasoningSelection::default(),
    );
    assert_eq!(
        selected_params_for_role(&provider_models, &roles, "engineer", &local).effort,
        tau_proto::ReasoningSelection::default(),
    );
}

/// A stale saved `default` role is not migrated. Runtime models are
/// provider-owned, so startup keeps the `engineer` role and waits for a
/// provider snapshot before selecting a model.
#[test]
fn load_roles_falls_back_to_engineer_role_while_models_are_provider_owned() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir.clone()),
        state_dir: Some(state_dir.clone()),
    };

    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"{
            agents: {
                role_groups: {
                engineer: {
                    roles: {
                        engineer: { order: -100, model: "local/engineer" },
                    },
                },
                manager: {
                    roles: {
                        manager: { model: "local/deep" },
                    },
                },
            },
            },
        }"#,
    )
    .expect("write harness config");
    std::fs::write(
        state_dir.join("harness.json"),
        r#"{
            "role_overrides": {
                "default": { "model": "local/deep" }
            }
        }"#,
    )
    .expect("write state");

    let harness_settings =
        tau_config::settings::load_harness_settings_in(&dirs).expect("load harness settings");
    let LoadedRoles {
        roles,
        role_overrides,
        selected_role,
        role_groups: _role_groups,
        missing_default_role: _missing_default_role,
    } = load_roles(&harness_settings);
    assert!(!role_overrides.contains_key("default"));
    assert!(!roles.contains_key("default"));
    assert_eq!(selected_role, "engineer");

    let available = ["local/deep".into(), "local/engineer".into()];
    let provider_models = provider_models(
        available
            .iter()
            .cloned()
            .map(|model| provider_model(model, 8_192)),
    );
    assert_eq!(
        select_model_for_role(
            &Default::default(),
            &provider_models,
            &roles,
            &selected_role
        )
        .as_ref()
        .map(ToString::to_string)
        .as_deref(),
        Some("local/engineer")
    );
}

/// A non-engineer role without model or effort uses the first available model,
/// inherits the built-in agent effort, and does not inherit engineer's
/// model-specific settings.
#[test]
fn role_missing_model_uses_model_defaults_and_effort_inherits_agent_default() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir.clone()),
        state_dir: Some(state_dir.clone()),
    };

    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"{
            agents: {
                role_groups: {
                engineer: {
                    roles: {
                        engineer: { model: "local/engineer", effort: 0.75 },
                        plain: { order: -100 },
                    },
                },
            },
            },
        }"#,
    )
    .expect("write harness config");
    let harness_settings =
        tau_config::settings::load_harness_settings_in(&dirs).expect("load harness settings");
    let LoadedRoles {
        roles,
        role_overrides: _role_overrides,
        selected_role,
        role_groups: _role_groups,
        missing_default_role: _missing_default_role,
    } = load_roles(&harness_settings);
    let available = ["local/aaa".into(), "local/engineer".into()];
    let available_provider_models = provider_models(
        available
            .iter()
            .cloned()
            .map(|model| provider_model(model, 8_192)),
    );
    let selected = select_model_for_role(
        &Default::default(),
        &available_provider_models,
        &roles,
        &selected_role,
    )
    .expect("selected model");
    assert_eq!(selected_role, "plain");
    assert_eq!(selected.to_string(), "local/aaa");

    let provider_models = provider_models([ProviderModelInfo {
        id: selected.clone(),
        display_name: None,
        tags: Vec::new(),
        hosted_tool_capabilities: Vec::new(),
        supported_tool_types: vec![tau_proto::ToolType::Function],
        input_modalities: Vec::new(),
        tool_result_modalities: Vec::new(),
        supports_parallel_tool_calls: true,
        default_affinity: 0,
        context_window: tau_proto::TokenCount::new(8_192),
        max_input_tokens: None,
        max_output_tokens: None,
        efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
            NativeReasoningEffort::None,
            NativeReasoningEffort::Low,
            NativeReasoningEffort::High,
        ]),
        verbosities: vec![Verbosity::Medium],
        thinking_summaries: vec![ThinkingSummary::Off],
        supports_compaction: false,
        supports_standalone_compaction: false,
        standalone_compaction_generation_negative: false,
        standalone_compaction_threshold: None,
        cache_policy: None,
        est_uncached_input_cost_1m_usd: Default::default(),
        est_cached_input_cost_1m_usd: Default::default(),
        est_cache_write_input_cost_1m_usd: Default::default(),
        est_output_cost_1m_usd: Default::default(),
        est_cache_storage_cost_1m_token_hour_usd: None,
    }]);
    let params = selected_params_for_role(&provider_models, &roles, "plain", &selected);
    assert_eq!(
        params.effort,
        tau_proto::ReasoningSelection {
            requested: tau_proto::ReasoningIntent::Intensity(
                tau_proto::ReasoningIntensity::from_millionths(500_000),
            ),
            effective: tau_proto::EffectiveReasoningEffort::Native(NativeReasoningEffort::Low),
        }
    );
}

/// Roles without an explicit verbosity default to low when the provider
/// supports the knob, keeping replies concise unless the user opts into more
/// detail. Providers without verbosity support publish a single fixed level.
#[test]
fn role_without_verbosity_picks_low_when_supported() {
    let openai: ModelId = "openai/gpt-5".parse().expect("model id");
    let local: ModelId = "local/llama".parse().expect("model id");
    let provider_models = provider_models([
        ProviderModelInfo {
            id: openai.clone(),
            display_name: None,
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            supports_parallel_tool_calls: true,
            default_affinity: 0,
            context_window: tau_proto::TokenCount::new(128_000),
            max_input_tokens: None,
            max_output_tokens: None,
            efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
                NativeReasoningEffort::None,
            ]),
            verbosities: vec![Verbosity::Low, Verbosity::Medium, Verbosity::High],
            thinking_summaries: vec![ThinkingSummary::Off],
            supports_compaction: false,
            supports_standalone_compaction: false,
            standalone_compaction_generation_negative: false,
            standalone_compaction_threshold: None,
            cache_policy: None,
            est_uncached_input_cost_1m_usd: Default::default(),
            est_cached_input_cost_1m_usd: Default::default(),
            est_cache_write_input_cost_1m_usd: Default::default(),
            est_output_cost_1m_usd: Default::default(),
            est_cache_storage_cost_1m_token_hour_usd: None,
        },
        ProviderModelInfo {
            id: local.clone(),
            display_name: None,
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            supports_parallel_tool_calls: true,
            default_affinity: 0,
            context_window: tau_proto::TokenCount::new(8_192),
            max_input_tokens: None,
            max_output_tokens: None,
            efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
                NativeReasoningEffort::None,
            ]),
            verbosities: vec![Verbosity::Medium],
            thinking_summaries: vec![ThinkingSummary::Off],
            supports_compaction: false,
            supports_standalone_compaction: false,
            standalone_compaction_generation_negative: false,
            standalone_compaction_threshold: None,
            cache_policy: None,
            est_uncached_input_cost_1m_usd: Default::default(),
            est_cached_input_cost_1m_usd: Default::default(),
            est_cache_write_input_cost_1m_usd: Default::default(),
            est_output_cost_1m_usd: Default::default(),
            est_cache_storage_cost_1m_token_hour_usd: None,
        },
    ]);
    let roles = path_std_collections::HashMap::from([(
        "engineer".to_owned(),
        path_tau_config_settings::AgentRole::default(),
    )]);

    assert_eq!(
        selected_params_for_role(&provider_models, &roles, "engineer", &openai).verbosity,
        Verbosity::Low,
    );
    assert_eq!(
        selected_params_for_role(&provider_models, &roles, "engineer", &local).verbosity,
        Verbosity::Medium,
    );
}

/// A malformed `harness.yaml` must reject startup with source context instead
/// of constructing a fallback harness whose extensions or roles differ.
#[test]
fn borked_harness_yaml_rejects_startup_with_context() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir.clone()),
        state_dir: Some(state_dir.clone()),
    };

    std::fs::write(
        config_dir.join("harness.yaml"),
        "{ extensions: { foo: { command: [ \"echo\" ",
    )
    .expect("write borked harness");

    let error = match echo_harness_with_dirs("s1", state_dir, dirs) {
        Ok(_) => panic!("malformed harness settings must reject startup"),
        Err(error) => error,
    };
    let message = error.to_string();
    assert!(
        message.contains("harness.yaml") && message.contains("failed to parse"),
        "error should identify the malformed source, got: {message}"
    );
}

/// Ensures a running harness keeps its accepted role and model baselines after
/// the source becomes invalid, including role reset, live publication, and
/// late-subscriber catch-up paths.
#[test]
fn runtime_role_and_model_baselines_use_accepted_startup_snapshot() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let config_path = config_dir.join("harness.yaml");
    std::fs::write(
        &config_path,
        "agents:\n  effort: 0.25\n  service_tier: flex\n",
    )
    .expect("write valid config");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir),
        state_dir: Some(state_dir.clone()),
    };
    let mut h = echo_harness_with_dirs("s1", state_dir, dirs).expect("start harness");
    h.config.selected_role = "engineer".to_owned();
    let role = h.config.selected_role.clone();
    std::fs::write(&config_path, "agents: [malformed\n").expect("invalidate source after startup");

    h.handle_ui_role_update(
        crate::harness::harness_connection_id(),
        tau_proto::UiRoleUpdate {
            role: role.clone(),
            action: tau_proto::UiRoleUpdateAction::SetEffort {
                effort: Some(NativeReasoningEffort::High.into()),
            },
        },
    )
    .expect("apply runtime role override");
    h.handle_ui_role_update(
        crate::harness::harness_connection_id(),
        tau_proto::UiRoleUpdate {
            role: role.clone(),
            action: tau_proto::UiRoleUpdateAction::Delete,
        },
    )
    .expect("reset role to accepted startup baseline");
    assert_eq!(
        h.config.available_roles[&role].effort,
        Some(NativeReasoningEffort::Low.into())
    );

    h.publish_current_model_state();
    let mut sequence = path_crate_event_log::EventLogSeq::new(0);
    let mut live = None;
    while let Some(entry) = h.runtime_io.event_log.get_next_from(sequence) {
        sequence = entry.seq.next();
        if let Event::HarnessRoleSelected(selected) = entry.event {
            live = Some(selected);
        }
    }
    let live = live.expect("live selected-role publication");
    assert_eq!(
        live.baseline_params
            .as_ref()
            .and_then(|params| params.service_tier),
        Some(tau_proto::ServiceTier::Flex)
    );

    let sink = connect_test_client(&mut h, "snapshot-catch-up", tau_proto::ClientKind::Ui);
    h.handle_client_event(
        "snapshot-catch-up",
        TestProtocolItem::Message(TestMessage::Subscribe(Subscribe {
            historical_selectors: vec![EventSelector::Exact(
                tau_proto::EventName::HARNESS_ROLE_SELECTED,
            )],
            live_selectors: Vec::new(),
        })),
    )
    .expect("subscribe for selected-role catch-up");
    let replay_baseline = sink
        .lock()
        .expect("sink")
        .iter()
        .filter_map(|routed| match &routed.frame {
            HarnessOutputMessage::Deliver(delivery) if delivery.replay => match &*delivery.event {
                Event::HarnessRoleSelected(selected) => selected
                    .baseline_params
                    .as_ref()
                    .and_then(|params| params.service_tier),
                _ => None,
            },
            _ => None,
        })
        .next_back()
        .expect("catch-up selected-role publication");
    assert_eq!(replay_baseline, tau_proto::ServiceTier::Flex);
    h.shutdown().expect("shutdown");
}

/// Authenticated UI clients cannot bypass the nominal absolute effort range;
/// only the explicit relative action may retain out-of-range requested intent.
#[test]
fn runtime_role_update_rejects_out_of_range_absolute_effort() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("harness");
    let role = h.config.selected_role.clone();
    let before = h.config.available_roles[&role].effort;

    for millionths in [-1, 1_000_001, 2_000_000] {
        h.handle_ui_role_update(
            crate::harness::harness_connection_id(),
            tau_proto::UiRoleUpdate {
                role: role.clone(),
                action: tau_proto::UiRoleUpdateAction::SetEffort {
                    effort: Some(tau_proto::ReasoningIntent::Intensity(
                        tau_proto::ReasoningIntensity::from_millionths(millionths),
                    )),
                },
            },
        )
        .expect("reject invalid absolute effort");
        assert_eq!(h.config.available_roles[&role].effort, before);
        assert!(!h.config.role_overrides.contains_key(&role));
    }
}

/// Disabling every role is a configuration error: startup must fail clearly
/// instead of selecting the built-in fallback role name even though it was
/// filtered out.
#[test]
fn harness_startup_errors_when_no_roles_are_enabled() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir.clone()),
        state_dir: Some(state_dir.clone()),
    };

    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"{
            agents: {
                role_groups: {
                engineer: {
                    roles: {
                        "engineer": { enable: false },
                        "engineer-junior": { enable: false },
                        "engineer-senior": { enable: false },
                    },
                },
                },
            },
        }"#,
    )
    .expect("write harness config");

    let error = match echo_harness_with_dirs("s1", state_dir, dirs) {
        Ok(_) => panic!("startup should fail"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("no roles are enabled"),
        "error should explain that every role was disabled, got: {error}"
    );
}

/// Ensures a non-selected role with a missing required skill is removed from
/// selectable/delegatable role state and surfaced as a mandatory configuration
/// notice instead of letting an agent best-effort without its role skill.
#[test]
fn missing_required_skill_disables_role_and_emits_notice() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir.clone()),
        state_dir: Some(state_dir.clone()),
    };

    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"
        agents:
          role_groups:
            custom:
              roles:
                reviewer:
                  required_skills: [missing-review-skill]
        "#,
    )
    .expect("write harness config");

    let h = echo_harness_with_dirs("s1", state_dir, dirs).expect("harness");

    assert!(!h.config.available_roles.contains_key("reviewer"));
    assert!(
        h.config.disabled_role_reasons.contains_key("reviewer"),
        "disabled role reason should be retained for later UI/delegation errors"
    );
    let message = find_mandatory_warning_notice(&h, "role `reviewer` disabled")
        .expect("expected required-skill warning notice");
    assert!(message.contains("`missing-review-skill` is not discovered"));
    assert!(message.contains("required_skills"));
}

/// Ensures an explicitly selected startup role cannot silently fall back when a
/// required skill is missing. This protects specialized roles such as reviewers
/// from continuing without their mandatory review-process skill.
#[test]
fn selected_role_missing_required_skill_fails_startup() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir.clone()),
        state_dir: Some(state_dir.clone()),
    };

    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"
        agents:
          enable: false
          role_groups:
            custom:
              enable: true
              roles:
                reviewer:
                  required_skills: [missing-review-skill]
        "#,
    )
    .expect("write harness config");

    let error = match echo_harness_with_dirs("s1", state_dir, dirs) {
        Ok(_) => panic!("selected role with missing skill should fail startup"),
        Err(error) => error,
    };

    assert!(
        error.to_string().contains("role `reviewer` disabled")
            && error
                .to_string()
                .contains("selected/default role is unavailable"),
        "error should explain the disabled selected role, got: {error}"
    );
}

/// Ensures exact-name required skills accept model-loadable built-in skills so
/// startup validation does not depend on project skill discovery when the
/// requirement is already available in the harness.
#[test]
fn available_required_skill_keeps_role_enabled() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir.clone()),
        state_dir: Some(state_dir.clone()),
    };

    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"
        agents:
          role_groups:
            custom:
              roles:
                reviewer:
                  required_skills: [tau-self-knowledge-config]
        "#,
    )
    .expect("write harness config");

    let h = echo_harness_with_dirs("s1", state_dir, dirs).expect("harness");
    assert!(h.config.available_roles.contains_key("reviewer"));
}

/// A misspelled startup default must be visible instead of silently selecting a
/// different role. The harness falls back to the first configured role so users
/// still get a usable session.
#[test]
fn missing_default_role_emits_mandatory_warning_notice_and_falls_back() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir.clone()),
        state_dir: Some(state_dir.clone()),
    };

    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"{
            agents: {
                default_role: "ghost",
            },
        }"#,
    )
    .expect("write harness config");

    let error = echo_harness_with_dirs("s1", state_dir, dirs)
        .err()
        .expect("retired config must fail");
    assert!(
        error.to_string().contains("unknown field `default_role`"),
        "{error}"
    );
}

/// An explicit role model absent after every startup provider settles must
/// produce actionable replayable alerts without selecting a substitute.
#[test]
fn unavailable_explicit_role_model_emits_replayable_configuration_warning() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir.clone()),
        state_dir: Some(state_dir.clone()),
    };
    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"
agents:
  enable: false
  role_groups:
    custom:
      enable: true
      roles:
        coordinator:
          model: echo/not-published
        reviewer:
          model: echo/also-not-published
"#,
    )
    .expect("write harness config");

    let mut h = echo_harness_with_dirs("s1", state_dir, dirs).expect("harness");
    assert_eq!(h.config.selected_role, "coordinator");
    assert_eq!(h.config.selected_model, None);
    assert!(
        h.provider_runtime
            .model_info
            .contains_key(&ModelId::from("echo/model")),
        "the warning must be distinct from the settled-empty provider path"
    );

    let notices = h
        .runtime_io
        .replayable_harness_notices
        .iter()
        .filter(|notice| notice.kind == tau_proto::notice_kind::HARNESS_CONFIG_ERROR)
        .collect::<Vec<_>>();
    assert_eq!(notices.len(), 2);
    assert!(notices.iter().all(|notice| {
        notice.level == NoticeLevel::Warning
            && notice.purpose == tau_proto::NoticePurpose::Alert
            && notice.message.contains("no substitute was selected")
            && notice.message.contains("tau provider list")
    }));
    assert!(notices[0].message.contains("role `coordinator`"));
    assert!(notices[0].message.contains("model `echo/not-published`"));
    assert!(notices[1].message.contains("role `reviewer`"));
    assert!(
        notices[1]
            .message
            .contains("model `echo/also-not-published`")
    );

    let ui_conn = crate::test_connection_id("late-ui-invalid-role-model");
    let ui_sink = connect_test_client(&mut h, ui_conn.as_str(), tau_proto::ClientKind::Ui);
    h.handle_client_event(
        &ui_conn,
        TestProtocolItem::Message(subscribe_history_and_live(vec![EventSelector::Prefix(
            "harness.".to_owned(),
        )])),
    )
    .expect("subscribe late");
    assert!(
        ui_sink
            .lock()
            .expect("ui sink")
            .iter()
            .any(|routed| matches!(
                &routed.frame,
                HarnessOutputMessage::Deliver(delivery)
                    if delivery.replay
                        && matches!(
                            delivery.event.as_ref(),
                            Event::HarnessNotice(replayed)
                                if replayed.kind == tau_proto::notice_kind::HARNESS_CONFIG_ERROR
                                    && replayed.message.contains("echo/not-published")
                        )
            ))
    );
}

/// An explicit role model advertised by the settled provider registry must not
/// produce a configuration warning.
#[test]
fn available_explicit_role_model_does_not_emit_configuration_warning() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir.clone()),
        state_dir: Some(state_dir.clone()),
    };
    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"
agents:
  enable: false
  role_groups:
    custom:
      enable: true
      roles:
        coordinator:
          model: echo/model
"#,
    )
    .expect("write harness config");

    let h = echo_harness_with_dirs("s1", state_dir, dirs).expect("harness");
    assert_eq!(h.config.selected_role, "coordinator");
    assert_eq!(h.config.selected_model, Some(ModelId::from("echo/model")));
    assert!(
        h.runtime_io
            .replayable_harness_notices
            .iter()
            .all(|notice| {
                notice.kind != tau_proto::notice_kind::HARNESS_CONFIG_ERROR
                    || !notice.message.contains("role `coordinator`")
            })
    );
}

/// A missing optional prompts directory is ordinary startup state and must not
/// produce configuration feedback.
#[test]
fn missing_prompt_templates_directory_is_quiet() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir),
        state_dir: Some(state_dir.clone()),
    };

    let h = echo_harness_with_dirs("s1", state_dir, dirs).expect("harness");
    assert!(
        h.runtime_io
            .replayable_harness_notices
            .iter()
            .all(|notice| {
                !notice.message.contains("prompt templates directory")
                    && !notice.message.contains("prompt template `")
            })
    );
}

/// Existing prompt discovery paths that cannot be traversed must produce a
/// bounded actionable warning rather than silently retaining only built-ins.
#[test]
fn unreadable_prompt_templates_discovery_emits_configuration_warning() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    std::fs::write(config_dir.join("prompts"), "not a directory")
        .expect("write prompts path as file");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir.clone()),
        state_dir: Some(state_dir.clone()),
    };

    let h = echo_harness_with_dirs("s1", state_dir, dirs).expect("harness");
    let message = find_mandatory_warning_notice(&h, "could not read prompt templates directory")
        .expect("prompt discovery warning");
    assert!(message.contains(&config_dir.join("prompts").display().to_string()));
    assert!(message.contains("not a directory"));
    assert!(message.contains("permissions and type"));
}

/// A dangling prompts symlink is an existing broken discovery path, not the
/// ordinary missing-directory case, so startup must report it.
#[test]
fn dangling_prompt_templates_symlink_emits_configuration_warning() {
    use std::os::unix::fs::symlink;

    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    symlink("missing-target", config_dir.join("prompts")).expect("create dangling prompts symlink");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir),
        state_dir: Some(state_dir.clone()),
    };

    let h = echo_harness_with_dirs("s1", state_dir, dirs).expect("harness");
    let message = find_mandatory_warning_notice(&h, "could not read prompt templates directory")
        .expect("dangling prompts symlink warning");
    assert!(message.contains("not found"));
    assert!(message.contains("permissions and type"));
}

/// A `.hbs` entry that is not a readable file must produce a bounded warning
/// naming the exact harness-owned template path.
#[test]
fn unreadable_prompt_template_file_emits_configuration_warning() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let prompts_dir = config_dir.join("prompts");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(prompts_dir.join("broken.hbs")).expect("mkdir template path");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir),
        state_dir: Some(state_dir.clone()),
    };

    let h = echo_harness_with_dirs("s1", state_dir, dirs).expect("harness");
    let message = find_mandatory_warning_notice(&h, "could not read prompt template")
        .expect("prompt file warning");
    assert!(message.contains(&prompts_dir.join("broken.hbs").display().to_string()));
    assert!(message.contains("is a directory"));
    assert!(message.contains("was not loaded"));
}

/// An explicit override that resolves to a loaded custom template must remain
/// quiet and preserve the loaded template unchanged.
#[test]
fn loaded_explicit_prompt_override_is_quiet() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let prompts_dir = config_dir.join("prompts");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&prompts_dir).expect("mkdir prompts");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    std::fs::write(prompts_dir.join("review-v2.hbs"), "custom {{role.name}}")
        .expect("write prompt template");
    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"
agents:
  enable: false
  role_groups:
    custom:
      enable: true
      roles:
        reviewer:
          prompt_override: review-v2
"#,
    )
    .expect("write harness config");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir),
        state_dir: Some(state_dir.clone()),
    };

    let h = echo_harness_with_dirs("s1", state_dir, dirs).expect("harness");
    assert_eq!(
        h.system_template_for_role("reviewer").expect("template"),
        "custom {{role.name}}"
    );
    assert!(
        h.runtime_io
            .replayable_harness_notices
            .iter()
            .all(|notice| {
                !notice
                    .message
                    .contains("role `reviewer` selects prompt template")
            })
    );
}

/// A malformed but readable template remains a runtime render concern; startup
/// validates only that the explicit override name resolved.
#[test]
fn malformed_loaded_prompt_template_is_not_eagerly_rendered() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let prompts_dir = config_dir.join("prompts");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&prompts_dir).expect("mkdir prompts");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    std::fs::write(prompts_dir.join("malformed.hbs"), "{{#if")
        .expect("write malformed prompt template");
    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"
agents:
  enable: false
  role_groups:
    custom:
      enable: true
      roles:
        reviewer:
          prompt_override: malformed
"#,
    )
    .expect("write harness config");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir),
        state_dir: Some(state_dir.clone()),
    };

    let h = echo_harness_with_dirs("s1", state_dir, dirs).expect("harness");
    assert_eq!(
        h.system_template_for_role("reviewer").expect("template"),
        "{{#if"
    );
    assert!(
        h.runtime_io
            .replayable_harness_notices
            .iter()
            .all(|notice| {
                !notice
                    .message
                    .contains("role `reviewer` selects prompt template")
            })
    );
}

/// A missing explicit override name must produce an actionable replayable Alert
/// while preserving the runtime lookup failure and selecting no fallback.
#[test]
fn missing_explicit_prompt_override_emits_replayable_configuration_warning() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir_all(&config_dir).expect("mkdir config");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    std::fs::write(
        config_dir.join("harness.yaml"),
        r#"
agents:
  enable: false
  role_groups:
    custom:
      enable: true
      roles:
        reviewer:
          prompt_override: review-v2
"#,
    )
    .expect("write harness config");
    let dirs = tau_config::settings::TauDirs {
        config_dir: Some(config_dir),
        state_dir: Some(state_dir.clone()),
    };

    let mut h = echo_harness_with_dirs("s1", state_dir, dirs).expect("harness");
    let notice = h
        .runtime_io
        .replayable_harness_notices
        .iter()
        .find(|notice| {
            notice.kind == tau_proto::notice_kind::HARNESS_CONFIG_ERROR
                && notice.message.contains("role `reviewer`")
                && notice.message.contains("prompt template `review-v2`")
        })
        .expect("missing override warning");
    assert_eq!(notice.level, NoticeLevel::Warning);
    assert_eq!(notice.purpose, tau_proto::NoticePurpose::Alert);
    assert!(notice.message.contains("prompt_override"));
    assert!(notice.message.contains("config `prompts` directory"));
    assert!(
        h.system_template_for_role("reviewer")
            .expect_err("runtime lookup must still fail")
            .to_string()
            .contains("unknown system prompt template `review-v2`")
    );

    let ui_conn = crate::test_connection_id("late-ui-invalid-prompt-override");
    let ui_sink = connect_test_client(&mut h, ui_conn.as_str(), tau_proto::ClientKind::Ui);
    h.handle_client_event(
        &ui_conn,
        TestProtocolItem::Message(subscribe_history_and_live(vec![EventSelector::Prefix(
            "harness.".to_owned(),
        )])),
    )
    .expect("subscribe late");
    assert!(
        ui_sink
            .lock()
            .expect("ui sink")
            .iter()
            .any(|routed| matches!(
                &routed.frame,
                HarnessOutputMessage::Deliver(delivery)
                    if delivery.replay
                        && matches!(
                            delivery.event.as_ref(),
                            Event::HarnessNotice(replayed)
                                if replayed.kind == tau_proto::notice_kind::HARNESS_CONFIG_ERROR
                                    && replayed.message.contains("prompt template `review-v2`")
                        )
            ))
    );
}

/// Prompt feedback bounds and neutralizes config-derived labels so long names,
/// control characters, and presentation controls cannot reshape an Alert.
#[test]
fn prompt_template_configuration_warning_labels_are_bounded_and_sanitized() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path().join("state")).expect("harness");
    let hostile_role = format!("role`\n\u{202e}{}", "r".repeat(1_000));
    let hostile_template = format!("template`\n\u{200f}{}", "t".repeat(1_000));
    h.config.available_roles.insert(
        hostile_role,
        tau_config::settings::AgentRole {
            prompt_override: Some(hostile_template),
            ..Default::default()
        },
    );

    h.emit_prompt_template_configuration_warnings(Vec::new());

    let notice = h
        .runtime_io
        .replayable_harness_notices
        .last()
        .expect("prompt override warning");
    assert!(notice.message.contains('\u{fffd}'));
    assert!(notice.message.contains('…'));
    assert!(!notice.message.contains('\n'));
    assert!(!notice.message.contains('\u{202e}'));
    assert!(!notice.message.contains('\u{200f}'));
    assert!(notice.message.len() < 512);
}

/// Prompt-template filesystem warnings apply the same fixed display boundary
/// to harness-owned paths before publishing them.
#[test]
fn prompt_template_path_warning_is_bounded_and_sanitized() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td
        .path()
        .join(format!("config`\n\u{202e}{}", "x".repeat(180)));
    std::fs::create_dir_all(&config_dir).expect("mkdir hostile config path");
    std::fs::write(config_dir.join("prompts"), "not a directory")
        .expect("write prompts path as file");

    let (_, warnings) = crate::harness::load_system_prompt_templates(Some(&config_dir));
    let warning = warnings.first().expect("prompt path warning");
    assert!(warning.contains('\u{fffd}'));
    assert!(warning.contains('…'));
    assert!(!warning.contains('\n'));
    assert!(!warning.contains('\u{202e}'));
    assert!(warning.len() < 512);
}

/// Retired default-role profile keys fail explicitly rather than silently
/// selecting ordinary work or the session main.
#[test]
fn profile_default_role_is_rejected() {
    let td = TempDir::new().expect("tempdir");
    std::fs::write(
        td.path().join("harness.yaml"),
        r#"
profiles:
  focused:
    agents:
      default_role: ghost
"#,
    )
    .expect("write profile");
    let dirs = path_tau_config_settings::TauDirs {
        config_dir: Some(td.path().to_path_buf()),
        state_dir: None,
    };
    let profile =
        path_tau_config_settings::ProfileSelection::parse("focused").expect("profile selection");
    let error = path_tau_config_settings::load_harness_settings_with_profile_and_cli_overrides_in(
        &dirs,
        Some(&profile),
        &[],
        &[],
    )
    .expect_err("retired profile field");
    assert!(error.to_string().contains("unknown field `default_role`"));
}

/// A profile-enabled ordinary role participates in fallback selection after
/// disabled-role filtering.
#[test]
fn profile_enabled_role_participates_in_ordinary_fallback() {
    let td = TempDir::new().expect("tempdir");
    std::fs::write(
        td.path().join("harness.yaml"),
        r#"
agents:
  enable: false
  role_groups:
    focused:
      roles:
        focused-role:
          enable: false
profiles:
  focused:
    agents:
      role_groups:
        focused:
          roles:
            focused-role:
              enable: true
"#,
    )
    .expect("write profile");
    let dirs = path_tau_config_settings::TauDirs {
        config_dir: Some(td.path().to_path_buf()),
        state_dir: None,
    };
    let profile =
        path_tau_config_settings::ProfileSelection::parse("focused").expect("profile selection");
    let settings =
        path_tau_config_settings::load_harness_settings_with_profile_and_cli_overrides_in(
            &dirs,
            Some(&profile),
            &[],
            &[],
        )
        .expect("load selected profile");

    let loaded = load_roles(&settings);

    assert!(loaded.roles.contains_key("focused-role"));
    assert_eq!(loaded.selected_role, "focused-role");
    assert_eq!(loaded.missing_default_role, None);
}

/// Provider snapshots are the only source for effort choices. The harness
/// should expose exactly what the provider published and report no choices for
/// Verbosity choices come from the provider snapshot. Providers that do not
/// support the knob publish a single fixed level, and unknown models expose no
/// levels.
#[test]
fn verbosities_for_model_uses_provider_snapshot_levels() {
    use tau_proto::Verbosity as V;

    let gpt: ModelId = "openai/gpt-5".parse().expect("model id");
    let locked: ModelId = "openai/gpt-5-locked".parse().expect("model id");
    let provider_models = provider_models([
        ProviderModelInfo {
            id: gpt.clone(),
            display_name: None,
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            supports_parallel_tool_calls: true,
            default_affinity: 0,
            context_window: tau_proto::TokenCount::new(128_000),
            max_input_tokens: None,
            max_output_tokens: None,
            efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
                NativeReasoningEffort::None,
            ]),
            verbosities: vec![V::Low, V::Medium, V::High],
            thinking_summaries: vec![ThinkingSummary::Off],
            supports_compaction: false,
            supports_standalone_compaction: false,
            standalone_compaction_generation_negative: false,
            standalone_compaction_threshold: None,
            cache_policy: None,
            est_uncached_input_cost_1m_usd: Default::default(),
            est_cached_input_cost_1m_usd: Default::default(),
            est_cache_write_input_cost_1m_usd: Default::default(),
            est_output_cost_1m_usd: Default::default(),
            est_cache_storage_cost_1m_token_hour_usd: None,
        },
        ProviderModelInfo {
            id: locked.clone(),
            display_name: None,
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            supports_parallel_tool_calls: true,
            default_affinity: 0,
            context_window: tau_proto::TokenCount::new(128_000),
            max_input_tokens: None,
            max_output_tokens: None,
            efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
                NativeReasoningEffort::None,
            ]),
            verbosities: vec![V::Medium],
            thinking_summaries: vec![ThinkingSummary::Off],
            supports_compaction: false,
            supports_standalone_compaction: false,
            standalone_compaction_generation_negative: false,
            standalone_compaction_threshold: None,
            cache_policy: None,
            est_uncached_input_cost_1m_usd: Default::default(),
            est_cached_input_cost_1m_usd: Default::default(),
            est_cache_write_input_cost_1m_usd: Default::default(),
            est_output_cost_1m_usd: Default::default(),
            est_cache_storage_cost_1m_token_hour_usd: None,
        },
    ]);

    assert_eq!(
        verbosities_for_model(&provider_models, &gpt),
        vec![V::Low, V::Medium, V::High],
    );
    assert_eq!(
        verbosities_for_model(&provider_models, &locked),
        vec![V::Medium],
    );
    assert!(
        verbosities_for_model(
            &provider_models,
            &"local/missing".parse().expect("model id"),
        )
        .is_empty(),
    );
}

/// Thinking-summary choices come from the provider snapshot, so the harness no
/// longer consults provider compatibility flags in config.
#[test]
fn thinking_summaries_for_model_uses_provider_snapshot_levels() {
    use tau_proto::ThinkingSummary as T;

    let gpt: ModelId = "openai/gpt-5".parse().expect("model id");
    let local: ModelId = "local/llama".parse().expect("model id");
    let provider_models = provider_models([
        ProviderModelInfo {
            id: gpt.clone(),
            display_name: None,
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            supports_parallel_tool_calls: true,
            default_affinity: 0,
            context_window: tau_proto::TokenCount::new(128_000),
            max_input_tokens: None,
            max_output_tokens: None,
            efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
                NativeReasoningEffort::None,
            ]),
            verbosities: vec![Verbosity::Medium],
            thinking_summaries: vec![T::Off, T::Auto, T::Concise, T::Detailed],
            supports_compaction: false,
            supports_standalone_compaction: false,
            standalone_compaction_generation_negative: false,
            standalone_compaction_threshold: None,
            cache_policy: None,
            est_uncached_input_cost_1m_usd: Default::default(),
            est_cached_input_cost_1m_usd: Default::default(),
            est_cache_write_input_cost_1m_usd: Default::default(),
            est_output_cost_1m_usd: Default::default(),
            est_cache_storage_cost_1m_token_hour_usd: None,
        },
        ProviderModelInfo {
            id: local.clone(),
            display_name: None,
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            supports_parallel_tool_calls: true,
            default_affinity: 0,
            context_window: tau_proto::TokenCount::new(8_192),
            max_input_tokens: None,
            max_output_tokens: None,
            efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
                NativeReasoningEffort::None,
            ]),
            verbosities: vec![Verbosity::Medium],
            thinking_summaries: vec![T::Off],
            supports_compaction: false,
            supports_standalone_compaction: false,
            standalone_compaction_generation_negative: false,
            standalone_compaction_threshold: None,
            cache_policy: None,
            est_uncached_input_cost_1m_usd: Default::default(),
            est_cached_input_cost_1m_usd: Default::default(),
            est_cache_write_input_cost_1m_usd: Default::default(),
            est_output_cost_1m_usd: Default::default(),
            est_cache_storage_cost_1m_token_hour_usd: None,
        },
    ]);

    assert_eq!(
        thinking_summaries_for_model(&provider_models, &gpt),
        vec![T::Off, T::Auto, T::Concise, T::Detailed],
    );
    assert_eq!(
        thinking_summaries_for_model(&provider_models, &local),
        vec![T::Off],
    );
}

/// Runtime role updates become the active role definition, then clamp against
/// provider-owned metadata for the resolved model.
#[test]
fn selected_params_use_runtime_role_fields() {
    let model: ModelId = "openai/gpt-5".parse().expect("model id");
    let roles = path_std_collections::HashMap::from([(
        "engineer".to_owned(),
        tau_config::settings::AgentRole {
            model: Some(model.clone()),
            effort: Some(NativeReasoningEffort::High.into()),
            verbosity: Some(Verbosity::Low),
            thinking_summary: Some(ThinkingSummary::Concise),
            ..Default::default()
        },
    )]);
    let selected_role = "engineer";

    let provider_models = provider_models([ProviderModelInfo {
        id: model.clone(),
        display_name: None,
        tags: Vec::new(),
        hosted_tool_capabilities: Vec::new(),
        supported_tool_types: vec![tau_proto::ToolType::Function],
        input_modalities: Vec::new(),
        tool_result_modalities: Vec::new(),
        supports_parallel_tool_calls: true,
        default_affinity: 0,
        context_window: tau_proto::TokenCount::new(128_000),
        max_input_tokens: None,
        max_output_tokens: None,
        efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
            NativeReasoningEffort::None,
            NativeReasoningEffort::Low,
            NativeReasoningEffort::High,
        ]),
        verbosities: vec![Verbosity::Low, Verbosity::High],
        thinking_summaries: vec![
            ThinkingSummary::Off,
            ThinkingSummary::Auto,
            ThinkingSummary::Concise,
        ],
        supports_compaction: false,
        supports_standalone_compaction: false,
        standalone_compaction_generation_negative: false,
        standalone_compaction_threshold: None,
        cache_policy: None,
        est_uncached_input_cost_1m_usd: Default::default(),
        est_cached_input_cost_1m_usd: Default::default(),
        est_cache_write_input_cost_1m_usd: Default::default(),
        est_output_cost_1m_usd: Default::default(),
        est_cache_storage_cost_1m_token_hour_usd: None,
    }]);

    let params = selected_params_for_role(&provider_models, &roles, selected_role, &model);
    assert_eq!(
        params.effort,
        tau_proto::ReasoningSelection::native(NativeReasoningEffort::High)
    );
    assert_eq!(params.verbosity, Verbosity::Low);
    assert_eq!(params.thinking_summary, ThinkingSummary::Concise);
}

/// Reserve resolution must use the provider-qualified selected model's actual
/// context window rather than another route's metadata or provider default.
#[test]
fn compaction_reserve_uses_selected_model_context_window() {
    let selected: ModelId = "provider/selected".parse().expect("selected model");
    let other: ModelId = "provider/other".parse().expect("other model");
    let models = provider_models([
        provider_model(selected.clone(), 200_000),
        provider_model(other, 500_000),
    ]);

    assert_eq!(
        compaction_threshold_from_reserve(&selected, models.get(&selected), 25_000)
            .expect("selected model reserve"),
        tau_proto::TokenCount::new(175_000)
    );
}

/// Reserve resolution must use a separately published legal input maximum
/// instead of scheduling into the output-only portion of the total context.
#[test]
fn compaction_reserve_uses_selected_model_input_limit() {
    let selected: ModelId = "provider/selected".parse().expect("selected model");
    let mut info = provider_model(selected.clone(), 1_050_000);
    info.max_input_tokens = Some(tau_proto::TokenCount::new(922_000));
    let models = provider_models([info.clone()]);

    assert_eq!(
        compaction_threshold_from_reserve(&selected, Some(&info), 22_000)
            .expect("selected model reserve"),
        tau_proto::TokenCount::new(900_000)
    );
    assert_eq!(
        crate::model::context_window_for_model(&models, &selected),
        Some(tau_proto::TokenCount::new(922_000))
    );
}

/// Missing provider metadata and oversized reserves must produce actionable
/// role/model diagnostics rather than silently disabling automatic compaction.
#[test]
fn compaction_reserve_configuration_errors_are_explicit() {
    let model: ModelId = "provider/model".parse().expect("model");
    let role = path_tau_config_settings::AgentRole {
        inference_compaction: Some(path_tau_config_settings::RoleCompaction::Reserve(100_001)),
        ..Default::default()
    };
    let info = provider_model(model.clone(), 100_000);
    let oversized = compaction_reserve_configuration_error("engineer", &role, &model, Some(&info))
        .expect("oversized reserve");
    assert!(oversized.contains("inference_compaction.reserve"));
    assert!(oversized.contains("100001"));
    assert!(oversized.contains("100000"));

    let missing = compaction_reserve_configuration_error("engineer", &role, &model, None)
        .expect("missing model metadata");
    assert!(missing.contains("provider model metadata is unavailable"));
    assert!(missing.contains("provider/model"));
}
