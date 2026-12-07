//! One ephemeral Monty REPL per process. Only the parent speaks on stdio;
//! Python output goes into the response, never into the framing stream.
//! Each request is UTF-8 source prefixed by a big-endian u32 byte count. Each
//! reply is length-prefixed JSON. An ordinary exception retains the mutated
//! REPL. Child exit retires it; a supervisor must reap the child, discard any
//! incomplete frame, and never replay a snippet to reconstruct its globals.
//! The allocator bounds live allocations, not RSS. The feed watchdog covers
//! execution and serialization; end-to-end I/O deadlines belong to the parent.

use std::fmt::{self, Write as FmtWrite};
use std::io::{self, Read, Write};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use monty::MontyRepl;
use monty_types::{
    CompileOptions, DateTimeSource, OsPolicy, PrintWriter, RandomStart, ResourceLimits,
    ResourceTracker, SleepMode,
};
use serde::Serialize;

#[global_allocator]
static ALLOCATOR: monty_alloc::LimitedAllocator = monty_alloc::LimitedAllocator;

const MAX_CODE: usize = 32 * 1024;
const MAX_OUTPUT: usize = 16 * 1024;
const HEAP_BYTES: usize = 32 * 1024 * 1024;

#[derive(Serialize)]
struct Outcome {
    /// Combined captured Python stdout and stderr in emission order.
    printed: String,
    /// Final expression or exception text.
    result: Result<String, String>,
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
    let (watch, feeds) = mpsc::sync_channel::<mpsc::Receiver<()>>(0);
    thread::spawn(move || {
        for feed in feeds {
            if feed.recv_timeout(timeout).is_err() {
                std::process::exit(124);
            }
        }
    });
    loop {
        let mut header = [0; 4];
        if input.read(&mut header[..1])? == 0 {
            return Ok(());
        }
        input.read_exact(&mut header[1..])?;
        let size = u32::from_be_bytes(header) as usize;
        if MAX_CODE < size {
            return Err(io::Error::other("exec code exceeds 32 KiB"));
        }
        let mut code = vec![0; size];
        input.read_exact(&mut code)?;
        let code = str::from_utf8(&code).map_err(io::Error::other)?;
        let (done, deadline) = mpsc::sync_channel(1);
        watch
            .send(deadline)
            .map_err(|_| io::Error::other("exec watchdog exited"))?;
        let mut printed = String::new();
        let result = match repl.feed_run(
            code,
            vec![],
            PrintWriter::CollectString(&mut printed, Some(MAX_OUTPUT)),
        ) {
            Ok(value) => render(&value),
            Err(error) => Err(render(&error).unwrap_or_else(|e| e)),
        };
        let frame = serde_json::to_vec(&Outcome { printed, result })?;
        done.send(()).map_err(io::Error::other)?;
        output.write_all(&(frame.len() as u32).to_be_bytes())?;
        output.write_all(&frame)?;
        output.flush()?;
    }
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
