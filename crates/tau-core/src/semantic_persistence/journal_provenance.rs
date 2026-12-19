//! Body-independent writer provenance, not a persistence format version.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use tau_proto::{PROTOCOL_VERSION, ProtocolVersion};

use super::backend::{FilesystemBackend, PersistenceBackend};
use super::owner::PersistenceFailureKind;

/// Stable sidecar shared by the canonical journals in one owner directory.
pub(super) const FILE_NAME: &str = "journal-wire-protocol";
const PREFIX: &str = "tau-journal-wire ";
static TEMPORARY_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Publication failure with the actual filesystem phase retained for
/// diagnostics.
pub(super) struct ProvenancePublicationError {
    /// Retry/collision classification for the asynchronous agent writer.
    pub(super) kind: PersistenceFailureKind,
    /// Original filesystem failure for synchronous session preparation.
    source: io::Error,
}

impl From<ProvenancePublicationError> for io::Error {
    fn from(error: ProvenancePublicationError) -> Self {
        error.source
    }
}

/// Admits a read-only agent journal before any body decoding, including startup
/// role inspection of unavailable members. This grants no mutation authority.
pub(crate) fn admit_read_only_agent_journal(path: &Path) -> io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("journal has no parent"))?;
    admit_read_only_journal_directory(directory)
}

/// Check writer provenance before reading an agent or both session journals
/// offline.
pub fn admit_read_only_journal_directory(directory: &Path) -> io::Result<()> {
    JournalProvenance::read(&FilesystemBackend, directory)?.admit_reader()
}

/// Original writer provenance; successful replay never upgrades this value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum JournalProvenance {
    /// Recognized canonical state created before provenance was recorded.
    Legacy,
    /// Wire revision of the writer that created these canonical journals.
    Recorded(ProtocolVersion),
}

impl JournalProvenance {
    /// Reads only the stable sidecar, without opening or decoding event bodies.
    pub(super) fn read(backend: &dyn PersistenceBackend, directory: &Path) -> io::Result<Self> {
        let file =
            match backend.open_existing_regular_file_read_no_follow(&directory.join(FILE_NAME)) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::Legacy),
                Err(error) => return Err(error),
            };
        // Two canonical decimal u32 values, a dot and a newline. Read one
        // extra byte so a valid prefix cannot hide an oversized marker.
        const MAX_LENGTH: usize = PREFIX.len() + 10 + 1 + 10 + 1;
        Self::parse(&backend.read_open_prefix(&file, (MAX_LENGTH + 1) as u64)?)
    }

    fn parse(bytes: &[u8]) -> io::Result<Self> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid journal wire provenance",
            )
        };
        let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
        let version = text
            .strip_prefix(PREFIX)
            .and_then(|s| s.strip_suffix('\n'))
            .ok_or_else(invalid)?;
        let (major, minor) = version.split_once('.').ok_or_else(invalid)?;
        let canonical_number = |part: &str| -> io::Result<u32> {
            let number = part.parse::<u32>().map_err(|_| invalid())?;
            if number.to_string() != part {
                return Err(invalid());
            }
            Ok(number)
        };
        Ok(Self::Recorded(ProtocolVersion::new(
            canonical_number(major)?,
            canonical_number(minor)?,
        )))
    }

    /// Returns reset eligibility or rejects an unknown future writer.
    pub(super) fn reset_eligible(self) -> io::Result<bool> {
        match self {
            Self::Legacy => Ok(true),
            Self::Recorded(version) if version.major > PROTOCOL_VERSION.major => {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "journal wire protocol {version} is newer than harness {PROTOCOL_VERSION}; refusing downgrade"
                    ),
                ))
            }
            Self::Recorded(version) => Ok(version.major < PROTOCOL_VERSION.major),
        }
    }

    /// Preserves legacy replay but refuses marked incompatible history.
    pub(super) fn admit_reader(self) -> io::Result<()> {
        match self {
            Self::Legacy => Ok(()),
            Self::Recorded(version) if version.major == PROTOCOL_VERSION.major => Ok(()),
            Self::Recorded(version) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "journal wire protocol {version} is incompatible with harness {PROTOCOL_VERSION}"
                ),
            )),
        }
    }

    /// Returns the recorded revision for a content-free reset diagnostic.
    pub(super) fn version(self) -> Option<ProtocolVersion> {
        match self {
            Self::Legacy => None,
            Self::Recorded(version) => Some(version),
        }
    }
}

/// Publishes provenance only while creating a new canonical journal generation.
///
/// The temporary file cannot be mistaken for canonical provenance after a
/// crash. Publication never replaces an existing marker.
pub(super) fn write_new(
    backend: &dyn PersistenceBackend,
    directory: &Path,
) -> Result<(), ProvenancePublicationError> {
    let open = |source| ProvenancePublicationError {
        kind: PersistenceFailureKind::Open,
        source,
    };
    let write = |source| ProvenancePublicationError {
        kind: PersistenceFailureKind::Write,
        source,
    };
    let sync = |source| ProvenancePublicationError {
        kind: PersistenceFailureKind::Sync,
        source,
    };
    let target = directory.join(FILE_NAME);
    // A retained new-agent creation may retry after publication but before its
    // directory sync completed. No event frame has been written at this point.
    let published = match backend.existing_path_kind(&target) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(open(error)),
    };
    if published {
        if JournalProvenance::read(backend, directory).map_err(open)?
            != JournalProvenance::Recorded(PROTOCOL_VERSION)
        {
            return Err(ProvenancePublicationError {
                kind: PersistenceFailureKind::Collision,
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    "new journal provenance collision",
                ),
            });
        }
        return backend
            .sync_all(&backend.open_directory(directory).map_err(open)?)
            .map_err(sync);
    }
    let (temporary, file) = loop {
        let suffix = TEMPORARY_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!(
            "{FILE_NAME}.pending-{}-{suffix}",
            std::process::id()
        ));
        match backend.create_new_file(&path) {
            Ok(file) => break (path, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(open(error)),
        }
    };
    let publication = (|| {
        backend
            .write_all(&file, format!("{PREFIX}{PROTOCOL_VERSION}\n").as_bytes())
            .map_err(write)?;
        backend.sync_all(&file).map_err(sync)?;
        backend
            .publish_no_replace(&temporary, &target)
            .map_err(open)
    })();
    // Remove only the name created exclusively by this attempt. Failed cleanup
    // may leave an inert private alias, never a reason to truncate another
    // path.
    let _ = backend.remove_file(&temporary);
    publication?;
    backend
        .sync_all(&backend.open_directory(directory).map_err(open)?)
        .map_err(sync)
}
