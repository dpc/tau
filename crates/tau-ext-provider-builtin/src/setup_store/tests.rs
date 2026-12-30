use std::fs::Permissions;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::mpsc::TryRecvError;
use std::sync::{Arc, Barrier, mpsc};
use std::time::Duration;

use tau_config::provider_settings::ProviderCredentialReference;

use super::*;
use crate::credential_record::ApiKeyCredential;

/// Login rejects a stale effective profile, and parent mutations do not orphan
/// children.
#[test]
fn provider_inheritance_management_protects_parent_and_effective_settings() {
    let temp = tempfile::tempdir().expect("temporary settings");
    let store = SetupStore::open_in(temp.path());
    let root = temp.path().join("config/providers/provider-work");
    std::fs::create_dir_all(&root).expect("profile root");
    let parent = root.join("ren.json");
    let child = root.join("chatgpt.json");
    let parent_bytes = |url| {
        serde_json::to_vec(&serde_json::json!({
            "kind": "chat_completions",
            "credential": {"kind":"none"},
            "base_url": url,
            "models": [{"id":"test"}]
        }))
        .expect("parent settings")
    };
    std::fs::write(&parent, parent_bytes("http://localhost:8000/v1")).expect("parent");
    let bytes = br#"{"inherits":"ren","credential":{"kind":"api_key","identity":"0123456789abcdef0123456789abcdef"}}"#;
    std::fs::write(&child, bytes).expect("child");
    let snapshot = store.snapshot(&extension()).expect("settings snapshot");
    let profile = snapshot
        .profiles
        .iter()
        .find(|profile| profile.provider == provider())
        .expect("child selected");
    assert_eq!(profile.contents, bytes);
    assert!(crate::parse_settings_profile(profile.settings().expect("resolved")).is_ok());
    let parent_name = tau_proto::ProviderName::new("ren");
    assert!(
        store
            .rename_profile(
                &extension(),
                &parent_name,
                &tau_proto::ProviderName::new("ren-new")
            )
            .is_err()
    );
    assert!(
        store
            .remove_from(&extension(), &parent_name, Some(ProfileSource::Config))
            .is_err()
    );
    let parent_replacement = ProviderSetupPlan {
        provider: parent_name,
        ..replacement_plan()
    };
    let error = store
        .apply_to(&parent_replacement, ProfileTarget::Config)
        .expect_err("a referenced config parent cannot be replaced");
    assert!(error.to_string().contains("inherits from 'ren'"));
    assert_eq!(
        std::fs::read(&parent).expect("parent unchanged"),
        parent_bytes("http://localhost:8000/v1")
    );
    let replacement_identity =
        ProviderCredentialIdentity::parse("fedcba9876543210fedcba9876543210")
            .expect("replacement identity");
    assert_eq!(
        store
            .credential(
                &extension(),
                &replacement_identity,
                ProviderCredentialSlot::OAuth
            )
            .expect_err("replacement did not publish a Secret")
            .kind(),
        ErrorKind::NotFound,
    );

    std::fs::write(&parent, parent_bytes("http://localhost:8001/v1")).expect("change parent");
    let error = store
        .apply_to_snapshot(&replacement_plan(), ProfileTarget::Config, &snapshot)
        .expect_err("registration rejects a stale parent");
    assert!(error.to_string().contains("changed during authentication"));
    let secret = SecretWrite {
        path: ProviderCredentialSlot::ApiKey.path(&identity()),
        contents: SecretBytes::new(b"new secret".to_vec()),
    };
    let error = store
        .publish_credential(
            &extension(),
            &provider(),
            ProfileSource::Config,
            profile.expected_settings().expect("selected settings"),
            &secret,
            None,
        )
        .expect_err("stale parent");
    assert!(error.to_string().contains("changed while authentication"));
    assert_eq!(std::fs::read(child).expect("child unchanged"), bytes);
}

/// Authentication may not replace a profile added or edited during the browser
/// wait, nor publish its new Secret before detecting that settings race.
#[test]
fn setup_snapshot_publication_rejects_changed_or_new_profile() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let absent = store.snapshot(&extension()).expect("empty snapshot");
    store.apply(&plan()).expect("concurrent addition");
    assert!(
        store
            .apply_to_snapshot(&replacement_plan(), ProfileTarget::State, &absent)
            .is_err()
    );
    let original = store.snapshot(&extension()).expect("initial snapshot");
    store
        .apply(&replacement_plan())
        .expect("concurrent replacement");
    let changed = store.snapshot(&extension()).expect("changed snapshot");
    assert!(
        store
            .apply_to_snapshot(&plan(), ProfileTarget::State, &original)
            .is_err()
    );
    let final_state = store
        .snapshot(&extension())
        .expect("unchanged after rejection");
    assert_eq!(
        final_state.profiles[0].contents,
        changed.profiles[0].contents
    );
    assert_eq!(final_state.credentials, changed.credentials);
    store
        .apply_to_snapshot(&replacement_plan(), ProfileTarget::State, &changed)
        .expect("unchanged candidate allowed");
}

/// Native logout removes only the stable Grok Secret; rename and a config
/// symlink keep their bytes and identity, and later login can republish
/// locally.
#[cfg(unix)]
#[test]
fn grok_logout_preserves_renamed_config_symlink_and_relogin_identity() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let contents = br#"{"kind":"grok","models":[{"id":"grok-4.7","context_window":500000}],"credential":{"kind":"grok_oauth","identity":"0123456789abcdef0123456789abcdef"}}"#;
    let deployed = temp.path().join("deployed.json");
    std::fs::write(&deployed, contents).expect("deployment");
    let config = temp
        .path()
        .join("config/providers/provider-work/chatgpt.json");
    std::fs::create_dir_all(config.parent().expect("parent")).expect("config directory");
    symlink(&deployed, &config).expect("symlink");
    let reference =
        ProviderCredentialReference::new(identity(), ProviderCredentialSlot::GrokOAuth, None)
            .expect("native slot");
    let secret = SecretWrite {
        path: reference.path().clone(),
        contents: SecretBytes::new(b"local-only".to_vec()),
    };
    store
        .publish_credential(
            &extension(),
            &provider(),
            ProfileSource::Config,
            (contents, contents),
            &secret,
            None,
        )
        .expect("login");
    let renamed = tau_proto::ProviderName::new("grok-renamed");
    store
        .rename_profile(&extension(), &provider(), &renamed)
        .expect("rename");
    let config = config.with_file_name("grok-renamed.json");
    store
        .logout_profile(
            &extension(),
            &renamed,
            ProfileSource::Config,
            (contents, contents),
            &reference,
        )
        .expect("logout");
    assert!(
        std::fs::symlink_metadata(&config)
            .expect("metadata")
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read(&deployed).expect("deployment unchanged"),
        contents
    );
    let path = temp.path().join(
        "secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/grok-oauth.json",
    );
    assert!(!path.exists());
    store
        .publish_credential(
            &extension(),
            &renamed,
            ProfileSource::Config,
            (contents, contents),
            &secret,
            None,
        )
        .expect("relogin");
    assert_eq!(std::fs::read(path).expect("republished"), b"local-only");
    assert!(
        store
            .logout_profile(
                &extension(),
                &renamed,
                ProfileSource::Config,
                (b"changed", b"changed"),
                &reference
            )
            .is_err()
    );
}

/// Proves config-targeted setup publishes credentials in state while keeping
/// the profile source explicit and collision-free.
#[test]
fn config_target_uses_portable_profile_and_host_local_secret() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());

    let path = store
        .apply_to(&plan(), ProfileTarget::Config)
        .expect("config setup")
        .expect("config path");
    assert_eq!(
        path,
        temp.path()
            .join("config/providers/provider-work/chatgpt.json")
    );
    assert!(
        temp.path()
            .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json")
            .exists()
    );
    let snapshot = store.snapshot(&extension()).expect("snapshot");
    assert_eq!(snapshot.profiles[0].source, ProfileSource::Config);
}

/// Proves an explicitly keyless portable setup writes only its profile and
/// never creates a dummy Secret tree or record.
#[test]
fn keyless_config_target_does_not_publish_secret_state() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let mut keyless = plan();
    keyless.settings =
        br#"{"kind":"chat_completions","models":[{"id":"local"}],"credential":{"kind":"none"}}"#
            .to_vec();
    keyless.credential = CredentialSetup::Keyless;

    store
        .apply_to(&keyless, ProfileTarget::Config)
        .expect("keyless config setup");

    assert!(!temp.path().join("secrets/ext/provider-work").exists());
}

/// Proves inspection and credential-only login follow a Home Manager-style
/// config leaf symlink without replacing it or modifying its read-only target.
#[cfg(unix)]
#[test]
fn snapshot_and_login_preserve_external_config_profile_symlink() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let deployment = temp.path().join("nix-store-chatgpt.json");
    std::fs::write(
        &deployment,
        br#"{"kind":"chatgpt","credential":{"kind":"oauth","identity":"0123456789abcdef0123456789abcdef"}}"#,
    )
    .expect("deployment");
    std::fs::set_permissions(&deployment, Permissions::from_mode(0o444))
        .expect("read-only deployment");
    let profile = temp
        .path()
        .join("config/providers/provider-work/chatgpt.json");
    std::fs::create_dir_all(profile.parent().expect("profile parent")).expect("config instance");
    symlink(&deployment, &profile).expect("profile symlink");

    let snapshot = store.snapshot(&extension()).expect("snapshot");

    assert_eq!(snapshot.profiles.len(), 1);
    assert_eq!(snapshot.profiles[0].source, ProfileSource::Config);
    assert_eq!(snapshot.profiles[0].path, profile);
    assert_eq!(
        snapshot.profiles[0].contents,
        br#"{"kind":"chatgpt","credential":{"kind":"oauth","identity":"0123456789abcdef0123456789abcdef"}}"#
    );

    let replacement = SecretWrite {
        path: ProviderCredentialSlot::OAuth.path(&identity()),
        contents: SecretBytes::new(b"host-local-secret".to_vec()),
    };
    store
        .publish_credential(
            &extension(),
            &provider(),
            ProfileSource::Config,
            (
                br#"{"kind":"chatgpt","credential":{"kind":"oauth","identity":"0123456789abcdef0123456789abcdef"}}"#,
                br#"{"kind":"chatgpt","credential":{"kind":"oauth","identity":"0123456789abcdef0123456789abcdef"}}"#,
            ),
            &replacement,
            None,
        )
        .expect("credential publication");
    assert!(
        std::fs::symlink_metadata(&profile)
            .expect("profile metadata")
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read(&deployment).expect("deployed profile"),
        br#"{"kind":"chatgpt","credential":{"kind":"oauth","identity":"0123456789abcdef0123456789abcdef"}}"#
    );
}

/// Proves output mode refuses an existing state owner before replacing its
/// credential record.
#[test]
fn stdout_target_rejects_state_collision_before_secret_write() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    store.apply(&plan()).expect("state setup");
    let secret = temp
        .path()
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json");
    let before = std::fs::read(&secret).expect("credential before collision");

    let error = store
        .apply_to(
            &direct_plan_with("new", "replacement"),
            ProfileTarget::Stdout,
        )
        .expect_err("collision");

    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(
        std::fs::read(secret).expect("credential after collision"),
        before
    );
}

/// Proves removal safely infers the sole config owner and deletes credentials
/// only after profile deactivation.
#[test]
fn remove_infers_unique_config_source() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    store
        .apply_to(&plan(), ProfileTarget::Config)
        .expect("config setup");

    assert!(
        store
            .remove_from(&extension(), &provider(), None)
            .expect("remove")
    );
    assert!(
        !temp
            .path()
            .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json")
            .exists()
    );
}

/// Proves an explicit source mismatch cannot deactivate another source or
/// remove its credential.
#[test]
fn remove_rejects_source_mismatch_without_touching_credentials() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    store.apply(&plan()).expect("state setup");
    let secret = temp
        .path()
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json");

    let error = store
        .remove_from(&extension(), &provider(), Some(ProfileSource::Config))
        .expect_err("source mismatch");

    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    assert!(secret.exists());
}

/// Proves an invalid duplicate owner remains ambiguous and preserves both the
/// profiles and credential.
#[test]
fn remove_rejects_cross_source_ambiguity() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    store.apply(&plan()).expect("state setup");
    let config = temp
        .path()
        .join("config/providers/provider-work/chatgpt.json");
    std::fs::create_dir_all(config.parent().expect("parent")).expect("config root");
    std::fs::write(&config, b"{}").expect("duplicate config");

    let error = store
        .remove_from(&extension(), &provider(), None)
        .expect_err("ambiguous source");

    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert!(config.exists());
    assert!(
        temp.path()
            .join("provider-state/provider-work/chatgpt.json")
            .exists()
    );
    assert!(
        temp.path()
            .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json")
            .exists()
    );
}

/// Proves a read-only config deletion failure leaves host-local credentials
/// intact because credentials are removed only after deactivation.
#[cfg(unix)]
#[test]
fn remove_config_failure_preserves_credentials() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    store
        .apply_to(&plan(), ProfileTarget::Config)
        .expect("config setup");
    let config_root = temp.path().join("config/providers/provider-work");
    std::fs::set_permissions(&config_root, Permissions::from_mode(0o500))
        .expect("read-only config root");

    let result = store.remove_from(&extension(), &provider(), Some(ProfileSource::Config));

    std::fs::set_permissions(&config_root, Permissions::from_mode(0o700))
        .expect("restore permissions");
    assert!(result.is_err());
    assert!(
        temp.path()
            .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json")
            .exists()
    );
}

fn extension() -> tau_proto::ExtensionName {
    tau_proto::ExtensionName::parse("provider-work").expect("extension")
}

fn provider() -> tau_proto::ProviderName {
    tau_proto::ProviderName::new("chatgpt")
}

fn identity() -> ProviderCredentialIdentity {
    ProviderCredentialIdentity::parse("0123456789abcdef0123456789abcdef").expect("identity")
}

fn plan() -> ProviderSetupPlan {
    ProviderSetupPlan {
        extension_instance: extension(),
        provider: provider(),
        settings: br#"{"kind":"chatgpt","credential":{"kind":"oauth","identity":"0123456789abcdef0123456789abcdef"}}"#.to_vec(),
        credential: CredentialSetup::Stored {
            secret: SecretWrite {
                path: tau_proto::ExtensionDataPath::new(
                    "providers/0123456789abcdef0123456789abcdef/oauth.json".to_owned(),
                ),
                contents: SecretBytes::new(b"typed-secret".to_vec()),
            },
            named_source: None,
        },
    }
}

fn replacement_plan() -> ProviderSetupPlan {
    let replacement_identity =
        ProviderCredentialIdentity::parse("fedcba9876543210fedcba9876543210").expect("identity");
    let mut replacement = plan();
    replacement.settings = String::from_utf8(replacement.settings)
        .expect("settings text")
        .replace(
            "0123456789abcdef0123456789abcdef",
            replacement_identity.as_str(),
        )
        .into_bytes();
    let CredentialSetup::Stored { secret, .. } = &mut replacement.credential else {
        panic!("test profile stores credentials");
    };
    secret.path = ProviderCredentialSlot::OAuth.path(&replacement_identity);
    secret.contents = SecretBytes::new(b"replacement-secret".to_vec());
    replacement
}

fn named_plan() -> ProviderSetupPlan {
    ProviderSetupPlan {
        settings: br#"{"kind":"chat_completions","credential":{"kind":"api_key","identity":"0123456789abcdef0123456789abcdef","source":{"kind":"named_secret","name":"setup_key"}}}"#.to_vec(),
        credential: CredentialSetup::Stored {
            secret: SecretWrite {
                path: tau_proto::ExtensionDataPath::new(
                    "providers/0123456789abcdef0123456789abcdef/api-key.json".to_owned(),
                ),
                contents: SecretBytes::new(b"placeholder".to_vec()),
            },
            named_source: Some(NamedSecretSource {
                name: "setup_key".to_owned(),
                declaration: tau_config::settings::ExtensionSecretEntry { optional: false },
            }),
        },
        ..plan()
    }
}

fn deferred_named_plan() -> ProviderSetupPlan {
    ProviderSetupPlan {
        settings: br#"{"kind":"chat_completions","credential":{"kind":"api_key","identity":"0123456789abcdef0123456789abcdef","source":{"kind":"named_secret","name":"configured_key"}}}"#.to_vec(),
        credential: CredentialSetup::DeferredNamed {
            path: tau_proto::ExtensionDataPath::new(
                "providers/0123456789abcdef0123456789abcdef/api-key.json".to_owned(),
            ),
        },
        ..plan()
    }
}

/// Proves an explicit deferred binding leaves a same-named available source
/// unmaterialized and writes no Secret record for any SetupStore target.
#[test]
fn deferred_named_setup_never_materializes_or_writes_secret_state() {
    for target in [
        ProfileTarget::State,
        ProfileTarget::Config,
        ProfileTarget::Stdout,
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = SetupStore::open_in(temp.path());
        let plan = deferred_named_plan();
        let source = temp.path().join("secrets/configured_key.yaml");
        std::fs::create_dir_all(source.parent().expect("source root")).expect("source root");
        std::fs::write(&source, "available-deferred-source").expect("available deferred source");

        store.apply_to(&plan, target).expect("deferred setup");
        assert_eq!(
            std::fs::read_to_string(&source).expect("unmodified source"),
            "available-deferred-source"
        );

        assert!(
            !temp
                .path()
                .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/api-key.json")
                .exists()
        );
        if target != ProfileTarget::Stdout {
            let profile = store
                .snapshot(&extension())
                .expect("snapshot")
                .profiles
                .pop()
                .expect("profile");
            assert_eq!(profile.contents, plan.settings);
        }
    }
}

/// Proves replacing an active profile with a future binding removes even a
/// same-identity stale credential after settings activation.
#[test]
fn deferred_named_replacement_removes_stale_same_identity_credential() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let direct = plan();
    store.apply(&direct).expect("direct setup");
    let credential = temp
        .path()
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json");
    assert!(credential.exists());

    let mut deferred = deferred_named_plan();
    deferred.provider = direct.provider;
    deferred.credential = CredentialSetup::DeferredNamed {
        path: tau_proto::ExtensionDataPath::new(
            "providers/0123456789abcdef0123456789abcdef/oauth.json".to_owned(),
        ),
    };
    store.apply(&deferred).expect("deferred replacement");

    assert!(!credential.exists());
}

fn direct_plan_with(settings_marker: &str, secret: &str) -> ProviderSetupPlan {
    ProviderSetupPlan {
        extension_instance: extension(),
        provider: provider(),
        settings: format!(
            "{{\"kind\":\"chatgpt\",\"marker\":\"{settings_marker}\",\"credential\":{{\"kind\":\"oauth\",\"identity\":\"0123456789abcdef0123456789abcdef\"}}}}"
        )
        .into_bytes(),
        credential: CredentialSetup::Stored {
            secret: SecretWrite {
                path: tau_proto::ExtensionDataPath::new(
                    "providers/0123456789abcdef0123456789abcdef/oauth.json".to_owned(),
                ),
                contents: SecretBytes::new(secret.as_bytes().to_vec()),
            },
            named_source: None,
        },
    }
}

/// Ensures a rename moves only a profile filename, preserving opaque credential
/// ownership and every profile byte, including unrelated harness configuration.
#[test]
fn rename_profile_keeps_credentials_and_harness_config_unchanged() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let plan = plan();
    let old_path = store
        .apply_to(&plan, ProfileTarget::Config)
        .expect("config setup")
        .expect("profile path");
    let profile_before = std::fs::read(&old_path).expect("profile");
    let harness = temp.path().join("config/harness.yaml");
    std::fs::write(&harness, "extensions: {}\n").expect("harness config");
    let harness_before = std::fs::read(&harness).expect("harness config");
    let credential = temp
        .path()
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json");
    let credential_before = std::fs::read(&credential).expect("credential");

    let source = store
        .rename_profile(
            &extension(),
            &provider(),
            &tau_proto::ProviderName::new("renamed"),
        )
        .expect("rename");

    assert_eq!(source, ProfileSource::Config);
    assert!(!old_path.exists());
    assert_eq!(
        std::fs::read(
            temp.path()
                .join("config/providers/provider-work/renamed.json")
        )
        .expect("renamed profile"),
        profile_before
    );
    assert_eq!(
        std::fs::read(&credential).expect("credential"),
        credential_before
    );
    assert_eq!(
        std::fs::read(&harness).expect("harness config"),
        harness_before
    );
}

/// Ensures a colliding target rejects before moving the source profile or
/// changing its stable opaque credential record.
#[test]
fn rename_profile_rejects_target_collision_without_partial_move() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let plan = plan();
    let old_path = store.apply(&plan).expect("state setup").expect("profile");
    let profile_before = std::fs::read(&old_path).expect("profile");
    let credential = temp
        .path()
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json");
    let credential_before = std::fs::read(&credential).expect("credential");
    let target = temp
        .path()
        .join("config/providers/provider-work/renamed.json");
    std::fs::create_dir_all(target.parent().expect("target parent")).expect("target parent");
    std::fs::write(&target, b"collision").expect("target profile");

    let error = store
        .rename_profile(
            &extension(),
            &provider(),
            &tau_proto::ProviderName::new("renamed"),
        )
        .expect_err("target collision");

    assert_eq!(error.kind(), ErrorKind::AlreadyExists);
    assert_eq!(
        std::fs::read(&old_path).expect("old profile"),
        profile_before
    );
    assert_eq!(
        std::fs::read(&credential).expect("credential"),
        credential_before
    );
}

/// Ensures replacing a profile retires its previous opaque credential so a
/// later removal leaves no inaccessible credential record behind.
#[test]
fn replacing_profile_retires_superseded_credential_identity() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let old = plan();
    store.apply(&old).expect("initial setup");
    let old_credential = temp
        .path()
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json");
    let replacement_identity =
        ProviderCredentialIdentity::parse("fedcba9876543210fedcba9876543210").expect("identity");
    let mut replacement = plan();
    replacement.settings = String::from_utf8(replacement.settings)
        .expect("settings text")
        .replace(
            "0123456789abcdef0123456789abcdef",
            replacement_identity.as_str(),
        )
        .into_bytes();
    let CredentialSetup::Stored { secret, .. } = &mut replacement.credential else {
        panic!("test profile stores credentials");
    };
    secret.path = ProviderCredentialSlot::OAuth.path(&replacement_identity);

    store.apply(&replacement).expect("replacement setup");

    assert!(!old_credential.exists());
    let replacement_credential = temp
        .path()
        .join("secrets/ext/provider-work/providers/fedcba9876543210fedcba9876543210/oauth.json");
    assert!(replacement_credential.exists());
    assert!(
        store
            .remove(&extension(), &provider())
            .expect("remove replacement")
    );
    assert!(!replacement_credential.exists());
}

/// Proves config replacement reaches its parent-directory durability barrier
/// after the new profile and credential are visible but before retiring the
/// superseded credential.
#[test]
fn config_replacement_syncs_parent_before_retiring_superseded_credential() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let old = plan();
    store
        .apply_to(&old, ProfileTarget::Config)
        .expect("initial config setup");
    let old_credential = temp
        .path()
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json");
    let replacement = replacement_plan();
    let replacement_credential = temp
        .path()
        .join("secrets/ext/provider-work/providers/fedcba9876543210fedcba9876543210/oauth.json");
    let profile = temp
        .path()
        .join("config/providers/provider-work/chatgpt.json");
    let (entered_tx, entered_rx) = mpsc::channel();
    let release = Arc::new(Barrier::new(2));
    let worker_store = SetupStore::open_in(temp.path())
        .with_config_persisted_pause(entered_tx, Arc::clone(&release));
    let worker =
        std::thread::spawn(move || worker_store.apply_to(&replacement, ProfileTarget::Config));

    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("replacement must reach config parent barrier");
    assert!(old_credential.exists());
    assert!(replacement_credential.exists());
    assert!(
        std::fs::read_to_string(&profile)
            .expect("visible replacement profile")
            .contains("fedcba9876543210fedcba9876543210")
    );
    release.wait();
    worker
        .join()
        .expect("replacement thread")
        .expect("config replacement");

    assert!(!old_credential.exists());
    assert!(replacement_credential.exists());
}

/// Proves a real config-parent open failure at the post-persist durability
/// barrier propagates without retiring either the old or new credential.
#[test]
fn config_parent_sync_failure_preserves_both_credentials() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    store
        .apply_to(&plan(), ProfileTarget::Config)
        .expect("initial config setup");
    let old_credential = temp
        .path()
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json");
    let replacement = replacement_plan();
    let replacement_credential = temp
        .path()
        .join("secrets/ext/provider-work/providers/fedcba9876543210fedcba9876543210/oauth.json");
    let profile_parent = temp.path().join("config/providers/provider-work");
    let moved_parent = temp.path().join("config/providers/provider-work-moved");
    let (entered_tx, entered_rx) = mpsc::channel();
    let release = Arc::new(Barrier::new(2));
    let worker_store = SetupStore::open_in(temp.path())
        .with_config_persisted_pause(entered_tx, Arc::clone(&release));
    let worker =
        std::thread::spawn(move || worker_store.apply_to(&replacement, ProfileTarget::Config));

    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("replacement must reach config parent barrier");
    assert_eq!(
        std::fs::read(&old_credential).expect("old credential before barrier failure"),
        b"typed-secret"
    );
    assert_eq!(
        std::fs::read(&replacement_credential)
            .expect("replacement credential before barrier failure"),
        b"replacement-secret"
    );
    std::fs::rename(&profile_parent, &moved_parent).expect("move published config parent");
    release.wait();
    let error = worker
        .join()
        .expect("replacement thread")
        .expect_err("config parent open must fail");

    assert_eq!(error.kind(), ErrorKind::NotFound);
    assert_eq!(
        std::fs::read(old_credential).expect("old credential after barrier failure"),
        b"typed-secret"
    );
    assert_eq!(
        std::fs::read(replacement_credential)
            .expect("replacement credential after barrier failure"),
        b"replacement-secret"
    );
    assert!(
        std::fs::read_to_string(moved_parent.join("chatgpt.json"))
            .expect("already published replacement profile")
            .contains("fedcba9876543210fedcba9876543210")
    );
}

/// Ensures dotfiles output cannot strand a config profile's opaque credential
/// before the caller has deployed a replacement profile.
#[test]
fn stdout_rejects_config_replacement_without_changing_credentials() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let plan = plan();
    store
        .apply_to(&plan, ProfileTarget::Config)
        .expect("config setup");
    let credential = temp
        .path()
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json");
    let before = std::fs::read(&credential).expect("credential");

    let error = store
        .apply_to(&plan, ProfileTarget::Stdout)
        .expect_err("stdout replacement");

    assert_eq!(error.kind(), ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&credential).expect("credential"), before);
}

/// Proves registration uses the exact scoped layout and private modes, then
/// removes both activation settings and credentials.
#[test]
fn apply_and_remove_use_scoped_private_layout() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let plan = plan();
    let settings = plan.settings.clone();
    store.apply(&plan).expect("apply");

    let settings_path = temp
        .path()
        .join("provider-state/provider-work/chatgpt.json");
    let secret_path = temp
        .path()
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json");
    assert_eq!(std::fs::read(&settings_path).expect("settings"), settings);
    assert_eq!(
        std::fs::read(&secret_path).expect("secret"),
        b"typed-secret"
    );
    assert_eq!(
        std::fs::metadata(&settings_path)
            .expect("settings metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&secret_path)
            .expect("secret metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    for directory in [
        temp.path().join("secrets"),
        temp.path().join("secrets/ext"),
        temp.path().join("secrets/ext/provider-work"),
        temp.path().join("secrets/ext/provider-work/providers"),
        temp.path()
            .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef"),
    ] {
        assert_eq!(
            std::fs::metadata(directory)
                .expect("private directory metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    assert!(store.remove(&extension(), &provider()).expect("remove"));
    assert!(!settings_path.exists());
    assert!(!secret_path.exists());
}

/// Proves list/status captures only credential slots belonging to the settings
/// generation and ignores orphan records.
#[test]
fn snapshot_pairs_active_settings_with_matching_credentials_only() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    store.apply(&plan()).expect("apply");
    let orphan = temp
        .path()
        .join("secrets/ext/provider-work/providers/orphan/api-key.json");
    std::fs::create_dir_all(orphan.parent().expect("orphan parent")).expect("orphan root");
    std::fs::write(&orphan, b"orphan").expect("orphan");

    let snapshot = store.snapshot(&extension()).expect("snapshot");

    assert_eq!(snapshot.profiles.len(), 1);
    assert_eq!(
        snapshot
            .credentials
            .get(&(identity(), ProviderCredentialSlot::OAuth)),
        Some(&b"typed-secret".to_vec())
    );
    assert!(
        snapshot
            .credentials
            .keys()
            .all(|(provider, _)| provider.as_str() != "orphan")
    );

    std::fs::remove_file(
        temp.path()
            .join("provider-state/provider-work/chatgpt.json"),
    )
    .expect("remove settings");
    let empty = store.snapshot(&extension()).expect("empty snapshot");
    assert!(empty.profiles.is_empty());
    assert!(empty.credentials.is_empty());
}

/// Proves setup inspection accepts empty and exact-limit credential records,
/// rejects one excess byte, and preserves missing-slot omission.
#[test]
fn credential_read_enforces_secret_file_limit_and_boundaries() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let secret_limit =
        usize::try_from(MAX_SECRET_DATA_FILE_BYTES).expect("Secret limit fits usize");
    let identity = identity();
    let oauth = credential_path(temp.path(), ProviderCredentialSlot::OAuth);
    std::fs::create_dir_all(oauth.parent().expect("credential parent")).expect("credential parent");

    for expected in [Vec::new(), b"small".to_vec(), vec![b'x'; secret_limit]] {
        std::fs::write(&oauth, &expected).expect("credential fixture");
        assert_eq!(
            store
                .credential(&extension(), &identity, ProviderCredentialSlot::OAuth)
                .expect("bounded credential"),
            expected
        );
    }

    std::fs::write(&oauth, vec![b'y'; secret_limit + 1]).expect("oversized credential");
    let error = store
        .credential(&extension(), &identity, ProviderCredentialSlot::OAuth)
        .expect_err("oversized credential must fail");
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert!(
        !error
            .to_string()
            .contains(temp.path().to_string_lossy().as_ref())
    );

    std::fs::remove_file(oauth).expect("remove oversized credential");
    let error = store
        .credential(&extension(), &identity, ProviderCredentialSlot::OAuth)
        .expect_err("missing credential");
    assert_eq!(error.kind(), ErrorKind::NotFound);
}

/// Proves both closed slots reject non-regular leaves, abort the whole active
/// snapshot, and release the instance and Secret locks after the error.
#[cfg(unix)]
#[test]
fn snapshot_rejects_non_regular_slots_and_releases_lifecycle_locks() {
    use fs2::FileExt as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    store.apply(&plan()).expect("active profile");
    let oauth = credential_path(temp.path(), ProviderCredentialSlot::OAuth);
    let api_key = credential_path(temp.path(), ProviderCredentialSlot::ApiKey);
    let original_oauth = std::fs::read(&oauth).expect("original OAuth credential");

    for malformed in [&api_key, &oauth] {
        if malformed.exists() {
            std::fs::remove_file(malformed).expect("remove regular slot");
        }
        std::fs::create_dir(malformed).expect("malformed directory slot");

        let error = match store.snapshot(&extension()) {
            Ok(_) => panic!("non-regular slot must fail the snapshot"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        let diagnostic = error.to_string();
        assert!(!diagnostic.contains("typed-secret"));
        assert!(!diagnostic.contains(temp.path().to_string_lossy().as_ref()));

        let settings_lock =
            ProviderSettingsInstanceLock::try_acquire_existing(temp.path(), None, "provider-work")
                .expect("instance lock attempt");
        assert!(matches!(
            settings_lock,
            ProviderSettingsLockAttempt::Acquired(_)
        ));
        drop(settings_lock);
        let secret_root = temp.path().join("secrets/ext/provider-work");
        let secret_lock = open_directory_no_follow(&secret_root).expect("Secret directory");
        secret_lock
            .try_lock_exclusive()
            .expect("Secret lock released after snapshot error");
        fs2::FileExt::unlock(&secret_lock).expect("unlock Secret directory");

        std::fs::remove_dir(malformed).expect("remove malformed directory");
        if malformed == &oauth {
            std::fs::write(&oauth, &original_oauth).expect("restore OAuth credential");
        }
        let snapshot = store.snapshot(&extension()).expect("recovered snapshot");
        assert_eq!(
            snapshot
                .credentials
                .get(&(identity(), ProviderCredentialSlot::OAuth)),
            Some(&original_oauth)
        );
        assert!(
            !snapshot
                .credentials
                .contains_key(&(identity(), ProviderCredentialSlot::ApiKey))
        );
    }
}

/// Proves stable leaf and ancestor symlinks cannot redirect setup credential
/// inspection to another regular file.
#[cfg(unix)]
#[test]
fn credential_read_rejects_leaf_and_ancestor_symlinks() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let oauth = credential_path(temp.path(), ProviderCredentialSlot::OAuth);
    std::fs::create_dir_all(oauth.parent().expect("credential parent")).expect("credential parent");
    let outside = temp.path().join("outside-secret");
    std::fs::write(&outside, b"outside").expect("outside fixture");
    symlink(&outside, &oauth).expect("leaf symlink");
    assert!(
        store
            .credential(&extension(), &identity(), ProviderCredentialSlot::OAuth)
            .is_err()
    );

    std::fs::remove_file(&oauth).expect("remove leaf symlink");
    let provider_dir = oauth.parent().expect("provider directory");
    std::fs::remove_dir(provider_dir).expect("remove provider directory");
    let outside_dir = temp.path().join("outside-provider");
    std::fs::create_dir(&outside_dir).expect("outside provider directory");
    std::fs::write(outside_dir.join("oauth.json"), b"outside").expect("outside credential");
    symlink(&outside_dir, provider_dir).expect("ancestor symlink");
    assert!(
        store
            .credential(&extension(), &identity(), ProviderCredentialSlot::OAuth)
            .is_err()
    );
}

/// Proves a writerless FIFO in the unused closed slot fails the whole snapshot
/// without allowing a blocking open to hang the test process.
#[cfg(unix)]
#[test]
fn snapshot_rejects_writerless_fifo_without_blocking() {
    const CHILD_MARKER: &str = "TAU_SETUP_STORE_FIFO_CHILD";
    const ROOT_ENV: &str = "TAU_SETUP_STORE_FIFO_ROOT";
    const TEST_NAME: &str = "setup_store::tests::snapshot_rejects_writerless_fifo_without_blocking";

    if std::env::var_os(CHILD_MARKER).is_some() {
        let root = PathBuf::from(std::env::var_os(ROOT_ENV).expect("child root"));
        let error = match SetupStore::open_in(&root).snapshot(&extension()) {
            Ok(_) => panic!("writerless FIFO must fail the snapshot"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert!(!error.to_string().contains(root.to_string_lossy().as_ref()));
        return;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    store.apply(&plan()).expect("active profile");
    let fifo = credential_path(temp.path(), ProviderCredentialSlot::ApiKey);
    make_fifo(&fifo);

    let child = Command::new(std::env::current_exe().expect("current test executable"))
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env(CHILD_MARKER, "1")
        .env(ROOT_ENV, temp.path())
        .spawn()
        .expect("spawn isolated FIFO snapshot");
    let status = wait_for_killable_child(child, Duration::from_secs(10))
        .expect("isolated FIFO snapshot timed out");
    assert!(status.success(), "isolated FIFO snapshot failed: {status}");

    std::fs::remove_file(fifo).expect("remove FIFO");
    let snapshot = store
        .snapshot(&extension())
        .expect("snapshot after FIFO removal");
    assert_eq!(snapshot.credentials.len(), 1);
}

/// Returns the canonical test credential path for one closed slot.
fn credential_path(root: &Path, slot: ProviderCredentialSlot) -> std::path::PathBuf {
    root.join("secrets/ext/provider-work")
        .join(slot.path(&identity()).as_str())
}

/// Creates one private writerless FIFO fixture.
#[cfg(unix)]
fn make_fifo(path: &Path) {
    let status = Command::new("mkfifo")
        .args(["-m", "600"])
        .arg(path)
        .status()
        .expect("run mkfifo");
    assert!(status.success(), "mkfifo failed: {status}");
}

/// Waits for an isolated child without polling; on timeout it kills and reaps
/// the child before returning.
#[cfg(unix)]
fn wait_for_killable_child(
    mut child: std::process::Child,
    timeout: Duration,
) -> Option<ExitStatus> {
    let pid = child.id();
    let (sender, receiver) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let status = child.wait();
        sender.send(status).expect("send child status");
    });
    let status = match receiver.recv_timeout(timeout) {
        Ok(status) => Some(status.expect("wait for isolated child")),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let kill = Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status()
                .expect("run kill for timed-out isolated child");
            assert!(
                kill.success(),
                "kill timed-out isolated child failed: {kill}"
            );
            receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("reap killed isolated child")
                .expect("wait for killed isolated child");
            None
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("isolated child waiter disconnected"),
    };
    waiter.join().expect("join isolated child waiter");
    status
}

/// Proves login publishes only the host-local Secret and leaves a portable
/// profile byte-for-byte unchanged without creating a shadow state profile.
#[test]
fn publish_credential_preserves_config_profile_without_state_shadow() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let plan = plan();
    let config_path = store
        .apply_to(&plan, ProfileTarget::Config)
        .expect("config setup")
        .expect("config path");
    let settings_before = std::fs::read(&config_path).expect("settings");
    let replacement = SecretWrite {
        path: ProviderCredentialSlot::ApiKey.path(&identity()),
        contents: SecretBytes::new(b"refreshed-secret".to_vec()),
    };

    store
        .publish_credential(
            &plan.extension_instance,
            &plan.provider,
            ProfileSource::Config,
            (&settings_before, &settings_before),
            &replacement,
            None,
        )
        .expect("credential publication");

    assert_eq!(
        std::fs::read(&config_path).expect("settings after"),
        settings_before
    );
    assert!(
        !temp
            .path()
            .join("provider-state/provider-work/chatgpt.json")
            .exists()
    );
    assert_eq!(
        store
            .credential(
                &plan.extension_instance,
                &identity(),
                ProviderCredentialSlot::ApiKey
            )
            .expect("credential"),
        b"refreshed-secret"
    );
}

/// Proves credential publication refuses changed bytes, moved ownership, and a
/// cross-source collision while preserving the previously active Secret.
#[test]
fn publish_credential_rejects_every_stale_profile_identity() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let plan = plan();
    let config_path = store
        .apply_to(&plan, ProfileTarget::Config)
        .expect("config setup")
        .expect("config path");
    let settings_before = std::fs::read(&config_path).expect("settings");
    let replacement = SecretWrite {
        path: ProviderCredentialSlot::OAuth.path(&identity()),
        contents: SecretBytes::new(b"new-secret".to_vec()),
    };
    let secret_before = store
        .credential(
            &plan.extension_instance,
            &identity(),
            ProviderCredentialSlot::OAuth,
        )
        .expect("credential");

    std::fs::write(&config_path, b"changed settings").expect("changed settings");
    for (label, expected_kind) in [
        ("changed bytes", ErrorKind::InvalidData),
        ("moved source", ErrorKind::InvalidData),
        ("cross-source collision", ErrorKind::AlreadyExists),
    ] {
        if label == "moved source" {
            std::fs::remove_file(&config_path).expect("remove config profile");
            std::fs::write(
                temp.path()
                    .join("provider-state/provider-work/chatgpt.json"),
                &settings_before,
            )
            .expect("state profile");
        } else if label == "cross-source collision" {
            std::fs::write(&config_path, &settings_before).expect("config duplicate");
        }
        let error = store
            .publish_credential(
                &plan.extension_instance,
                &plan.provider,
                ProfileSource::Config,
                (&settings_before, &settings_before),
                &replacement,
                None,
            )
            .expect_err(label);
        assert_eq!(error.kind(), expected_kind, "{label}");
        assert_eq!(
            store
                .credential(
                    &plan.extension_instance,
                    &identity(),
                    ProviderCredentialSlot::OAuth
                )
                .expect("credential after refusal"),
            secret_before,
            "{label}"
        );
    }
}

/// Proves login materializes the current named-source value rather than its
/// placeholder and preserves the old credential when later resolution fails.
#[test]
fn publish_credential_materializes_named_source_before_replacement() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let plan = plan();
    let config_path = store
        .apply_to(&plan, ProfileTarget::Config)
        .expect("config setup")
        .expect("config path");
    let settings = std::fs::read(config_path).expect("settings");
    std::fs::create_dir_all(temp.path().join("secrets")).expect("source root");
    let source_path = temp.path().join("secrets/setup_key.yaml");
    std::fs::write(&source_path, "resolved-value\n").expect("named source");
    let replacement = SecretWrite {
        path: ProviderCredentialSlot::ApiKey.path(&identity()),
        contents: SecretBytes::new(b"placeholder".to_vec()),
    };
    let source = NamedSecretSource {
        name: "setup_key".to_owned(),
        declaration: tau_config::settings::ExtensionSecretEntry { optional: false },
    };

    store
        .publish_credential(
            &plan.extension_instance,
            &plan.provider,
            ProfileSource::Config,
            (&settings, &settings),
            &replacement,
            Some(&source),
        )
        .expect("named publication");
    let before = store
        .credential(
            &plan.extension_instance,
            &identity(),
            ProviderCredentialSlot::ApiKey,
        )
        .expect("materialized credential");
    let parsed: crate::credential_record::ApiKeyCredential =
        tau_provider::credential_codec::decode(&before).expect("typed credential");
    assert_eq!(parsed.into_value(), "resolved-value");

    std::fs::remove_file(source_path).expect("remove source");
    store
        .publish_credential(
            &plan.extension_instance,
            &plan.provider,
            ProfileSource::Config,
            (&settings, &settings),
            &replacement,
            Some(&source),
        )
        .expect_err("missing named source");
    assert_eq!(
        store
            .credential(
                &plan.extension_instance,
                &identity(),
                ProviderCredentialSlot::ApiKey,
            )
            .expect("preserved credential"),
        before
    );
}

/// Proves direct credential-only publication accepts the exact Secret file
/// limit and rejects one extra byte without replacing the accepted record.
#[test]
fn publish_credential_enforces_direct_secret_file_limit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let plan = plan();
    let config_path = store
        .apply_to(&plan, ProfileTarget::Config)
        .expect("config setup")
        .expect("config path");
    let settings = std::fs::read(config_path).expect("settings");
    let secret_limit =
        usize::try_from(MAX_SECRET_DATA_FILE_BYTES).expect("Secret limit fits usize");
    let exact = SecretWrite {
        path: ProviderCredentialSlot::OAuth.path(&identity()),
        contents: SecretBytes::new(vec![b'x'; secret_limit]),
    };
    store
        .publish_credential(
            &plan.extension_instance,
            &plan.provider,
            ProfileSource::Config,
            (&settings, &settings),
            &exact,
            None,
        )
        .expect("exact-limit credential");
    let too_large = SecretWrite {
        path: ProviderCredentialSlot::OAuth.path(&identity()),
        contents: SecretBytes::new(vec![b'y'; secret_limit + 1]),
    };

    let error = store
        .publish_credential(
            &plan.extension_instance,
            &plan.provider,
            ProfileSource::Config,
            (&settings, &settings),
            &too_large,
            None,
        )
        .expect_err("oversized credential");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(
        store
            .credential(
                &plan.extension_instance,
                &identity(),
                ProviderCredentialSlot::OAuth,
            )
            .expect("preserved exact-limit credential"),
        exact.contents.expose()
    );
}

/// Proves named-source materialization applies the Secret file limit to the
/// fully serialized typed record and preserves the exact-limit winner.
#[test]
fn publish_credential_enforces_materialized_named_secret_file_limit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let plan = plan();
    let config_path = store
        .apply_to(&plan, ProfileTarget::Config)
        .expect("config setup")
        .expect("config path");
    let settings = std::fs::read(config_path).expect("settings");
    std::fs::create_dir_all(temp.path().join("secrets")).expect("source root");
    let source_path = temp.path().join("secrets/setup_key.yaml");
    // Use the same CBOR text length width as the near-limit key.
    let sample = "x".repeat(65536);
    let serialized_overhead =
        tau_provider::credential_codec::encode(&ApiKeyCredential::new(sample.clone()))
            .expect("typed credential")
            .len()
            - sample.len();
    let secret_limit =
        usize::try_from(MAX_SECRET_DATA_FILE_BYTES).expect("Secret limit fits usize");
    let exact_value = "x".repeat(secret_limit - serialized_overhead);
    std::fs::write(&source_path, &exact_value).expect("exact named source");
    let replacement = SecretWrite {
        path: ProviderCredentialSlot::ApiKey.path(&identity()),
        contents: SecretBytes::new(b"placeholder".to_vec()),
    };
    let source = NamedSecretSource {
        name: "setup_key".to_owned(),
        declaration: tau_config::settings::ExtensionSecretEntry { optional: false },
    };
    store
        .publish_credential(
            &plan.extension_instance,
            &plan.provider,
            ProfileSource::Config,
            (&settings, &settings),
            &replacement,
            Some(&source),
        )
        .expect("exact-limit named credential");
    let before = store
        .credential(
            &plan.extension_instance,
            &identity(),
            ProviderCredentialSlot::ApiKey,
        )
        .expect("exact-limit credential");
    assert_eq!(before.len(), secret_limit);

    std::fs::write(&source_path, format!("{exact_value}x")).expect("oversized named source");
    let error = store
        .publish_credential(
            &plan.extension_instance,
            &plan.provider,
            ProfileSource::Config,
            (&settings, &settings),
            &replacement,
            Some(&source),
        )
        .expect_err("oversized named credential");

    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(
        store
            .credential(
                &plan.extension_instance,
                &identity(),
                ProviderCredentialSlot::ApiKey,
            )
            .expect("preserved credential"),
        before
    );
}

/// Proves list/status holds the instance lock across settings and credential
/// reads, so a concurrent replacement yields a complete old snapshot followed
/// by a complete new registration.
#[test]
fn snapshot_cannot_mix_concurrent_replacement_generations() {
    let temp = tempfile::tempdir().expect("tempdir");
    SetupStore::open_in(temp.path())
        .apply(&direct_plan_with("old", "old-secret"))
        .expect("old apply");
    let snapshot_entered = Arc::new(Barrier::new(2));
    let release_snapshot = Arc::new(Barrier::new(2));
    let state = temp.path().to_path_buf();
    let worker_entered = Arc::clone(&snapshot_entered);
    let worker_release = Arc::clone(&release_snapshot);
    let snapshot = std::thread::spawn(move || {
        SetupStore::open_in(state)
            .with_acquired_pause(worker_entered, worker_release)
            .snapshot(&extension())
    });
    snapshot_entered.wait();

    let replacement_contended = Arc::new(Barrier::new(2));
    let worker_contended = Arc::clone(&replacement_contended);
    let state = temp.path().to_path_buf();
    let replacement = std::thread::spawn(move || {
        SetupStore::open_in(state)
            .with_contention(worker_contended)
            .apply(&direct_plan_with("new", "new-secret"))
    });
    replacement_contended.wait();
    release_snapshot.wait();

    let snapshot = snapshot.join().expect("snapshot thread").expect("snapshot");
    replacement
        .join()
        .expect("replacement thread")
        .expect("replacement");
    assert!(
        String::from_utf8(snapshot.profiles[0].contents.clone())
            .expect("settings")
            .contains("\"marker\":\"old\"")
    );
    assert_eq!(
        snapshot
            .credentials
            .get(&(identity(), ProviderCredentialSlot::OAuth)),
        Some(&b"old-secret".to_vec())
    );
    assert!(
        std::fs::read_to_string(
            temp.path()
                .join("provider-state/provider-work/chatgpt.json"),
        )
        .expect("new settings")
        .contains("\"marker\":\"new\"")
    );
    assert_eq!(
        std::fs::read(temp.path().join(
            "secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json"
        ),)
        .expect("new secret"),
        b"new-secret"
    );
}

/// Proves secret bytes never appear through ordinary diagnostic formatting.
#[test]
fn secret_bytes_debug_redacts_payload() {
    let debug = format!("{:?}", SecretBytes::new(b"never-print-this".to_vec()));
    assert!(!debug.contains("never-print-this"));
    assert!(debug.contains("len"));
}

/// Proves named-source resolution and publication happen while setup owns the
/// instance lifecycle lock, and settings remain the final activation write.
#[test]
fn named_apply_blocks_on_instance_lock_and_publishes_coherent_pair() {
    let temp = tempfile::tempdir().expect("tempdir");
    let settings_root = temp.path().join("provider-state/provider-work");
    std::fs::create_dir_all(&settings_root).expect("settings root");
    std::fs::create_dir_all(temp.path().join("secrets")).expect("source root");
    std::fs::write(
        temp.path().join("secrets/setup_key.yaml"),
        " named-value \n",
    )
    .expect("source");
    let lock = ProviderSettingsInstanceLock::acquire_existing(temp.path(), None, "provider-work")
        .expect("lock")
        .expect("existing root");
    let (sender, receiver) = mpsc::channel();
    let state = temp.path().to_path_buf();
    let barrier = Arc::new(Barrier::new(2));
    let worker_barrier = Arc::clone(&barrier);
    let worker = std::thread::spawn(move || {
        sender.send(
            SetupStore::open_in(state)
                .with_contention(worker_barrier)
                .apply(&named_plan()),
        )
    });

    barrier.wait();
    assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
    drop(lock);
    receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("setup completion")
        .expect("named apply");
    worker.join().expect("setup thread").expect("send result");

    let credential =
        std::fs::read(temp.path().join(
            "secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/api-key.json",
        ))
        .expect("credential");
    let credential: crate::credential_record::ApiKeyCredential =
        tau_provider::credential_codec::decode(&credential).expect("typed credential");
    assert_eq!(credential.into_value(), "named-value");
    assert!(
        temp.path()
            .join("provider-state/provider-work/chatgpt.json")
            .is_file()
    );
}

/// Proves setup fails before either activation boundary when its selected
/// required declaration has no value.
#[test]
fn missing_named_source_does_not_activate_settings_or_write_placeholder() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());

    let error = store
        .apply(&named_plan())
        .expect_err("missing required named source");

    assert!(error.to_string().contains("setup_key"));
    assert!(
        !temp
            .path()
            .join("provider-state/provider-work/chatgpt.json")
            .exists()
    );
    assert!(
        !temp
            .path()
            .join(
                "secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/api-key.json"
            )
            .exists()
    );
}

/// Proves removal of an orphan credential and first setup serialize even when
/// no provider settings file established an earlier generation.
#[test]
fn orphan_removal_racing_first_setup_leaves_one_complete_generation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let settings_root = temp.path().join("provider-state/provider-work");
    let secret = temp
        .path()
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json");
    std::fs::create_dir_all(secret.parent().expect("secret parent")).expect("secret root");
    std::fs::write(&secret, "orphan").expect("orphan credential");
    assert!(!settings_root.exists());
    let removal_entered = Arc::new(Barrier::new(2));
    let release_removal = Arc::new(Barrier::new(2));
    let state = temp.path().to_path_buf();
    let worker_removal_entered = Arc::clone(&removal_entered);
    let worker_release_removal = Arc::clone(&release_removal);
    let remove = std::thread::spawn(move || {
        SetupStore::open_in(state)
            .with_acquired_pause(worker_removal_entered, worker_release_removal)
            .remove(&extension(), &provider())
    });
    removal_entered.wait();
    assert!(settings_root.is_dir());

    let setup_contended = Arc::new(Barrier::new(2));
    let state = temp.path().to_path_buf();
    let worker_setup_contended = Arc::clone(&setup_contended);
    let setup = std::thread::spawn(move || {
        SetupStore::open_in(state)
            .with_contention(worker_setup_contended)
            .apply(&direct_plan_with("new", "new-secret"))
    });
    setup_contended.wait();
    release_removal.wait();
    remove.join().expect("remove thread").expect("remove");
    setup.join().expect("setup thread").expect("setup");

    let settings = settings_root.join("chatgpt.json");
    assert!(
        std::fs::read_to_string(settings)
            .expect("settings")
            .contains("\"marker\":\"new\"")
    );
    assert_eq!(std::fs::read(secret).expect("secret"), b"new-secret");
}

/// Proves removal waits for the same instance lock before deactivating
/// settings, then removes credentials in the universal settings-before-Secret
/// order.
#[test]
fn remove_blocks_on_instance_lock_and_removes_complete_registration() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    store.apply(&plan()).expect("apply");
    let lock = ProviderSettingsInstanceLock::acquire_existing(temp.path(), None, "provider-work")
        .expect("lock")
        .expect("existing root");
    let (sender, receiver) = mpsc::channel();
    let state = temp.path().to_path_buf();
    let barrier = Arc::new(Barrier::new(2));
    let worker_barrier = Arc::clone(&barrier);
    let worker = std::thread::spawn(move || {
        sender.send(
            SetupStore::open_in(state)
                .with_contention(worker_barrier)
                .remove(&extension(), &provider()),
        )
    });

    barrier.wait();
    assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
    drop(lock);
    assert!(
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("remove completion")
            .expect("remove")
    );
    worker.join().expect("remove thread").expect("send result");
    assert!(
        !temp
            .path()
            .join("provider-state/provider-work/chatgpt.json")
            .exists()
    );
    assert!(
        !temp
            .path()
            .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json")
            .exists()
    );
}

/// Proves a startup generation holding the instance lock observes the complete
/// old pair while replacement setup blocks, and the next generation observes
/// the complete new pair.
#[test]
fn setup_replacement_cannot_split_startup_generation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    store
        .apply(&direct_plan_with("old", "old-secret"))
        .expect("old apply");
    let lock = ProviderSettingsInstanceLock::acquire_existing(temp.path(), None, "provider-work")
        .expect("lock")
        .expect("existing root");
    let old_settings = std::fs::read(lock.root().join("chatgpt.json")).expect("old settings");
    let old_secret =
        std::fs::read(temp.path().join(
            "secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json",
        ))
        .expect("old secret");
    let (sender, receiver) = mpsc::channel();
    let state = temp.path().to_path_buf();
    let barrier = Arc::new(Barrier::new(2));
    let worker_barrier = Arc::clone(&barrier);
    let worker = std::thread::spawn(move || {
        sender.send(
            SetupStore::open_in(state)
                .with_contention(worker_barrier)
                .apply(&direct_plan_with("new", "new-secret")),
        )
    });

    barrier.wait();
    assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
    assert!(
        String::from_utf8(old_settings)
            .expect("UTF-8")
            .contains("\"marker\":\"old\"")
    );
    assert_eq!(old_secret, b"old-secret");
    drop(lock);
    receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("replacement completion")
        .expect("replacement");
    worker.join().expect("setup thread").expect("send result");

    assert!(
        std::fs::read_to_string(
            temp.path()
                .join("provider-state/provider-work/chatgpt.json"),
        )
        .expect("new settings")
        .contains("\"marker\":\"new\"")
    );
    assert_eq!(
        std::fs::read(temp.path().join(
            "secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json"
        ),)
        .expect("new secret"),
        b"new-secret"
    );
}

/// Proves a startup generation holding the instance lock sees the complete old
/// registration while removal blocks; a subsequent generation sees no active
/// settings even if credential cleanup were to fail.
#[test]
fn removal_cannot_split_startup_generation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    store.apply(&plan()).expect("apply");
    let lock = ProviderSettingsInstanceLock::acquire_existing(temp.path(), None, "provider-work")
        .expect("lock")
        .expect("existing root");
    assert!(lock.root().join("chatgpt.json").is_file());
    assert!(
        temp.path()
            .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json")
            .is_file()
    );
    let (sender, receiver) = mpsc::channel();
    let state = temp.path().to_path_buf();
    let barrier = Arc::new(Barrier::new(2));
    let worker_barrier = Arc::clone(&barrier);
    let worker = std::thread::spawn(move || {
        sender.send(
            SetupStore::open_in(state)
                .with_contention(worker_barrier)
                .remove(&extension(), &provider()),
        )
    });

    barrier.wait();
    assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
    drop(lock);
    assert!(
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("remove completion")
            .expect("remove")
    );
    worker.join().expect("remove thread").expect("send result");
    assert!(
        !temp
            .path()
            .join("provider-state/provider-work/chatgpt.json")
            .exists()
    );
}

/// Proves a leaf settings publication failure occurs after the secret write,
/// leaving an inactive orphan rather than an active registration without
/// credentials.
#[cfg(unix)]
#[test]
fn apply_failure_preserves_secret_first_boundary() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("tempdir");
    let settings_root = temp.path().join("provider-state/provider-work");
    std::fs::create_dir_all(&settings_root).expect("settings root");
    let outside = temp.path().join("outside.json");
    std::fs::write(&outside, "outside").expect("outside");
    symlink(&outside, settings_root.join("chatgpt.json")).expect("settings symlink");
    let store = SetupStore::open_in(temp.path());

    store
        .apply(&plan())
        .expect_err("settings publication must fail");

    assert_eq!(
        std::fs::read(temp.path().join(
            "secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef/oauth.json"
        ),)
        .expect("orphaned secret"),
        b"typed-secret"
    );
    assert_eq!(
        std::fs::read_to_string(&outside).expect("outside"),
        "outside"
    );
}

/// Proves a credential-removal failure occurs after settings disappear, so a
/// stale secret cannot remain activated by its settings record.
#[cfg(unix)]
#[test]
fn remove_failure_preserves_settings_first_boundary() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    store.apply(&plan()).expect("apply");
    let provider_dir = temp
        .path()
        .join("secrets/ext/provider-work/providers/0123456789abcdef0123456789abcdef");
    std::fs::remove_dir_all(&provider_dir).expect("remove provider directory");
    let outside = temp.path().join("outside");
    std::fs::create_dir(&outside).expect("outside");
    std::fs::write(outside.join("oauth.json"), "outside-secret").expect("outside secret");
    symlink(&outside, &provider_dir).expect("provider symlink");

    store
        .remove(&extension(), &provider())
        .expect_err("credential removal must fail");

    assert!(
        !temp
            .path()
            .join("provider-state/provider-work/chatgpt.json")
            .exists()
    );
    assert_eq!(
        std::fs::read(outside.join("oauth.json")).expect("outside secret"),
        b"outside-secret"
    );
}

/// While old profiles exist, setup must read and mutate that same generation.
#[test]
fn legacy_state_setup_writes_in_place_until_last_removal() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = SetupStore::open_in(temp.path());
    let legacy = temp.path().join("providers/provider-work");
    let current = temp.path().join("provider-state/provider-work");
    std::fs::create_dir_all(&legacy).expect("profile fixture");
    std::fs::write(legacy.join("other.json"), plan().settings).expect("profile fixture");
    store.apply(&plan()).expect("add beside legacy profile");
    assert_eq!(
        store
            .snapshot(&extension())
            .expect("snapshot")
            .profiles
            .len(),
        2
    );
    assert!(legacy.join("chatgpt.json").is_file());
    assert!(!current.exists());
    std::fs::remove_file(legacy.join("other.json")).expect("profile fixture");
    assert!(store.remove(&extension(), &provider()).expect("remove"));
    assert!(!legacy.join("chatgpt.json").exists());
    store.apply(&plan()).expect("fresh add");
    assert!(current.join("chatgpt.json").is_file());
}
