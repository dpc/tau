//! Per-instance provider settings lifecycle lock.

use std::path::{Path, PathBuf};
use std::{fmt, fs, io};

/// Select the mutable instance directory without creating anything. The
/// directory itself is the lifecycle lock, so a lock-only directory is empty.
/// Count even malformed entries as data: discovery must not silently skip them.
pub fn resolve_provider_state(
    state: &Path,
    config: Option<&Path>,
    instance: &str,
) -> io::Result<PathBuf> {
    let current = crate::settings::extension_provider_settings_dir_of(state, instance)
        .map_err(io::Error::other)?;
    let legacy = state.join("providers").join(instance);
    if let Some(config) = config {
        let portable = config.join("providers").join(instance);
        if aliases_config(&current, &portable)? {
            return Err(io::Error::other(format!(
                "provider-state/{instance} aliases provider config"
            )));
        }
        if aliases_config(&legacy, &portable)? {
            return Ok(current);
        }
    }
    if !populated(&legacy)? {
        return Ok(current);
    }
    if populated(&current)? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "both providers/{instance} and provider-state/{instance} contain state; consolidate the profiles in provider-state/{instance}"
            ),
        ));
    }
    Ok(legacy)
}

/// Describe manual migration without exposing host paths in startup notices.
pub fn legacy_provider_warning(root: &Path, instance: &str) -> Option<String> {
    root.ends_with(Path::new("providers").join(instance)).then(|| format!(
        "Using legacy provider state under providers/{instance}. Stop Tau and move the profile files to provider-state/{instance} under the state directory. Leave credentials in place."
    ))
}

fn aliases_config(state: &Path, config: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;

    // Either directory would be chmod'ed by persistent startup. Follow
    // config links and compare actual identities, including bind mounts.
    for (left, right) in state.ancestors().take(2).zip(config.ancestors()) {
        let identity = |path: &Path| match fs::metadata(path) {
            Ok(meta) => Ok(Some((meta.dev(), meta.ino()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        };
        if let Some(id) = identity(left)?
            && Some(id) == identity(right)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn populated(root: &Path) -> io::Result<bool> {
    if !real_directory_exists(root)? {
        return Ok(false);
    }
    Ok(fs::read_dir(root)?.next().transpose()?.is_some())
}

/// Exclusive lifecycle ownership for one configured provider instance.
///
/// Holding this lock serializes setup/removal against the startup snapshot and
/// named-credential publication transaction.
pub struct ProviderSettingsInstanceLock {
    /// Canonical providers directory used as both data root and lock.
    root: PathBuf,
    /// Open directory handle retaining the process-scoped exclusive lock.
    _directory: fs::File,
}

/// Outcome of a nonblocking attempt to own one provider instance lifecycle.
pub enum ProviderSettingsLockAttempt {
    /// The instance settings directory does not exist.
    Missing,
    /// The caller now owns the instance lifecycle lock.
    Acquired(ProviderSettingsInstanceLock),
    /// Another caller currently owns the instance lifecycle lock.
    Contended,
}

impl fmt::Debug for ProviderSettingsInstanceLock {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderSettingsInstanceLock")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl ProviderSettingsInstanceLock {
    /// Ensures and locks the Tau-private mutable lifecycle directory for a
    /// persistent provider instance.
    pub fn acquire_or_create(
        state_dir: &Path,
        config_dir: Option<&Path>,
        extension_instance: &str,
    ) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt as _;

        let root = resolve_provider_state(state_dir, config_dir, extension_instance)?;
        for directory in [root.parent().expect("instance parent"), &root] {
            match fs::create_dir(directory) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            let metadata = fs::symlink_metadata(directory)?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "provider lifecycle lock path is not a real directory",
                ));
            }
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
        }
        Self::acquire_existing(state_dir, config_dir, extension_instance)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "provider lifecycle directory disappeared before locking",
            )
        })
    }

    /// Lock an existing providers directory without following its leaf
    /// if it is a symlink. A missing directory means the instance has no
    /// registrations and returns `None`.
    pub fn acquire_existing(
        state_dir: &Path,
        config_dir: Option<&Path>,
        extension_instance: &str,
    ) -> io::Result<Option<Self>> {
        match acquire_with(
            state_dir,
            config_dir,
            extension_instance,
            fs2::FileExt::lock_exclusive,
        )? {
            ProviderSettingsLockAttempt::Missing => Ok(None),
            ProviderSettingsLockAttempt::Acquired(lock) => Ok(Some(lock)),
            ProviderSettingsLockAttempt::Contended => Err(io::ErrorKind::WouldBlock.into()),
        }
    }

    /// Try to lock an existing instance without waiting for its current owner.
    pub fn try_acquire_existing(
        state_dir: &Path,
        config_dir: Option<&Path>,
        extension_instance: &str,
    ) -> io::Result<ProviderSettingsLockAttempt> {
        acquire_with(
            state_dir,
            config_dir,
            extension_instance,
            fs2::FileExt::try_lock_exclusive,
        )
    }

    /// Return the locked providers directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }
}

pub(super) fn acquire_with(
    state: &Path,
    config: Option<&Path>,
    instance: &str,
    lock: impl Fn(&fs::File) -> io::Result<()>,
) -> io::Result<ProviderSettingsLockAttempt> {
    let mut root = resolve_provider_state(state, config, instance)?;
    loop {
        let Some(directory) = open_existing(&root)? else {
            return Ok(ProviderSettingsLockAttempt::Missing);
        };
        match lock(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(ProviderSettingsLockAttempt::Contended);
            }
            Err(error) => return Err(error),
        }
        let selected = resolve_provider_state(state, config, instance)?;
        if selected == root {
            return Ok(ProviderSettingsLockAttempt::Acquired(
                ProviderSettingsInstanceLock {
                    root,
                    _directory: directory,
                },
            ));
        }
        // Removing the last legacy profile switches ownership to the new
        // directory. Follow this one-way handoff, never a second switch.
        if !root.ends_with(Path::new("providers").join(instance)) {
            return Err(io::Error::other(
                "provider state location changed while locking; retry",
            ));
        }
        root = selected;
    }
}

fn real_directory_exists(root: &Path) -> io::Result<bool> {
    for directory in [root.parent().expect("instance parent"), root] {
        match fs::symlink_metadata(directory) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "provider settings lock path is not a real directory",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }
    }

    Ok(true)
}

fn open_existing(root: &Path) -> io::Result<Option<fs::File>> {
    if !real_directory_exists(root)? {
        return Ok(None);
    }
    match open_directory_no_follow(root) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn open_directory_no_follow(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(unix))]
fn open_directory_no_follow(path: &Path) -> io::Result<fs::File> {
    let file = fs::File::open(path)?;
    if file.metadata()?.is_dir() {
        Ok(file)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "provider settings root is not a directory",
        ))
    }
}
