use serde_json::json;
use tau_template::{register_random_alphanumeric, register_stable_alphanumeric, renderer};

/// Keeps shared field, block, escaping, and subexpression behavior usable by
/// independent callers while preserving strict failures for absent fields.
#[test]
fn common_templates_keep_root_context_and_string_values() {
    let mut renderer = renderer();
    register_stable_alphanumeric(&mut renderer, |len, context| {
        Ok(context.data()["owner"].as_str().expect("owner").repeat(len))
    });
    let context = json!({"owner": "a", "role": "<engineer>", "nested": {"role": "nested"}});
    assert_eq!(
        renderer.render_template(
            "{{role}}/{{#with nested}}{{role}}-{{stable_alphanumeric 2}}{{/with}}/{{#if (eq (stable_alphanumeric 1) \"a\")}}yes{{/if}}",
            &context,
        ).expect("render shared operations"),
        "<engineer>/nested-aa/yes"
    );
    assert!(renderer.render_template("{{missing}}", &context).is_err());
    assert!(renderer.render_template("{{unknown 4}}", &context).is_err());
}

/// Preserves core's permissive argument grammar, including zero and ignored
/// extra arguments, without coupling the shared helper to an RNG.
#[test]
fn random_arguments_retain_legacy_meaning() {
    let mut renderer = renderer();
    register_random_alphanumeric(&mut renderer, |len, _| Ok(len.to_string()));
    for (args, expected) in [
        ("", "6"),
        ("4", "4"),
        ("0", "0"),
        ("-1", "6"),
        ("1.5", "6"),
        ("\"4\"", "6"),
        ("true", "6"),
        ("null", "6"),
        ("4 9", "4"),
        ("4 ignored=9", "4"),
    ] {
        assert_eq!(
            renderer
                .render_template(&format!("{{{{random_alphanumeric {args}}}}}"), &json!({}))
                .expect("render random helper"),
            expected,
            "{args}"
        );
    }
}

/// Stable identity lengths must fail closed instead of silently using random
/// helper defaults or accepting ignored options.
#[test]
fn stable_arguments_are_bounded_and_exact() {
    let mut renderer = renderer();
    register_stable_alphanumeric(&mut renderer, |len, _| Ok("a".repeat(len)));
    for len in [1, 4, 64] {
        assert_eq!(
            renderer
                .render_template(&format!("{{{{stable_alphanumeric {len}}}}}"), &json!({}))
                .expect("render stable helper"),
            "a".repeat(len)
        );
    }
    for args in [
        "",
        "0",
        "65",
        "-1",
        "1.5",
        "\"4\"",
        "true",
        "null",
        "4 9",
        "4 ignored=9",
    ] {
        assert!(
            renderer
                .render_template(&format!("{{{{stable_alphanumeric {args}}}}}"), &json!({}))
                .is_err(),
            "{args}"
        );
    }
}

/// Callers must be able to surface identity-domain failures rather than render
/// an empty or partially accepted identity.
#[test]
fn generation_errors_propagate() {
    let mut renderer = renderer();
    register_stable_alphanumeric(&mut renderer, |_, _| {
        Err(tau_template::RenderErrorReason::Other("owner unavailable".into()).into())
    });
    assert!(
        renderer
            .render_template("prefix-{{stable_alphanumeric 4}}", &json!({}))
            .expect_err("generation must fail")
            .to_string()
            .contains("owner unavailable")
    );
}
