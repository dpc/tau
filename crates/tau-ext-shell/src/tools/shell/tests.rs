use std::sync::mpsc;
use std::time as path_std_time;
#[cfg(unix)]
use std::{fs::File, process::Command};

use super::*;
use crate::tools as path_crate_tools;

fn shell_args(command: &str) -> CborValue {
    CborValue::Map(vec![(
        CborValue::Text("command".to_owned()),
        CborValue::Text(command.to_owned()),
    )])
}

fn output_text(result: &CborValue) -> &str {
    crate::test_output::text(result, "output").expect("output body")
}

#[cfg(unix)]
#[test]
fn wake_pipe_endpoints_and_cancel_waiter_clone_are_close_on_exec() {
    let pipe = ShellWaitWakePipe::open().expect("open wake pipe");
    let cancel_writer = pipe.clone_cancel_writer().expect("clone cancel writer");
    for (name, fd) in [
        ("reader", &pipe.read),
        ("writer", &pipe.write),
        ("cancel writer", &cancel_writer),
    ] {
        let flags = rustix_v1::io::fcntl_getfd(fd).expect("inspect descriptor flags");
        assert!(flags.contains(rustix_v1::io::FdFlags::CLOEXEC), "{name}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn exec_child_does_not_inherit_live_wake_pipe() {
    use std::os::fd::AsRawFd;

    let pipe = ShellWaitWakePipe::open().expect("open wake pipe");
    let cancel_writer = pipe.clone_cancel_writer().expect("clone cancel writer");
    let target = std::fs::read_link(format!("/proc/self/fd/{}", pipe.read.as_raw_fd()))
        .expect("read parent wake pipe identity");
    let inherited = Command::new("ls")
        .env_remove("QUOTING_STYLE")
        .args(["-l", "/proc/self/fd"])
        .output()
        .expect("list exec child's descriptors");
    assert!(inherited.status.success(), "{inherited:?}");
    let descriptors = String::from_utf8_lossy(&inherited.stdout);
    let needle = format!(" -> {}", target.display());
    assert!(
        !descriptors.lines().any(|line| line.ends_with(&needle)),
        "child inherited the live parent wake pipe:\n{descriptors}"
    );
    drop((pipe, cancel_writer));
}

#[test]
fn queued_model_shell_cancellation_skips_spawn() {
    let directory = tempfile::tempdir().expect("directory");
    let shell_config: ShellConfig = serde_json::from_value(serde_json::json!({
        "command": directory.path().join("missing-shell"),
    }))
    .expect("shell config");
    let arguments = shell_args("printf hello");
    let run = |cancel_rx| {
        run_command_live(
            &arguments,
            &shell_config,
            ShellCommandMode::READ_WRITE_HIDDEN,
            false,
            Some(cancel_rx),
        )
    };

    let (cancel_tx, cancel_rx) = mpsc::channel();
    drop(cancel_tx);
    let failure = run(cancel_rx).expect_err("a closed channel still attempts spawn");
    assert_eq!(
        crate::test_output::text(
            failure.details.as_deref().expect("details"),
            "termination_reason"
        ),
        Some("start_error")
    );

    let (cancel_tx, cancel_rx) = mpsc::channel();
    cancel_tx.send(()).expect("queue cancellation");
    assert!(matches!(
        run(cancel_rx).expect("skip spawning the missing executable"),
        CommandOutcome::Cancelled { output: None }
    ));
}

#[cfg(unix)]
#[test]
fn transient_shell_spawn_recovers_without_replaying_nonzero_exit() {
    let directory = tempfile::tempdir().expect("directory");
    let mut attempts = 0;
    let (cancel_tx, cancel_rx) = mpsc::channel();
    drop(cancel_tx);
    let mut child = spawn_retry::spawn_model_shell(Some(&cancel_rx), || {
        attempts += 1;
        match attempts {
            1 => Err(path_std_io::Error::from_raw_os_error(libc::EAGAIN)),
            2 => Err(path_std_io::Error::from_raw_os_error(libc::ETXTBSY)),
            _ => ShellConfig::default().spawn_isolated(
                "printf executed >> effects; exit 7",
                ShellCommandOrigin::Agent,
                Some(directory.path()),
                false,
                false,
            ),
        }
    })
    .expect("spawn after transient errors")
    .expect("not cancelled");
    assert_eq!(child.child.wait().expect("child exit").code(), Some(7));
    assert_eq!(attempts, 3);
    assert_eq!(
        std::fs::read(directory.path().join("effects")).expect("effect file"),
        b"executed"
    );
}

#[cfg(unix)]
#[test]
fn shell_spawn_returns_final_errno_on_exhaustion_and_never_retries_permanent_errors() {
    for (errno, expected_attempts) in [(libc::ENOENT, 1), (libc::EAGAIN, 4)] {
        let mut attempts = 0;
        let outcome = spawn_retry::spawn_model_shell(None, || {
            attempts += 1;
            Err(path_std_io::Error::from_raw_os_error(errno))
        });
        assert_eq!(
            outcome.err().expect("spawn failed").raw_os_error(),
            Some(errno)
        );
        assert_eq!(attempts, expected_attempts);
    }
}

#[cfg(unix)]
#[test]
fn shell_spawn_cancellation_after_transient_error_stops_before_next_attempt() {
    let (cancel_tx, cancel_rx) = mpsc::channel();
    let mut attempts = 0;
    let outcome = spawn_retry::spawn_model_shell(Some(&cancel_rx), || {
        attempts += 1;
        assert_eq!(attempts, 1);
        cancel_tx.send(()).expect("cancel while spawn fails");
        Err(path_std_io::Error::from_raw_os_error(libc::EAGAIN))
    });
    assert!(matches!(outcome, Ok(None)));
    assert_eq!(attempts, 1);
}

/// Even without WouldBlock, one pass yields with its reader open, and the
/// next pass captures the unread tail before closing at EOF.
#[cfg(unix)]
#[test]
fn model_shell_read_pass_yields_then_resumes_capture() {
    struct ReadyReader {
        /// Number of lines before the tail.
        remaining: usize,
        /// Tail and EOF become readable when the next pass starts.
        tail: Option<&'static [u8]>,
    }

    impl std::io::Read for ReadyReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let bytes = if self.remaining == 0 {
                let tail = self.tail.as_mut().expect("read beyond the first pass");
                std::mem::take(tail)
            } else {
                self.remaining -= 1;
                b"x\n"
            };
            buf[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        }
    }

    let mut reader = Some(ReadyReader {
        remaining: 32,
        tail: None,
    });
    let mut capture = CapturedOutput::default();
    shell_wait_read_available(&mut reader, OutputStream::Stdout, &mut capture);
    assert_eq!(capture.total_lines, 32);
    reader.as_mut().expect("stream stays open").tail = Some(b"tail\n");

    shell_wait_read_available(&mut reader, OutputStream::Stdout, &mut capture);
    assert!(reader.is_none(), "close only after EOF");
    assert_eq!(capture.total_lines, 33);
    let expected = "out x\n".repeat(32) + "out tail";
    assert_eq!(capture.total_bytes, expected.len());
    assert_eq!(capture.saved_output, expected);
}

/// Cancellation before the first flush keeps available pipe diagnostics, and
/// cancellation after an accepted batch keeps only the new tail.
#[cfg(unix)]
#[test]
fn cancellation_retains_available_tail_without_repeating_accepted_batches() {
    use std::io::Read;

    for earlier_batch in [false, true] {
        let directory = tempfile::tempdir().expect("directory");
        let fifo = directory.path().join("ready");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("create readiness FIFO")
                .success()
        );
        let (output_tx, output_rx) = mpsc::channel();
        let (cancel_tx, cancel_rx) = mpsc::channel();
        let mut stream = OutputStreamCapture::new(
            crate::Output::channel(output_tx),
            "cancel-tail".into(),
            tau_proto::ToolName::new("shell"),
        )
        .expect("stream");
        if earlier_batch {
            let now = path_std_time::Instant::now();
            stream.push(OutputStream::Stdout, b"EARLIER_ACCEPTED", now);
            stream.poll(now + path_std_time::Duration::from_secs(15));
            output_rx
                .recv_timeout(path_std_time::Duration::from_secs(1))
                .expect("accepted batch");
        }
        let arguments = shell_args(&format!(
            "printf FINAL_CANCEL_DIAGNOSTIC; printf R > '{}'; sleep 60",
            fifo.display()
        ));
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            crate::shell_output_spool::take_spool_io();
            let result = run_command_live_for_surface_with_authorized_cwd(
                path_crate_tools::ShellSurface::Generic,
                &arguments,
                &ShellConfig::default(),
                ShellCommandMode::READ_WRITE_HIDDEN,
                false,
                None,
                ShellRunControl {
                    split_capture: false,
                    cancel_rx: Some(cancel_rx),
                    output_stream: Some(stream),
                },
            );
            assert_eq!(crate::shell_output_spool::take_spool_io(), (0, 0));
            done_tx.send(result).expect("outcome");
        });
        let controller = std::thread::spawn(move || {
            let mut ready = File::open(fifo).expect("readiness FIFO");
            ready
                .read_exact(&mut [0u8])
                .expect("child wrote its diagnostics");
            cancel_tx.send(()).expect("cancel");
        });
        let outcome = done_rx
            .recv_timeout(path_std_time::Duration::from_secs(10))
            .expect("prompt cancellation")
            .expect("shell");
        controller.join().expect("controller");
        worker.join().expect("worker");
        let CommandOutcome::Cancelled { output: Some(tail) } = outcome else {
            panic!("expected cancellation with available tail");
        };
        assert!(tail.contains("FINAL_CANCEL_DIAGNOSTIC"));
        assert!(!tail.contains("EARLIER_ACCEPTED"));
        assert!(
            output_rx.try_recv().is_err(),
            "no empty or duplicate update"
        );
    }
}

/// A small command that emitted a live batch must expose its complete ordered
/// shell file at natural completion even though neither native body was
/// clipped.
#[cfg(unix)]
#[test]
fn live_batch_then_natural_completion_exposes_complete_shell_file() {
    use std::fs::OpenOptions;
    use std::io::Write;
    let directory = tempfile::tempdir().expect("directory");
    let fifo = directory.path().join("release");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("FIFO")
            .success()
    );
    let arguments = shell_args(&format!(
        "printf 'EARLY\\n'; read ignored < '{}'; printf 'FINAL\\n' >&2; exit 7",
        fifo.display()
    ));
    let (output_tx, output_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let stream = OutputStreamCapture::new(
            crate::Output::channel(output_tx),
            "natural-stream".into(),
            tau_proto::ToolName::new("shell"),
        )
        .expect("stream capture");
        let outcome = run_command_live_for_surface_with_authorized_cwd(
            path_crate_tools::ShellSurface::Generic,
            &arguments,
            &ShellConfig::default(),
            ShellCommandMode::READ_WRITE_HIDDEN,
            false,
            None,
            ShellRunControl {
                split_capture: false,
                cancel_rx: None,
                output_stream: Some(stream),
            },
        );
        done_tx.send(outcome).expect("outcome");
    });
    let message = output_rx
        .recv_timeout(path_std_time::Duration::from_secs(30))
        .expect("live batch before command completes");
    let tau_proto::HarnessInputMessage::Emit(emit) = message else {
        panic!("emitted batch");
    };
    let Event::ToolOutputReported(report) = *emit.event else {
        panic!("output report");
    };
    assert!(report.text.contains("EARLY"));
    assert!(
        done_rx.try_recv().is_err(),
        "source must precede completion"
    );
    OpenOptions::new()
        .write(true)
        .open(&fifo)
        .expect("release writer")
        .write_all(b"go\n")
        .expect("release child");
    let CommandOutcome::Finished(output) = done_rx
        .recv_timeout(path_std_time::Duration::from_secs(10))
        .expect("completion")
        .expect("shell")
    else {
        panic!("natural completion");
    };
    worker.join().expect("worker");
    let result = tau_proto::ToolOutput::from_cbor(&output.result).expect("explicit result");
    assert_eq!(
        result.process_facts().expect("exit facts").exit_code(),
        Some(7)
    );
    assert_eq!(result.body_text(), "err FINAL");
    assert_eq!(result.aggregate_text(), "out EARLY\nerr FINAL");
    assert!(
        result
            .retention()
            .expect("retention facts")
            .omission
            .is_none()
    );
    let path = crate::test_output::text(&output.result, "full_output_path").expect("complete path");
    let captured = tau_proto::ToolFinalOutput::capture(
        &output.result,
        tau_proto::ProviderToolResultStatus::Success,
    );
    assert!(!captured.text.contains("EARLY"));
    assert!(captured.text.contains(&format!("full_output_path: {path}")));
    assert_eq!(
        std::fs::read_to_string(path).expect("ordinary file read"),
        "out EARLY\nerr FINAL"
    );
}

/// If the optional lifecycle wake pipe is unavailable, the pre-effect capacity
/// endpoint still wakes closed-output waits for a later child exit or cancel.
#[cfg(unix)]
#[test]
fn missing_lifecycle_pipe_does_not_strand_closed_output_exit_or_cancellation() {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    for cancel in [false, true] {
        let (output_tx, _output_rx) = mpsc::channel();
        let stream = OutputStreamCapture::new(
            crate::Output::channel(output_tx),
            "closed-output".into(),
            tau_proto::ToolName::new("shell"),
        )
        .expect("pre-effect wake endpoint");
        let mut child = Command::new("sh")
            .args(["-c", "read ignored"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("controlled child");
        let mut input = child.stdin.take().expect("child input");
        let process = ShellProcess {
            child,
            stdout: None,
            stderr: None,
            #[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
            output_users: None,
        };
        let (cancel_tx, cancel_rx) = mpsc::channel();
        let pid = process.child.id();
        let (poll_tx, poll_rx) = mpsc::sync_channel(1);
        let (entered, at_reap) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (signals, observed_signals) = mpsc::channel();
        // Inject failure/absence of the optional child wake allocation. No
        // stdout/stderr descriptor can accidentally deliver the terminal wake.
        let mut state = ShellWaitState::start_with_wake_pipe(
            process,
            Some(cancel_rx),
            Some(stream.lifecycle_waker()),
            None,
            foreground::Hooks {
                signals: Some(signals),
                before_reap: Some((entered, gate)),
                ..Default::default()
            },
        );
        state.closed_output_poll = Some(poll_tx);
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            done_tx
                .send(state.wait(CapturedOutput {
                    stream: Some(stream),
                    ..Default::default()
                }))
                .expect("wait result");
        });
        poll_rx
            .recv_timeout(path_std_time::Duration::from_secs(2))
            .expect("closed-output poll boundary");
        if cancel {
            cancel_tx.send(()).expect("late cancellation");
        } else {
            input.write_all(b"exit\n").expect("release child to exit");
        }
        at_reap
            .recv_timeout(path_std_time::Duration::from_secs(5))
            .expect("before foreground reap");
        assert!(foreground::waitable(pid, libc::WNOHANG).expect("waitable until reap"));
        let expected = if cancel {
            vec![-(pid as i32), pid as i32]
        } else {
            Vec::new()
        };
        assert_eq!(observed_signals.try_iter().collect::<Vec<_>>(), expected);
        assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        release.send(()).expect("release reap");
        let outcome = done_rx
            .recv_timeout(path_std_time::Duration::from_secs(5))
            .expect("terminal must wake before deadline");
        assert_eq!(
            foreground::waitable(pid, libc::WNOHANG)
                .expect_err("child already reaped")
                .raw_os_error(),
            Some(libc::ECHILD)
        );
        assert_eq!(outcome.cancelled, cancel);
        assert!(!outcome.timed_out);
        if !cancel {
            assert_eq!(outcome.termination_reason, ShellTerminationReason::Exit);
            assert_eq!(outcome.status_code, Some(0));
        }
        worker.join().expect("worker");
    }
}

/// One wake can cover both events, in either order.
#[cfg(unix)]
#[test]
fn queued_cancellation_does_not_mask_foreground_observation() {
    use ShellWaitEvent::{Cancelled, Observed};

    for events in [[Cancelled, Observed], [Observed, Cancelled]] {
        let (tx, rx) = mpsc::channel();
        for event in events {
            tx.send(event).expect("queue event");
        }
        assert_eq!(ShellWaitEvent::collect(&rx, None), Some(Observed));
        assert!(rx.try_recv().is_err());
    }
}

/// A group kill can reach only a descendant. Simulate both a live,
/// unsignalable leader and one that exits before the direct signal.
#[cfg(unix)]
#[test]
fn partial_group_kill_requires_foreground_confirmation() {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    for (exits, errno) in [
        (false, libc::EPERM),
        (true, libc::EPERM),
        (true, libc::ESRCH),
        (true, 0),
    ] {
        let mut child = Command::new("sh")
            .args(["-c", "read line"])
            .process_group(0)
            .stdin(Stdio::piped())
            .spawn()
            .expect("controlled child");
        let pid = child.id();
        let mut input = child.stdin.take();
        let (events, _rx) = mpsc::channel();
        let (signals, calls) = mpsc::channel();
        let (joining, joined) = mpsc::channel();
        let (done, result) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (probes, attempts) = mpsc::channel();
        let mut n = 0;
        let hooks = foreground::Hooks {
            before_observe: Some(gate),
            before_join: Some(joining),
            signals: Some(signals),
            before_probe: Some(Box::new(move || {
                probes.send(()).expect("trace probe");
                n += 1;
                if n == 2 {
                    return Err(path_std_io::Error::from_raw_os_error(libc::EINTR));
                }
                Ok(())
            })),
            fake_signal: Some(Box::new(move |target| {
                if target < 0 {
                    return Ok(());
                }
                if exits {
                    drop(input.take());
                    assert!(foreground::waitable(pid, 0).expect("exit before direct signal"));
                }
                if errno == 0 {
                    Ok(())
                } else {
                    Err(path_std_io::Error::from_raw_os_error(errno))
                }
            })),
            ..Default::default()
        };
        let fg = Foreground::start(child, events, || {}, hooks);
        let worker = std::thread::spawn(move || {
            let _ = done.send(fg.finish(ShellWaitEvent::TimedOut));
        });
        let timeout = path_std_time::Duration::from_secs(5);
        if exits {
            joined.recv_timeout(timeout).expect("safe join");
            assert!(foreground::waitable(pid, libc::WNOHANG).expect("exit still pinned"));
            release.send(()).expect("start observer");
            let (_, event) = result
                .recv_timeout(timeout)
                .expect("completion")
                .expect("reaped");
            assert_eq!(event, ShellWaitEvent::TimedOut);
            assert_eq!(
                foreground::waitable(pid, 0)
                    .expect_err("already reaped")
                    .raw_os_error(),
                Some(libc::ECHILD)
            );
        } else {
            let error = result
                .recv_timeout(timeout)
                .expect("no foreground join")
                .expect_err("signal failed");
            assert_eq!(error.raw_os_error(), Some(libc::EPERM));
            assert!(joined.try_recv().is_err());
            release.send(()).expect("permit background cleanup");
            let deadline = path_std_time::Instant::now() + timeout;
            while foreground::waitable(pid, libc::WNOHANG).is_ok() {
                assert!(
                    path_std_time::Instant::now() < deadline,
                    "unreaped after failure"
                );
                std::thread::yield_now();
            }
            assert_eq!(
                foreground::waitable(pid, libc::WNOHANG)
                    .expect_err("eventual reap")
                    .raw_os_error(),
                Some(libc::ECHILD)
            );
        }
        worker.join().expect("coordinator");
        assert_eq!(attempts.try_iter().count(), if errno == 0 { 1 } else { 3 });
        assert_eq!(
            calls.try_iter().collect::<Vec<_>>(),
            [-(pid as i32), pid as i32]
        );
    }
}

/// Cancellation must neither signal nor free an exited child's PID before
/// the late observer starts. Exercise the no-fd channel fallback as well.
#[cfg(unix)]
#[test]
fn cancellation_before_first_observation_preserves_real_exit() {
    use std::os::unix::process::CommandExt;
    let child = Command::new("sh")
        .args(["-c", "exit 37"])
        .process_group(0)
        .spawn()
        .expect("spawn child");
    let pid = child.id();
    let (cancel, cancel_rx) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let (joining, joining_rx) = mpsc::channel();
    let (signals, observed_signals) = mpsc::channel();
    let state = ShellWaitState::start_with_wake_pipe(
        ShellProcess {
            child,
            stdout: None,
            stderr: None,
            #[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
            output_users: None,
        },
        Some(cancel_rx),
        None,
        None,
        foreground::Hooks {
            before_observe: Some(gate),
            before_join: Some(joining),
            signals: Some(signals),
            ..Default::default()
        },
    );
    let worker = std::thread::spawn(move || state.wait(CapturedOutput::default()));
    assert!(foreground::waitable(pid, 0).expect("child exit"));
    cancel.send(()).expect("cancel");
    joining_rx
        .recv_timeout(path_std_time::Duration::from_secs(5))
        .expect("coordinator before join");
    assert!(foreground::waitable(pid, libc::WNOHANG).expect("pinned exit"));
    assert!(!worker.is_finished());
    release.send(()).expect("release observer");
    let result = worker.join().expect("wait worker");
    assert_eq!(observed_signals.try_iter().count(), 0);
    assert_eq!(result.termination_reason, ShellTerminationReason::Exit);
    assert_eq!(result.status_code, Some(37));
    assert_eq!(
        foreground::waitable(pid, libc::WNOHANG)
            .expect_err("child already reaped")
            .raw_os_error(),
        Some(libc::ECHILD)
    );
}

/// Exercise the real pipe/PTY coordinator, not only the capture clock: a
/// nonterminal report arrives while the process is alive, cancellation reaps
/// it, and VCR replay retains the same output without executing it again.
#[test]
fn live_stream_can_cancel_running_shell_and_replay_preserves_batches() {
    let cassette_dir = tempfile::tempdir().expect("cassette directory");
    let marker = cassette_dir.path().join("executed");
    let arguments = shell_args(&format!(
        "printf ran > '{}'; printf STREAM_SENTINEL; sleep 60; printf NATURAL_EXIT",
        marker.display()
    ));
    for mode in [
        tau_vcr::VcrMode::RecordIfMissing,
        tau_vcr::VcrMode::ReplayOnly,
    ] {
        let mut world = ShellWorld::for_tool(
            "shell",
            "stream-vcr",
            &arguments,
            Some(tau_vcr::VcrConfig::new(mode, cassette_dir.path())),
        )
        .expect("shell world");
        let (output_tx, output_rx) = mpsc::channel();
        let (cancel_tx, cancel_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let arguments = arguments.clone();
        let worker = std::thread::spawn(move || {
            let outcome = run_command_cancellable_for_tool(
                ShellInvocation {
                    surface: path_crate_tools::ShellSurface::Generic,
                    call_id: "stream-vcr",
                    arguments: &arguments,
                    authorized_cwd: None,
                    output_stream: Some(
                        OutputStreamCapture::new(
                            crate::Output::channel(output_tx),
                            "stream-vcr".into(),
                            tau_proto::ToolName::new("shell"),
                        )
                        .expect("stream capture"),
                    ),
                },
                &ShellConfig::default(),
                ShellCommandMode::READ_WRITE_HIDDEN,
                false,
                Some(cancel_rx),
                &mut world,
            );
            world.finish().expect("finish shell world");
            done_tx.send(outcome).expect("send outcome");
        });
        let message = output_rx.recv_timeout(path_std_time::Duration::from_secs(30));
        let still_running = done_rx.try_recv().is_err();
        cancel_tx.send(()).expect("cancel running invocation");
        let outcome = done_rx
            .recv_timeout(path_std_time::Duration::from_secs(10))
            .expect("prompt cancellation")
            .expect("shell invocation");
        worker.join().expect("worker");
        assert!(still_running, "output must precede terminal completion");
        assert!(matches!(outcome, CommandOutcome::Cancelled { .. }));
        let tau_proto::HarnessInputMessage::Emit(emit) = message.expect("streamed output") else {
            panic!("expected output emission");
        };
        let tau_proto::Event::ToolOutputReported(report) = *emit.event else {
            panic!("expected output report");
        };
        assert_eq!(report.sequence, 0);
        assert!(report.text.contains("STREAM_SENTINEL"));
        assert!(!report.text.contains("NATURAL_EXIT"));
        assert_eq!(report.omitted_bytes, 0);
        assert!(
            output_rx.try_recv().is_err(),
            "terminal cannot repeat the batch"
        );
        if mode == tau_vcr::VcrMode::RecordIfMissing {
            assert!(marker.exists(), "recording must execute");
            std::fs::remove_file(&marker).expect("remove live marker");
        } else {
            assert!(!marker.exists(), "replay must not execute the command");
        }
    }
}

/// GPT surface validation must run before VCR replay so a cassette cannot
/// turn the removed legacy `cwd` spelling into a successful invocation.
#[test]
fn replay_rejects_legacy_gpt_cwd_without_consuming_outcome() {
    let cassette_dir = tempfile::tempdir().expect("cassette directory");
    let arguments = CborValue::Map(vec![
        (
            CborValue::Text("cmd".to_owned()),
            CborValue::Text("pwd".to_owned()),
        ),
        (
            CborValue::Text("cwd".to_owned()),
            CborValue::Text("/tmp".to_owned()),
        ),
    ]);
    let record_config =
        tau_vcr::VcrConfig::new(tau_vcr::VcrMode::RecordIfMissing, cassette_dir.path());
    let mut recording = ShellWorld::for_tool(
        crate::tools::GPT_SHELL_TOOL_NAME,
        "legacy-gpt-cwd",
        &arguments,
        Some(record_config),
    )
    .expect("recording world");
    recording.record_shell_outcome(WorldShellOutcome::Cancelled { output: None });
    recording.finish().expect("finish recording");

    let replay_config = tau_vcr::VcrConfig::new(tau_vcr::VcrMode::ReplayOnly, cassette_dir.path());
    let mut replay = ShellWorld::for_tool(
        crate::tools::GPT_SHELL_TOOL_NAME,
        "legacy-gpt-cwd",
        &arguments,
        Some(replay_config),
    )
    .expect("replay world");
    let error = run_command_cancellable_for_tool(
        ShellInvocation {
            output_stream: None,
            surface: path_crate_tools::ShellSurface::ChatGpt,
            call_id: "legacy-gpt-cwd",
            arguments: &arguments,
            authorized_cwd: None,
        },
        &ShellConfig::default(),
        ShellCommandMode::READ_WRITE_HIDDEN,
        false,
        None,
        &mut replay,
    )
    .expect_err("legacy cwd must fail before replay");
    assert_eq!(
        error.explanation(),
        "argument `cwd` is not supported by `exec_command`; use call-local `workdir`"
    );
    assert!(
        replay.finish().is_err(),
        "validation failure must not consume the recorded shell outcome"
    );
}

/// Ensures user shell progress streaming shares one bounded budget while
/// output capture can keep draining both child pipes.
#[test]
fn user_shell_progress_stream_is_bounded() {
    let mut progress = UserProgressBudget::default();
    let content_limit = MAX_OUTPUT_BYTES - USER_OUTPUT_TRUNCATED_MARKER.len();
    let first = progress
        .chunk(&"x".repeat(content_limit - 1))
        .expect("first progress chunk");
    let marker = progress.chunk("abcdef").expect("truncation marker");

    assert_eq!(first.len(), content_limit - 1);
    assert_eq!(marker, format!("a{USER_OUTPUT_TRUNCATED_MARKER}"));
    assert_eq!(first.len() + marker.len(), MAX_OUTPUT_BYTES);
    assert!(progress.chunk("more").is_none());
}

/// The final UI and spool share progress read order; only the agent gets stream
/// labels.
#[test]
fn operator_capture_renders_both_audiences_from_observed_reads() {
    use tau_proto::ShellStream::{Stderr, Stdout};
    let mut capture = UserCapture::new(true);
    for (stream, text) in [
        (Stderr, "first\n"),
        (Stdout, "sec"),
        (Stdout, "ond\n"),
        (Stderr, "third"),
    ] {
        assert_eq!(
            capture.observe_bytes(stream, text.as_bytes()).as_deref(),
            Some(text)
        );
    }
    assert!(capture.observe_bytes(Stderr, &[0xc3]).is_none());
    assert_eq!(capture.observe_bytes(Stderr, &[0xa9]).as_deref(), Some("é"));
    let (ui, agent) = capture.render(None, "test", ShellProcessFacts::exited(0), "core-shell");
    assert_eq!(ui, "first\nsecond\nthirdé");
    assert_eq!(
        agent.expect("agent presentation").body_text(),
        "err first\nout second\nerr(no_nl) thirdé"
    );
}

/// Recovery preserves interleaving, complete totals and a UTF-8-safe bounded
/// prefix.
#[test]
fn operator_capture_saves_bounded_ordered_output() {
    use tau_proto::ShellStream::{Stderr, Stdout};
    for size in [MAX_OUTPUT_BYTES, MAX_SAVED_OUTPUT_BYTES] {
        let partial = size == MAX_SAVED_OUTPUT_BYTES;
        let mut capture = UserCapture::new(!partial);
        let text = "é".repeat(size / 2);
        capture.observe_bytes(Stderr, b"e");
        capture.observe_bytes(Stdout, text.as_bytes());
        capture.observe_bytes(Stderr, b"z");
        let (ui, agent) = capture.render(None, "test", ShellProcessFacts::exited(0), "core-shell");
        assert!(ui.starts_with("eééé"), "preserve the streamed prefix");
        assert!(ui.contains(USER_OUTPUT_TRUNCATED_MARKER));
        assert!(ui.len() <= MAX_OUTPUT_BYTES);
        assert!(ui.contains(&format!("total_bytes: {}", size + 2)));
        let key = if partial {
            "saved_output_path: "
        } else {
            "full_output_path: "
        };
        let path = ui
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .expect("saved output path");
        let saved = std::fs::read_to_string(path).expect("read saved output");
        if partial {
            assert!(agent.is_none());
            assert!(ui.contains("saved_output_truncated: true"));
            assert_eq!(saved, format!("e{}", &text[..size - 2]));
        } else {
            let response = agent
                .expect("agent output")
                .into_response()
                .expect("valid headers")
                .render();
            let agent_path = response
                .lines()
                .find_map(|line| line.strip_prefix("full_output_path: "))
                .expect("native spill");
            assert_eq!(
                std::fs::read_to_string(agent_path).expect("read agent spill"),
                format!("err(no_nl) e\nout(no_nl) {text}\nerr(no_nl) z")
            );
            assert_eq!(saved, format!("e{text}z"));
        }
    }
}

/// Even a native body below the final limit can overflow once its close tags
/// are escaped in the attributed, timestamped frame. Keep a readable full
/// spill.
#[test]
fn operator_capture_spills_on_frame_only_omission() {
    let source = "</user_command_output>".repeat(331);
    let mut capture = UserCapture::new(true);
    capture.observe_bytes(tau_proto::ShellStream::Stdout, source.as_bytes());
    let command = "\n".repeat(1024);
    let (_, agent) = capture.render(None, &command, ShellProcessFacts::exited(19), "core-shell");
    let (body, omitted) = crate::user_shell_output::bounded_operator_body(
        agent.expect("agent"),
        &command,
        "core-shell",
    );
    assert!(omitted > 0);
    assert!(body.contains("exit_code: 19"));
    let path = body
        .lines()
        .find_map(|l| l.strip_prefix("full_output_path: "))
        .expect("readable spill");
    assert_eq!(
        std::fs::read_to_string(path).expect("open spill"),
        format!("out(no_nl) {source}")
    );
    let envelope = tau_proto::USER_COMMAND_OUTPUT_PAYLOAD_ENVELOPE;
    let framed = envelope
        .render_attributed(&[("publisher", "core-shell".to_owned())], &body)
        .expect("frame");
    assert!(
        envelope
            .with_time(framed, tau_proto::UnixMicros::now())
            .len()
            <= tau_proto::MAX_TOOL_OUTPUT_FINAL_BYTES
    );
}

/// A legal long TMPDIR path must survive clipping as one readable header.
#[cfg(target_os = "linux")]
#[test]
fn operator_capture_preserves_long_spill_path() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut dir = tmp.path().to_owned();
    while dir.as_os_str().len() < 3500 {
        dir.push("x".repeat(180));
    }
    std::fs::create_dir_all(&dir).expect("long temporary directory");
    let path = dir.join("output");
    let source = "out line\n".repeat(2000);
    std::fs::write(&path, &source).expect("spill");
    let output = tau_proto::ToolOutput::new()
        .body(&source)
        .shell_process_facts(ShellProcessFacts::exited(0))
        .output_retention(tau_proto::OutputRetention {
            omission: None,
            saved: Some(tau_proto::SavedArtifact::Available(
                tau_proto::SavedOutput {
                    path,
                    retained_rendered_bytes: tau_proto::ByteCount::new(source.len() as u64),
                    complete_rendering: true,
                },
            )),
        });
    let (body, omitted) = crate::user_shell_output::bounded_operator_body(
        output,
        &"\u{1b}".repeat(256),
        "core-shell",
    );
    assert!(omitted > 0);
    let path = body
        .lines()
        .find_map(|l| l.strip_prefix("full_output_path: "))
        .expect("full path");
    assert_eq!(
        std::fs::read_to_string(path).expect("open rendered path"),
        source
    );
}

/// A spool path that expands past the UI budget must not crowd out the result.
#[test]
fn operator_capture_bounds_escaped_recovery_path() {
    let retention = tau_proto::OutputRetention {
        omission: Some(tau_proto::OutputOmission {
            rendered_bytes_omitted: None,
        }),
        saved: Some(tau_proto::SavedArtifact::Available(
            tau_proto::SavedOutput {
                path: PathBuf::from("\u{2028}".repeat(1360)),
                retained_rendered_bytes: tau_proto::ByteCount::new(50000),
                complete_rendering: true,
            },
        )),
    };
    let footer = user_capture::recovery_footer(1, 50000, retention, MAX_OUTPUT_BYTES);
    assert!(footer.len() <= MAX_OUTPUT_BYTES);
    assert!(footer.contains("saved_output_unavailable: true"));
    assert!(footer.contains("total_bytes: 50000"));
}

fn record_cancelled_shell(cassette_dir: &std::path::Path, call_id: &str) -> CborValue {
    let args = shell_args("sleep 10");
    let (cancel_tx, cancel_rx) = mpsc::channel();
    let cassette_path = cassette_dir.to_owned();
    let args_for_thread = args.clone();
    let call_id = call_id.to_owned();
    let handle = std::thread::spawn(move || {
        let mut world = ShellWorld::for_tool(
            "shell",
            &call_id,
            &args_for_thread,
            Some(tau_vcr::VcrConfig::new(
                tau_vcr::VcrMode::RecordIfMissing,
                &cassette_path,
            )),
        )?;
        let outcome = run_command_cancellable(
            &call_id,
            &args_for_thread,
            &ShellConfig::default(),
            ShellCommandMode::READ_WRITE_HIDDEN,
            false,
            Some(cancel_rx),
            &mut world,
        );
        world.finish()?;
        outcome
    });
    std::thread::sleep(path_std_time::Duration::from_millis(25));
    cancel_tx.send(()).expect("send cancel");
    let outcome = handle
        .join()
        .expect("join recording")
        .expect("record shell");
    assert!(matches!(outcome, CommandOutcome::Cancelled { .. }));
    args
}

#[test]
fn shell_vcr_replays_finished_result_without_running_command() {
    let cassette_dir = tempfile::TempDir::new().expect("cassette dir");
    let data_dir = tempfile::TempDir::new().expect("data dir");
    let file = data_dir.path().join("value.txt");
    std::fs::write(&file, "recorded-output").expect("write recorded value");
    let args = shell_args(&format!("cat {}", file.display()));
    let mut world = ShellWorld::for_tool(
        "shell",
        "call_shell",
        &args,
        Some(tau_vcr::VcrConfig::new(
            tau_vcr::VcrMode::RecordIfMissing,
            cassette_dir.path(),
        )),
    )
    .expect("record world");
    let recorded = run_command_cancellable(
        "call_shell",
        &args,
        &ShellConfig::default(),
        ShellCommandMode::READ_WRITE_HIDDEN,
        false,
        None,
        &mut world,
    )
    .expect("record shell");
    world.finish().expect("finish recording");
    assert!(matches!(recorded, CommandOutcome::Finished(_)));
    let cassette = std::fs::read_to_string(cassette_dir.path().join("call_shell.yaml"))
        .expect("read cassette");
    assert!(cassette.contains("op: shell"));
    std::fs::write(&file, "live-output").expect("write live value");

    let mut world = ShellWorld::for_tool(
        "shell",
        "call_shell",
        &args,
        Some(tau_vcr::VcrConfig::new(
            tau_vcr::VcrMode::ReplayOnly,
            cassette_dir.path(),
        )),
    )
    .expect("replay world");
    let outcome = run_command_cancellable(
        "call_shell",
        &args,
        &ShellConfig::default(),
        ShellCommandMode::READ_WRITE_HIDDEN,
        false,
        None,
        &mut world,
    )
    .expect("replay shell");
    world.finish().expect("finish replay");

    let CommandOutcome::Finished(output) = outcome else {
        panic!("expected finished outcome");
    };
    assert_eq!(output_text(&output.result), "out(no_nl) recorded-output");
}

#[test]
fn shell_vcr_finished_replay_sleeps_at_scaled_recorded_duration() {
    let cassette_dir = tempfile::TempDir::new().expect("cassette dir");
    let args = shell_args("printf live-output");
    let mut world = ShellWorld::for_tool(
        "shell",
        "call_slow_finished_shell",
        &args,
        Some(tau_vcr::VcrConfig::new(
            tau_vcr::VcrMode::RecordIfMissing,
            cassette_dir.path(),
        )),
    )
    .expect("record world");
    world.record_shell_outcome(WorldShellOutcome::Finished {
        result: CborValue::Map(vec![(
            CborValue::Text("output".to_owned()),
            CborValue::Text("out(no_nl) recorded-output".to_owned()),
        )]),
        display: Box::new(ok_display("recorded")),
        elapsed_ms: 5_000,
        saved_output: None,
    });
    world.finish().expect("finish recording");

    let mut world = ShellWorld::for_tool(
        "shell",
        "call_slow_finished_shell",
        &args,
        Some(tau_vcr::VcrConfig::new(
            tau_vcr::VcrMode::ReplayOnly,
            cassette_dir.path(),
        )),
    )
    .expect("replay world");
    let started = path_std_time::Instant::now();
    let outcome = run_command_cancellable(
        "call_slow_finished_shell",
        &args,
        &ShellConfig::default(),
        ShellCommandMode::READ_WRITE_HIDDEN,
        false,
        None,
        &mut world,
    )
    .expect("replay shell");
    let elapsed = started.elapsed();
    world.finish().expect("finish replay");

    assert!(
        elapsed >= std::time::Duration::from_millis(40),
        "replay should preserve scaled shell timing, elapsed={elapsed:?}"
    );
    let CommandOutcome::Finished(output) = outcome else {
        panic!("expected finished outcome");
    };
    assert_eq!(output_text(&output.result), "out(no_nl) recorded-output");
}

#[test]
fn shell_vcr_cancelled_replay_requires_cancel_request() {
    let cassette_dir = tempfile::TempDir::new().expect("cassette dir");
    let args = record_cancelled_shell(cassette_dir.path(), "call_cancelled_shell");
    let (cancel_tx, cancel_rx) = mpsc::channel();
    let cassette_path = cassette_dir.path().to_owned();
    let args_for_thread = args.clone();
    let handle = std::thread::spawn(move || {
        let mut world = ShellWorld::for_tool(
            "shell",
            "call_cancelled_shell",
            &args_for_thread,
            Some(tau_vcr::VcrConfig::new(
                tau_vcr::VcrMode::ReplayOnly,
                &cassette_path,
            )),
        )?;
        let outcome = run_command_cancellable(
            "call_cancelled_shell",
            &args_for_thread,
            &ShellConfig::default(),
            ShellCommandMode::READ_WRITE_HIDDEN,
            false,
            Some(cancel_rx),
            &mut world,
        );
        world.finish()?;
        outcome
    });
    std::thread::sleep(path_std_time::Duration::from_millis(25));
    cancel_tx.send(()).expect("send cancel");

    let outcome = handle.join().expect("join replay").expect("replay shell");
    assert!(matches!(outcome, CommandOutcome::Cancelled { .. }));
}

#[test]
fn shell_vcr_records_cancelled_outcome() {
    let cassette_dir = tempfile::TempDir::new().expect("cassette dir");
    record_cancelled_shell(cassette_dir.path(), "call_record_cancelled_shell");
    let cassette =
        std::fs::read_to_string(cassette_dir.path().join("call_record_cancelled_shell.yaml"))
            .expect("read cassette");
    assert!(cassette.contains("op: shell"));
    assert!(cassette.contains("kind: cancelled"));
}

#[test]
fn shell_vcr_cancelled_replay_errors_when_cancellation_channel_closes() {
    let cassette_dir = tempfile::TempDir::new().expect("cassette dir");
    let args = record_cancelled_shell(cassette_dir.path(), "call_cancelled_shell");
    let (cancel_tx, cancel_rx) = mpsc::channel();
    drop(cancel_tx);
    let mut world = ShellWorld::for_tool(
        "shell",
        "call_cancelled_shell",
        &args,
        Some(tau_vcr::VcrConfig::new(
            tau_vcr::VcrMode::ReplayOnly,
            cassette_dir.path(),
        )),
    )
    .expect("replay world");

    let error = run_command_cancellable(
        "call_cancelled_shell",
        &args,
        &ShellConfig::default(),
        ShellCommandMode::READ_WRITE_HIDDEN,
        false,
        Some(cancel_rx),
        &mut world,
    )
    .expect_err("missing cancel should fail");

    assert!(error.explanation().contains("expected shell cancellation"));
}

/// Ensures VCR stores truncated shell rendering in its bounded side
/// artifact and replay creates a fresh ephemeral path instead of
/// persisting one.
#[test]
fn shell_vcr_regenerates_saved_output_from_side_artifact() {
    let cassette_dir = tempfile::TempDir::new().expect("cassette dir");
    let source_dir = tempfile::TempDir::new().expect("source dir");
    let source_path = source_dir.path().join("output");
    let saved = "out x\n".repeat(2_000);
    std::fs::write(&source_path, &saved).expect("write source");
    let args = CborValue::Map(vec![(
        CborValue::Text("command".to_owned()),
        CborValue::Text("printf replay".to_owned()),
    )]);
    let mut world = ShellWorld::for_tool(
        "shell",
        "saved_vcr",
        &args,
        Some(tau_vcr::VcrConfig::new(
            tau_vcr::VcrMode::RecordIfMissing,
            cassette_dir.path(),
        )),
    )
    .expect("record world");
    world.record_shell_outcome(WorldShellOutcome::Finished {
        result: CborValue::Map(vec![
            (
                CborValue::Text("output".to_owned()),
                CborValue::Text("out x".to_owned()),
            ),
            (
                CborValue::Text("saved_output_path".to_owned()),
                CborValue::Text(source_path.to_string_lossy().into_owned()),
            ),
            (
                CborValue::Text("saved_output_truncated".to_owned()),
                CborValue::Bool(true),
            ),
            (
                CborValue::Text("saved_output_bytes".to_owned()),
                CborValue::Integer((saved.len() as i64).into()),
            ),
        ]),
        display: Box::new(ok_display("recorded")),
        elapsed_ms: 1,
        saved_output: None,
    });
    world.finish().expect("finish recording");
    let yaml = std::fs::read_to_string(cassette_dir.path().join("saved_vcr.yaml")).expect("yaml");
    assert!(!yaml.contains(source_path.to_string_lossy().as_ref()));
    assert!(!yaml.contains(&saved));
    assert_eq!(
        std::fs::read(cassette_dir.path().join("saved_vcr.shell-output")).expect("side artifact"),
        saved.as_bytes()
    );

    let mut replay = ShellWorld::for_tool(
        "shell",
        "saved_vcr",
        &args,
        Some(tau_vcr::VcrConfig::new(
            tau_vcr::VcrMode::ReplayOnly,
            cassette_dir.path(),
        )),
    )
    .expect("replay world");
    let WorldShellOutcome::Finished { result, .. } = replay
        .replay_shell_outcome()
        .expect("replay")
        .expect("outcome")
    else {
        panic!("finished outcome");
    };
    let CborValue::Map(entries) = result else {
        panic!("result map");
    };
    let replay_path = entries
        .iter()
        .find_map(|(key, value)| match (key, value) {
            (CborValue::Text(key), CborValue::Text(path)) if key == "saved_output_path" => {
                Some(path)
            }
            _ => None,
        })
        .expect("fresh output path");
    assert!(entries.iter().any(|(key, value)| matches!(
        (key, value),
        (CborValue::Text(key), CborValue::Bool(true))
            if key == "saved_output_truncated"
    )));
    assert!(entries.iter().any(|(key, value)| {
        matches!(
            (key, value),
            (CborValue::Text(key), CborValue::Integer(bytes))
                if key == "saved_output_bytes"
                    && i128::from(*bytes) == saved.len() as i128
        )
    }));
    assert_ne!(replay_path, &source_path.to_string_lossy());
    assert_eq!(
        std::fs::read_to_string(replay_path).expect("fresh artifact"),
        saved
    );
    std::fs::remove_file(cassette_dir.path().join("saved_vcr.shell-output"))
        .expect("remove recorded side artifact");
    let mut replay = ShellWorld::for_tool(
        "shell",
        "saved_vcr",
        &args,
        Some(tau_vcr::VcrConfig::new(
            tau_vcr::VcrMode::ReplayOnly,
            cassette_dir.path(),
        )),
    )
    .expect("missing-side replay world");
    let WorldShellOutcome::Finished { result, .. } = replay
        .replay_shell_outcome()
        .expect("replay missing side")
        .expect("outcome")
    else {
        panic!("finished");
    };
    assert_eq!(
        tau_proto::cbor_bool_field(&result, "saved_output_unavailable"),
        Some(true)
    );
    assert!(tau_proto::cbor_field(&result, "truncated").is_none());
}

/// Replay must retain an original spool failure even without native truncation,
/// rather than silently dropping the only recovery-state header.
#[test]
fn shell_vcr_preserves_originally_unavailable_saved_output() {
    let cassette = tempfile::tempdir().expect("cassette");
    let args = shell_args("printf short");
    for mode in [
        tau_vcr::VcrMode::RecordIfMissing,
        tau_vcr::VcrMode::ReplayOnly,
    ] {
        let mut world = ShellWorld::for_tool(
            "shell",
            "unavailable_vcr",
            &args,
            Some(tau_vcr::VcrConfig::new(mode, cassette.path())),
        )
        .expect("world");
        if mode == tau_vcr::VcrMode::RecordIfMissing {
            world.record_shell_outcome(WorldShellOutcome::Finished {
                result: CborValue::Map(vec![
                    (
                        CborValue::Text("output".into()),
                        CborValue::Text("out short".into()),
                    ),
                    (
                        CborValue::Text("saved_output_unavailable".into()),
                        CborValue::Bool(true),
                    ),
                ]),
                display: Box::new(ok_display("recorded unavailable spool")),
                elapsed_ms: 1,
                saved_output: None,
            });
            world.finish().expect("record unavailable");
        } else {
            let WorldShellOutcome::Finished { result, .. } = world
                .replay_shell_outcome()
                .expect("replay")
                .expect("recorded result")
            else {
                panic!("finished");
            };
            let captured = tau_proto::ToolFinalOutput::capture(
                &result,
                tau_proto::ProviderToolResultStatus::Success,
            );
            assert!(captured.text.contains("saved_output_unavailable: true"));
            assert!(tau_proto::cbor_field(&result, "truncated").is_none());
        }
    }
}

/// Earlier live batches need a visible file header even when the native total
/// fits its cap; complete, capped, and unavailable spools must remain truthful.
#[test]
fn earlier_stream_batches_keep_truthful_saved_headers_without_native_truncation() {
    let mut overflow = CapturedOutput::default();
    overflow.push_bytes(
        OutputStream::Stdout,
        "é".repeat(MAX_SAVED_OUTPUT_BYTES / 2 + 100).as_bytes(),
    );
    overflow.finish();
    assert!(overflow.saved_output_incomplete);
    for saved in [
        SavedArtifact::Available(
            crate::shell_output_spool::save("out first\nerr second", false)
                .expect("complete spool"),
        ),
        SavedArtifact::Available(
            crate::shell_output_spool::save(
                &overflow.saved_output,
                overflow.saved_output_incomplete,
            )
            .expect("capped spool"),
        ),
        SavedArtifact::Unavailable,
    ] {
        let expected = match &saved {
            SavedArtifact::Available(saved) => {
                Some((saved.path.clone(), saved.incomplete, saved.saved_bytes))
            }
            SavedArtifact::Unavailable => None,
        };
        let result = command_details_value(CommandDetails {
            status: Some(0),
            signal: None,
            duration_seconds: None,
            termination_reason: tau_proto::ShellTerminationReason::Exit,
            total_lines: None,
            total_bytes: None,
            output: "out final".into(),
            truncated: false,
            valid_utf8: true,
            saved_output: Some(saved),
        });
        assert!(tau_proto::cbor_field(&result, "truncated").is_none());
        let captured = tau_proto::ToolFinalOutput::capture(
            &result,
            tau_proto::ProviderToolResultStatus::Success,
        );
        match expected {
            Some((path, incomplete, saved_bytes)) => {
                let key = if incomplete {
                    "saved_output_path"
                } else {
                    "full_output_path"
                };
                assert!(
                    captured
                        .text
                        .contains(&format!("{key}: {}", path.display()))
                );
                let bytes = std::fs::read(&path).expect("ordinary shell spool access");
                assert_eq!(bytes.len(), saved_bytes);
                assert!(std::str::from_utf8(&bytes).is_ok());
                if incomplete {
                    assert!(bytes.len() <= MAX_SAVED_OUTPUT_BYTES);
                    assert!(captured.text.contains("saved_output_truncated: true"));
                    assert!(!captured.text.contains("full_output_path"));
                } else {
                    assert_eq!(bytes, b"out first\nerr second");
                }
            }
            None => {
                assert!(captured.text.contains("saved_output_unavailable: true"))
            }
        }
    }
}

/// Ensures a line beyond the saved hard cap becomes an honestly incomplete
/// saved artifact and a marker-only model-visible line.
#[test]
fn captured_output_bounds_no_newline_lines() {
    let mut output = CapturedOutput::default();
    output.push_bytes(
        OutputStream::Stdout,
        &vec![b'x'; MAX_CAPTURED_LINE_BYTES + 128],
    );
    output.finish();

    let truncated = output.truncate();
    assert_eq!(truncated.content, "out(no_nl,truncated) ");
    assert!(truncated.was_truncated);
    assert!(MAX_MODEL_SHELL_OUTPUT_BYTES < truncated.total_bytes);
    assert!(output.saved_output_incomplete);
    assert!(output.saved_output.len() <= MAX_SAVED_OUTPUT_BYTES);
    assert!(output.saved_output.starts_with("out(no_nl,truncated) xxx"));
}

/// Ensures shell totals and saved artifacts count the complete rendered UTF-8
/// records rather than the child process's raw stdout/stderr payload bytes.
#[test]
fn captured_output_totals_match_rendered_records() {
    let stdout = b"a\nb\r\n";
    let stderr = b"c\rd\xff";
    let mut output = CapturedOutput::default();
    output.push_bytes(OutputStream::Stdout, stdout);
    output.push_bytes(OutputStream::Stderr, stderr);
    output.finish();

    let expected = "out a\nout(crlf) b\nerr(cr) c\nerr(invalid-utf8,no_nl) d\u{fffd}";
    assert_eq!(output.saved_output, expected);
    assert_eq!(output.total_lines, 4);
    assert_eq!(output.total_bytes, expected.len());
    assert_ne!(output.total_bytes, stdout.len() + stderr.len());
    let visible = output.truncate();
    assert_eq!(visible.content, expected);
    assert_eq!(visible.total_bytes, expected.len());
}

fn with_decoded_capture() -> CapturedOutput {
    CapturedOutput {
        decoded: Some(DecodedCapture::default()),
        ..Default::default()
    }
}

#[test]
fn split_capture_retains_decoded_pipes_before_rendering() {
    let many_lines = "line\n".repeat(MAX_OUTPUT_LINES + 1);
    let long_line = "x".repeat(MAX_MODEL_SHELL_OUTPUT_BYTES + 1);
    let input: &[(OutputStream, &[u8])] = &[
        (OutputStream::Stdout, many_lines.as_bytes()),
        (OutputStream::Stdout, b"line\r"),
        (OutputStream::Stderr, long_line.as_bytes()),
        (OutputStream::Stdout, b"\nleft\rright\xef\xbf\xbd"),
        (OutputStream::Stderr, b"\xff\r\xef"),
    ];
    let mut enabled = with_decoded_capture();
    let mut default = CapturedOutput::default();
    for &(stream, bytes) in input {
        enabled.push_bytes(stream, bytes);
        default.push_bytes(stream, bytes);
    }
    enabled.finish();
    default.finish();

    let decoded = enabled.decoded.as_ref().expect("opt-in capture");
    assert_eq!(
        decoded.stdout,
        format!("{many_lines}line\r\nleft\rright\u{fffd}")
    );
    assert_eq!(decoded.stderr, format!("{long_line}\u{fffd}\r\u{fffd}"));
    assert!(!decoded.truncated);
    assert!(!enabled.stdout.had_invalid_utf8, "literal U+FFFD is valid");
    assert!(enabled.stderr.had_invalid_utf8);

    assert!(default.decoded.is_none());
    assert!(enabled.truncate().was_truncated);
    assert_eq!(enabled.truncate().content, default.truncate().content);
    assert_eq!(enabled.saved_output, default.saved_output);
}

#[test]
fn split_capture_counts_the_shared_prefix_in_decoder_emission_order() {
    use super::decoded_capture::MAX_DECODED_CAPTURE_BYTES;

    let cases: &[(usize, &[u8], &str)] = &[
        // Stderr uses the byte that the carried euro sign needs.
        (3, b"\x82\xac", ""),
        // The euro sign fits, but the following é in the same span does not.
        (5, b"\x82\xac\xc3\xa9", "€"),
    ];
    for &(remaining, suffix, retained) in cases {
        let prefix = "a".repeat(MAX_DECODED_CAPTURE_BYTES - remaining);
        let mut output = with_decoded_capture();
        output.push_bytes(OutputStream::Stdout, prefix.as_bytes());
        output.push_bytes(OutputStream::Stdout, b"\xe2");
        output.push_bytes(OutputStream::Stderr, b"b");
        output.push_bytes(OutputStream::Stdout, suffix);
        // Even the smaller ASCII cannot fill the unused space, and invalid
        // EOF still affects validity.
        output.push_bytes(OutputStream::Stderr, b"c");
        output.push_bytes(OutputStream::Stdout, b"\xf0");
        output.finish();

        let decoded = output.decoded.expect("opt-in capture");
        assert_eq!(decoded.stdout, format!("{prefix}{retained}"));
        assert_eq!(decoded.stderr, "b");
        assert!(decoded.truncated);
        assert!(output.stdout.had_invalid_utf8);
        assert!(!output.stderr.had_invalid_utf8);
    }
}

#[test]
fn split_capture_distinguishes_exact_fit_from_omission_and_counts_eof_replacement() {
    use super::decoded_capture::MAX_DECODED_CAPTURE_BYTES;

    for overflow in [false, true] {
        let prefix = "a".repeat(MAX_DECODED_CAPTURE_BYTES - 3 + usize::from(overflow));
        let mut output = with_decoded_capture();
        output.push_bytes(OutputStream::Stdout, prefix.as_bytes());
        output.push_bytes(OutputStream::Stderr, b"\xe2");
        output.finish();

        let decoded = output.decoded.expect("opt-in capture");
        assert_eq!(decoded.stdout, prefix);
        assert_eq!(decoded.stderr, if overflow { "" } else { "\u{fffd}" });
        assert_eq!(decoded.truncated, overflow);
        assert!(output.stderr.had_invalid_utf8);
    }
}

/// Saved and delivered source must agree on pipe-observation order even when
/// stdout has no final newline before a complete stderr record arrives.
#[test]
fn saved_capture_and_model_tail_preserve_observed_pipe_segments() {
    let (tx, _rx) = mpsc::channel();
    let capture = OutputStreamCapture::new(
        Output::channel(tx),
        "ordered-source".into(),
        tau_proto::ToolName::new("exec_command"),
    )
    .expect("stream capture");
    let mut output = CapturedOutput {
        stream: Some(capture),
        ..Default::default()
    };
    output.push_bytes(OutputStream::Stdout, b"stream-start\nstream-tail");
    output.push_bytes(OutputStream::Stderr, b"stderr-tail\n");
    output.finish();
    let tail = output.stream.as_mut().expect("capture").finish();
    let expected = "out stream-start\nout(no_nl) stream-tail\nerr stderr-tail";
    assert_eq!(tail, expected);
    assert_eq!(output.saved_output, expected);
    assert_eq!(output.truncate().content, expected);
    let result = command_details_value(CommandDetails {
        status: Some(0),
        signal: None,
        duration_seconds: None,
        termination_reason: tau_proto::ShellTerminationReason::Exit,
        total_lines: None,
        total_bytes: None,
        output: tail,
        truncated: false,
        valid_utf8: true,
        saved_output: None,
    });
    assert_eq!(
        tau_proto::ToolResponse::from_cbor(&result).render(),
        format!("termination_reason: exit\nexit_code: 0\n\n{expected}")
    );
}

/// EOF carry resolution must not move stdout ahead of later observed stderr;
/// incomplete UTF-8 remains explicitly marked in the saved diagnostic.
#[test]
fn saved_capture_and_tail_preserve_order_across_eof_carries() {
    for (chunks, expected_tail, expected_saved) in [
        (
            vec![
                (OutputStream::Stdout, &b"a\r"[..]),
                (OutputStream::Stderr, &b"b"[..]),
            ],
            "out(no_nl) a\nerr(no_nl) b\nout(cr) ",
            "out(no_nl) a\nerr(no_nl) b\nout(cr) ",
        ),
        (
            vec![
                (OutputStream::Stdout, &b"\xc3"[..]),
                (OutputStream::Stderr, &b"b"[..]),
            ],
            "err(no_nl) b\nout(no_nl) \u{fffd}",
            "err(no_nl) b\nout(invalid-utf8,no_nl) \u{fffd}",
        ),
        (
            vec![
                (OutputStream::Stdout, &b"a"[..]),
                (OutputStream::Stderr, &b"\xc3"[..]),
                (OutputStream::Stdout, &b"b\n"[..]),
            ],
            "out ab\nerr(no_nl) \u{fffd}",
            "out ab\nerr(invalid-utf8,no_nl) \u{fffd}",
        ),
        (
            vec![
                (OutputStream::Stdout, &b"\xc3"[..]),
                (OutputStream::Stderr, &b"b"[..]),
                (OutputStream::Stdout, &b"\xa9\r\n"[..]),
            ],
            "err(no_nl) b\nout(crlf) é",
            "err(no_nl) b\nout(crlf) é",
        ),
    ] {
        let (tx, _rx) = mpsc::channel();
        let mut output = CapturedOutput {
            stream: Some(
                OutputStreamCapture::new(
                    Output::channel(tx),
                    "carry-source".into(),
                    tau_proto::ToolName::new("exec_command"),
                )
                .expect("stream capture"),
            ),
            ..Default::default()
        };
        for (stream, bytes) in chunks {
            output.push_bytes(stream, bytes);
        }
        output.finish();
        assert_eq!(
            output.stream.as_mut().expect("capture").finish(),
            expected_tail
        );
        assert_eq!(output.saved_output, expected_saved);
        assert_eq!(output.truncate().content, expected_saved);
    }
}

/// Ensures many complete prefixed lines stop the saved rendering at its
/// hard cap and later lines cannot grow the retained buffer.
#[test]
fn captured_output_stops_saved_rendering_after_hard_cap() {
    let mut output = CapturedOutput::default();
    let line = OutputContent::Text {
        text: "é".repeat(4096),
        ending: Some(LineEndingKind::Lf),
    };
    while !output.saved_output_incomplete {
        output.push_line(OutputStream::Stdout, line.clone());
    }
    let capped_len = output.saved_output.len();
    output.push_line(OutputStream::Stderr, line);

    assert!(output.saved_output_incomplete);
    assert!(capped_len <= MAX_SAVED_OUTPUT_BYTES);
    assert_eq!(output.saved_output.len(), capped_len);
    assert!(
        output
            .saved_output
            .lines()
            .all(|line| { line == "...(saved output truncated)" || line.starts_with("out ") })
    );
    assert!(std::str::from_utf8(output.saved_output.as_bytes()).is_ok());
}
