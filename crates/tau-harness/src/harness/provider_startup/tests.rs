use super::*;

/// A deployed parent and its keyless child keep raw bytes and separate
/// bindings.
#[cfg(unix)]
#[test]
fn provider_inheritance_keeps_named_binding_on_config_parent() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("temporary settings root");
    let config = temp.path().join("config");
    std::fs::create_dir(&config).expect("config");
    let deployed = temp.path().join("deployed.json");
    let parent = br#"{"kind":"chat_completions","models":[{"id":"test"}],"credential":{
        "kind":"api_key","identity":"0123456789abcdef0123456789abcdef",
        "source":{"kind":"named_secret","name":"ren-key"}}}"#;
    let child = br#"{"inherits":"ren","base_url":"http://localhost/v1",
        "unix_socket":"/run/ren.sock","credential":{"kind":"none"}}"#;
    std::fs::write(&deployed, parent).expect("deployed parent");
    symlink(&deployed, config.join("ren.json")).expect("deployed profile link");
    std::fs::write(config.join("ren-local.json"), child).expect("child");
    let settings = merged_settings_files(Some(config), None, true).expect("settings snapshot");
    assert_eq!(settings["ren.json"], parent);
    assert_eq!(settings["ren-local.json"], child);
    let bindings: Vec<_> = settings
        .iter()
        .filter_map(|(name, contents)| api_key_binding(name, contents))
        .collect();
    let [(provider, reference)] = bindings.as_slice() else {
        panic!("only the parent may bind a credential");
    };
    assert_eq!(provider.as_str(), "ren");
    assert_eq!(reference.named_source(), Some("ren-key"));
}

/// Discovery accepts a config dependency, never a link across ownership layers.
#[test]
fn provider_inheritance_preserves_profile_source_ownership() {
    let temp = tempfile::tempdir().expect("temporary settings roots");
    let config = temp.path().join("config");
    let state = temp.path().join("state");
    std::fs::create_dir(&config).expect("config");
    std::fs::create_dir(&state).expect("state");
    let parent = config.join("ren.json");
    let child = config.join("ren-local.json");
    std::fs::write(&parent, br#"{"credential":{"kind":"none"}}"#).expect("parent");
    std::fs::write(
        &child,
        br#"{"inherits":"ren","credential":{"kind":"none"}}"#,
    )
    .expect("child");
    assert!(merged_settings_files(Some(config.clone()), Some(&state), true).is_ok());

    std::fs::rename(&parent, state.join("ren.json")).expect("move parent to state");
    let error = merged_settings_files(Some(config.clone()), Some(&state), true)
        .expect_err("config parent cannot come from state");
    assert!(error.contains("cannot inherit from state"));

    std::fs::rename(&child, state.join("ren-local.json")).expect("move child to state");
    let error = merged_settings_files(Some(config), Some(&state), true)
        .expect_err("state child cannot inherit");
    assert!(error.contains("state provider profile 'ren-local.json' cannot inherit"));
}
