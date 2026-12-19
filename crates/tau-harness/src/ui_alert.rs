//! Live operator notices within one private local runtime root.

use std::collections::HashMap;
use std::os::unix::fs::FileTypeExt as _;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{io, thread};

use serde::{Deserialize, Serialize};
use tau_proto::{AgentId, AgentPromptId, SessionId};

/// Foreign sessions age out unanswered requests after one hour.
pub const FOREIGN_ATTENTION_TTL: Duration = Duration::from_secs(3600);

/// Content-free projection of one canonical event for human operators.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UiAlert {
    /// Originating session, even when no UI is attached there.
    pub session: SessionId,
    /// Public source agent identity.
    pub agent: AgentId,
    /// Closed set of facts allowed between sessions.
    pub kind: UiAlertKind,
}

/// Information permitted on the live UI notice lane.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum UiAlertKind {
    /// The reason remains private to the source session.
    Attention,
    /// A user responded to a previously announced request.
    AttentionCleared,
    /// A large estimated reusable prefix yielded few cache reads.
    CacheMiss {
        /// Canonical prompt identity shared with the agent performance trace.
        prompt: AgentPromptId,
        /// Estimated reusable input tokens.
        reusable: u64,
        /// Tokens read from the cache.
        cached: u64,
    },
}

impl UiAlertKind {
    /// Flag near-total loss on a substantial prefix, or a loss of at
    /// least 32k tokens on a prefix with at most half reused.
    pub(crate) fn severe_miss(reusable: u64, cached: u64) -> bool {
        (16_384 <= reusable && cached <= reusable / 5)
            || (32_768 <= reusable.saturating_sub(cached) && cached <= reusable / 2)
    }
}

/// A grep key shared by the operator warning and the source daemon log.
pub fn cache_miss_id(session: &SessionId, prompt: &AgentPromptId) -> String {
    format!("cache-miss:{session}:{prompt}")
}

/// One interactive UI's ephemeral subscription. Datagrams have no history.
pub struct UiAlertListener {
    socket: UnixDatagram,
    path: PathBuf,
}

impl UiAlertListener {
    /// Register a private socket for this UI in its selected runtime root.
    pub fn bind() -> io::Result<Self> {
        Self::bind_in(&crate::runtime_dir::prepare_ui_alert_dir()?)
    }

    fn bind_in(directory: &Path) -> io::Result<Self> {
        let path = directory.join(format!("{:016x}", rand::random::<u64>()));
        let socket = UnixDatagram::bind(&path)?;
        let listener = Self { socket, path };
        listener.socket.set_nonblocking(true)?;
        Ok(listener)
    }

    /// Read one available alert without waiting on the renderer thread.
    pub fn try_recv(&self) -> Option<UiAlert> {
        let mut buf = [0; 4097];
        let len = self.socket.recv(&mut buf).ok()?;
        tau_proto::decode_message_from_slice(buf[..4096].get(..len)?).ok()
    }
}

impl Drop for UiAlertListener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Bound filesystem fanout away from both canonical publication and rendering.
pub(crate) struct UiAlertPublisher {
    tx: mpsc::SyncSender<UiAlert>,
    /// Recently announced requests in this source session.
    attention: HashMap<AgentId, Instant>,
    last_cache_warning: HashMap<AgentId, Instant>,
}

impl UiAlertPublisher {
    /// Start the bounded publisher using the caller's runtime namespace.
    pub(crate) fn spawn(directory: PathBuf) -> io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(32);
        thread::Builder::new()
            .name("tau-ui-alerts".into())
            .spawn(move || {
                let Ok(socket) = UnixDatagram::unbound() else {
                    return;
                };
                if socket.set_nonblocking(true).is_err() {
                    return;
                }
                for alert in rx {
                    broadcast(&directory, &socket, &alert);
                }
            })?;
        Ok(Self {
            tx,
            attention: HashMap::new(),
            last_cache_warning: HashMap::new(),
        })
    }

    /// Enqueue a live alert, suppressing repeated cache warnings per source.
    pub(crate) fn publish(&mut self, alert: UiAlert, now: Instant) {
        let cache = matches!(alert.kind, UiAlertKind::CacheMiss { .. });
        self.attention
            .retain(|_, last| now.duration_since(*last) < FOREIGN_ATTENTION_TTL);
        let request = matches!(alert.kind, UiAlertKind::Attention);
        if matches!(alert.kind, UiAlertKind::AttentionCleared)
            && self.attention.remove(&alert.agent).is_none()
        {
            return;
        }
        if cache {
            self.last_cache_warning
                .retain(|_, last| now.duration_since(*last) < Duration::from_secs(300));
            if self.last_cache_warning.contains_key(&alert.agent) {
                return;
            }
        }
        let agent = alert.agent.clone();
        if self.tx.try_send(alert).is_err() {
            return;
        }
        if request {
            self.attention.insert(agent, now);
        } else if cache {
            self.last_cache_warning.insert(agent, now);
        }
    }
}

fn broadcast(directory: &Path, socket: &UnixDatagram, alert: &UiAlert) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let Ok(payload) = tau_proto::encode_message_to_vec(alert) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Err(error) = socket.send_to(&payload, &path)
            && error.kind() == io::ErrorKind::ConnectionRefused
            && entry.file_type().is_ok_and(|t| t.is_socket())
        {
            // A killed UI left its randomly named socket behind.
            let _ = std::fs::remove_file(path);
        }
    }
}
