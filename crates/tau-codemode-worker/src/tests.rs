use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::python::serve;
use crate::shared::HEAP_BYTES;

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
        input
            .write_all(&(source.len() as u32).to_be_bytes())
            .expect("header");
        input.write_all(source.as_bytes()).expect("snippet");
        drop(input);
        let deadline = Instant::now() + Duration::from_secs(5);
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
        child
            .stdout
            .take()
            .expect("stdout")
            .read_to_end(&mut out)
            .expect("read reply");
        // libtest emits a banner. A framed CBOR reply would contain a NUL
        // header byte.
        assert!(!out.contains(&0), "{mode} published a frame");
    }
}
