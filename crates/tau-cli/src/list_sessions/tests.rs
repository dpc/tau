use std::path::PathBuf;

use super::*;
use crate::cli as path_crate_cli;

fn session(session_id: &str, project_root: impl Into<PathBuf>) -> RunningSession {
    RunningSession {
        session_id: session_id
            .parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        project_root: project_root.into(),
    }
}

/// Bare output remains sorted, deduplicated, and headerless even
/// when multiple responsive harnesses report the same current session id.
#[test]
fn human_output_preserves_running_session_list_contract() {
    let output = render(
        &[
            session("z-session", "/work/z"),
            session("a_session", "/work/a"),
            session("a_session", "/work/duplicate"),
        ],
        &path_crate_cli::SessionListArgs::default(),
    )
    .expect("human output");

    assert_eq!(output, "a_session\nz-session\n");
}

/// JSON always emits one array with the two required stable fields and retains
/// one record per responsive harness so callers can detect duplicate
/// identities.
#[test]
fn json_output_preserves_each_responsive_harness_record() {
    let output = render(
        &[
            session("same-session", "/work/project"),
            session("same-session", "/work/project"),
        ],
        &crate::cli::SessionListArgs {
            dir: None,
            json: true,
        },
    )
    .expect("JSON output");

    let value: serde_json::Value = serde_json::from_str(&output).expect("valid JSON");
    assert_eq!(
        value,
        serde_json::json!([
            {
                "session_id": "same-session",
                "project_root": "/work/project"
            },
            {
                "session_id": "same-session",
                "project_root": "/work/project"
            }
        ])
    );
}

/// Directory filtering compares the already-canonical roots exactly rather than
/// admitting a parent, child, or textual-prefix path.
#[test]
fn directory_filter_matches_only_the_exact_project_root() {
    let output = render(
        &[
            session("parent", "/work"),
            session("exact", "/work/project"),
            session("child", "/work/project/child"),
            session("prefix", "/work/project-other"),
        ],
        &crate::cli::SessionListArgs {
            dir: Some(PathBuf::from("/work/project")),
            json: false,
        },
    )
    .expect("filtered output");

    assert_eq!(output, "exact\n");
}

struct Unwritable(io::ErrorKind);

impl Write for Unwritable {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(self.0.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Stderr does not change verified rows. A closed pipe succeeds; another
/// error fails even though the final diagnostic cannot be displayed either.
#[test]
fn session_list_warning_preserves_rows_and_handles_stderr_failures() {
    for (json, expected_stdout) in [
        (false, "verified\n"),
        (
            true,
            "[{\"session_id\":\"verified\",\"project_root\":\"/work/project\"}]\n",
        ),
    ] {
        let args = crate::cli::SessionListArgs { dir: None, json };
        let mut snapshot = RunningSessionSnapshot {
            sessions: vec![session("verified", "/work/project")],
            incomplete_claims: 0,
        };
        for (count, claims) in [
            (0, ""),
            (1, "1 contended runtime claim"),
            (3, "3 contended runtime claims"),
        ] {
            snapshot.incomplete_claims = count;
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            write_snapshot(&snapshot, &args, &mut stdout, &mut stderr).expect("listing");
            assert_eq!(stdout, expected_stdout.as_bytes());
            if count == 0 {
                assert!(stderr.is_empty());
            } else {
                assert_eq!(
                    stderr,
                    format!("warning: omitted {claims} that did not complete compatible exact-session admission\n").as_bytes(),
                );
            }
        }

        let mut stdout = Vec::new();
        write_snapshot(
            &snapshot,
            &args,
            &mut stdout,
            &mut Unwritable(io::ErrorKind::BrokenPipe),
        )
        .expect("closed warning pipe is not a failure");
        assert_eq!(stdout, expected_stdout.as_bytes());

        let mut stdout = Vec::new();
        let mut stderr = Unwritable(io::ErrorKind::StorageFull);
        let error = write_snapshot(&snapshot, &args, &mut stdout, &mut stderr)
            .expect_err("other stderr failures fail the listing");
        assert_eq!(stdout, expected_stdout.as_bytes());
        assert!(
            matches!(&error, CliError::Io(error) if error.kind() == io::ErrorKind::StorageFull)
        );
        assert_eq!(
            error.report_exit(&mut stderr),
            std::process::ExitCode::FAILURE
        );
    }
}
