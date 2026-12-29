use std::io::{Error, ErrorKind, Read as _};
use std::process::Command;

use super::ShellProcess;

/// A device-restricted shell still runs noninteractively with both streams.
#[test]
fn unavailable_stdout_pty_falls_back_to_separate_pipes() {
    let mut command = Command::new("sh");
    command.args([
        "-c",
        "[ ! -t 0 ] && [ ! -t 1 ] && [ ! -t 2 ] && ! read -r input \
         && printf stdout && printf stderr >&2",
    ]);
    let process = ShellProcess::spawn_with(command, |_| {
        Err(Error::new(ErrorKind::PermissionDenied, "no PTY device"))
    })
    .expect("run shell without a PTY");
    assert!(
        process
            .child
            .wait_with_output()
            .expect("wait")
            .status
            .success()
    );

    let mut stdout = String::new();
    let mut stderr = String::new();
    process
        .stdout
        .expect("stdout")
        .read_to_string(&mut stdout)
        .expect("read stdout");
    process
        .stderr
        .expect("stderr")
        .read_to_string(&mut stderr)
        .expect("read stderr");
    assert_eq!(stdout, "stdout");
    assert_eq!(stderr, "stderr");
}
