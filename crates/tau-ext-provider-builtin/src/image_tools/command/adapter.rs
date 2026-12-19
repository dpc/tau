//! Fixed-argv invocation in a private per-request directory.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{Read as _, Seek as _, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use rustix_v1::process::{Pid, Signal, kill_process_group};
use tokio::process::Command as AsyncCommand;
use tokio::runtime::Builder;

use super::super::{GenerationCancellation, InputImage, image_generation};

/// Executes the configured program once; never exposes its diagnostics or
/// environment.
pub(super) fn execute(
    command: &[String],
    prompt: String,
    originals: Vec<Vec<u8>>,
    cancel: &GenerationCancellation,
    deadline: Instant,
) -> Result<Vec<u8>, &'static str> {
    let setup = "image command setup failed";
    let dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .map_err(|_| setup)?;
    let mut input = tempfile::tempfile().map_err(|_| setup)?;
    input
        .write_all(prompt.as_bytes())
        .and_then(|()| input.rewind())
        .map_err(|_| setup)?;
    let mut child = Command::new(&command[0]);
    child
        .args(&command[1..])
        .env_clear()
        .current_dir(dir.path())
        .stdin(input)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .arg("output.png");
    for (index, original) in originals.into_iter().enumerate() {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err("image command cancelled");
        }
        let (mime, bytes) = InputImage::validate(original)
            .map_err(|_| "invalid image command input")?
            .into_original();
        let extension = match mime {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            _ => return Err("invalid image command input"),
        };
        let name = format!("input-{}.{}", index + 1, extension);
        std::fs::write(dir.path().join(&name), bytes).map_err(|_| setup)?;
        child.arg(name);
    }
    wait_for_adapter(child, cancel, deadline)?;
    read_output(&dir.path().join("output.png"))
}

/// Wait for child exit or the shared call deadline/cancellation notification.
fn wait_for_adapter(
    command: Command,
    cancel: &GenerationCancellation,
    deadline: Instant,
) -> Result<(), &'static str> {
    let setup = "image command setup failed";
    let rt = Builder::new_current_thread()
        .enable_io()
        .build()
        .map_err(|_| setup)?;
    rt.block_on(async {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err("image command cancelled");
        }
        let mut child = AsyncCommand::from(command)
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| setup)?;
        let pgid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            .ok_or(setup)?;
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = kill_process_group(pgid, Signal::KILL);
                let _ = child.wait().await;
                Err("image command cancelled")
            }
            status = child.wait() => match status {
                Ok(status) if status.success() => Ok(()),
                Ok(_) => Err("image command returned failure; not retried"),
                Err(_) => Err("image command wait failed; not retried"),
            }
        }
    })
}

fn read_output(path: &Path) -> Result<Vec<u8>, &'static str> {
    let invalid = "image command must produce one bounded static PNG";
    let file: File = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| invalid)?;
    let metadata = file.metadata().map_err(|_| invalid)?;
    if !metadata.is_file() || metadata.len() > image_generation::MAX_IMAGE_BYTES as u64 {
        return Err(invalid);
    }
    let mut bytes = Vec::new();
    file.take(image_generation::MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid)?;
    let (mime, original) = InputImage::validate(bytes)
        .map_err(|_| invalid)?
        .into_original();
    if mime != "image/png" {
        return Err(invalid);
    }
    Ok(original)
}
