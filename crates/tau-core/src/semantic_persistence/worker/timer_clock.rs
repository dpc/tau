//! Optional one-use timer clock under the ordinary session lock. This is not
//! timer state: only agent journal entries install or mutate an active timer.

use tau_proto::UnixMicros;

use super::*;
use crate::semantic_persistence::identity::LeaseIdentity;

fn marker(shared: &Shared, lease: &LeaseIdentity) -> io::Result<std::path::PathBuf> {
    Ok(registered_path(shared, lease)?.with_file_name("timer-clean-stop"))
}

/// Consume a clean clock if it is readable and its removal can be synced.
pub(super) fn consume(shared: &Shared, lease: &Arc<LeaseIdentity>) -> Option<UnixMicros> {
    let read = || -> io::Result<_> {
        let path = marker(shared, lease)?;
        let backend = &shared.backend;
        let file = match backend.open_existing_regular_file_read_no_follow(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        use std::io::Read as _;
        let mut bytes = [0; 8];
        let mut reader = &file;
        reader.read_exact(&mut bytes)?;
        let mut extra = [0];
        if reader.read(&mut extra)? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid timer clock",
            ));
        }
        backend.remove_file(&path)?;
        let dir = backend.open_directory(path.parent().expect("session directory"))?;
        backend.sync_all(&dir)?;
        Ok(Some(UnixMicros::new(u64::from_le_bytes(bytes))))
    };
    read().unwrap_or_else(|_| {
        report_failure(
            shared,
            Some(lease.clone()),
            PersistenceFailureKind::TimerClock,
        );
        None
    })
}

/// Publish a complete fixed-width timestamp atomically; an error is not a
/// session release failure.
pub(super) fn record(shared: &Shared, lease: &Arc<LeaseIdentity>, stop: UnixMicros) {
    let write = || -> io::Result<()> {
        let path = marker(shared, lease)?;
        let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), stop.get()));
        let backend = &shared.backend;
        let mut file = backend.create_new_file(&tmp)?;
        if let Err(error) = backend
            .write_all(&mut file, &stop.get().to_le_bytes())
            .and_then(|()| backend.sync_all(&file))
            .and_then(|()| backend.rename(&tmp, &path))
        {
            let _ = backend.remove_file(&tmp);
            return Err(error);
        }
        let dir = backend.open_directory(path.parent().expect("session directory"))?;
        backend.sync_all(&dir)
    };
    if write().is_err() {
        report_failure(
            shared,
            Some(lease.clone()),
            PersistenceFailureKind::TimerClock,
        );
    }
}
