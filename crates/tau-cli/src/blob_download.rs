//! Local-first blob download and private staging for local viewers.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tau_config::settings::{self, HarnessConfigCliOverride, HarnessConfigSource};
use tau_proto::{BlobError, BlobKey};

use crate::{CliError, blob_file};

const STAGING_PREFIX: &str = "download-";
const STAGING_AGE: Duration = Duration::from_secs(60 * 60);

/// Validates the exact URI spelling accepted from a terminal hyperlink.
pub(crate) fn parse_uri(uri: &str) -> Result<BlobKey, &'static str> {
    uri.strip_prefix("tau-blob:")
        .and_then(|key| BlobKey::parse(key).ok())
        .ok_or("expected tau-blob: followed by exactly 24 lowercase hexadecimal digits")
}

/// Downloads a verified original and prints the single path used to open it.
pub(crate) fn run(
    key: BlobKey,
    profile: Option<&str>,
    overrides: &[HarnessConfigCliOverride],
) -> Result<(), CliError> {
    let state_root = tau_session_inspect::default_state_dir();
    let local = || tau_harness::download_local_blob(&state_root, key.clone());
    let (descriptor, bytes) = match local() {
        Err(BlobError::NotFound)
            if settings::standard_state_dir().as_ref() == Some(&state_root) =>
        {
            let file = tau_config::paths::harness_config_file();
            let selection = if file.is_none() {
                settings::selected_profile(profile)
                    .map_err(|error| CliError::Participant(error.to_string()))?
            } else {
                None
            };
            let source = file.as_deref().map_or(
                HarnessConfigSource::Discovered(selection.as_ref()),
                HarnessConfigSource::File,
            );
            let settings = settings::load_harness_settings_with_source_and_cli_overrides_in(
                &settings::TauDirs::default(),
                source,
                &[],
                overrides,
            )
            .map_err(|error| CliError::Participant(error.to_string()))?;
            tau_harness::fetch_shared_blob(&state_root, &settings, &key)
                .map_err(|error| io::Error::other(format!("fetching shared blob: {error}")))?;
            local().map_err(|error| {
                io::Error::other(format!("reading cached blob after fetch: {error}"))
            })?
        }
        result => {
            result.map_err(|error| io::Error::other(format!("reading local blob: {error}")))?
        }
    };
    let media =
        blob_file::infer(&bytes).map_err(|error| CliError::Participant(error.to_owned()))?;
    let name = blob_file::file_name(&descriptor.identity, &media, || {
        format!("blob-{}", descriptor.key)
    })
    .map_err(|error| CliError::Participant(error.to_owned()))?;

    let root = prepare_staging_root(&state_root)?;
    prune(&root);
    let staging = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(root)?;
    let path = staging.path().join(name.as_str());
    let line = path
        .to_str()
        .filter(|path| !path.chars().any(char::is_control))
        .ok_or_else(|| {
            io::Error::other("download path must be UTF-8 without control characters")
        })?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?
        .write_all(&bytes)?;

    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{line}")?;
    stdout.flush()?;
    let _ = staging.keep();
    Ok(())
}

/// Keeps copies behind the same filesystem isolation as the original store.
fn prepare_staging_root(state_root: &Path) -> io::Result<PathBuf> {
    let root = state_root.canonicalize()?.join("blob-downloads");
    match DirBuilder::new().mode(0o700).create(&root) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(&root)?;
    if !metadata.is_dir()
        || metadata.uid() != rustix_v1::process::geteuid().as_raw()
        || metadata.permissions().mode() & 0o777 != 0o700
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "blob staging directory must be owned by the current user and have mode 0700",
        ));
    }
    Ok(root)
}

/// Best-effort cleanup of our own temporary directories on later downloads.
fn prune(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(STAGING_PREFIX.as_bytes())
            && let Ok(metadata) = fs::symlink_metadata(entry.path())
            && metadata.is_dir()
            && let Ok(created) = metadata.modified()
            && created.elapsed().is_ok_and(|age| STAGING_AGE <= age)
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}
