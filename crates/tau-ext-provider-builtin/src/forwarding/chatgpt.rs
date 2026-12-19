//! Native publisher planning and per-create authority. The listener owns the
//! pair of sockets; the manual loop alone can rotate credentials.
use std::sync::OnceLock;
use std::sync::mpsc::Sender;
use std::time::Instant;

use tau_proto::ModelId;
use tau_provider::forwarding::ChatGptDescriptor;
use tau_provider_codex::ResolvedConfig;
use tokio::sync::Semaphore;

use super::meter::Ticket;
use super::*;
use crate::{ManualRuntimeWaker, WorkerMessage, chatgpt_account_identity, oauth_token_is_expired};

pub(crate) type Runtime = Arc<OnceLock<(Sender<WorkerMessage>, ManualRuntimeWaker)>>;

/// Immutable account binding, mutable Secret generation. A replacement retires
/// all existing sockets, even if the credential changes back before a wakeup.
pub(super) struct Pin {
    /// Startup account, never sent downstream.
    account: String,
    /// Last observed generation of this account.
    generation: watch::Sender<blake3::Hash>,
}

impl Pin {
    pub(super) fn matches(&self, generation: &str) -> bool {
        self.generation.borrow().to_hex().as_str() == generation
    }

    pub(super) fn observe(
        &self,
        profile: Option<&BuiltinProviderProfile>,
        observed: Option<&CredentialObservation>,
    ) -> bool {
        let (
            Some(BuiltinProviderProfile::Chatgpt(profile)),
            Some(CredentialObservation::Contents(hash)),
        ) = (profile, observed)
        else {
            return false;
        };
        if chatgpt_account_identity(&profile.auth)
            .ok()
            .flatten()
            .as_ref()
            != Some(&self.account)
            || profile.auth.access_token.trim().is_empty()
        {
            return false;
        }
        self.generation.send_if_modified(|current| {
            let changed = *current != *hash;
            *current = *hash;
            changed
        });
        true
    }
}

enum Source {
    /// No fallback or local credential lookup, including on Unix dial failure.
    Local(crate::forwarded_chatgpt::ForwardedChatGpt),
    /// The root joins ordinary prompt refreshes for this exact generation.
    Root(watch::Receiver<blake3::Hash>, Runtime),
}

pub(super) struct Native {
    /// All allowed IDs belong to one startup provider.
    pub(super) models: BTreeMap<String, ModelId>,
    /// Same subset advertised to clients; checked on every create.
    pub(super) lite_models: Vec<tau_proto::ModelName>,
    /// Fixed destination and authentication authority.
    source: Source,
    /// Maximum JSON payload of one response.create.
    pub(super) bytes: usize,
    /// Shared by turns across all downstream sockets and scopes.
    pub(super) meter: Arc<Mutex<Meter>>,
    /// Bound main-loop waiters even when clients disconnect during a refresh.
    pending: Arc<Semaphore>,
}

pub(super) fn plan(
    name: &str,
    export: Export,
    usable: &BuiltinProviderProfiles,
    observations: Option<&BTreeMap<ProviderName, CredentialObservation>>,
    runtime: Runtime,
) -> Option<(Plan<Native>, Binding)> {
    let name = service_name(name)?;
    if export.responses || export.protocol != "chatgpt" || !export.limits.valid(true) {
        return None;
    }
    let provider = export.models.first()?.parse::<ModelId>().ok()?.provider;
    let observed = observations.and_then(|all| all.get(&provider));
    let profile = usable.providers.get(&provider)?;
    let (source, binding) = match (profile, usable.credentials.get(&provider)?, observed) {
        (BuiltinProviderProfile::ForwardedChatgpt(local), ProviderCredential::Keyless, None) => {
            local.validate().ok()?;
            (Source::Local(local.clone()), Binding::Fixed(None))
        }
        (
            BuiltinProviderProfile::Chatgpt(root),
            ProviderCredential::Stored(_),
            Some(CredentialObservation::Contents(hash)),
        ) => {
            usable.chatgpt_credential_reference(&provider)?;
            let pin = Pin {
                account: chatgpt_account_identity(&root.auth).ok()??,
                generation: watch::channel(*hash).0,
            };
            if !pin.observe(Some(profile), observed) {
                return None;
            }
            (
                Source::Root(pin.generation.subscribe(), runtime),
                Binding::OAuth(pin),
            )
        }
        _ => return None,
    };
    let mut public = ChatGptDescriptor {
        version: 1,
        protocol: export.protocol,
        models: vec![],
        lite_models: vec![],
    };
    let mut models = BTreeMap::new();
    let catalog = tau_provider_codex::models_for_provider(&provider);
    for id in export.models {
        let id = id.parse::<ModelId>().ok()?;
        if id.provider != provider || !catalog.iter().any(|info| info.id == id) {
            return None;
        }
        let lite = match &source {
            Source::Root(..) => tau_provider_codex::supports_lite(id.model.as_str()),
            Source::Local(local) => {
                local.config(&id)?;
                local.allows_lite(id.model.as_str())
            }
        };
        if lite {
            public.lite_models.push(id.model.clone());
        }
        public.models.push(id.model.clone());
        if models.insert(id.model.as_str().to_owned(), id).is_some() {
            return None;
        }
    }
    let descriptor = serde_json::to_vec(&public).ok()?;
    if descriptor.len() > tau_proto::socket::DESCRIPTOR {
        return None;
    }
    let route = Native {
        models,
        lite_models: public.lite_models,
        source,
        pending: Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS)),
        bytes: export.limits.max_request_bytes,
        meter: Arc::new(Mutex::new(Meter::new(export.limits))),
    };
    Some((
        Plan {
            name,
            descriptor,
            provider,
            route,
        },
        binding,
    ))
}

/// One authentication decision. Retain the receiver with the connected socket;
/// a change invalidates the pair, never transparently redials it.
pub(super) struct Resolved {
    /// Provider-owned handshake material.
    pub(super) config: ResolvedConfig,
    /// Absent when another publisher owns the credentials.
    pub(super) generation: Option<watch::Receiver<blake3::Hash>>,
}

/// Content-free, independent of prompt ordering and retry authority.
pub(crate) struct Request {
    /// Allowlisted model in the publisher's namespace.
    pub(crate) model: ModelId,
    /// Only the live export lease holds the sender.
    generation: watch::Receiver<blake3::Hash>,
    /// Returns only to the requesting publisher task.
    reply: oneshot::Sender<Resolved>,
    /// Held through the Secret read and any joined refresh.
    _permit: tokio::sync::OwnedSemaphorePermit,
}
impl Request {
    /// A saved admission cannot reactivate a withdrawn or superseded lease.
    pub(crate) fn accepts(
        &self,
        observations: &BTreeMap<ProviderName, CredentialObservation>,
    ) -> bool {
        self.generation.has_changed().is_ok()
            && observations.get(&self.model.provider)
                == Some(&CredentialObservation::Contents(*self.generation.borrow()))
    }

    /// Return only the still-current generation after any asynchronous
    /// rotation.
    pub(crate) fn finish(
        mut self,
        profiles: &BuiltinProviderProfiles,
        observations: &BTreeMap<ProviderName, CredentialObservation>,
    ) {
        if !self.accepts(observations) {
            return;
        }
        let Some(BuiltinProviderProfile::Chatgpt(profile)) =
            profiles.providers.get(&self.model.provider)
        else {
            return;
        };
        let Ok(Some(account)) = chatgpt_account_identity(&profile.auth) else {
            return;
        };
        if profile.auth.access_token.trim().is_empty()
            || oauth_token_is_expired(profile.auth.expires_at_ms)
        {
            return;
        }
        let config = tau_provider_codex::resolved_config_for_provider_model(
            &self.model.provider,
            &self.model.model,
            tau_provider_codex::ResolvedCredentials::new(
                profile.auth.access_token.clone(),
                Some(account),
            ),
            // Upgrade only. Each create selects its own mode in WS metadata.
            crate::CodexMode::Standard,
        )
        .with_application_idle_timeout_secs(profile.application_idle_timeout_secs);
        self.generation.borrow_and_update();
        let _ = self.reply.send(Resolved {
            config,
            generation: Some(self.generation),
        });
    }
}

impl Native {
    /// Reserve once per create, including repairs and prewarms. Socket lifetime
    /// is independent: the ticket ends at the terminal or cancellation.
    pub(super) fn admit(
        &self,
        scope: Option<&str>,
        model: &str,
        bytes: usize,
    ) -> Result<Ticket, (u16, Option<u64>)> {
        if bytes > self.bytes || !self.models.contains_key(model) {
            let mut meter = self.meter.lock().expect("meter");
            meter
                .check(scope, Instant::now())
                .map_err(|status| (status, None))?;
            meter.reject(scope, self.models.contains_key(model).then_some(model));
            return Err((if bytes > self.bytes { 413 } else { 400 }, None));
        }
        Ticket::admit(self.meter.clone(), scope, model, 0)
    }

    /// Resolve on every admitted create, including reuse of an open pair.
    pub(super) async fn resolve(&self, name: &str) -> Option<Resolved> {
        let model = self.models.get(name)?;
        match &self.source {
            Source::Local(profile) => Some(Resolved {
                config: profile.config(model)?,
                generation: None,
            }),
            Source::Root(generation, runtime) => {
                let (tx, waker) = runtime.get()?;
                let (reply, rx) = oneshot::channel();
                let request = Request {
                    model: model.clone(),
                    generation: generation.clone(),
                    reply,
                    _permit: self.pending.clone().try_acquire_owned().ok()?,
                };
                crate::send_worker_message(tx, waker, WorkerMessage::Forward(request)).ok()?;
                rx.await.ok()
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests;
