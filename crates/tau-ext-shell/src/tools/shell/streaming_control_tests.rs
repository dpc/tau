//! Model-shell streaming controls retain terminal diagnostics and replay.

use super::*;

/// Both shell surfaces must retain stdout/stderr on exit and
/// cancellation when intermediate updates are disabled, including VCR replay.
#[cfg(unix)]
#[test]
fn disabled_streaming_retains_terminal_output_and_replay() {
    use std::fs::File;
    use std::io::Read;

    for surface in [
        path_crate_tools::ShellSurface::Generic,
        path_crate_tools::ShellSurface::ChatGpt,
    ] {
        for termination in ["exit", "cancel", "large"] {
            let directory = tempfile::tempdir().expect("directory");
            let fifo = directory.path().join("ready");
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&fifo)
                    .status()
                    .expect("readiness FIFO")
                    .success()
            );
            let command = match termination {
                "exit" => "printf STDOUT; printf STDERR >&2; exit 7".to_owned(),
                "large" => "printf STDOUT; printf STDERR >&2; i=0; while [ \"$i\" -lt 3000 ]; do printf 'line-%s\\n' \"$i\"; i=$((i+1)); done".to_owned(),
                _ => format!(
                    "printf STDOUT; printf STDERR >&2; printf R > '{}'; sleep 60",
                    fifo.display()
                ),
            };
            let arguments = CborValue::Map(vec![
                ("command".into(), command.into()),
                ("stream".into(), CborValue::Bool(false)),
            ]);
            for mode in [
                tau_vcr::VcrMode::RecordIfMissing,
                tau_vcr::VcrMode::ReplayOnly,
            ] {
                let mut world = ShellWorld::for_tool(
                    "shell",
                    "disabled-stream",
                    &arguments,
                    Some(tau_vcr::VcrConfig::new(mode, directory.path())),
                )
                .expect("world");
                let (output_tx, output_rx) = mpsc::channel();
                let (cancel_tx, cancel_rx) = mpsc::channel();
                let controller = if termination == "cancel" {
                    let fifo = fifo.clone();
                    Some(std::thread::spawn(move || {
                        if mode == tau_vcr::VcrMode::RecordIfMissing {
                            File::open(fifo)
                                .expect("ready")
                                .read_exact(&mut [0u8])
                                .expect("diagnostics written");
                        }
                        cancel_tx.send(()).expect("cancel");
                    }))
                } else {
                    // Keep the sender alive until the command completes.
                    None
                };
                let outcome = run_command_cancellable_for_tool(
                    ShellInvocation {
                        surface,
                        call_id: "disabled-stream",
                        arguments: &arguments,
                        authorized_cwd: None,
                        output_stream: Some(
                            OutputStreamCapture::new(
                                crate::Output::channel(output_tx),
                                "disabled-stream".into(),
                                tau_proto::ToolName::new("shell"),
                            )
                            .expect("capture")
                            .with_aggregate_result(true),
                        ),
                    },
                    &ShellConfig::default(),
                    ShellCommandMode::READ_WRITE_HIDDEN,
                    false,
                    Some(cancel_rx),
                    &mut world,
                )
                .expect("shell outcome");
                if let Some(controller) = controller {
                    controller.join().expect("controller");
                }
                let text = match outcome {
                    CommandOutcome::Cancelled { output: Some(text) } => {
                        assert_eq!(termination, "cancel");
                        text
                    }
                    CommandOutcome::Finished(output) => {
                        assert_ne!(termination, "cancel");
                        let result = tau_proto::ToolOutput::from_cbor(&output.result)
                            .expect("explicit result");
                        let facts = result.process_facts().expect("process facts");
                        let aggregate = result
                            .machine_data()
                            .and_then(|data| tau_proto::cbor_text_field(data, "captured_output"));
                        if termination == "exit" {
                            assert_eq!(facts.exit_code(), Some(7));
                            assert!(aggregate.is_none(), "complete body needs no duplicate");
                        }
                        if termination == "large" {
                            let aggregate = aggregate.expect("truncated aggregate");
                            assert!(aggregate.contains("line-0"));
                            assert!(aggregate.contains("out line-2999"));
                            assert!(aggregate.len() <= MAX_MODEL_SHELL_OUTPUT_BYTES);
                            let retention = result.retention().expect("retention facts");
                            assert!(retention.omission.is_some());
                            let path = crate::test_output::text(&output.result, "full_output_path")
                                .expect("complete saved output");
                            let saved = std::fs::read_to_string(path).expect("saved output");
                            assert!(saved.contains("STDOUT"));
                            assert!(saved.contains("STDERR"));
                            assert!(saved.contains("line-0"));
                            assert!(saved.contains("line-2999"));
                        }
                        result.body_text().to_owned()
                    }
                    _ => panic!("missing terminal diagnostics"),
                };
                if termination == "large" {
                    assert!(text.contains("line-2999"));
                } else {
                    assert!(text.contains("STDOUT"), "{termination}: {text}");
                    assert!(text.contains("STDERR"), "{termination}: {text}");
                }
                assert!(output_rx.try_recv().is_err(), "no intermediate output");
                world.finish().expect("world finish");
            }
        }
    }
}

/// Malformed streaming controls must fail before either surface executes its
/// command, rather than silently interpreting a string or null as false.
#[cfg(unix)]
#[test]
fn malformed_stream_control_prevents_shell_execution() {
    let directory = tempfile::tempdir().expect("directory");
    let marker = directory.path().join("executed");
    for surface in [
        path_crate_tools::ShellSurface::Generic,
        path_crate_tools::ShellSurface::ChatGpt,
    ] {
        for value in [CborValue::Null, CborValue::Text("false".into()), 0.into()] {
            let arguments = CborValue::Map(vec![
                (
                    "command".into(),
                    format!("printf ran > '{}'", marker.display()).into(),
                ),
                ("stream".into(), value),
            ]);
            let result = run_command_live_for_surface(
                surface,
                &arguments,
                &ShellConfig::default(),
                ShellCommandMode::READ_WRITE_HIDDEN,
                false,
                None,
            );
            let Err(error) = result else {
                panic!("malformed stream control must fail");
            };
            assert!(error.explanation().contains("`stream` must be a boolean"));
            assert!(!marker.exists(), "invalid arguments must not execute");
        }
    }
}
