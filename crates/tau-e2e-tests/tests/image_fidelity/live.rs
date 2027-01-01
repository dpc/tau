//! Explicit live trials through a keyless forwarded ChatGPT profile.
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use tau_config::settings::TauDirs;
use tau_harness::{EmbeddedOptions, InteractionOutcome, run_embedded_message_with_options};

type Error = Box<dyn std::error::Error>;

/// Ordinary test runs must never contact a provider.
pub(super) fn enabled() -> Result<bool, Error> {
    use std::env::VarError;

    match std::env::var("TAU_IMAGE_FIDELITY_ORACLE") {
        Err(VarError::NotPresent) => Ok(false),
        Ok(value) if value == "1" => {
            if std::env::var_os("TAU_VCR").is_some() {
                return Err("unset TAU_VCR for the live oracle".into());
            }
            Ok(true)
        }
        _ => Err("set TAU_IMAGE_FIDELITY_ORACLE=1 to run or unset to skip".into()),
    }
}

fn required(name: &str) -> Result<String, Error> {
    std::env::var(name)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("live image oracle requires a nonblank UTF-8 {name}").into())
}

/// Each observation owns its own work, session, extension and runtime roots.
pub(super) fn run(name: &str, png: &[u8], prompt: &str) -> Result<InteractionOutcome, Error> {
    let trial = required("TAU_IMAGE_FIDELITY_TRIAL_ID")?;
    let session_id = format!("{trial}-{name}")
        .parse::<tau_proto::SessionId>()
        .map_err(
            |_| "TAU_IMAGE_FIDELITY_TRIAL_ID must form a valid session ID with the case name",
        )?;
    let model = required("TAU_E2E_MODEL")?;
    let bin = required("TAU_E2E_TAU_BIN")?;
    let candidate = Path::new(&bin);
    if !candidate.is_absolute()
        || !candidate.is_file()
        || candidate.metadata()?.permissions().mode() & 0o111 == 0
    {
        return Err("TAU_E2E_TAU_BIN must be an absolute executable path".into());
    }
    let candidate = candidate.canonicalize()?;
    let forwarded = required("TAU_FORWARDED_CONFIG_DIR")?;
    let root = tempfile::tempdir()?;
    let runtime = tau_e2e_tests::bounded_runtime_tempdir()?;
    let config = root.path().join("config");
    let state = root.path().join("state");
    let work = root.path().join("work");
    let session = root.path().join("session");
    for path in [&work, &session, &state] {
        fs::create_dir(path)?;
    }
    fs::write(work.join("fidelity.png"), png)?;
    configure(
        &config,
        Path::new(&forwarded),
        &model,
        candidate.to_str().ok_or("candidate path is not UTF-8")?,
        work.to_str().ok_or("work path is not UTF-8")?,
    )?;
    eprintln!(
        "live trial {trial} case {name} model {model} candidate {}",
        candidate.display()
    );
    run_embedded_message_with_options(
        &session,
        session_id.as_str(),
        prompt,
        EmbeddedOptions::builder()
            .dirs(TauDirs {
                config_dir: Some(config),
                state_dir: Some(state),
            })
            .runtime_dir(runtime.path().to_owned())
            .ignore_startup_environment(true)
            .allowed_extensions(BTreeSet::from([
                "provider-builtin".parse()?,
                "core-shell".parse()?,
                "std-utils".parse()?,
            ]))
            .build(),
    )
    .map_err(Into::into)
}

/// Expose only the requested keyless profile through normal Configure
/// discovery.
fn configure(
    config: &Path,
    forwarded: &Path,
    model: &str,
    bin: &str,
    work: &str,
) -> Result<(), Error> {
    let (profile, id) = model
        .split_once('/')
        .ok_or("TAU_E2E_MODEL must be profile/model")?;
    let profile = tau_proto::ProviderName::try_new(profile.to_owned())?;
    let file = format!("{profile}.json");
    let profiles = config.join("providers/provider-builtin");
    fs::create_dir_all(&profiles)?;
    let source = forwarded
        .join("providers/provider-builtin")
        .join(&file)
        .canonicalize()?;
    use std::os::unix::fs::symlink;
    symlink(source, profiles.join(&file))?;
    let files = tau_harness::inspection_settings_files(&profiles)?;
    let selected: serde_json::Value =
        serde_json::from_slice(files.get(&file).ok_or("missing forwarded profile")?)?;
    if selected["kind"] != "forwarded_chatgpt"
        || selected["credential"]["kind"] != "none"
        || !selected["models"]
            .as_array()
            .is_some_and(|models| models.iter().any(|model| model == id))
    {
        return Err("TAU_E2E_MODEL must select an exported ChatGPT model".into());
    }
    let settings = serde_json::json!({
        "agents": {
            "enable": false,
            "id_template": "main",
            "role_groups": {
                "e2e": {
                    "enable": true,
                    "roles": {"image-oracle": {"model": model, "tools": ["blob_export", "read_image"]}}
                }
            }
        },
        "extensions": {
            "provider-builtin": {
                "command": [bin], "suffix": ["component", "ext-provider-builtin"], "require": true
            },
            "core-shell": {
                "command": [bin], "suffix": ["component", "ext-shell"], "require": true,
                "config": {"working_directory": work}
            },
            "std-utils": {
                "command": [bin], "suffix": ["component", "ext-utils"], "require": true
            },
            "std-notifications": {"enable": false},
            "std-websearch": {"enable": false}
        }
    });
    fs::write(
        config.join("harness.yaml"),
        serde_json::to_vec_pretty(&settings)?,
    )?;
    Ok(())
}

#[test]
fn generated_settings_pin_candidate_and_select_forwarded_profile() -> Result<(), Error> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("providers/provider-builtin");
    fs::create_dir_all(&source)?;
    let profile=br#"{"kind":"forwarded_chatgpt","credential":{"kind":"none"},"unix_socket":"/missing","base_url":"http://localhost/v1","models":["gpt-5.6-sol"]}"#;
    fs::write(source.join("bench.json"), profile)?;
    let config = root.path().join("config");
    let candidate = "/candidate with spaces/tau";
    let work = "/synthetic work";
    configure(&config, root.path(), "bench/gpt-5.6-sol", candidate, work)?;
    let files = tau_harness::inspection_settings_files(&config.join("providers/provider-builtin"))?;
    assert_eq!(files["bench.json"], profile);
    let settings = tau_config::settings::load_harness_settings_in(&TauDirs {
        config_dir: Some(config),
        state_dir: None,
    })?;
    for (name, component) in [
        ("provider-builtin", "ext-provider-builtin"),
        ("core-shell", "ext-shell"),
        ("std-utils", "ext-utils"),
    ] {
        let extension = &settings.extensions[name];
        assert_eq!(extension.command.as_ref().expect("command"), &[candidate]);
        assert_eq!(
            extension.suffix.as_ref().expect("suffix"),
            &["component", component]
        );
    }
    assert_eq!(
        settings.extensions["core-shell"]
            .config
            .as_ref()
            .expect("config")["working_directory"],
        work
    );
    for (index, model) in ["", "missing/gpt-5.6-sol", "bench/not-exported"]
        .into_iter()
        .enumerate()
    {
        assert!(
            configure(
                &root.path().join(index.to_string()),
                root.path(),
                model,
                candidate,
                work
            )
            .is_err()
        );
    }
    Ok(())
}
