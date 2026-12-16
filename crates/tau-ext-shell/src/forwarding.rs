//! Project exact live provider registrations into the shell's filesystem.
//! Blocking broker operations run on workers, never on the policy loop.
pub(crate) mod blobs;
mod endpoint;
mod owned_path;
pub(crate) mod shared;

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use std::{fs, io, thread};

use serde_json::{Value, json};
use tau_client::socket::{Change, Registration, Sockets, Watch};
use tau_client::{ClientError, ClientResult};
use tau_proto::ExtensionName;
use tau_provider::forwarding::{ChatDescriptor, ChatGptDescriptor, service_name};

use self::endpoint::Endpoint;
use self::owned_path::OwnedPath;
use crate::{Output, OutputInner};

const PROFILES: &str = "providers/provider-builtin";

/// Sole lifetime owner. Pending watch/attach replies cannot resurrect the
/// directory.
pub(super) struct Projection {
    /// Stable across publisher withdrawals and replacements.
    pub(super) root: PathBuf,
    /// Shutdown takes the directory before closing any watch.
    directory: Arc<Mutex<Option<Directory>>>,
}

impl Projection {
    pub(super) fn start(tx: &Output, selectors: &[String]) -> ClientResult<Option<Self>> {
        if selectors.is_empty() {
            return Ok(None);
        }
        let watches = parse(selectors)?;
        let sockets = match &tx.inner {
            OutputInner::Client(client) => client.sockets().map_err(|_| {
                ClientError::handler("forwarded_providers requires named socket support")
            })?,
            #[cfg(test)]
            OutputInner::Channel(_) => return Err(ClientError::handler("no socket client")),
        };
        let projection = Self::new().map_err(|e| ClientError::handler(e.to_string()))?;
        for (export, (publisher, name)) in watches {
            let directory = Arc::downgrade(&projection.directory);
            let sockets = sockets.clone();
            thread::Builder::new()
                .name("provider-watch".into())
                .spawn(move || subscribe(&directory, &export, sockets, publisher, &name))
                .map_err(|e| ClientError::handler(e.to_string()))?;
        }
        Ok(Some(projection))
    }

    fn new() -> io::Result<Self> {
        // Keep paths short even when TMPDIR is a long build or remote launcher
        // path.
        let temp = private_directory()?;
        fs::create_dir_all(temp.path().join(PROFILES))?;
        let index = OwnedPath::publish(&temp.path().join("endpoints.json"), &json!({}))?;
        let root = temp.keep();
        let directory = Directory {
            root: root.clone(),
            index: Some(index),
            watches: BTreeMap::new(),
            connections: Arc::default(),
            active: BTreeMap::new(),
            serial: 0,
        };
        Ok(Self {
            root,
            directory: Arc::new(Mutex::new(Some(directory))),
        })
    }
}

fn private_directory() -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("tau-fwd-")
        .rand_bytes(16)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
}

impl Drop for Projection {
    fn drop(&mut self) {
        let directory = self.directory.lock().expect("projection lock").take();
        drop(directory);
    }
}

fn parse(selectors: &[String]) -> ClientResult<BTreeMap<String, (ExtensionName, String)>> {
    if selectors.len() > 8 {
        return Err(ClientError::handler("at most eight forwarded_providers"));
    }
    let mut watches = BTreeMap::<String, _>::new();
    for selector in selectors {
        let invalid =
            || ClientError::handler("expected forwarded_providers entry publisher/export");
        let (publisher, export) = selector.split_once('/').ok_or_else(invalid)?;
        let publisher = ExtensionName::parse(publisher).map_err(|_| invalid())?;
        let name = service_name(export).ok_or_else(invalid)?;
        if watches.keys().any(|s| s.eq_ignore_ascii_case(export)) {
            return Err(ClientError::handler(
                "duplicate forwarded provider export name",
            ));
        }
        watches.insert(export.to_owned(), (publisher, name));
    }
    Ok(watches)
}

type Owner = Weak<Mutex<Option<Directory>>>;

fn update(owner: &Owner, f: impl FnOnce(&mut Directory)) -> bool {
    let Some(owner) = owner.upgrade() else {
        return false;
    };
    let mut guard = owner.lock().expect("projection lock");
    let Some(directory) = guard.as_mut() else {
        return false;
    };
    f(directory);
    true
}

// Reacquire an exact snapshot after transient control-plane pressure. Never
// retry a stream: it may have already spent part of the provider allowance.
fn subscribe(owner: &Owner, export: &str, sockets: Sockets, publisher: ExtensionName, name: &str) {
    while owner.strong_count() != 0 {
        let result = sockets
            .watch(publisher.clone(), name)
            .and_then(|w| observe(owner, export, Arc::new(w)));
        let Err(error) = result else {
            return;
        };
        if !update(owner, |d| {
            d.watches.remove(export);
            d.retire(export);
            tracing::warn!(%export,%error,"provider watch lost");
        }) || !matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
        {
            return;
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn observe(owner: &Owner, export: &str, watch: Arc<Watch>) -> io::Result<()> {
    if !update(owner, |d| {
        d.watches.insert(export.to_owned(), watch.clone());
    }) {
        return Ok(());
    }
    loop {
        let registration = match watch.recv()? {
            Change::Snapshot(None) => {
                tracing::info!(%export, "waiting for provider");
                continue;
            }
            Change::Withdrawn(_) => {
                tracing::info!(%export, "provider withdrawn");
                update(owner, |d| d.retire(export));
                continue;
            }
            Change::Snapshot(Some(r)) | Change::Available(r) => r,
        };
        // Process transitions in order. A delayed attachment is pinned to the
        // observed registration; it can never open streams to a replacement.
        let attachment = match watch.attach(registration.id) {
            Ok(attachment) => attachment,
            // Withdrawn while attaching: consume the ordered watch delta.
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !update(owner, |d| {
            d.retire(export);
            if let Err(error) = d.install(export, registration, attachment) {
                tracing::warn!(%export, %error, "cannot project provider");
            }
        }) {
            return Ok(());
        }
    }
}

/// Serialize local metadata changes across independently advancing watches.
struct Directory {
    /// Unique on the execution host.
    root: PathBuf,
    /// Close these to unblock recv on shell shutdown.
    watches: BTreeMap<String, Arc<Watch>>,
    /// Reserve client control slots across all listeners.
    connections: Arc<AtomicUsize>,
    /// Only fully installed endpoints are discoverable.
    active: BTreeMap<String, (Endpoint, Option<OwnedPath>, Value)>,
    /// Atomically replaced public index, removed before its parent.
    index: Option<OwnedPath>,
    /// Never rebind even a withdrawn path.
    serial: u64,
}

impl Directory {
    fn install(
        &mut self,
        export: &str,
        registration: Registration,
        attachment: tau_client::socket::Attachment,
    ) -> io::Result<()> {
        let descriptor: Value = serde_json::from_slice(&registration.descriptor)?;
        let protocol = descriptor["protocol"]
            .as_str()
            .filter(|p| !p.is_empty())
            .ok_or(io::ErrorKind::InvalidData)?;
        let version = descriptor["version"]
            .as_u64()
            .ok_or(ErrorKind::InvalidData)?;
        self.serial += 1;
        let path = self.root.join(format!("{}.sock", self.serial));
        let endpoint = Endpoint::bind(&path, attachment, self.connections.clone())?;
        let mut public = json!({"protocol":protocol, "version":version, "unix_socket":path});
        let profile = if protocol == "chat_completions" && version == 1 {
            let chat: ChatDescriptor = serde_json::from_value(descriptor)?;
            public["base_url"] = json!("http://localhost/v1");
            Some(OwnedPath::publish(
                &self.profile(export),
                &json!({
                    "kind":"chat_completions", "base_url":public["base_url"], "unix_socket":path,
                    "credential":{"kind":"none"}, "max_output_tokens":chat.max_output_tokens, "models":chat.models,
                }),
            )?)
        } else if protocol == "chatgpt" && version == 1 {
            let chat: ChatGptDescriptor = serde_json::from_slice(&registration.descriptor)?;
            public["base_url"] = json!("http://localhost/v1");
            let mut profile = json!({
                    "kind":"forwarded_chatgpt", "base_url":public["base_url"], "unix_socket":path,
                    "credential":{"kind":"none"}, "models":chat.models,
            });
            if !chat.lite_models.is_empty() {
                profile["lite_models"] = json!(chat.lite_models);
            }
            Some(OwnedPath::publish(&self.profile(export), &profile)?)
        } else {
            tracing::info!(%export, "unsupported Tau provider protocol; Unix socket only");
            None
        };
        self.active
            .insert(export.to_owned(), (endpoint, profile, public));
        if let Err(error) = self.refresh() {
            self.retire(export);
            return Err(error);
        }
        Ok(())
    }

    fn profile(&self, export: &str) -> PathBuf {
        self.root.join(PROFILES).join(format!("{export}.json"))
    }

    fn refresh(&mut self) -> io::Result<()> {
        let map = self
            .active
            .iter()
            .map(|(name, (_, _, v))| (name.clone(), v.clone()))
            .collect();
        self.index
            .as_mut()
            .expect("live index")
            .replace(&Value::Object(map))?;
        Ok(())
    }

    fn retire(&mut self, export: &str) {
        if self.active.remove(export).is_some()
            && let Err(error) = self.refresh()
        {
            tracing::warn!(%error, "cannot update provider index");
        }
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        for watch in self.watches.values() {
            watch.close();
        }
        self.active.clear();
        self.index.take();
        // A client may have put its own files here. Never remove recursively.
        let _ = fs::remove_dir(self.root.join(PROFILES));
        let _ = fs::remove_dir(self.root.join("providers"));
        let _ = fs::remove_dir(&self.root);
    }
}
