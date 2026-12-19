//! Opt-in, same-protocol exports. These are not harness prompt attempts.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::thread::Builder;
use std::time::Duration;

use serde::Deserialize;
use tau_client::{ClientError, ClientHandle, ClientResult};
use tau_proto::{ExtensionDataResultPayload, ProviderName};
use tau_provider::OutboundNetworkPolicy;
use tau_provider::forwarding::{ChatDescriptor, ChatModel, service_name};
use tokio::sync::{Semaphore, oneshot, watch};

use self::meter::Meter;
use crate::{
    BuiltinProviderProfile, BuiltinProviderProfiles, ChatCompletionsCompat, ChatCompletionsModel,
    CredentialObservation, ProviderCredential,
};
pub(super) mod chatgpt;
mod http;
mod meter;
mod rates;
mod relay;
mod request;
mod responses;
mod stream;
#[cfg(all(test, unix))]
mod tests;

/// Each admitted native request can need a WebSocket pair and a credential
/// lookup.
const MAX_CONCURRENT_REQUESTS: usize = 32;

#[derive(Default, Deserialize)]
struct Config {
    /// Exact named exports. Unrelated extension options remain independent.
    #[serde(default)]
    forward: BTreeMap<String, Export>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    /// Same protocol at both ends.
    protocol: String,
    /// Also expose scoped HTTP Responses on a compatible Chat route.
    #[serde(default)]
    responses: bool,
    /// Operator-qualified IDs.
    models: Vec<String>,
    /// Shared grant policy.
    limits: rates::Limits,
}
struct Model {
    /// Selected operator capabilities and prices.
    settings: ChatCompletionsModel,
    /// Effective wire controls.
    compat: ChatCompletionsCompat,
    /// Effective output limit.
    max: u32,
}
struct Plan<R = Route> {
    /// Broker name.
    name: String,
    /// Public metadata only.
    descriptor: Vec<u8>,
    /// Source of credentials.
    provider: ProviderName,
    /// Frozen route without secrets.
    route: R,
}
/// HTTP request and stream dialect selected by the scoped route.
enum Wire {
    Chat,
    Responses,
}
struct Route {
    /// Fixed destination.
    url: String,
    /// Fixed sibling endpoint; never accept a client-selected URL.
    responses: Option<String>,
    /// Optional exclusive local transport.
    socket: Option<std::path::PathBuf>,
    /// Public IDs only.
    models: BTreeMap<String, Model>,
    /// Request bytes before decoding.
    bytes: usize,
    /// Application-level stream idle bound.
    idle: Duration,
    /// Shared by every client of this export.
    meter: Arc<Mutex<Meter>>,
}
fn plan(name: &str, export: Export, profiles: &BuiltinProviderProfiles) -> Option<Plan> {
    let name = service_name(name)?;
    if export.protocol != "chat_completions" || !export.limits.valid(false) {
        return None;
    }
    let provider = export
        .models
        .first()?
        .parse::<tau_proto::ModelId>()
        .ok()?
        .provider;
    let BuiltinProviderProfile::ChatCompletions(profile) = profiles.providers.get(&provider)?
    else {
        return None;
    };
    let base = profile.base_url.trim_end_matches('/');
    let url = format!("{base}/chat/completions");
    let endpoint = url::Url::parse(&url).ok()?;
    if !profile.extra_body.is_empty()
        || !matches!(endpoint.scheme(), "http" | "https")
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
    {
        return None;
    }
    let mut models = BTreeMap::new();
    let mut cap = export.limits.max_output_tokens?;
    if profile.max_output_tokens > 0 {
        cap = cap.min(profile.max_output_tokens);
    }
    let mut public = ChatDescriptor {
        version: 1,
        protocol: export.protocol,
        max_output_tokens: cap,
        models: vec![],
    };
    for id in export.models {
        let id = id.parse::<tau_proto::ModelId>().ok()?;
        let m = profile.models.iter().find(|m| m.id == id.model)?;
        if id.provider != provider
            || models.contains_key(m.id.as_str())
            || !m.extra_body.is_empty()
            || !m.effort_overrides.is_empty()
            || !m.hosted_tool_capabilities.is_empty()
        {
            return None;
        }
        let mut compat = crate::chat_completions::resolved_compat(profile, m).into_owned();
        let mut settings = m.clone();
        if crate::chat_completions::is_toolless_openai_route(profile, m) {
            settings.supported_tool_types.clear();
            settings.supports_parallel_tool_calls = false;
        }
        if settings.supported_tool_types.is_empty() {
            compat.tool_choice = false;
        }
        // The scoped forwarder does not admit response_format.
        compat.json_schema = false;
        compat.scheme_exec_grammar = false;
        compat.parallel_tool_calls &= settings.supports_parallel_tool_calls;
        if compat.openai_prompt_cache.is_some()
            || !matches!(
                compat.cache_usage,
                crate::chat_completions::CacheUsageCompat::None
                    | crate::chat_completions::CacheUsageCompat::OpenAi
            )
        {
            return None;
        }
        let max = m.requested_output_tokens(cap);
        public.models.push(ChatModel {
            id: m.id.clone(),
            context_window: m.context_window,
            max_input_tokens: m.max_input_tokens,
            max_output_tokens: max,
            supported_tool_types: settings.supported_tool_types.clone(),
            supports_parallel_tool_calls: settings.supports_parallel_tool_calls,
            compat: serde_json::to_value(&compat).ok()?,
        });
        models.insert(
            m.id.as_str().to_owned(),
            Model {
                settings,
                compat,
                max,
            },
        );
    }
    let descriptor = serde_json::to_vec(&public).ok()?;
    if descriptor.len() > tau_proto::socket::DESCRIPTOR {
        return None;
    }
    Some(Plan {
        name,
        descriptor,
        provider,
        route: Route {
            url,
            responses: export.responses.then(|| format!("{base}/responses")),
            socket: profile.unix_socket.clone(),
            models,
            bytes: export.limits.max_request_bytes,
            idle: Duration::from_secs(profile.application_idle_timeout_secs.get().into()),
            meter: Arc::new(Mutex::new(Meter::new(export.limits))),
        },
    })
}

type Replies = Arc<Mutex<BTreeMap<String, oneshot::Sender<ExtensionDataResultPayload>>>>;
/// A canceled request removes its waiter even when the Secret reply is late.
struct Pending<'a> {
    /// RPC registry in the manual loop.
    replies: &'a Replies,
    /// Unique key for this read.
    id: String,
}
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.replies
            .lock()
            .expect("secret replies")
            .remove(&self.id);
    }
}
struct Secret {
    /// Startup credential generation, never silently rebound.
    hash: blake3::Hash,
    /// Configured Secret file.
    path: tau_proto::ExtensionDataPath,
    /// Provider-owned RPC endpoint.
    handle: ClientHandle,
    /// Correlations shared with the manual loop.
    replies: Replies,
}
impl Secret {
    async fn key(&self) -> Option<String> {
        let request_id = format!("forward-{:032x}", rand::random::<u128>());
        let (tx, rx) = oneshot::channel();
        self.replies
            .lock()
            .expect("secret replies")
            .insert(request_id.clone(), tx);
        let _pending = Pending {
            replies: &self.replies,
            id: request_id.clone(),
        };
        let handle = self.handle.clone();
        let request = tau_proto::ExtensionDataRequest {
            request_id: request_id.clone(),
            scope: tau_proto::ExtensionDataScope::Secret,
            expected_session_id: None,
            op: tau_proto::ExtensionDataRequestOp::ReadFile {
                path: self.path.clone(),
            },
        };
        let result = tokio::time::timeout(Duration::from_secs(10), async move {
            tokio::task::spawn_blocking(move || {
                handle.send(tau_proto::HarnessInputMessage::ExtensionDataRequest(
                    request,
                ))
            })
            .await
            .ok()?
            .ok()?;
            rx.await.ok()
        })
        .await;
        let ExtensionDataResultPayload::Ok {
            value: tau_proto::ExtensionDataValue::ReadFile { contents },
        } = result.ok()??
        else {
            return None;
        };
        if blake3::hash(&contents) != self.hash {
            return None;
        }
        Some(
            tau_provider::credential_codec::decode::<crate::credential_record::ApiKeyCredential>(
                &contents,
            )
            .ok()?
            .into_value(),
        )
    }
}
enum Destination {
    Chat(Route),
    Native(chatgpt::Native),
}
impl<R> Plan<R> {
    fn into_service(self, route: fn(R) -> Destination) -> Plan<Destination> {
        Plan {
            name: self.name,
            descriptor: self.descriptor,
            provider: self.provider,
            route: route(self.route),
        }
    }
}
struct Service {
    /// Validated export.
    route: Destination,
    /// Persistent pairs leave room for control requests.
    pairs: Semaphore,
    /// Shared provider outbound policy.
    network: Arc<OutboundNetworkPolicy>,
    /// Absent for keyless profiles.
    secret: Option<Secret>,
    /// Withdraw on changed or lost credentials.
    stop: watch::Sender<bool>,
}
enum Binding {
    Fixed(Option<CredentialObservation>),
    OAuth(chatgpt::Pin),
}
struct Lease {
    /// Operator profile name.
    provider: ProviderName,
    /// Pinned Secret generation, if any.
    binding: Binding,
    /// Listener and all active work share this cancellation signal.
    stop: watch::Sender<bool>,
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}
#[derive(Default)]
pub(super) struct Exports {
    /// One lifetime per configured listener.
    leases: Vec<Lease>,
    /// Async Secret reads older than a synchronous observation of their
    /// provider.
    superseded: BTreeMap<ProviderName, BTreeSet<String>>,
    /// The manual loop installs its waker immediately after Configure.
    pub(super) runtime: chatgpt::Runtime,
    /// Only live forwarded credential reads.
    replies: Replies,
}
impl Exports {
    pub(super) fn start(
        configure: &tau_proto::Configure,
        profiles: &BuiltinProviderProfiles,
        usable: &BuiltinProviderProfiles,
        observations: Option<&BTreeMap<ProviderName, CredentialObservation>>,
        handle: &ClientHandle,
        network: Arc<OutboundNetworkPolicy>,
    ) -> ClientResult<Self> {
        let config = configure
            .config
            .deserialized::<Option<Config>>()
            .map_err(|_| ClientError::handler("invalid provider forward configuration"))?
            .unwrap_or_default();
        let mut exports = Self::default();
        if config.forward.is_empty() {
            return Ok(exports);
        }
        if config.forward.len() > 8 {
            return Err(ClientError::handler("at most eight provider exports"));
        }
        let sockets = handle
            .sockets()
            .map_err(|_| ClientError::handler("provider forwarding requires named sockets"))?;
        let mut ready = vec![];
        for (name, export) in config.forward {
            let invalid = || {
                ClientError::handler(
                    "invalid or unavailable provider forward route, model or limits",
                )
            };
            if export.protocol == "chatgpt" {
                let (plan, binding) =
                    chatgpt::plan(&name, export, usable, observations, exports.runtime.clone())
                        .ok_or_else(invalid)?;
                ready.push((plan.into_service(Destination::Native), binding, None));
                continue;
            }
            let plan = plan(&name, export, profiles).ok_or_else(invalid)?;
            usable.providers.get(&plan.provider).ok_or_else(invalid)?;
            let binding = observations.and_then(|o| o.get(&plan.provider)).cloned();
            let secret = match (profiles.credentials.get(&plan.provider), &binding) {
                (Some(ProviderCredential::Keyless), None) => None,
                (
                    Some(ProviderCredential::Stored(reference)),
                    Some(CredentialObservation::Contents(hash)),
                ) => Some(Secret {
                    hash: *hash,
                    path: reference.path().clone(),
                    handle: handle.clone(),
                    replies: exports.replies.clone(),
                }),
                _ => return Err(invalid()),
            };
            ready.push((
                plan.into_service(Destination::Chat),
                Binding::Fixed(binding),
                secret,
            ));
        }
        for (plan, binding, secret) in ready {
            let (stop, rx) = watch::channel(false);
            exports.leases.push(Lease {
                provider: plan.provider,
                binding,
                stop: stop.clone(),
            });
            let service = Arc::new(Service {
                route: plan.route,
                pairs: Semaphore::new(MAX_CONCURRENT_REQUESTS),
                network: network.clone(),
                secret,
                stop,
            });
            let sockets = sockets.clone();
            Builder::new()
                .name("provider-forward".into())
                .spawn(move || {
                    if http::serve(sockets, plan.name, plan.descriptor, service, rx).is_err() {
                        tracing::warn!("provider forwarding listener unavailable");
                    }
                })
                .map_err(|_| ClientError::handler("cannot start provider forwarding"))?;
        }
        Ok(exports)
    }
    /// Synchronous Secret RPC can skip over earlier replies in the manual
    /// runtime. Those replies still belong to their prompts, but cannot update
    /// the publisher. Replace each set with only the currently pending reads.
    pub(super) fn observe_sync(
        &mut self,
        selected: Option<&ProviderName>,
        profiles: &BuiltinProviderProfiles,
        observations: &BTreeMap<ProviderName, CredentialObservation>,
        pending: &crate::PromptCredentialAdmissionState,
    ) {
        self.reconcile(selected, profiles, observations);
        for lease in &self.leases {
            let provider = &lease.provider;
            if selected.is_some_and(|name| name != provider) {
                continue;
            }
            let reads = pending
                .admissions
                .iter()
                .filter(|a| &a.kind.model().provider == provider)
                .filter_map(|a| a.request_id.clone());
            let reloads = pending.oauth_rpcs.iter().filter_map(|(id, rpc)| match rpc {
                crate::PromptOAuthRpc::Reload { key, .. }
                | crate::PromptOAuthRpc::CompareAndSwap { key, .. }
                    if &key.provider == provider =>
                {
                    Some(id.clone())
                }
                _ => None,
            });
            self.superseded
                .insert(provider.clone(), reads.chain(reloads).collect());
        }
    }

    /// Reconcile in Secret observation order, independently of prompt FIFO.
    pub(super) fn observe_async(
        &mut self,
        provider: &ProviderName,
        id: &str,
        profiles: &BuiltinProviderProfiles,
        observations: &BTreeMap<ProviderName, CredentialObservation>,
    ) {
        if !self.superseded(provider, id) {
            self.reconcile(Some(provider), profiles, observations);
        }
    }

    fn superseded(&self, provider: &ProviderName, id: &str) -> bool {
        self.superseded
            .get(provider)
            .is_some_and(|ids| ids.contains(id))
    }

    /// A failed read is authoritative unless a synchronous read overtook it.
    pub(super) fn read_failed(&mut self, provider: &ProviderName, id: &str) {
        if !self.superseded(provider, id) {
            self.leases.retain(|lease| &lease.provider != provider);
        }
    }

    /// A transport or CAS failure belongs only to its original generation.
    pub(super) fn refresh_failed(&mut self, key: &crate::PromptOAuthRefreshKey, id: Option<&str>) {
        if id.is_some_and(|id| self.superseded(&key.provider, id)) {
            return;
        }
        self.leases.retain(|lease| {
            lease.provider != key.provider
                || !matches!(&lease.binding, Binding::OAuth(pin) if pin.matches(&key.generation))
        });
    }

    fn reconcile(
        &mut self,
        selected: Option<&ProviderName>,
        profiles: &BuiltinProviderProfiles,
        observations: &BTreeMap<ProviderName, CredentialObservation>,
    ) {
        self.leases.retain(|lease| {
            let provider = &lease.provider;
            if selected.is_some_and(|name| name != provider) {
                return true;
            }
            let observed = observations.get(provider);
            match &lease.binding {
                Binding::Fixed(binding) => observed == binding.as_ref(),
                Binding::OAuth(pin) => pin.observe(profiles.providers.get(provider), observed),
            }
        });
    }
    pub(super) fn reply(&self, id: &str) -> Option<oneshot::Sender<ExtensionDataResultPayload>> {
        self.replies.lock().expect("secret replies").remove(id)
    }
}
