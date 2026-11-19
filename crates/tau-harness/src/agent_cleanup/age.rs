//! Read-only candidate age inspection. Writers cooperate through the agent
//! lock; never follow a substituted symlink while examining descendants.

use std::ffi::CStr;
use std::fs::{File, Metadata};
use std::io;
use std::path::Path;
use std::time::SystemTime;

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, StatExt as _, openat, statat};

/// Pin the directory and journal while refreshing usage and filesystem age.
pub(super) struct AgeEvidence {
    /// Locked candidate's inspected directory.
    directory: File,
    /// Keep the inspected inode alive until the final pathname check.
    _journal: File,
    /// Journal identity and boundary before reading any record timestamps.
    boundary: Metadata,
}

impl AgeEvidence {
    /// An ID without a canonical journal is not reserved. A recent filesystem
    /// or journal timestamp protects a history independently of replayability.
    pub(super) fn capture(
        path: &Path,
        old: impl Fn(SystemTime) -> bool,
    ) -> io::Result<Option<Self>> {
        let directory = super::open_directory_nofollow(path)?;
        if !tree_is_old(&directory, &old)? {
            return Ok(None);
        }
        let journal = open_child(&directory, c"events.cbor", OFlags::RDONLY)?;
        let boundary = journal.metadata()?;
        if !boundary.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular journal",
            ));
        }
        Ok(tau_core::latest_agent_record_timestamp(&journal)?
            .is_none_or(old)
            .then_some(Self {
                directory,
                _journal: journal,
                boundary,
            }))
    }

    /// Recheck after both the journal read and the final usage refresh.
    /// Ordinary appends and checkpoint replacement are excluded by the held
    /// writer lock.
    pub(super) fn still_expired(
        &self,
        path: &Path,
        old: impl Fn(SystemTime) -> bool,
    ) -> io::Result<bool> {
        if !super::path_still_names_directory(path, &self.directory.metadata()?)
            || !tree_is_old(&self.directory, &old)?
        {
            return Ok(false);
        }
        let current = open_child(&self.directory, c"events.cbor", OFlags::RDONLY)?.metadata()?;
        Ok(current.is_file()
            && super::same_identity(&self.boundary, &current)
            && self.boundary.len() == current.len()
            && self.boundary.modified()? == current.modified()?)
    }
}

fn open_child(directory: &File, name: &CStr, flags: OFlags) -> io::Result<File> {
    Ok(File::from(openat(
        directory,
        name,
        flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}

fn tree_is_old(root: &File, old: &impl Fn(SystemTime) -> bool) -> io::Result<bool> {
    if !old(root.metadata()?.modified()?) {
        return Ok(false);
    }
    let mut stack = vec![(root.try_clone()?, Dir::read_from(root)?)];
    while let Some((parent, entries)) = stack.last_mut() {
        let Some(entry) = entries.next() else {
            stack.pop();
            continue;
        };
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let stat = statat(&*parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let kind = FileType::from_raw_mode(stat.st_mode);
        if !matches!(kind, FileType::RegularFile | FileType::Directory) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected agent artifact type",
            ));
        }
        let nanos = i128::from(stat.mtime()) * 1_000_000_000 + i128::from(stat.st_mtime_nsec);
        let modified =
            time::OffsetDateTime::from_unix_timestamp_nanos(nanos).map_err(io::Error::other)?;
        if !old(modified.into()) {
            return Ok(false);
        }
        if kind == FileType::Directory {
            let file = open_child(parent, name, OFlags::RDONLY | OFlags::DIRECTORY)?;
            let entries = Dir::read_from(&file)?;
            stack.push((file, entries));
        }
    }
    Ok(true)
}
