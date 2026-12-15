use std::path::Path;

use super::InterSessionPolicy;

/// Notice text is optional, preserves an explicitly configured empty value,
/// and rejects either direction above the approved 64 KiB bound.
#[test]
fn notices_preserve_optional_text_and_enforce_byte_limit() {
    let omitted = serde_yaml_ng::from_str::<InterSessionPolicy>("{}").expect("omitted notices");
    assert_eq!(omitted.outgoing_notice, None);
    assert_eq!(omitted.incoming_notice, None);

    let configured = serde_yaml_ng::from_str::<InterSessionPolicy>(
        "outgoing_notice: ''\nincoming_notice: recipient guidance\n",
    )
    .expect("configured notices");
    assert_eq!(configured.outgoing_notice.as_deref(), Some(""));
    assert_eq!(
        configured.incoming_notice.as_deref(),
        Some("recipient guidance")
    );

    let oversized = "x".repeat(tau_proto::INTER_SESSION_NOTICE_MAX_BYTES + 1);
    for field in ["outgoing_notice", "incoming_notice"] {
        let error =
            serde_yaml_ng::from_str::<InterSessionPolicy>(&format!("{field}: '{oversized}'\n"))
                .expect_err("oversized notice must fail");
        assert!(error.to_string().contains("64 KiB"), "{error}");
    }
}

/// Exact-worker review defaults on and requires an explicit false to disable.
#[test]
fn review_defaults_on_and_can_be_disabled() {
    let omitted = serde_yaml_ng::from_str::<InterSessionPolicy>("{}").expect("omitted review");
    assert!(omitted.review_direct_messages);

    let configured =
        serde_yaml_ng::from_str::<InterSessionPolicy>("review_direct_messages: false\n")
            .expect("configured review");
    assert!(!configured.review_direct_messages);
}

/// Ensures an absent grant denies while deny matches veto
/// access after the allow decision.
#[test]
fn allow_then_deny_precedence_is_explicit() {
    let unconfigured = InterSessionPolicy::default();
    assert!(!unconfigured.outgoing(Path::new("/local"), Path::new("/srv/work/private")));

    let policy: InterSessionPolicy = serde_yaml_ng::from_str(
        r#"
allow_project_roots: [/srv/**]
deny_project_roots: [/srv/**/private]
"#,
    )
    .expect("valid inter-session policy");
    assert!(policy.outgoing(Path::new("/local"), Path::new("/srv/work/public")));
    assert!(!policy.outgoing(Path::new("/local"), Path::new("/srv/work/private")));
    assert!(!policy.outgoing(Path::new("/local"), Path::new("/home/work/public")));
}

/// Ensures an explicitly empty allowlist denies every remote project rather
/// than behaving like an omitted list with other grants.
#[test]
fn explicit_empty_allowlist_denies_all() {
    let policy: InterSessionPolicy =
        serde_yaml_ng::from_str("allow_project_roots: []\npermissions: {outgoing: [{project_root: /local, allow_project_roots: [/srv/work]}]}\n").expect("empty allowlist");
    assert!(!policy.outgoing(Path::new("/local"), Path::new("/srv/work")));
}

/// Ensures project-root patterns are absolute, separator-aware path globs so
/// ambiguous relative or cross-directory single-star patterns fail closed.
#[test]
fn project_root_globs_are_absolute_and_separator_aware() {
    assert!(
        serde_yaml_ng::from_str::<InterSessionPolicy>("allow_project_roots: [relative/**]\n")
            .is_err()
    );
    let policy: InterSessionPolicy =
        serde_yaml_ng::from_str("allow_project_roots: [/srv/*]\n").expect("absolute glob");
    assert!(policy.outgoing(Path::new("/local"), Path::new("/srv/work")));
    assert!(!policy.outgoing(Path::new("/local"), Path::new("/srv/team/work")));
}

/// No implicit same-root grant; every matching constraint applies at both ends.
#[test]
fn inter_session_ordered_pair_requires_a_grant_without_any_veto() {
    let (a, b) = (Path::new("/a"), Path::new("/b"));
    assert!(!InterSessionPolicy::default().incoming(a, a));
    for (outgoing, incoming, expected) in [
        (
            "[]",
            "[{project_root: /b, allow_project_roots: [/a]}]",
            true,
        ),
        (
            "[{project_root: /a, deny_project_roots: [/c]}]",
            "[]",
            false,
        ),
        (
            "[{project_root: /a, deny_project_roots: [/c]}]",
            "[{project_root: /b, allow_project_roots: [/a]}]",
            true,
        ),
        (
            "[{project_root: /a, allow_project_roots: [/b]}]",
            "[{project_root: /b, deny_project_roots: [/a]}]",
            false,
        ),
        (
            "[{project_root: /a, allow_project_roots: [/b]}, {project_root: /**, allow_project_roots: [/c]}]",
            "[]",
            false,
        ),
    ] {
        let policy: InterSessionPolicy = serde_yaml_ng::from_str(&format!(
            "permissions:\n  incoming: {incoming}\n  outgoing: {outgoing}"
        ))
        .expect("ordered pair policy");
        assert_eq!(policy.outgoing(a, b), expected);
        assert_eq!(policy.incoming(b, a), expected);
        assert!(!policy.outgoing(b, a));
    }
}
