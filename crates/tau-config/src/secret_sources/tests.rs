use tempfile::TempDir;

use super::*;

/// Proves declaration optionality and invalid UTF-8 behavior are shared rather
/// than reimplemented by setup or harness startup.
#[test]
fn declared_secret_handles_optional_missing_and_invalid_utf8() {
    let temp = TempDir::new().expect("tempdir");
    let optional = ExtensionSecretEntry { optional: true };
    assert!(
        resolve_declared_secret(
            temp.path(),
            &SecretSources::default(),
            "provider-builtin",
            "missing",
            &optional,
        )
        .expect("optional")
        .is_none()
    );

    std::fs::create_dir(temp.path().join("secrets")).expect("secrets");
    std::fs::write(temp.path().join("secrets/bad.yaml"), [0xff]).expect("invalid UTF-8");
    assert!(
        resolve_declared_secret(
            temp.path(),
            &SecretSources::default(),
            "provider-builtin",
            "bad",
            &optional,
        )
        .is_err()
    );
}
