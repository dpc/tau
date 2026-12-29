//! Spawned shell process and standard-stream endpoint ownership.

use std::process::{Child, ChildStderr, Command, Stdio};

/// Readable stdout capture endpoint for the current platform.
#[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
pub(crate) type ShellStdout = std::fs::File;
/// Readable stdout capture endpoint for the current platform.
#[cfg(not(any(target_os = "android", target_os = "linux", target_os = "macos")))]
pub(crate) type ShellStdout = std::process::ChildStdout;

/// A spawned shell process and its separately captured output streams.
pub(crate) struct ShellProcess {
    /// Foreground shell child transferred to the platform lifecycle
    /// implementation.
    pub(crate) child: Child,
    /// Captured stdout from a PTY when available, or from a pipe.
    pub(crate) stdout: Option<ShellStdout>,
    /// Captured stderr pipe.
    pub(crate) stderr: Option<ChildStderr>,
}

impl ShellProcess {
    /// Spawn a shell with stdin at EOF and separate stdout and stderr capture.
    pub(crate) fn spawn(command: Command) -> std::io::Result<Self> {
        Self::spawn_with(
            command,
            #[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
            crate::pty_stdio::attach_stdout,
        )
    }

    fn spawn_with(
        mut command: Command,
        #[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
        attach_stdout_pty: impl FnOnce(&mut Command) -> std::io::Result<ShellStdout>,
    ) -> std::io::Result<Self> {
        command.stdin(Stdio::null()).stderr(Stdio::piped());
        #[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
        let stdout = match attach_stdout_pty(&mut command) {
            Ok(pty) => Some(pty),
            Err(error) => {
                tracing::debug!(%error, "shell stdout PTY unavailable; using a pipe");
                command.stdout(Stdio::piped());
                None
            }
        };
        #[cfg(not(any(target_os = "android", target_os = "linux", target_os = "macos")))]
        command.stdout(Stdio::piped());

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
        // Drop the Command's copy of the user endpoint before readers start.
        // A closed child stdout can then immediately signal EOF or hangup.
        drop(command);
        #[cfg(not(any(target_os = "android", target_os = "linux", target_os = "macos")))]
        let stdout = child.stdout.take();
        #[cfg(any(target_os = "android", target_os = "linux", target_os = "macos"))]
        let stdout = stdout.or_else(|| {
            use std::os::fd::OwnedFd;
            child
                .stdout
                .take()
                .map(|pipe| ShellStdout::from(OwnedFd::from(pipe)))
        });
        let stderr = child.stderr.take();
        Ok(Self {
            child,
            stdout,
            stderr,
        })
    }
}

#[cfg(all(
    test,
    any(target_os = "android", target_os = "linux", target_os = "macos")
))]
mod tests;
