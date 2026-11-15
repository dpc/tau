//! Missing-credential diagnostics cross the finite admission boundary without
//! exposing Secret backend detail or inventing provider-side retry status.

use super::*;
use crate::tests::SharedTraceWriter;

#[test]
fn missing_login_hydration_is_actionable_and_redacted() {
    let provider = ProviderName::new("chatgpt-fedi");
    let api_key_provider = ProviderName::new("local");
    let secret_detail = "Secret providers/credential-id/oauth.json missing";
    let mut profiles = BuiltinProviderProfiles::default();
    profiles.providers.insert(
        provider.clone(),
        BuiltinProviderProfile::Chatgpt(ChatGptProfile::default()),
    );
    profiles.providers.insert(
        api_key_provider.clone(),
        BuiltinProviderProfile::ChatCompletions(ChatCompletionsProvider {
            base_url: "https://local.invalid/v1".to_owned(),
            models: vec![chat_model("model")],
            ..Default::default()
        }),
    );
    for (provider, slot) in [
        (provider.clone(), ProviderCredentialSlot::OAuth),
        (api_key_provider.clone(), ProviderCredentialSlot::ApiKey),
    ] {
        profiles.credentials.insert(
            provider,
            ProviderCredential::Stored(
                ProviderCredentialReference::new(ProviderCredentialIdentity::random(), slot, None)
                    .expect("reference"),
            ),
        );
    }
    let trace = SharedTraceWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .without_time()
        .with_ansi(false)
        .with_writer({
            let trace = trace.clone();
            move || trace.clone()
        })
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        hydrate_profile_credentials_with(&mut profiles, |_| {
            Err(tau_client::ExtensionDataRpcError::Harness {
                kind: tau_proto::ExtensionDataErrorKind::NotFound,
                message: secret_detail.to_owned(),
            })
        });
    });
    let trace = String::from_utf8(trace.bytes()).expect("trace");
    assert!(!trace.contains(secret_detail));
    assert!(trace.contains("credential_error"));
    assert!(trace.contains("not_found"));
    assert!(profiles.missing_login(&provider));
    assert!(!profiles.missing_login(&api_key_provider));
    assert!(profiles.providers.is_empty());
}

#[test]
fn configured_instance_reaches_finite_missing_login_report() {
    for (instance, expected) in [
        ("provider-builtin", "tau provider login chatgpt"),
        (
            "provider-work",
            "tau provider --extension provider-work login chatgpt",
        ),
    ] {
        let mut profiles = BuiltinProviderProfiles::default();
        profiles
            .missing_logins
            .insert(ProviderName::new(CHATGPT_PROVIDER_NAME));
        let mut runtime = finite_attempt::FiniteProvider::start_with_configuration(
            vec![HarnessOutputMessage::Configure(tau_proto::Configure {
                purpose: tau_proto::ConfigurePurpose::Runtime,
                artifact_limits: Default::default(),
                harness_protocol_version: None,
                tool_prefix: None,
                config: tau_proto::CborValue::Map(Vec::new()),
                instance_name: instance.parse().expect("instance"),
                state_dir: None,
                secrets: Default::default(),
                absent_optional_secrets: Default::default(),
                settings_files: Default::default(),
            })],
            move |input, output| {
                let reload = profiles.clone();
                run_inner_with_prompt_executor(
                    input,
                    output,
                    profiles,
                    move |_| reload.clone(),
                    1,
                    production_prompt_executor(),
                )
                .map_err(|error| error.to_string())
            },
        );
        let created = prompt();
        runtime.execute_first(created.clone());
        let Event::ProviderAttemptFailedReported(failed) =
            runtime.await_outcome(&created.agent_prompt_id)
        else {
            panic!("missing login must yield one finite auth failure");
        };
        assert_eq!(failed.category, tau_proto::ProviderRetryCategory::Auth);
        assert_eq!(
            failed.error.as_deref(),
            Some(format!("provider chatgpt is not logged in; run {expected}").as_str())
        );
        assert!(failed.usage.is_none());
        assert!(failed.backend.is_none());
        let frames = runtime.finish();
        assert!(
            !frames.iter().any(|frame| matches!(
                input_event(frame), Some(Event::ProviderResponseUpdatedReported(update))
                if update.status.as_ref().is_some_and(|status| status.retry.is_some())
            )),
            "only the harness may publish retry scheduling status"
        );
    }
    let mut runtime = finite_attempt::FiniteProvider::start(
        BuiltinProviderProfiles::default(),
        1,
        production_prompt_executor(),
    );
    let mut created = prompt();
    created.model = model_id("local", "model");
    runtime.execute_first(created.clone());
    let Event::ProviderAttemptFailedReported(failed) =
        runtime.await_outcome(&created.agent_prompt_id)
    else {
        panic!("unconfigured backend must yield one finite failure");
    };
    assert_eq!(failed.category, tau_proto::ProviderRetryCategory::Auth);
    assert!(
        failed.error.is_none(),
        "unknown credential failure cannot claim missing OAuth login"
    );
    runtime.finish();
}
