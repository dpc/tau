use super::*;

#[test]
fn signal_during_export_prevents_success_and_preserves_prior_failure() {
    let control = ExecControl::new(Duration::ZERO);
    let export = || {
        control.interrupted.store(true, Ordering::Relaxed);
        Ok(())
    };
    assert!(matches!(
        control.finish_with_accounting(Ok(()), export),
        Err(CliError::Exec(ExecError::Interrupted))
    ));
    assert!(matches!(
        control.finish_with_accounting(Err(CliError::Exec(ExecError::Timeout(None))), export),
        Err(CliError::Exec(ExecError::Timeout(None)))
    ));
}

#[test]
fn response_schema_is_self_contained_and_requires_one_unambiguous_json_value()
-> Result<(), CliError> {
    let file = tempfile::NamedTempFile::new()?;
    let load = |source: &str| {
        std::fs::write(file.path(), source)?;
        response_schema::ResponseSchema::load(file.path())
    };
    let external = tempfile::NamedTempFile::new()?;
    std::fs::write(external.path(), "true")?;
    let external_ref = format!(r#"{{"$ref":"file://{}"}}"#, external.path().display());
    for invalid in [
        "{",
        r#"{"type":"bad"}"#,
        r#"{"$ref":"https://example.invalid/schema"}"#,
        &external_ref,
        r#"{"multipleOf":9007199254740993}"#,
        r#"{"properties":{"n":{"multipleOf":3e-40}}}"#,
        r#"{"maximum":1.00000000000000001}"#,
    ] {
        assert!(matches!(
            load(invalid),
            Err(CliError::Exec(ExecError::Input(_)))
        ));
    }
    let schema = load(
        r##"{"$defs":{"n":{"type":"number"}},"properties":{"a":{"$ref":"#/$defs/n"}},"required":["a"]}"##,
    )?;
    for invalid in [
        "",
        "```json\n42\n```",
        "{} {}",
        "{}",
        r#"{"a":"private"}"#,
        r#"{"a":1,"nested":[{"k":1,"\u006b":2}]}"#,
    ] {
        let fix = schema.correction(invalid, 0)?.expect("correction");
        assert!(!fix.contains("private"));
    }
    assert!(schema.correction(" {\"a\":1.5}\n", 0)?.is_none());
    let schema = load(r#"{"type":"integer"}"#)?;
    assert!(schema.correction("1.00000000000000001", 0)?.is_some());
    let schema =
        load(r##"{"$schema":"http://json-schema.org/draft-07/schema#","format":"email"}"##)?;
    assert!(schema.correction(r#""annotation""#, 0)?.is_none());
    let schema = load("true")?;
    for valid in [
        "null",
        "true",
        "42",
        "1.000e+03",
        "-0.00120",
        r#""1.00000000000000001""#,
        r#""text""#,
        "[]",
    ] {
        assert!(schema.correction(valid, 0)?.is_none());
    }
    Ok(())
}

#[test]
fn terminal_json_preserves_whitespace_and_decoded_strings() -> io::Result<()> {
    let json = "[\n\t\"a\u{85}\u{202e}b\"\r\n]";
    let mut bytes = Vec::new();
    write_terminal_json(&mut bytes, json)?;
    assert!(bytes.is_ascii());
    assert!(!bytes.contains(&b'\r'));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes)?,
        serde_json::from_str::<serde_json::Value>(json)?
    );
    Ok(())
}
