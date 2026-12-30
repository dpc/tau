//! Exact initial discovery expected by the isolated production-adapter fixture.

/// Render the fixture's sole built-in advertisement, not a second task turn.
pub(super) fn expected_message() -> String {
    let content = "Tau coding agent help: self-knowledge, configuration, debugging, source code, and community.";
    let item = tau_proto::DiscoveryContextItem {
        applies_to: None,
        authority: tau_proto::ContextAuthority::System,
        identity: "skill:tau-self-knowledge".to_owned(),
        version: blake3::hash(content.as_bytes()).to_hex().to_string(),
        content: content.to_owned(),
    };
    tau_proto::DiscoveryContextDelivery {
        notice_only: false,
        instruction_diffs: None,
        workdirs: vec![],
        scope: vec![item.reference()],
        items: vec![item],
        updated: Vec::new(),
    }
    .render()
}
