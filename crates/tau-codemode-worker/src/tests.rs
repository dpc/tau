use std::io::{self, BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::python::serve;
use crate::shared::{HEAP_BYTES, read_frame, write_frame};

fn read_probe(output: &mut impl BufRead) -> io::Result<serde_json::Value> {
    // Libtest writes a text banner before serve starts. The first NUL is
    // the first byte of the small probe reply's frame header.
    let mut banner = Vec::new();
    output.read_until(0, &mut banner)?;
    if banner.last() != Some(&0) {
        return Err(io::Error::other("worker exited before its probe frame"));
    }
    let mut frame = (&[0][..]).chain(output);
    let body = read_frame(&mut frame, 1024, "worker probe frame too large")?
        .expect("frame starts with the NUL already read");
    ciborium::from_reader(body.as_slice()).map_err(io::Error::other)
}

#[test]
fn hard_limits_retire_only_the_worker() {
    const MODE: &str = "TAU_TEST_CODEMODE_WORKER_LIMIT";
    if let Ok(mode) = std::env::var(MODE) {
        let (bytes, timeout) = if mode == "memory" {
            (512 * 1024, Duration::from_secs(3))
        } else {
            (HEAP_BYTES, Duration::from_millis(10))
        };
        serve(bytes, timeout).expect("serve child");
        return;
    }
    for (mode, source, expected) in [
        ("memory", "x = 'a' * 4194304", monty_types::OOM_EXIT_CODE),
        ("deadline", "while True: pass", 124),
    ] {
        let mut child = Command::new(std::env::current_exe().expect("test worker"))
            .args([
                "--exact",
                "tests::hard_limits_retire_only_the_worker",
                "--nocapture",
            ])
            .env(MODE, mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn test worker");
        let mut input = child.stdin.take().expect("pipe");
        let mut output = BufReader::new(child.stdout.take().expect("stdout"));
        let deadline = Instant::now() + Duration::from_secs(5);
        if mode == "memory" {
            // Require a successful feed at the same heap limit before
            // sending the allocation that should retire this worker.
            let (tx, rx) = mpsc::channel();
            let reader = thread::spawn(move || {
                let _ = tx.send(read_probe(&mut output));
                output
            });
            let probe = write_frame(&mut input, b"print(40 + 2)")
                .map(|()| rx.recv_timeout(deadline.saturating_duration_since(Instant::now())));
            if !matches!(&probe, Ok(Ok(Ok(reply))) if reply == &serde_json::json!({"printed":"42\n","result":{"Ok":""}}))
            {
                let _ = child.kill();
                child.wait().expect("reap worker after failed probe");
                reader.join().expect("join probe reader");
                panic!("memory worker did not complete the probe feed: {probe:?}");
            }
            output = reader.join().expect("join probe reader");
        }
        write_frame(&mut input, source.as_bytes()).expect("trigger snippet");
        drop(input);
        let status = loop {
            if let Some(status) = child.try_wait().expect("wait for worker") {
                break status;
            }
            if deadline <= Instant::now() {
                child.kill().expect("kill stuck worker");
                child.wait().expect("reap stuck worker");
                panic!("{mode} did not retire worker");
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(expected), "{mode}");
        let mut out = Vec::new();
        output.read_to_end(&mut out).expect("read reply");
        if mode == "memory" {
            assert!(out.is_empty(), "{mode} emitted bytes after the probe");
        } else {
            // Account for the libtest banner; a frame includes a NUL header
            // byte.
            assert!(!out.contains(&0), "{mode} published a frame");
        }
    }
}
