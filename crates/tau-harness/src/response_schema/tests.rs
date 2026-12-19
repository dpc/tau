use super::ResponseValidator;

#[test]
fn object_keywords_ignore_key_order() {
    let cases = [
        (
            r#"{"const":{"outer":{"a":1,"b":2},"other":0}}"#,
            r#"{"other":0,"outer":{"b":2,"a":1}}"#,
        ),
        (r#"{"enum":[{"b":2,"a":1},{"a":3}]}"#, r#"{"a":1,"b":2}"#),
    ];
    for (schema, answer) in cases {
        let (_, validator) = ResponseValidator::compile(schema).expect("valid object schema");
        assert_eq!(validator.validate(answer), Ok(()), "{schema}");
    }
}

#[test]
fn unique_items_detects_reordered_object_duplicates() {
    let (_, validator) =
        ResponseValidator::compile(r#"{"uniqueItems":true}"#).expect("valid uniqueness schema");
    // Exercise both the pairwise and hash-based paths in jsonschema-value.
    for len in [2, 17] {
        let mut items: Vec<_> = (0..len).map(|i| format!(r#"{{"a":{i},"b":2}}"#)).collect();
        assert_eq!(
            validator.validate(&format!("[{}]", items.join(","))),
            Ok(())
        );

        items[len - 1] = r#"{"b":2,"a":0}"#.to_owned();
        let error = validator
            .validate(&format!("[{}]", items.join(",")))
            .expect_err("reordered object duplicates must fail");
        assert!(error.starts_with("uniqueItems failed"), "{error}");
    }
}
