//! Prepare a control on the scheduler, before committing it to the owner.
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::{fs, io};

use tau_client::socket::{Attachment, CapabilityListener, Sockets};
use tau_proto::{CborValue, ToolStarted};

use super::relay;
use crate::argument::argument_text;
use crate::forwarding::{OwnedPath, private_directory};
use crate::{ExtConfig, Output, OutputInner};

/// Shutdown interrupts a blocked offer and invalidates pending opens. The
/// forward's owned path must be dropped before its containing directory.
pub(super) enum Control {
    Publish(Arc<CapabilityListener>),
    Forward {
        attachment: Arc<Attachment>,
        _path: OwnedPath,
        _directory: Directory,
    },
}
impl Drop for Control {
    fn drop(&mut self) {
        match self {
            Self::Publish(listener) => listener.close(),
            Self::Forward { attachment, .. } => attachment.close(),
        }
    }
}

/// Never recursively delete user-created entries during path cleanup.
pub(super) struct Directory(PathBuf);
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

/// No local admission or backend dials until the owner runs this worker.
pub(super) struct Setup {
    /// Sole revocation authority.
    pub(super) control: Control,
    /// Reference or path sent only to the requesting caller.
    pub(super) field: (CborValue, CborValue),
    /// Lifetime monitor and bounded stream dispatcher.
    pub(super) worker: Box<dyn FnOnce() + Send>,
}

fn sockets(tx: &Output) -> Result<Sockets, String> {
    match &tx.inner {
        OutputInner::Client(client) => client.sockets().map_err(|e| e.to_string()),
        #[cfg(test)]
        OutputInner::Channel(_) => Err("no socket client".into()),
    }
}

/// Check local authority before asking the broker to do anything.
pub(super) fn prepare(
    invoke: &ToolStarted,
    cfg: &ExtConfig,
    tx: &Output,
    streams: Arc<AtomicUsize>,
) -> Result<Setup, String> {
    match invoke.tool_name.as_str() {
        "socket_expose" => {
            let target = argument_text(&invoke.arguments, "target")?;
            if !cfg.socket_targets.contains(&target) {
                return Err("socket target not allowed".into());
            }
            let targets = cfg.socket_targets.clone();
            let (token, listener) = sockets(tx)?
                .listen_capability()
                .map_err(|e| e.to_string())?;
            let listener = Arc::new(listener);
            Ok(Setup {
                control: Control::Publish(listener.clone()),
                field: ("socket".into(), token.into()),
                worker: Box::new(move || relay::publish(listener, target, targets, streams)),
            })
        }
        "socket_forward" if cfg.socket_forward => {
            let token = argument_text(&invoke.arguments, "socket")?;
            let attachment = Arc::new(
                sockets(tx)?
                    .attach_capability(&token)
                    .map_err(|e| e.to_string())?,
            );
            bind(attachment, streams).map_err(|e| e.to_string())
        }
        _ => Err("socket forwarding disabled".into()),
    }
}
fn bind(attachment: Arc<Attachment>, streams: Arc<AtomicUsize>) -> io::Result<Setup> {
    let dir = private_directory()?;
    let path = dir.path().join("socket");
    let listener = UnixListener::bind(&path)?;
    listener.set_nonblocking(true)?;
    Ok(Setup {
        control: Control::Forward {
            attachment: attachment.clone(),
            _path: OwnedPath::new(&path)?,
            _directory: Directory(dir.keep()),
        },
        field: ("path".into(), path.display().to_string().into()),
        worker: Box::new(move || relay::forward(listener, attachment, streams)),
    })
}
