//! Receiving-project admission for complete histories and bounded historical
//! facts.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::OnceLock;

use serde::Deserialize;
use tau_proto::AgentId;

use crate::{AgentTraceOrigin, PersistedAgentEvent};

/// The harness supplies its compiled project-root matcher once, before
/// preparation.
#[derive(Default)]
pub(super) struct AgentLoadAdmission {
    /// Absent only for stores outside the receiving-harness boundary.
    allows: OnceLock<Box<RootMatcher>>,
}

type RootMatcher = dyn Fn(&Path) -> bool + Send + Sync;

impl AgentLoadAdmission {
    pub(super) fn bind(&self, allows: impl Fn(&Path) -> bool + Send + Sync + 'static) {
        assert!(
            self.allows.set(Box::new(allows)).is_ok(),
            "saved-agent policy already bound"
        );
    }

    pub(super) fn is_bound(&self) -> bool {
        self.allows.get().is_some()
    }

    fn check_origin(&self, agent: &AgentId, origin: Option<&AgentTraceOrigin>) -> io::Result<()> {
        let Some(allows) = self.allows.get() else {
            return Ok(());
        };
        let Some(origin) = origin else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "cannot load agent `{agent}`: history lacks a recorded writer project; start a fresh session"
                ),
            ));
        };
        let root = Path::new(OsStr::from_bytes(&origin.project_root));
        if !allows(root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "cannot load agent `{agent}`: writer project {root:?} is outside agent_load.allow_project_roots"
                ),
            ));
        }
        Ok(())
    }

    pub(super) fn check_records(
        &self,
        agent: &AgentId,
        records: &[PersistedAgentEvent],
    ) -> io::Result<()> {
        for record in records {
            self.check_origin(agent, record.trace_origin.as_ref())?;
        }
        Ok(())
    }

    /// Inspect only complete frames under the preflight lock. Ordinary recovery
    /// owns torn tails, semantic validation and any later repairs.
    pub(super) fn check_preflight(&self, agent: &AgentId, journal: File) -> io::Result<()> {
        #[derive(Deserialize)]
        struct Stamp {
            trace_origin: Option<AgentTraceOrigin>,
        }
        let mut reader = BufReader::new(journal);
        let mut bytes = Vec::new();
        loop {
            let len = match crate::record_log::read_record_length(&mut reader) {
                Ok(Some(len)) => len,
                Ok(None) => break,
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(error) => return Err(error),
            };
            if len > crate::record_log::MAX_RECORD_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "agent frame exceeds the record limit",
                ));
            }
            bytes.resize(len as usize, 0);
            match reader.read_exact(&mut bytes) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(error) => return Err(error),
            }
            let stamp: Stamp = tau_proto::decode_message_from_slice(&bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            self.check_origin(agent, stamp.trace_origin.as_ref())?;
        }
        Ok(())
    }
}
