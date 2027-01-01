use tempfile::TempDir;

use super::*;

const GENERIC: ShellCommandOrigin = ShellCommandOrigin::Agent(crate::tools::ShellSurface::Generic);

/// The wrapper must see the correct interpreter even when sh is itself Bash.
#[test]
fn shell_prefix_preserves_surface_defaults_and_explicit_command() {
    for (origin, default) in [
        (GENERIC, "bash"),
        (
            ShellCommandOrigin::Agent(crate::tools::ShellSurface::ChatGpt),
            "sh",
        ),
        (ShellCommandOrigin::User, "sh"),
    ] {
        for explicit in [None, Some("sh"), Some("/custom shell")] {
            let mut input = serde_json::json!({"prefix":["printf", "%s|"]});
            if let Some(value) = explicit {
                input["command"] = value.into();
            }
            let config: ShellConfig = serde_json::from_value(input).expect("config");
            let output = config.command_for(origin, "a b").output().expect("wrapper");
            assert_eq!(
                String::from_utf8(output.stdout).expect("text"),
                format!("{}|-c|a b|", explicit.unwrap_or(default))
            );
        }
    }
}

/// Ensures the raw integer-second configuration field has the same default and
/// accepted zero/value forms while shell dispatch retains a unit-safe duration.
#[test]
fn user_command_timeout_config_decodes_integer_seconds_to_duration() {
    assert_eq!(
        ShellConfig::default().user_command_timeout,
        Duration::from_secs(60 * 60)
    );

    let configured: ShellConfig = serde_json::from_value(serde_json::json!({
        "user_command_timeout_secs": 17
    }))
    .expect("parse integer-second timeout");
    assert_eq!(configured.user_command_timeout, Duration::from_secs(17));

    let zero: ShellConfig = serde_json::from_value(serde_json::json!({
        "user_command_timeout_secs": 0
    }))
    .expect("parse zero timeout");
    assert_eq!(zero.user_command_timeout, Duration::ZERO);
}

/// Ensures omission preserves unrestricted behavior without requiring the
/// supplied cwd to exist.
#[test]
fn absent_allowlist_does_not_touch_or_restrict_the_workdir() {
    let config = ShellConfig::default();
    assert_eq!(
        config
            .authorize("anything", Path::new("/definitely/missing/tau-cwd"))
            .expect("absent allowlist is unrestricted"),
        None
    );
}

/// Ensures omitted command enforcement preserves the existing shell prompt
/// without an allowlist declaration.
#[test]
fn absent_allowlist_omits_the_prompt_fragment() {
    assert_eq!(ShellConfig::default().allowlist_prompt_fragment(), None);
}

/// Ensures an enabled allowlist renders its typed command selectors and paired
/// canonical-workdir selectors rather than claiming they are literal commands.
#[test]
fn allowlist_prompt_lists_typed_selector_pairs() {
    let config: ShellConfig = serde_json::from_value(serde_json::json!({
        "allowlist": [
            {
                "workdir": "/srv/project/**",
                "command": "cargo *"
            },
            {
                "workdir": "/srv/project",
                "command_regex": "jj (?:log|show)"
            }
        ]
    }))
    .expect("parse allowlist");

    assert_eq!(
        config.allowlist_prompt_fragment(),
        Some(
            "Shell command enforcement is enabled. A raw shell command and its \
             canonical effective workdir must both match one selector pair:\n\
             - command_glob: \"cargo *\"; workdir: \"/srv/project/**\"\n\
             - command_regex: \"jj (?:log|show)\"; workdir: \"/srv/project\""
                .to_owned()
        )
    );
}

/// Ensures optional rule descriptions use the same JSON-safe presentation on
/// denials and brace-safe presentation in the model prompt.
#[test]
fn allowlist_description_renders_safely_on_both_surfaces() {
    let workdir = TempDir::new().expect("workdir");
    let description = "Use \"jj log\"\\only.\n\t\u{1f} {{literal}} café";
    let config: ShellConfig = serde_json::from_value(serde_json::json!({
        "allowlist": [{
            "workdir": workdir.path().display().to_string(),
            "command_regex": "jj log",
            "description": description
        }]
    }))
    .expect("parse described allowlist");

    let prompt = config
        .allowlist_prompt_fragment()
        .expect("enabled allowlist has a prompt fragment");
    assert!(prompt.contains(
        r#"description: "Use \"jj log\"\\only.\n\t\u001f \u007b\u007bliteral\u007d\u007d café""#
    ));
    assert!(!prompt.contains("{{literal}}"));

    let error = config
        .authorize("denied-command-sentinel", workdir.path())
        .expect_err("command must be denied");
    assert!(error.contains(r#"description: "Use \"jj log\"\\only.\n\t\u001f {{literal}} café""#));
    assert!(!error.contains("denied-command-sentinel"));
}

/// Ensures an explicit empty allowlist states the total command denial instead
/// of making an enabled guardrail appear unrestricted.
#[test]
fn empty_allowlist_prompt_states_that_all_commands_are_denied() {
    let config: ShellConfig =
        serde_json::from_value(serde_json::json!({ "allowlist": [] })).expect("parse allowlist");

    assert_eq!(
        config.allowlist_prompt_fragment(),
        Some(
            "Shell command enforcement is enabled. A raw shell command and its \
             canonical effective workdir must both match one selector pair:\n\
             - none (all shell commands are denied)"
                .to_owned()
        )
    );
}

/// Ensures prompt presentation has stable set ordering while execution retains
/// the configured authored-rule order and duplicates.
#[test]
fn allowlist_prompt_sorts_and_deduplicates_selector_pairs() {
    let config: ShellConfig = serde_json::from_value(serde_json::json!({
        "allowlist": [
            {
                "workdir": "/srv/z",
                "command_regex": "z"
            },
            {
                "workdir": "/srv/a",
                "command": "a"
            },
            {
                "workdir": "/srv/z",
                "command_regex": "z"
            }
        ]
    }))
    .expect("parse allowlist");

    let prompt = config
        .allowlist_prompt_fragment()
        .expect("enabled allowlist has a prompt fragment");
    assert_eq!(prompt.matches("command_regex: \"z\"").count(), 1);
    assert!(
        prompt.find("command_glob: \"a\"").expect("glob selector")
            < prompt.find("command_regex: \"z\"").expect("regex selector")
    );
}

/// Ensures prompt de-duplication compares the complete rendered rule while
/// denial diagnostics retain authored order and duplicates.
#[test]
fn allowlist_description_participates_in_prompt_identity_only() {
    let workdir = TempDir::new().expect("workdir");
    let workdir_text = workdir.path().display().to_string();
    let config: ShellConfig = serde_json::from_value(serde_json::json!({
        "allowlist": [
            { "workdir": workdir_text, "command": "jj *", "description": "first" },
            { "workdir": workdir_text, "command": "jj *", "description": "second" },
            { "workdir": workdir_text, "command": "jj *", "description": "first" }
        ]
    }))
    .expect("parse duplicate described rules");

    let prompt = config
        .allowlist_prompt_fragment()
        .expect("enabled allowlist has a prompt fragment");
    assert_eq!(prompt.matches(r#"description: "first""#).count(), 1);
    assert_eq!(prompt.matches(r#"description: "second""#).count(), 1);

    let error = config
        .authorize("denied", workdir.path())
        .expect_err("command must be denied");
    assert_eq!(error.matches(r#"description: "first""#).count(), 2);
    assert_eq!(error.matches(r#"description: "second""#).count(), 1);
    assert!(
        error.find(r#"description: "first""#).expect("first")
            < error.find(r#"description: "second""#).expect("second")
    );
}

/// Ensures valid glob braces remain the exact JSON-decoded selector while
/// escaping Handlebars delimiters before the selector reaches prompt assembly.
#[test]
fn allowlist_prompt_escapes_handlebars_delimiters_in_glob_selectors() {
    let config: ShellConfig = serde_json::from_value(serde_json::json!({
        "allowlist": [{
            "workdir": "/srv/project",
            "command": "{{cargo,jj}} *"
        }]
    }))
    .expect("parse nested-brace glob");

    let prompt = config
        .allowlist_prompt_fragment()
        .expect("enabled allowlist has a prompt fragment");
    let selector = r#""\u007b\u007bcargo,jj\u007d\u007d *""#;
    assert!(prompt.contains(&format!("command_glob: {selector}")));
    assert_eq!(
        serde_json::from_str::<String>(selector).expect("selector JSON"),
        "{{cargo,jj}} *"
    );
    assert!(
        !prompt.contains("{{"),
        "selectors must stay literal when appended to a Handlebars template"
    );
}

/// Ensures command and workdir matchers bind as one conjunctive rule rather
/// than combining halves from different entries.
#[test]
fn allowlist_rules_bind_command_and_workdir_as_pairs() {
    let temp = TempDir::new().expect("tempdir");
    let other = TempDir::new().expect("other tempdir");
    let config: ShellConfig = serde_json::from_value(serde_json::json!({
        "allowlist": [
            {
                "workdir": temp.path().display().to_string(),
                "command": "cargo *"
            },
            {
                "workdir": other.path().display().to_string(),
                "command": "jj status"
            }
        ]
    }))
    .expect("parse allowlist");

    assert!(
        config
            .authorize("cargo test", temp.path())
            .expect("matching pair")
            .is_some()
    );
    let error = config
        .authorize("jj status", temp.path())
        .expect_err("split pair must not authorize");
    assert!(error.contains("allowed command/workdir rule pairs:"));
    assert!(error.contains(r#"command_glob: "cargo *""#));
    assert!(error.contains(&format!(r#"workdir: "{}""#, temp.path().display())));
}

/// Ensures the documented `jj` regular expression accepts only the intended
/// raw command language at each length and shell-syntax boundary.
#[test]
fn command_regex_matches_only_the_documented_jj_language() {
    let temp = TempDir::new().expect("tempdir");
    let config: ShellConfig = serde_json::from_value(serde_json::json!({
        "allowlist": [{
            "workdir": temp.path().display().to_string(),
            "command_regex": "jj (?:log|show [a-z]{6,32})"
        }]
    }))
    .expect("parse regex allowlist");

    for command in [
        "jj log",
        "jj show abcdef",
        "jj show abcdefghijklmnopqrstuvwxyzabcdef",
    ] {
        assert!(
            config
                .authorize(command, temp.path())
                .expect("permitted command")
                .is_some(),
            "{command:?} must match"
        );
    }
    for command in [
        "jj show abcde",
        "jj show abcdefghijklmnopqrstuvwxyzabcdefg",
        "jj show ABCDEF",
        "jj show abcde1",
        "jj show abcdéf",
        " jj log",
        "jj  log",
        "jj log ",
        "jj log\n",
        "jj log --no-pager",
        "jj show abcdef extra",
        "jj log | cat",
        "jj log >output",
        "jj log $(true)",
        "jj log `true`",
        "jj log; true",
        "jj log && true",
        "jj log || true",
    ] {
        assert!(
            config.authorize(command, temp.path()).is_err(),
            "{command:?} must be denied"
        );
    }
}

/// Ensures regex rules implicitly use absolute anchors even when multiline mode
/// would make ordinary line anchors accept a substring.
#[test]
fn command_regex_uses_implicit_absolute_whole_string_anchors() {
    let temp = TempDir::new().expect("tempdir");
    let config: ShellConfig = serde_json::from_value(serde_json::json!({
        "allowlist": [{
            "workdir": temp.path().display().to_string(),
            "command_regex": "(?m)^printf allowed$"
        }]
    }))
    .expect("parse regex allowlist");

    assert!(
        config
            .authorize("printf allowed", temp.path())
            .expect("whole command matches")
            .is_some()
    );
    assert!(
        config
            .authorize("printf allowed\nprintf denied", temp.path())
            .is_err(),
        "multiline mode must not weaken implicit absolute anchors"
    );
}

/// Ensures regex configuration stays case-sensitive even if an authored inline
/// flag attempts to weaken that stated allowlist invariant.
#[test]
fn command_regex_rejects_case_insensitive_inline_flags() {
    let error = serde_json::from_value::<ShellConfig>(serde_json::json!({
        "allowlist": [{
            "workdir": "/tmp/**",
            "command_regex": "(?i)jj log"
        }]
    }))
    .expect_err("case-insensitive regex must fail configuration");
    assert!(
        error
            .to_string()
            .contains("shell allowlist command regex must remain case-sensitive")
    );

    for pattern in [r"(?-i:jj log)", "(?x)# (?i)\njj\\x20log"] {
        let config: ShellConfig = serde_json::from_value(serde_json::json!({
            "allowlist": [{
                "workdir": "/tmp",
                "command_regex": pattern
            }]
        }))
        .expect("syntax-aware validation must accept case-sensitive regex");
        assert!(
            config
                .authorize("jj log", Path::new("/tmp"))
                .expect("accepted case-sensitive regex")
                .is_some()
        );
    }
}

/// Ensures command matching is anchored over the raw string while treating
/// separators and newlines as ordinary characters.
#[test]
fn command_globs_match_the_whole_raw_multiline_string() {
    let temp = TempDir::new().expect("tempdir");
    let config: ShellConfig = serde_json::from_value(serde_json::json!({
        "allowlist": [{
            "workdir": temp.path().display().to_string(),
            "command": "printf *"
        }]
    }))
    .expect("parse allowlist");

    assert!(
        config
            .authorize("printf a/b\nprintf second", temp.path())
            .expect("star spans separators and newline")
            .is_some()
    );
    assert!(
        config
            .authorize("x printf value", temp.path())
            .expect_err("glob is whole-string anchored")
            .contains("denied by configured allowlist")
    );
    assert!(
        config
            .authorize("Printf value", temp.path())
            .expect_err("matching is case-sensitive")
            .contains("denied by configured allowlist")
    );
}

/// Ensures workdir stars remain component-aware while double stars cross
/// multiple canonical path components.
#[test]
fn workdir_globs_distinguish_single_and_recursive_stars() {
    let temp = TempDir::new().expect("tempdir");
    let nested = temp.path().join("one/two");
    std::fs::create_dir_all(&nested).expect("create nested cwd");
    let single: ShellConfig = serde_json::from_value(serde_json::json!({
        "allowlist": [{
            "workdir": format!("{}/*", temp.path().display()),
            "command": "*"
        }]
    }))
    .expect("single-star config");
    let recursive: ShellConfig = serde_json::from_value(serde_json::json!({
        "allowlist": [{
            "workdir": format!("{}/**", temp.path().display()),
            "command": "*"
        }]
    }))
    .expect("recursive config");

    assert!(
        single
            .authorize("true", &nested)
            .expect_err("single star cannot cross components")
            .contains("denied")
    );
    assert!(
        recursive
            .authorize("true", &nested)
            .expect("double star crosses components")
            .is_some()
    );
}

/// Ensures an explicitly empty allowlist denies every command and discloses
/// that no paired rules are configured.
#[test]
fn empty_allowlist_denies_all_with_stable_diagnostic() {
    let temp = TempDir::new().expect("tempdir");
    let config: ShellConfig =
        serde_json::from_value(serde_json::json!({ "allowlist": [] })).expect("parse allowlist");
    let error = config
        .authorize("echo denied", temp.path())
        .expect_err("empty allowlist denies all");
    assert_eq!(
        error,
        format!(
            "shell command denied by configured allowlist: no rule matched workdir {} and command\nallowed command/workdir rule pairs:\n- none",
            temp.path().canonicalize().expect("canonical").display()
        )
    );
}

/// Ensures malformed, incomplete, and relative allowlist rules fail during
/// configuration instead of silently widening execution.
#[test]
fn malformed_allowlist_rules_fail_configuration() {
    for (value, expected) in [
        (serde_json::json!({ "allowlist": null }), "sequence"),
        (
            serde_json::json!({ "allowlist": [{ "workdir": "/tmp/**" }] }),
            "command",
        ),
        (
            serde_json::json!({ "allowlist": [{ "workdir": "relative/**", "command": "*" }] }),
            "must be absolute",
        ),
        (
            serde_json::json!({ "allowlist": [{ "workdir": "/tmp/[", "command": "*" }] }),
            "invalid shell allowlist workdir glob",
        ),
        (
            serde_json::json!({ "allowlist": [{ "workdir": "/tmp/**", "command": "[" }] }),
            "invalid shell allowlist command glob",
        ),
        (
            serde_json::json!({ "allowlist": [{ "workdir": "/tmp/**", "command": "*", "extra": true }] }),
            "unknown field",
        ),
    ] {
        let error = serde_json::from_value::<ShellConfig>(value).expect_err("malformed rule");
        assert!(error.to_string().contains(expected), "{error}");
    }
}

/// Ensures exactly one command matcher is required, invalid regular expressions
/// fail closed, and resource diagnostics remain stable at configuration time.
#[test]
fn command_matcher_choice_and_resource_bounds_fail_configuration() {
    let at_rule_limit = (0..MAX_SHELL_ALLOWLIST_RULES)
        .map(|_| serde_json::json!({ "workdir": "/tmp/**", "command": "*" }))
        .collect::<Vec<_>>();
    serde_json::from_value::<ShellConfig>(serde_json::json!({ "allowlist": at_rule_limit }))
        .expect("exact rule-count limit must be accepted");

    for description in [
        "x".repeat(MAX_SHELL_ALLOWLIST_DESCRIPTION_BYTES),
        "é".repeat(MAX_SHELL_ALLOWLIST_DESCRIPTION_BYTES / 2),
    ] {
        serde_json::from_value::<ShellConfig>(serde_json::json!({
            "allowlist": [{
                "workdir": "/tmp/**",
                "command": "*",
                "description": description
            }]
        }))
        .expect("exact authored-description limit must be accepted");
    }

    let mut too_many_rules = (0..MAX_SHELL_ALLOWLIST_RULES)
        .map(|_| serde_json::json!({ "workdir": "/tmp/**", "command": "*" }))
        .collect::<Vec<_>>();
    too_many_rules.push(serde_json::json!({
        "workdir": "/tmp/**",
        "command_regex": format!("a{{{MAX_SHELL_ALLOWLIST_COMPILE_BYTES}}}")
    }));

    let exact_workdir_pattern = format!("/{}", "x".repeat(MAX_SHELL_ALLOWLIST_PATTERN_BYTES - 1));
    for (field, pattern) in [
        ("workdir", exact_workdir_pattern),
        ("command", "x".repeat(MAX_SHELL_ALLOWLIST_PATTERN_BYTES)),
        (
            "command_regex",
            "x".repeat(MAX_SHELL_ALLOWLIST_PATTERN_BYTES),
        ),
    ] {
        let mut rule = serde_json::Map::new();
        rule.insert("workdir".to_owned(), serde_json::json!("/tmp/**"));
        rule.insert(field.to_owned(), serde_json::Value::String(pattern));
        if field == "workdir" {
            rule.insert("command".to_owned(), serde_json::json!("*"));
        }
        serde_json::from_value::<ShellConfig>(serde_json::json!({
            "allowlist": [rule]
        }))
        .expect("exact authored-pattern limit must be accepted");
    }

    let oversized_pattern = "x".repeat(MAX_SHELL_ALLOWLIST_PATTERN_BYTES + 1);
    let compiled_too_large = format!("a{{{}}}", MAX_SHELL_ALLOWLIST_COMPILE_BYTES);
    for (value, expected) in [
        (
            serde_json::json!({ "allowlist": [{ "workdir": "/tmp/**" }] }),
            "shell allowlist rule requires exactly one of `command` or `command_regex`",
        ),
        (
            serde_json::json!({
                "allowlist": [{
                    "workdir": "/tmp/**",
                    "command": "*",
                    "command_regex": ".*"
                }]
            }),
            "shell allowlist rule requires exactly one of `command` or `command_regex`",
        ),
        (
            serde_json::json!({
                "allowlist": [{ "workdir": "/tmp/**", "command_regex": "(" }]
            }),
            "invalid shell allowlist command regex",
        ),
        (
            serde_json::json!({
                "allowlist": [{ "workdir": "/tmp/**", "command": oversized_pattern }]
            }),
            "shell allowlist `command` must not exceed 2048 authored UTF-8 bytes",
        ),
        (
            serde_json::json!({
                "allowlist": [{
                    "workdir": format!("/{}", "x".repeat(MAX_SHELL_ALLOWLIST_PATTERN_BYTES)),
                    "command": "*"
                }]
            }),
            "shell allowlist `workdir` must not exceed 2048 authored UTF-8 bytes",
        ),
        (
            serde_json::json!({
                "allowlist": [{
                    "workdir": "/tmp/**",
                    "command_regex": oversized_pattern
                }]
            }),
            "shell allowlist `command_regex` must not exceed 2048 authored UTF-8 bytes",
        ),
        (
            serde_json::json!({
                "allowlist": [{
                    "workdir": "/tmp/**",
                    "command_regex": compiled_too_large
                }]
            }),
            "shell allowlist command regex compilation must not exceed 262144 bytes",
        ),
        (
            serde_json::json!({
                "allowlist": [{
                    "workdir": "/tmp/**",
                    "command": "*",
                    "description": format!(
                        "{}é",
                        "x".repeat(MAX_SHELL_ALLOWLIST_DESCRIPTION_BYTES - 1)
                    )
                }]
            }),
            "shell allowlist description must not exceed 1024 authored UTF-8 bytes",
        ),
        (
            serde_json::json!({ "allowlist": too_many_rules }),
            "shell allowlist permits at most 32 rules",
        ),
    ] {
        let error = serde_json::from_value::<ShellConfig>(value).expect_err("invalid allowlist");
        assert_eq!(error.to_string(), expected);
    }
}

/// Ensures YAML's recommended single-quoted scalar preserves regular-expression
/// escapes while strict command matcher selection remains active.
#[test]
fn command_regex_accepts_yaml_single_quoted_patterns() {
    let config: ShellConfig = serde_yaml_ng::from_str(
        r#"
allowlist:
  - workdir: /tmp
    command_regex: 'jj show [a-z]{6,32}\.json'
"#,
    )
    .expect("parse YAML regex allowlist");
    assert!(
        config
            .authorize("jj show abcdef.json", Path::new("/tmp"))
            .expect("matching YAML regex")
            .is_some()
    );
}

/// Ensures empty extra_env values implement the documented clear-variable
/// semantics instead of passing an empty string through to the child.
#[test]
fn empty_extra_env_removes_child_variable() {
    let mut extra_env = BTreeMap::new();
    extra_env.insert("HOME".to_owned(), String::new());
    let config = ShellConfig {
        extra_env,
        ..Default::default()
    };

    let output = config
        .command_for(GENERIC, "printf \"${HOME+set}\"")
        .env_remove("HOME")
        .output()
        .expect("spawn shell");
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");

    let output = config
        .spawn_isolated("printf \"${HOME+set}\"", GENERIC, None, false, false)
        .expect("spawn isolated shell")
        .child
        .wait_with_output()
        .expect("wait shell");
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
}

/// Exercises the child environment with controlled parents and no global env
/// edits.
#[test]
fn shell_agent_hint_follows_command_origin_and_environment() {
    for inherited in [None, Some(""), Some("outer-agent")] {
        let mut probe = Command::new(std::env::current_exe().expect("current test executable"));
        probe.args([
            "--exact",
            "config::tests::shell_agent_hint_subprocess",
            "--ignored",
            "--nocapture",
        ]);
        match inherited {
            Some(value) => probe.env("AI_AGENT", value),
            None => probe.env_remove("AI_AGENT"),
        };
        let output = probe.output().expect("run shell agent hint probe");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("shell agent hint verified"),
            "inherited AI_AGENT={inherited:?}: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Runs the shared shell spawn with each command origin and override.
#[test]
#[ignore = "subprocess fixture for controlled inherited AI_AGENT"]
fn shell_agent_hint_subprocess() {
    let inherited = std::env::var("AI_AGENT").ok();
    let agent_default = inherited
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or("tau");
    for (origin, configured, expected) in [
        (GENERIC, None, agent_default),
        (
            ShellCommandOrigin::User,
            None,
            inherited.as_deref().unwrap_or("unset"),
        ),
        (GENERIC, Some("configured-agent"), "configured-agent"),
        (GENERIC, Some(""), "unset"),
    ] {
        let mut config = ShellConfig::default();
        config
            .extra_env
            .insert("TAU_TEST_EXPECTED".to_owned(), expected.to_owned());
        if let Some(value) = configured {
            config
                .extra_env
                .insert("AI_AGENT".to_owned(), value.to_owned());
        }
        let status = config
            .spawn_isolated(
                r#"sh -c 'test "${AI_AGENT-unset}" = "$TAU_TEST_EXPECTED"'"#,
                origin,
                None,
                false,
                false,
            )
            .expect("spawn shell environment probe")
            .child
            .wait()
            .expect("wait for shell environment probe");
        assert!(status.success(), "expected AI_AGENT={expected:?}");
    }
    println!("shell agent hint verified");
}

/// Ensures the protected overlay wins over both inherited and ordinary
/// configured values while honoring explicit TERM, MANPAGER and BAT_PAGER.
#[test]
fn non_interactive_pager_overlay_has_final_precedence_and_narrow_scope() {
    let config: ShellConfig = serde_json::from_value(serde_json::json!({
        "extra_env": {
            "PAGER": "configured-pager",
            "GIT_PAGER": "configured-git-pager",
            "GH_PAGER": "configured-gh-pager",
            "SYSTEMD_PAGER": "configured-systemd-pager",
            "TERM": "tau-term",
            "JJ_PAGER": "configured-jj-pager",
            "MANPAGER": "configured-man-pager",
            "BAT_PAGER": "configured-bat-pager",
            "NEXTEST_PAGER": "configured-nextest-pager"
        }
    }))
    .expect("parse shell config");
    for (explicit, manpager, bat_pager) in [
        (false, "cat", "cat"),
        (true, "configured-man-pager", "configured-bat-pager"),
    ] {
        let mut config = config.clone();
        if !explicit {
            config.extra_env.remove("MANPAGER");
            config.extra_env.remove("BAT_PAGER");
        }
        let mut command = config.command_for(GENERIC,
            "printf '%s\\n' \"$PAGER\" \"$GIT_PAGER\" \"$GH_PAGER\" \"$SYSTEMD_PAGER\" \
             \"$TERM\" \"$JJ_PAGER\" \"$MANPAGER\" \"$BAT_PAGER\" \"$NEXTEST_PAGER\" \"${LESS-unset}\"",
        );
        command
            .env("PAGER", "inherited-pager")
            .env("GIT_PAGER", "inherited-git-pager")
            .env("MANPAGER", "inherited-man-pager")
            .env("BAT_PAGER", "inherited-bat-pager")
            .env("LESS", "--quit-if-one-screen --RAW-CONTROL-CHARS --no-init");
        config.apply_environment(&mut command, GENERIC);

        let output = command.output().expect("run environment probe");
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("cat\ncat\ncat\ncat\ntau-term\ncat\n{manpager}\n{bat_pager}\ncat\nunset\n")
        );
    }
}

/// Shell defaults ignore inherited terminal presentation preferences while
/// allowing an explicit config to set them.
#[test]
fn shell_isolation_normalizes_inherited_terminal_preferences() {
    let cleared = [
        "COLORTERM",
        "COLUMNS",
        "LINES",
        "CLICOLOR_FORCE",
        "FORCE_COLOR",
        "CARGO_TERM_COLOR",
    ];
    let test_vars = ["TERM", "NO_COLOR", "CLICOLOR"]
        .into_iter()
        .chain(cleared)
        .map(|name| format!("\"${{{name}-unset}}\""))
        .collect::<Vec<_>>()
        .join(" ");
    for (explicit, expected) in [
        (
            false,
            [
                "dumb", "1", "0", "unset", "unset", "unset", "unset", "unset", "unset",
            ],
        ),
        (
            true,
            [
                "xterm",
                "custom",
                "custom",
                "truecolor",
                "90",
                "25",
                "1",
                "1",
                "always",
            ],
        ),
    ] {
        let config = if explicit {
            serde_json::from_value(serde_json::json!({
                "extra_env": {
                    "TERM": "xterm", "NO_COLOR": "custom", "CLICOLOR": "custom",
                    "COLORTERM": "truecolor", "COLUMNS": "90", "LINES": "25",
                    "CLICOLOR_FORCE": "1", "FORCE_COLOR": "1", "CARGO_TERM_COLOR": "always"
                }
            }))
            .expect("parse explicit terminal preferences")
        } else {
            ShellConfig::default()
        };
        let mut command = config.command_for(GENERIC, &format!("printf '%s\\n' {test_vars}"));
        for name in ["TERM", "NO_COLOR", "CLICOLOR"].into_iter().chain(cleared) {
            command.env(name, "inherited");
        }
        apply_command_isolation(&mut command);
        config.apply_environment(&mut command, GENERIC);

        let output = command.output().expect("run terminal environment probe");
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).expect("UTF-8 probe output");
        assert_eq!(stdout.lines().collect::<Vec<_>>(), expected);
    }
}

/// Ensures the documented opt-out is explicit and leaves ordinary
/// `extra_env` pager and TERM choices intact.
#[test]
fn non_interactive_pager_opt_out_preserves_configured_environment() {
    let config: ShellConfig = serde_json::from_value(serde_json::json!({
        "non_interactive_pager": false,
        "extra_env": {
            "PAGER": "custom-pager",
            "GIT_PAGER": "custom-git-pager",
            "NEXTEST_PAGER": "custom-nextest-pager",
            "TERM": "custom-term"
        }
    }))
    .expect("parse shell config");
    let mut command = config.command_for(GENERIC,
        "printf '%s\\n' \"$PAGER\" \"$GIT_PAGER\" \"$NEXTEST_PAGER\" \"$TERM\" \"${LESS-unset}\" \"$MANPAGER\" \"$BAT_PAGER\"",
    );
    command
        .env("LESS", "--quit-if-one-screen")
        .env("MANPAGER", "inherited-man-pager")
        .env("BAT_PAGER", "inherited-bat-pager");
    config.apply_environment(&mut command, GENERIC);

    let output = command.output().expect("run opt-out probe");
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "custom-pager\ncustom-git-pager\ncustom-nextest-pager\ncustom-term\n--quit-if-one-screen\ninherited-man-pager\ninherited-bat-pager\n"
    );
}

/// Ensures directory-lock backend config keeps memory as the default while
/// accepting the opt-in filesystem backend and state directory.
#[test]
fn dir_lock_backend_config_defaults_memory_and_parses_filesystem() {
    assert_eq!(
        ExtConfig::default().dir_lock.backend,
        DirLockBackendConfig::Memory
    );

    let config: ExtConfig = serde_json::from_value(serde_json::json!({
        "dir_lock": {
            "enable": true,
            "backend": "filesystem",
            "state_dir": "/tmp/tau-dir-locks"
        }
    }))
    .expect("parse dir_lock backend config");

    assert_eq!(config.dir_lock.backend, DirLockBackendConfig::Filesystem);
    assert_eq!(
        config.dir_lock.state_dir,
        Some(PathBuf::from("/tmp/tau-dir-locks"))
    );
}
