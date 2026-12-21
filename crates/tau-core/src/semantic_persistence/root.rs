//! Startup directory creation shared by the launcher and persistence worker.

#[cfg(unix)]
use std::fs::Permissions;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use super::backend::{FilesystemBackend, PersistenceBackend};

/// Creates missing state directories before launcher logging can create them
/// implicitly. Sync only the entries we add, leaving existing modes alone.
pub fn create_state_directory(path: &Path) -> io::Result<()> {
    let backend = FilesystemBackend;
    let parents = create_missing(&backend, path)?;
    sync_directories(&backend, parents.into_iter().rev())
}

/// Also sync the private store root itself after setting its permissions.
pub(super) fn prepare_root(backend: &dyn PersistenceBackend, root: &Path) -> io::Result<()> {
    let parents = create_missing(backend, root)?;
    #[cfg(unix)]
    backend
        .set_permissions(root, Permissions::from_mode(0o700))
        .map_err(|error| failure("chmod directory", root, error))?;
    sync_directories(
        backend,
        std::iter::once(root).chain(parents.into_iter().rev()),
    )
}

/// Return only parents that gained entries, in creation order. We cannot
/// infer whether an earlier interrupted startup synced existing ancestors.
fn create_missing<'a>(
    backend: &dyn PersistenceBackend,
    root: &'a Path,
) -> io::Result<Vec<&'a Path>> {
    let mut missing = Vec::new();
    for path in root.ancestors() {
        if path.as_os_str().is_empty() {
            break;
        }
        match backend.is_directory(path) {
            Ok(true) => break,
            Ok(false) => {
                missing.push(path);
                break;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                missing.push(path)
            }
            Err(error) => return Err(failure("inspect directory", path, error)),
        }
    }
    let mut parents = Vec::new();
    for path in missing.into_iter().rev() {
        match backend.create_owner_directory(path) {
            Ok(()) => {
                if let Some(parent) = path.parent() {
                    parents.push(if parent.as_os_str().is_empty() {
                        Path::new(".")
                    } else {
                        parent
                    });
                }
            }
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    && backend.is_directory(path).unwrap_or(false) => {}
            Err(error) => return Err(failure("create directory", path, error)),
        }
    }
    Ok(parents)
}

fn sync_directories<'a>(
    backend: &dyn PersistenceBackend,
    paths: impl Iterator<Item = &'a Path>,
) -> io::Result<()> {
    for path in paths {
        let directory = backend
            .open_directory(path)
            .map_err(|error| failure("open directory for sync", path, error))?;
        backend
            .sync_all(&directory)
            .map_err(|error| failure("sync directory", path, error))?;
    }
    Ok(())
}

fn failure(operation: &str, path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("{operation} {}: {error}", path.display()),
    )
}
