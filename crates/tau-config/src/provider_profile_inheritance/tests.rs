use super::*;

#[test]
fn profile_inheritance_chain_uses_the_nearest_whole_field() {
    let parent = br#"{"inherits":"root","compat":{"parent":true},"credential":{"kind":"none"}}"#;
    let root = br#"{"models":[1,2],"compat":{"root":true},"base_url":"root","credential":{"kind":"api_key"}}"#;
    let name = ProviderName::new("child");
    let resolved = resolve_provider_profile(
        &name,
        br#"{"inherits":"parent","base_url":"child"}"#,
        |id| match id.as_str() {
            "parent" => Ok(Cow::Borrowed(parent)),
            "root" => Ok(Cow::Borrowed(root)),
            _ => Err(ProfileInheritanceError::MissingParent),
        },
    )
    .expect("chain");
    let value: Value = serde_json::from_slice(&resolved).expect("JSON");
    assert_eq!(
        value,
        serde_json::json!({
            "models":[1,2],
            "compat":{"parent":true},
            "base_url":"child"
        })
    );
}

#[test]
fn profile_inheritance_reports_indirect_cycles() {
    let name = ProviderName::new("child");
    let error = resolve_provider_profile(&name, br#"{"inherits":"parent"}"#, |_| {
        Ok(Cow::Borrowed(br#"{"inherits":"child"}"#))
    })
    .expect_err("cycle");
    assert_eq!(error, ProfileInheritanceError::Cycle);
}
