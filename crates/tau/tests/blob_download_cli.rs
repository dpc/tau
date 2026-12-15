use std::fs::{self, File, FileTimes};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use tau_proto::{BLOB_CHUNK_BYTES, BlobIdentity, BlobKey};
use tempfile::TempDir;

struct Offline {
    /// Isolated home for both state and staging fixtures.
    root: TempDir,
}

impl Offline {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("isolated roots"),
        }
    }

    fn stage_root(&self) -> PathBuf {
        self.root.path().join("state/blob-downloads")
    }

    /// Places a versioned original in the selected on-disk catalog.
    fn blob(
        &self,
        catalog: &str,
        name: Option<&str>,
        mime: Option<&str>,
        bytes: &[u8],
    ) -> (String, PathBuf) {
        let identity = BlobIdentity::metadata(name.map(str::to_owned), mime.map(str::to_owned))
            .expect("valid metadata");
        let digest = identity.digest(bytes).to_hex().to_string();
        let key = BlobKey::from_digest(&digest).expect("key");
        let object = self
            .root
            .path()
            .join("state/blobs")
            .join(catalog)
            .join(digest);
        fs::create_dir_all(&object).expect("object directory");
        fs::write(object.join("data"), bytes).expect("original bytes");
        fs::write(
            object.join("meta.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 3,
                "size": bytes.len(),
                "identity": identity,
                "last_put_at": 1,
            }))
            .expect("metadata JSON"),
        )
        .expect("object metadata");
        (format!("tau-blob:{key}"), object)
    }

    fn download(&self, uri: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tau"))
            .env_clear()
            .envs(tau_test_support::llvm_profile_environment())
            .env("TAU_PROVIDER_ALIASES", r#"{"old":"new"}"#)
            .env("TAU_MODEL_ALIASES", r#"{"old/model":"new/model"}"#)
            .env("TAU_HARNESS_RUNTIME_DIR", "/dev/null")
            .env(
                "TAU_HARNESS_CONFIG_FILE",
                self.root.path().join("missing.yaml"),
            )
            .env(
                "TAU_HARNESS_STATE_DIR",
                self.root.path().join("ignored-state"),
            )
            .current_dir(self.root.path())
            .args(["--harness-state-dir", "state", "blob", "download", uri])
            .output()
            .expect("run tau blob download")
    }

    fn check_file(&self, output: Output, name: &str, bytes: &[u8]) -> PathBuf {
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        let line = std::str::from_utf8(&output.stdout)
            .expect("UTF-8 output")
            .strip_suffix('\n')
            .expect("line terminator");
        assert!(!line.contains(['\r', '\n']));
        let path = Path::new(line);
        assert!(path.is_absolute());
        let stage = self.stage_root().canonicalize().expect("canonical staging");
        assert_eq!(path.parent().and_then(Path::parent), Some(stage.as_path()));
        assert_eq!(path.file_name().expect("basename"), name);
        assert_eq!(fs::read(path).expect("private file survives exit"), bytes);
        let mode = |path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode(path), 0o600);
        assert_eq!(mode(path.parent().expect("parent")), 0o700);
        path.to_owned()
    }
}

#[test]
fn downloads_known_originals_without_a_daemon() {
    let offline = Offline::new();
    let bytes = vec![0xa5; BLOB_CHUNK_BYTES + 30];
    let (uri, object) = offline.blob("blake3", Some("picture with spaces.png"), None, &bytes);
    let metadata = fs::read(object.join("meta.json")).expect("read initial age");
    let file = offline.check_file(offline.download(&uri), "picture with spaces.png", &bytes);
    assert_eq!(
        fs::read(object.join("meta.json")).expect("read age again"),
        metadata
    );
    assert_ne!(file, object.join("data"));

    File::open(file.parent().expect("stage directory"))
        .expect("open directory")
        .set_times(FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(7200)))
        .expect("expire old staging");

    let archive = b"\x28\xb5\x2f\xfdfixture archive";
    let (uri, _) = offline.blob(
        "transcript-objects",
        Some("my directory"),
        Some("application/vnd.tau.directory"),
        archive,
    );
    let fresh = offline.check_file(offline.download(&uri), "my directory.tar.zst", archive);
    assert!(!file.exists(), "later downloads prune expired stages");

    let text = b"the declared name is not a basename";
    let (uri, _) = offline.blob("blake3", Some("../escape\n.txt"), None, text);
    let fallback = format!("blob-{}.txt", uri.strip_prefix("tau-blob:").expect("URI"));
    offline.check_file(offline.download(&uri), &fallback, text);
    assert_eq!(
        fs::read(fresh).expect("fresh stage survives pruning"),
        archive
    );
}

#[test]
fn rejects_malformed_spellings_of_a_known_blob() {
    let offline = Offline::new();
    let (uri, _) = offline.blob("blake3", Some("known.txt"), None, b"present");
    let key = uri.strip_prefix("tau-blob:").expect("URI");
    let uppercase = key.to_ascii_uppercase();
    assert_ne!(key, uppercase, "fixture needs at least one hex letter");
    for invalid in [
        key.to_owned(),
        format!("<{uri}>"),
        format!("{uri}?query"),
        format!("{uri}#fragment"),
        format!("{uri}/"),
        format!("tau-blob://{key}"),
        format!("tau-blob:{uppercase}"),
    ] {
        assert_failed(&offline, &invalid);
    }
    assert!(!offline.stage_root().exists());
    offline.check_file(offline.download(&uri), "known.txt", b"present");
}

#[test]
fn rejects_missing_and_corrupt_originals_without_staging() {
    let offline = Offline::new();
    let (uri, object) = offline.blob("blake3", None, None, b"before");
    fs::write(object.join("data"), b"damage").expect("corrupt without changing size");

    assert_failed(&offline, &uri);
    assert_failed(&offline, "tau-blob:000000000000000000000000");
    assert!(!offline.stage_root().exists());
}

#[test]
fn refuses_to_stage_outside_the_selected_state_root() {
    let offline = Offline::new();
    let (uri, _) = offline.blob("blake3", None, None, b"present");
    let outside = offline.root.path().join("outside");
    fs::create_dir(&outside).expect("outside staging target");
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).expect("private target");
    std::os::unix::fs::symlink(&outside, offline.stage_root()).expect("symlink staging root");

    assert_failed(&offline, &uri);
    assert!(
        fs::read_dir(outside)
            .expect("target directory")
            .next()
            .is_none()
    );
}

/// Checks the failure side of the scripting contract.
fn assert_failed(offline: &Offline, uri: &str) {
    let output = offline.download(uri);
    assert!(!output.status.success(), "{uri}: {output:?}");
    assert!(output.stdout.is_empty(), "{uri}: {output:?}");
    assert!(!output.stderr.is_empty(), "{uri}: {output:?}");
}
