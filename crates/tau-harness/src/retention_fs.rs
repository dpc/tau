//! Filesystem durability helpers for startup retention staging.

#[cfg(test)]
mod tests;

use std::fs::OpenOptions;
use std::io;
use std::path::Path;

pub(crate) use tau_core::session_detach::{prepare_staging_directory, sync_detach_boundary};
/// Opens and synchronizes one exact real directory without following its final
/// path component.
pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let directory = options.open(path)?;
    if !directory.metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "retention sync target is not a directory",
        ));
    }
    directory.sync_all()
}

/// Recursively removes one staged tree and durably records its disappearance.
pub(crate) fn remove_staged_tree(
    path: &Path,
    staging_parent: &Path,
    remove: &mut dyn FnMut(&Path) -> io::Result<()>,
    sync: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    remove(path)?;
    sync(staging_parent)
}
