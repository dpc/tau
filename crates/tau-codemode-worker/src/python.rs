//! One ephemeral Monty VM per process. Only the parent speaks on stdio;
//! Python output goes into the response, never into the framing stream.
//! Each feed is UTF-8 source prefixed by a big-endian u32 byte count. Its
//! outcome is length-prefixed CBOR, as are any host exchanges while it runs.
//! An ordinary exception retains the mutated
//! VM. Child exit retires it; a supervisor must reap the child, discard any
//! incomplete frame, and never replay a snippet to reconstruct its globals.
//! The allocator bounds live allocations, not RSS. The feed watchdog covers
//! execution and serialization; end-to-end I/O deadlines belong to the parent.

use std::borrow::Cow;
use std::fmt::{self, Write as FmtWrite};
use std::io;
use std::time::Duration;

use monty::{MontyRepl, ReplProgress};
use monty_types::{
    CompileOptions, DateTimeSource, ExcType, MontyException, OsFunctionCall, OsPolicy, PrintWriter,
    PrintWriterCallback, RandomStart, ResourceLimits, ResourceTracker, SleepMode,
};

use crate::shared::*;
use crate::watchdog::Watchdog;
use crate::{host_bridge, print_capture};

/// Serve one restricted Python VM in a dedicated worker process.
pub fn run_python() -> io::Result<()> {
    serve(HEAP_BYTES + 4 * 1024 * 1024, Duration::from_secs(3))
}

pub(super) fn serve(hard_bytes: usize, timeout: Duration) -> io::Result<()> {
    monty_alloc::set_hard_limit(Some(hard_bytes)).map_err(io::Error::other)?;
    let tracker = ResourceTracker::new(
        ResourceLimits::default()
            .max_memory(HEAP_BYTES)
            .max_recursion_depth(128)
            .max_feed_duration(Duration::from_millis(250)),
    );
    let policy = OsPolicy {
        datetime: DateTimeSource::CallHost,
        random_start: RandomStart::CallHost,
        sleep: SleepMode::CallHost,
        ..Default::default()
    };
    let mut repl = MontyRepl::new(
        "exec.py",
        tracker,
        CompileOptions::default().without_final_expression(),
    )
    .with_os_policy(policy);
    repl.feed_run(include_str!("prelude.py"), vec![], PrintWriter::Disabled)
        .map_err(|error| io::Error::other(format!("initialize exec prelude: {error}")))?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    // Compilation and final-value conversion run outside interpreter
    // checkpoints. A hard expiry retires this worker and its VM instead of
    // hanging the host.
    let watchdog = Watchdog::new(timeout);
    while let Some(code) = read_frame(&mut input, MAX_CODE, "exec code exceeds 32 KiB")? {
        let code = str::from_utf8(&code).map_err(io::Error::other)?;
        let mut budget = watchdog.feed();
        budget.resume()?;
        let mut delivery = host_bridge::Delivery::Open;
        let mut capture = print_capture::PrintCapture::default();
        let mut progress = repl.feed_start(code, vec![], PrintWriter::Callback(&mut capture));
        let mut result = loop {
            progress = match progress {
                Ok(ReplProgress::Complete {
                    repl: next_repl, ..
                }) => {
                    repl = next_repl;
                    break Ok(String::new());
                }
                Err(error) => {
                    repl = error.repl;
                    break Err(render(&error.error).unwrap_or_else(|e| e));
                }
                Ok(ReplProgress::NameLookup(lookup)) => {
                    let result =
                        host_bridge::lookup(&lookup, &mut input, &mut output, &mut budget)?;
                    lookup.resume(result, PrintWriter::Callback(&mut capture))
                }
                Ok(ReplProgress::FunctionCall(call)) => {
                    let result = host_bridge::dispatch(
                        &call,
                        &mut input,
                        &mut output,
                        &mut budget,
                        &mut capture,
                        &mut delivery,
                    )?;
                    match result {
                        host_bridge::Answer::Inventory(tokens) => {
                            call.resume_tokens_in_turn(tokens, PrintWriter::Callback(&mut capture))
                        }
                        host_bridge::Answer::Future(token) => {
                            call.resume_token_in_turn(token, PrintWriter::Callback(&mut capture))
                        }
                        host_bridge::Answer::Immediate(result) => match result {
                            monty_types::ExtFunctionResult::Error(error)
                                if error.exc_type() == ExcType::KeyboardInterrupt =>
                            {
                                call.interrupt(PrintWriter::Callback(&mut capture))
                            }
                            result => {
                                call.resume_in_turn(result, PrintWriter::Callback(&mut capture))
                            }
                        },
                    }
                }
                Ok(ReplProgress::OsCall(call)) => match &call.function_call {
                    OsFunctionCall::Import(_) | OsFunctionCall::GetTypeHints(_) => call
                        .resume_with(PrintWriter::Callback(&mut capture), |call| {
                            call.no_handler_result()
                        }),
                    function => {
                        let error = MontyException::new(
                            ExcType::NotImplementedError,
                            Some(format!(
                                "OS function '{}' not implemented with standard execution",
                                function.name()
                            )),
                        );
                        call.abort(error, PrintWriter::Callback(&mut capture))
                    }
                },
                Ok(ReplProgress::ResolveFutures(futures)) => match host_bridge::resolve(
                    &futures.pending_tokens(),
                    &mut input,
                    &mut output,
                    &mut budget,
                )? {
                    Ok(result) => futures.resume(vec![result], PrintWriter::Callback(&mut capture)),
                    // A host interrupt applies to the whole pending set. Raise
                    // it at await sites so Python can unwind through finally.
                    Err(error) if error.exc_type() == ExcType::KeyboardInterrupt => {
                        futures.interrupt(PrintWriter::Callback(&mut capture))
                    }
                    Err(error) => futures.abort(error, PrintWriter::Callback(&mut capture)),
                },
            };
        };
        let outcome = match &mut result {
            Ok(value) | Err(value) => value,
        };
        let printed = capture.finish(outcome, |key, prefix| {
            // Inject data as a named input, never source. Monty skips empty
            // feeds.
            let inputs = vec![(key.to_owned(), monty_types::MontyObject::string(prefix))];
            repl.feed_run("pass", inputs, PrintWriter::Disabled).is_ok()
        });
        let (finish, print_user) = match delivery {
            host_bridge::Delivery::Final(text) if result.is_ok() => (Some(text), None),
            host_bridge::Delivery::Conversation(text) if result.is_ok() => (None, Some(text)),
            _ => (None, None),
        };
        let mut frame = Vec::new();
        ciborium::into_writer(
            &Outcome {
                implicit_wait: false,
                printed,
                finish,
                print_user,
                result,
            },
            &mut frame,
        )
        .map_err(io::Error::other)?;
        budget.pause()?;
        write_frame(&mut output, &frame)?;
    }
    Ok(())
}

fn render(value: &dyn fmt::Display) -> Result<String, String> {
    struct Limited(String);
    impl fmt::Write for Limited {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            if MAX_OUTPUT - self.0.len() < s.len() {
                return Err(fmt::Error);
            }
            self.0.push_str(s);
            Ok(())
        }
    }
    let mut text = Limited(String::new());
    write!(&mut text, "{value}").map_err(|_| "exec outcome exceeds 16 KiB".to_owned())?;
    Ok(text.0)
}

impl PrintWriterCallback for print_capture::PrintCapture {
    fn use_view(&self) -> bool {
        true
    }

    fn format_dict(
        &mut self,
        name: &str,
        kind: &str,
        heading: &str,
        value: &dyn monty_types::DisplayDict,
    ) -> Option<String> {
        match kind {
            "shell" => crate::shell_output::format(name, heading, value),
            _ => None,
        }
    }

    fn stdout_write(&mut self, output: Cow<'_, str>) -> Result<(), MontyException> {
        self.append(&output);
        Ok(())
    }

    fn stdout_push(&mut self, end: char) -> Result<(), MontyException> {
        self.append(end.encode_utf8(&mut [0; 4]));
        Ok(())
    }
}
