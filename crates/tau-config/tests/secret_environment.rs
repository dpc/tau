//! Run capture in a real single-threaded entrypoint, outside libtest.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::process::Command;

use tau_config::secret_sources::{
    SecretSourceError, is_secret_environment_key, load_secret_sources, resolve_named_secret,
    take_secret_sources,
};

fn main() {
    if std::env::args().any(|arg| arg == "--ignored") {
        return;
    }
    if std::env::args().any(|arg| arg == "--list") {
        println!("one_shot_secret_environment: test");
        return;
    }
    if let Ok(case) = std::env::var("TAU_TEST_SECRET_ENV") {
        let retained = load_secret_sources();
        assert!(std::env::var_os("TAU_SECRET_API_KEY").is_some());
        // SAFETY: this executable starts no threads.
        #[allow(unsafe_code)]
        let taken = unsafe { take_secret_sources() };
        assert!(!std::env::vars_os().any(|(key, _)| is_secret_environment_key(&key)));
        assert!(std::env::vars_os().any(|(key, _)| key.as_encoded_bytes() == b"OTHER_\xff"));
        for result in [retained, taken] {
            match case.as_str() {
                "success" => {
                    let sources = result.expect("valid snapshot");
                    let debug = format!("{sources:?}");
                    assert!(debug.contains("api_key") && !debug.contains("env-canary"));
                    let temp = tempfile::tempdir().expect("tempdir");
                    std::fs::create_dir(temp.path().join("secrets")).expect("create secrets");
                    std::fs::write(temp.path().join("secrets/api_key.yaml"), "file")
                        .expect("write fallback");
                    assert_eq!(
                        resolve_named_secret(temp.path(), &sources, "Api_Key")
                            .expect("resolve token")
                            .as_deref(),
                        Some("env-canary")
                    );
                }
                "collision" => assert!(
                    matches!(result, Err(SecretSourceError::EnvironmentCollision(name)) if name == "api_key")
                ),
                "invalid" => assert!(
                    matches!(result, Err(SecretSourceError::InvalidName(name)) if name == "bad/name")
                ),
                "suffix" => assert!(matches!(
                    result,
                    Err(SecretSourceError::EnvironmentNameNotUnicode)
                )),
                "value" => {
                    let error = result.expect_err("invalid value");
                    assert!(matches!(
                        error,
                        SecretSourceError::EnvironmentValueNotUnicode
                    ));
                    assert!(!format!("{error:?}: {error}").contains("value-canary"));
                }
                _ => unreachable!(),
            }
        }
        return;
    }
    for (case, key, value) in [
        ("success", "OTHER".into(), "ok".into()),
        ("collision", "TAU_SECRET_api_key".into(), "two".into()),
        ("invalid", "TAU_SECRET_BAD/NAME".into(), "bad".into()),
        (
            "suffix",
            OsString::from_vec(b"TAU_SECRET_BAD\xff".to_vec()),
            "bad".into(),
        ),
        (
            "value",
            "TAU_SECRET_BAD".into(),
            OsString::from_vec(b"value-canary\xff".to_vec()),
        ),
    ] {
        let status = Command::new(std::env::current_exe().expect("test executable"))
            .env_clear()
            .env("TAU_TEST_SECRET_ENV", case)
            .env("TAU_SECRET_API_KEY", " env-canary \n")
            .env(OsString::from_vec(b"OTHER_\xff".to_vec()), "unrelated")
            .env(key, value)
            .status()
            .expect("run secret helper");
        assert!(status.success(), "{case}: {status}");
    }
}
