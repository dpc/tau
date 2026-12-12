//! Retire only the directory entries installed by this projection.
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::{fs, io};

use serde_json::Value;

/// Best-effort identity check for cooperative clients replacing a file.
pub(super) struct OwnedPath {
    /// Absolute path in the private projection.
    path: PathBuf,
    /// Filesystem and inode at creation.
    identity: (u64, u64),
}

impl OwnedPath {
    pub(super) fn new(path: &Path) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(path)?;
        Ok(Self {
            path: path.to_owned(),
            identity: (metadata.dev(), metadata.ino()),
        })
    }

    fn current(&self) -> bool {
        fs::symlink_metadata(&self.path).is_ok_and(|m| (m.dev(), m.ino()) == self.identity)
    }

    pub(super) fn publish(path: &Path, value: &Value) -> io::Result<Self> {
        Self::write(path, value, false)
    }

    pub(super) fn replace(&mut self, value: &Value) -> io::Result<()> {
        *self = Self::write(&self.path, value, self.current())?;
        Ok(())
    }

    fn write(path: &Path, value: &Value, replace: bool) -> io::Result<Self> {
        let file = tempfile::NamedTempFile::new_in(path.parent().expect("projection parent"))?;
        serde_json::to_writer(&file, value)?;
        let metadata = file.as_file().metadata()?;
        if replace {
            file.persist(path)?;
        } else {
            file.persist_noclobber(path)?;
        }
        Ok(Self {
            path: path.to_owned(),
            identity: (metadata.dev(), metadata.ino()),
        })
    }
}
impl Drop for OwnedPath {
    fn drop(&mut self) {
        if self.current() {
            let _ = fs::remove_file(&self.path);
        }
    }
}
