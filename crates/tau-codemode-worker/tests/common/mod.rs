use std::io::{Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};
/// Drives a production child one frame at a time.
pub(super) struct Session {
    /// Worker to reap even if an assertion fails.
    pub(super) child: Child,
    /// Parent-to-worker feed and callback reply frames.
    pub(super) input: ChildStdin,
    /// Worker-to-parent callback and outcome frames.
    pub(super) output: ChildStdout,
}

impl Session {
    pub(super) fn start() -> Self {
        let mut child = Command::new(super::WORKER)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start worker");
        let input = child.stdin.take().expect("input pipe");
        let output = child.stdout.take().expect("output pipe");
        Self {
            child,
            input,
            output,
        }
    }

    pub(super) fn send(&mut self, frame: &str) {
        self.input
            .write_all(&(frame.len() as u32).to_be_bytes())
            .expect("frame header");
        self.input.write_all(frame.as_bytes()).expect("frame body");
    }

    pub(super) fn recv(&mut self) -> Value {
        let mut header = [0; 4];
        self.output.read_exact(&mut header).expect("frame header");
        let mut body = vec![0; u32::from_be_bytes(header) as usize];
        self.output.read_exact(&mut body).expect("frame body");
        serde_json::from_slice(&body).expect("JSON frame")
    }

    pub(super) fn exchange(&mut self, expected: Value, reply: Value) {
        assert_eq!(self.recv(), json!({"host": expected}));
        self.send(&reply.to_string());
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
