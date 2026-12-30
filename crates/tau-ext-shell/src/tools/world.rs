//! Filesystem operations and invocation context for ext-shell tools.

#[cfg(test)]
use std::path as path_std_path;
use std::{collections as path_std_collections, fs as path_std_fs, time as path_std_time};

#[cfg(test)]
mod tests;
use std::io::{self, Read, Write};
use std::path::Path;

pub(crate) const MAX_SAFE_FILE_READ_BYTES: usize = 10 * 1024 * 1024;

pub(crate) struct ShellWorld {
    /// Whether this invocation requests split exec streams.
    pub(super) split_capture: bool,
    cwd: std::path::PathBuf,
    /// Exact path whose next removal fails in this test-only world instance.
    #[cfg(test)]
    remove_file_failure: Option<std::path::PathBuf>,
}

impl ShellWorld {
    #[cfg(test)]
    pub(crate) fn real() -> Self {
        Self {
            split_capture: false,
            cwd: std::env::current_dir().unwrap_or_else(|_| path_std_path::PathBuf::from(".")),
            remove_file_failure: None,
        }
    }

    /// Configures this test world to fail once before removing the exact path.
    #[cfg(test)]
    pub(crate) fn fail_next_remove_file_for(&mut self, path: std::path::PathBuf) {
        self.remove_file_failure = Some(path);
    }

    pub(crate) fn new(cwd: std::path::PathBuf, split_capture: bool) -> Self {
        Self {
            cwd,
            split_capture,
            #[cfg(test)]
            remove_file_failure: None,
        }
    }

    pub(crate) fn current_dir(&self) -> &Path {
        &self.cwd
    }

    pub(crate) fn is_dir(&mut self, path: &Path) -> io::Result<bool> {
        Ok(std::fs::metadata(path)?.is_dir())
    }

    pub(crate) fn read_dir_limited(
        &mut self,
        path: &Path,
        max_entries: usize,
    ) -> io::Result<Vec<WorldDirEntry>> {
        read_dir_entries(path, max_entries)
    }

    pub(crate) fn read_file_limited(
        &mut self,
        path: &Path,
        max_bytes: usize,
    ) -> io::Result<Vec<u8>> {
        read_bounded_file(path, max_bytes)
    }

    pub(crate) fn write_file(&mut self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        atomic_write_file(path, bytes)
    }

    pub(crate) fn entry_exists(&mut self, path: &Path) -> io::Result<bool> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn path_exists(&mut self, path: &Path) -> io::Result<bool> {
        match std::fs::metadata(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn create_dir_all(&mut self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    pub(crate) fn read_to_string_limited(
        &mut self,
        path: &Path,
        max_bytes: usize,
    ) -> io::Result<String> {
        String::from_utf8(self.read_file_limited(path, max_bytes)?)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    pub(crate) fn remove_file(&mut self, path: &Path) -> io::Result<()> {
        #[cfg(test)]
        if self.remove_file_failure.as_deref() == Some(path) {
            self.remove_file_failure = None;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "test-only injected remove_file failure",
            ));
        }

        std::fs::remove_file(path)
    }
}
fn read_bounded_file(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    let file = open_for_limited_read(path)?;
    let metadata = file.metadata()?;
    if metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            format!("{}: Is a directory", path.display()),
        ));
    }
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    if max_bytes < metadata.len() as usize {
        return Err(file_too_large_error(max_bytes));
    }
    let mut limited = file.take((max_bytes as u64).saturating_add(1));
    let mut bytes = Vec::new();
    limited.read_to_end(&mut bytes)?;
    if max_bytes < bytes.len() {
        return Err(file_too_large_error(max_bytes));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn open_for_limited_read(path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    path_std_fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_for_limited_read(path: &Path) -> io::Result<std::fs::File> {
    path_std_fs::File::open(path)
}

fn file_too_large_error(max_bytes: usize) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("file is too large to read safely (limit: {max_bytes} bytes)"),
    )
}

#[derive(Clone, Debug)]
pub(crate) struct WorldDirEntry {
    pub(crate) name: Vec<u8>,
    pub(crate) is_dir: bool,
}

fn atomic_write_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let target = final_write_path(path)?;
    let parent = target.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path has no parent: {}", target.display()),
        )
    })?;
    let file_name = target.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path has no file name: {}", target.display()),
        )
    })?;
    let temp_path = parent.join(format!(
        ".{}.tmp-{}-{}",
        file_name.to_string_lossy(),
        std::process::id(),
        unique_temp_suffix()
    ));

    atomic_write_file_to_temp(&target, &temp_path, bytes)
}

fn atomic_write_file_to_temp(target: &Path, temp_path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = target.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path has no parent: {}", target.display()),
        )
    })?;
    let mut created_temp = false;
    let result = (|| {
        let mut file = path_std_fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temp_path)?;
        created_temp = true;
        if let Ok(metadata) = std::fs::metadata(target) {
            file.set_permissions(metadata.permissions())?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(temp_path, target)?;
        if let Ok(dir) = path_std_fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() && created_temp {
        let _ = std::fs::remove_file(temp_path);
    }
    result
}

const MAX_FINAL_SYMLINK_HOPS: usize = 40;

pub(crate) fn final_write_path(path: &Path) -> io::Result<std::path::PathBuf> {
    let mut current = path.to_owned();
    let mut seen = path_std_collections::HashSet::new();
    for _ in 0..MAX_FINAL_SYMLINK_HOPS {
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                if !seen.insert(current.clone()) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("symlink loop while resolving {}", path.display()),
                    ));
                }
                let link = std::fs::read_link(&current)?;
                current = if link.is_absolute() {
                    link
                } else {
                    current
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(link)
                };
            }
            Ok(_) => return Ok(current),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(current);
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("too many symlink hops while resolving {}", path.display()),
    ))
}

fn unique_temp_suffix() -> u128 {
    path_std_time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

fn read_dir_entries(path: &Path, max_entries: usize) -> io::Result<Vec<WorldDirEntry>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        entries.push(WorldDirEntry {
            name: os_str_name(&entry.file_name()),
            is_dir: entry.file_type()?.is_dir(),
        });
        if max_entries <= entries.len() {
            break;
        }
    }
    Ok(entries)
}

#[cfg(unix)]
fn os_str_name(value: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;

    value.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn os_str_name(value: &std::ffi::OsStr) -> Vec<u8> {
    value.to_string_lossy().into_owned().into_bytes()
}
