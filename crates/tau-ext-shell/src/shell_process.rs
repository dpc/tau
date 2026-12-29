//! Spawned shell process and standard-stream endpoint ownership.

use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};

/// A spawned shell process and its separately captured output streams.
pub(crate) struct ShellProcess {
    /// Foreground shell child transferred to the platform lifecycle
    /// implementation.
    pub(crate) child: Child,
    /// Captured stdout pipe.
    pub(crate) stdout: Option<ChildStdout>,
    /// Captured stderr pipe.
    pub(crate) stderr: Option<ChildStderr>,
}

impl ShellProcess {
    /// Spawn a noninteractive shell with stdin at EOF and separate output
    /// pipes.
    pub(crate) fn spawn(command: &mut Command) -> std::io::Result<Self> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = {
            // Rust may create macOS capture pipes with pipe() followed by
            // fcntl(). Serialize ext-shell's only child-spawn boundary so a
            // concurrent fork cannot inherit them in that window. Keep command
            // execution parallel.
            #[cfg(target_os = "macos")]
            let _spawn_guard = {
                use std::sync::{Mutex, PoisonError};
                static SPAWN: Mutex<()> = Mutex::new(());
                SPAWN.lock().unwrap_or_else(PoisonError::into_inner)
            };
            command.spawn()?
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        Ok(Self {
            child,
            stdout,
            stderr,
        })
    }
}
