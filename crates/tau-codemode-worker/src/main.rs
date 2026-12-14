//! One ephemeral Monty REPL per process. Only the parent speaks on stdio;
//! Python output goes into the response, never into the framing stream.
//! Each feed is UTF-8 source prefixed by a big-endian u32 byte count. Its
//! outcome is length-prefixed JSON, as are any host exchanges while it runs.
//! An ordinary exception retains the mutated
//! REPL. Child exit retires it; a supervisor must reap the child, discard any
//! incomplete frame, and never replay a snippet to reconstruct its globals.
//! The allocator bounds live allocations, not RSS. The feed watchdog covers
//! execution and serialization; end-to-end I/O deadlines belong to the parent.

use std::fmt::{self, Write as FmtWrite};
use std::io::{self, Read, Write};
use std::sync::atomic::Ordering;
use std::time::Duration;

use monty::{MontyRepl, ReplProgress};
use monty_types::{
    BASELINE_MEMORY, CompileOptions, DateTimeSource, ExcType, LIVE_MEMORY, MontyException,
    OsFunctionCall, OsPolicy, PrintWriter, RandomStart, ResourceLimits, ResourceTracker, SleepMode,
};
use serde::Serialize;

use crate::watchdog::Watchdog;

mod host_bridge;
mod print_capture;
mod watchdog;

#[global_allocator]
static ALLOCATOR: monty_alloc::LimitedAllocator = monty_alloc::LimitedAllocator;

const MAX_CODE: usize = 32 * 1024;
const MAX_OUTPUT: usize = 16 * 1024;
const HEAP_BYTES: usize = 32 * 1024 * 1024;

/// Soft-limit headroom for importing host values into the interpreter.
fn remaining_memory() -> usize {
    let used = LIVE_MEMORY
        .load(Ordering::Relaxed)
        .saturating_sub(BASELINE_MEMORY.load(Ordering::Relaxed));
    HEAP_BYTES.saturating_sub(used)
}

#[derive(Serialize)]
struct Outcome {
    /// Combined captured Python stdout and stderr in emission order.
    printed: String,
    /// Final expression or exception text.
    result: Result<String, String>,
    /// Optional final answer request, independent of the display budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    finish: Option<String>,
    /// Optional nonterminal transcript output, mutually exclusive with finish.
    #[serde(skip_serializing_if = "Option::is_none")]
    print_user: Option<String>,
}

fn main() -> io::Result<()> {
    serve(HEAP_BYTES + 4 * 1024 * 1024, Duration::from_secs(3))
}

fn serve(hard_bytes: usize, timeout: Duration) -> io::Result<()> {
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
    let mut repl =
        MontyRepl::new("exec.py", tracker, CompileOptions::default()).with_os_policy(policy);
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    // Compilation and final-value conversion run outside interpreter
    // checkpoints. A hard expiry retires this worker and its REPL instead of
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
                    repl: next_repl,
                    value,
                }) => {
                    repl = next_repl;
                    if matches!(delivery, host_bridge::Delivery::Conversation(_))
                        && value == monty_types::MontyObject::none()
                    {
                        break Ok(String::new());
                    }
                    break render(&value);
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
                    call.resume_in_turn(result, PrintWriter::Callback(&mut capture))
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
                Ok(ReplProgress::ResolveFutures(futures)) => futures.abort(
                    MontyException::new(
                        ExcType::NotImplementedError,
                        Some("async futures not supported by standard execution.".to_owned()),
                    ),
                    PrintWriter::Callback(&mut capture),
                ),
            };
        };
        let outcome = match &mut result {
            Ok(value) | Err(value) => value,
        };
        let printed = capture.finish(&mut repl, outcome);
        let (finish, print_user) = match delivery {
            host_bridge::Delivery::Final(text) if result.is_ok() => (Some(text), None),
            host_bridge::Delivery::Conversation(text) if result.is_ok() => (None, Some(text)),
            _ => (None, None),
        };
        let frame = serde_json::to_vec(&Outcome {
            printed,
            finish,
            print_user,
            result,
        })?;
        budget.pause()?;
        write_frame(&mut output, &frame)?;
    }
    Ok(())
}

fn read_frame(
    input: &mut impl Read,
    limit: usize,
    oversize: &'static str,
) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0; 4];
    if input.read(&mut header[..1])? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut header[1..])?;
    let size = u32::from_be_bytes(header) as usize;
    if limit < size {
        return Err(io::Error::other(oversize));
    }
    let mut body = vec![0; size];
    input.read_exact(&mut body)?;
    Ok(Some(body))
}

fn write_frame(output: &mut impl Write, body: &[u8]) -> io::Result<()> {
    let size = u32::try_from(body.len()).map_err(io::Error::other)?;
    output.write_all(&size.to_be_bytes())?;
    output.write_all(body)?;
    output.flush()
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

#[cfg(test)]
mod tests;
