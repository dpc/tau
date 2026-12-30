use std::path::Path;
use std::process::{Command, Output};

use tau_proto::{HarnessInputMessage, MessageReader};

fn extension(cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tau-ext-shell"));
    command.current_dir(cwd);
    command
}

fn assert_sent_hello(output: &Output) {
    // With no Configure on stdin, Hello is the observable startup boundary.
    let mut reader = MessageReader::new(output.stdout.as_slice());
    assert!(
        matches!(
            reader.read_message().expect("read startup message"),
            Some(HarnessInputMessage::Hello(_))
        ),
        "missing Hello; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_rejected_before_hello(output: &Output, diagnostic: &str) {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(diagnostic), "unexpected stderr: {stderr}");
}

#[test]
fn startup_accepts_inherited_and_explicit_workdir() {
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(temp.path().join("project")).expect("project directory");
    assert_sent_hello(
        &extension(temp.path())
            .output()
            .expect("run with inherited cwd"),
    );
    assert_sent_hello(
        &extension(temp.path())
            .args(["--workdir", "project"])
            .output()
            .expect("run with relative workdir"),
    );
}

#[test]
fn startup_rejects_workdir_without_operand() {
    let temp = tempfile::tempdir().expect("tempdir");
    let output = extension(temp.path())
        .arg("--workdir")
        .output()
        .expect("run without workdir operand");
    assert_rejected_before_hello(&output, "--workdir requires a directory");
}

// The fixture needs a filesystem that accepts non-UTF-8 names; APFS does not.
#[cfg(target_os = "linux")]
#[test]
fn startup_checks_resolved_workdir_encoding_not_operand_encoding() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(temp.path().join("project")).expect("project directory");
    let alias = OsStr::from_bytes(b"alias-\xff");
    symlink("project", temp.path().join(alias)).expect("native path alias");
    let actual = OsStr::from_bytes(b"project-\xff");
    std::fs::create_dir(temp.path().join(actual)).expect("native project directory");

    let start = |dir: &OsStr| {
        extension(temp.path())
            .arg("--workdir")
            .arg(dir)
            .output()
            .expect("run with native path")
    };
    assert_sent_hello(&start(alias));
    assert_rejected_before_hello(&start(actual), "path is not valid UTF-8");
}
