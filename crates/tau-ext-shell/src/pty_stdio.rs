//! Pseudo-terminal attachment for shell output on explicitly supported targets.

use std::fs::File;
use std::process::{Command, Stdio};

use rustix::fd::OwnedFd;
use rustix::termios::{OptionalActions, OutputModes, Winsize, tcgetattr, tcsetattr};
#[cfg(any(target_os = "android", target_os = "linux"))]
use rustix_openpty::rustix;
#[cfg(target_os = "macos")]
use rustix_v1 as rustix;

/// The controller and user endpoints for one output PTY.
struct Pty {
    /// Parent-side endpoint used to capture output.
    controller: OwnedFd,
    /// Child-side endpoint attached to one output stream.
    user: OwnedFd,
}

/// Attach the child end of one PTY to stdout, returning its capture endpoint.
pub(crate) fn attach_stdout(command: &mut Command) -> std::io::Result<File> {
    let pty = open_pty()?;
    command.stdout(Stdio::from(pty.user));
    Ok(File::from(pty.controller))
}

const SHELL_WINSIZE: Winsize = Winsize {
    ws_row: 40,
    ws_col: 120,
    ws_xpixel: 0,
    ws_ypixel: 0,
};

/// Open one 120x40 output PTY with byte-preserving terminal behavior.
#[cfg(any(target_os = "android", target_os = "linux"))]
fn open_pty() -> std::io::Result<Pty> {
    let pty = rustix_openpty::openpty(None, Some(&SHELL_WINSIZE))?;
    configure_user(&pty.user)?;
    Ok(Pty {
        controller: pty.controller,
        user: pty.user,
    })
}

/// Open one macOS PTY with atomically close-on-exec endpoints.
#[cfg(target_os = "macos")]
fn open_pty() -> std::io::Result<Pty> {
    use rustix::fs::{Mode, OFlags, open};
    use rustix::pty::{grantpt, ptsname, unlockpt};
    use rustix::termios::tcsetwinsize;

    let flags = OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC;
    let controller = open("/dev/ptmx", flags, Mode::empty())?;
    grantpt(&controller)?;
    unlockpt(&controller)?;
    let user_name = ptsname(&controller, Vec::new())?;
    let user = open(user_name.as_c_str(), flags, Mode::empty())?;
    tcsetwinsize(&user, SHELL_WINSIZE)?;
    configure_user(&user)?;
    Ok(Pty { controller, user })
}

/// Configure one user endpoint without unsafe descriptor manipulation.
fn configure_user(user: &OwnedFd) -> std::io::Result<()> {
    let mut attributes = tcgetattr(user)?;
    attributes.output_modes.remove(OutputModes::OPOST);
    tcsetattr(user, OptionalActions::Now, &attributes)?;
    Ok(())
}
