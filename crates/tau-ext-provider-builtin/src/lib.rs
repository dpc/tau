//! Built-in provider registry extension.
//!
//! This crate owns Tau's built-in provider process, registration CLI, scoped
//! credential hydration, model publication, and dispatch across built-in
//! provider backends. Individual backend crates own provider-specific wire
//! formats. Component responsibilities and trust boundaries are summarized in
//! `ARCH-tau-ext-provider-builtin`.

use std::collections::hash_map as path_std_collections_hash_map;
use std::io as path_std_io;

mod backend_observation;
mod cache_contract;
mod cache_refresh;
mod chat_completions;
mod chatgpt_profile;
pub use chatgpt_profile::ChatGptProfile;
mod chatgpt_plan;
mod credential_record;
mod forwarded_chatgpt;
mod forwarding;
mod grok;
mod grok_runtime;
pub use grok::{GrokModel, GrokProfile};
use tau_provider_chatgpt::credential::Credential as ChatGptPlanCredential;
use tau_provider_grok::credential::Credential as GrokCredential;
mod image_resolution;
mod image_tools;
mod search_tools;
use image_tools::ImageRuntime as _;
pub use image_tools::command::run_image_command_stdio;
mod local_summary_validation_error;
mod oauth_refresh_rejection;
mod openai_auth;
mod openai_prompt_cache;
mod output_cost_observation;
mod prewarm;
mod prompt_backend;
mod prompt_oauth;
mod provider_admission;
mod provider_episode_pins;
mod provider_images;
mod quota_refresh;
use prompt_backend::handle_prompt_backend;
mod provider_catalog;
mod provider_settings_validation;
use provider_catalog::{
    PROVIDER_CLI_HELP, PROVIDER_KINDS, models_for_profiles, provider_cli_entry_is_builtin,
    replace_provider_models,
};
mod public_backends;
#[cfg(feature = "quota-test-support")]
mod quota_test_support;
mod reasoning_effort_mapping;
mod receipt_observation;
mod report_sink;
mod responses;
mod retry_status;
mod setup_store;
mod startup;
mod startup_identity;
mod worker_report_sink;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::hash::{Hash, Hasher};
#[cfg(test)]
use std::io::Cursor;
use std::io::{Read, Write};
use std::marker::PhantomData;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use backend_observation::{
    chat_completions_backend, codex_backend as backend_descriptor, observed_backend,
    responses_backend,
};
pub use cache_contract::ProviderCacheContract;
pub use chat_completions::{
    ChatCompletionsCompat, ChatCompletionsModel, ChatCompletionsProvider,
    ChatCompletionsReasoningEffort, ChatCompletionsReasoningEffortWire,
    ChatCompletionsReasoningReplay, LocalSummaryCompactionConfig,
    OpenAiPromptCache as ChatCompletionsOpenAiPromptCache, OpenAiPromptCacheBoundary,
    OpenAiPromptCacheMode, OpenAiPromptCacheOptions, OpenAiPromptCacheTtl,
    OpenRouterDiscoveryError, OpenRouterProfile,
};
use chat_completions::{fetch_openrouter_models, models_for_provider as chat_models_for_provider};
use dialoguer::{Confirm, Input, Password, Select};
use oauth_refresh_rejection::{OAuthRefreshRejectionCache, RefreshCredentialsError};
pub use openai_auth::OpenAiAuth;
pub use openai_prompt_cache::OpenAiPromptCacheKey;
use output_cost_observation::{
    SamplerObservation, WorkerDrainObservation, WorkerOutputObservation, WorkerQueueState,
};
#[cfg(test)]
use prewarm::prewarm_prompt;
use prewarm::{PrewarmAbort, PrewarmKey, PrewarmSupervisor, handle_resolved_prewarm};
use prompt_oauth::{
    PromptOAuthRefresh, PromptOAuthRefreshKey, PromptOAuthRefreshOwner, PromptOAuthRpc,
};
use provider_settings_validation::{
    ProviderSettingsValidationError, ProviderSettingsValidationReason,
    reject_obsolete_local_summary_fields,
};
use public_backends::{handle_chat_completions_backend, handle_public_responses_backend};
#[cfg(feature = "quota-test-support")]
pub use quota_test_support::run_quota_recovery_fixture;
pub use reasoning_effort_mapping::ReasoningEffortMapping;
use receipt_observation::{ReceiptObservation, ReceiptOutcome};
use report_sink::ProviderReportSink;
use responses::models_for_provider as responses_models_for_provider;
pub use responses::{
    OpenAiPromptCache as ResponsesOpenAiPromptCache,
    OpenAiPromptCacheBoundary as ResponsesOpenAiPromptCacheBoundary,
    OpenAiPromptCacheMode as ResponsesOpenAiPromptCacheMode,
    OpenAiPromptCacheOptions as ResponsesOpenAiPromptCacheOptions,
    OpenAiPromptCacheTtl as ResponsesOpenAiPromptCacheTtl, ResponsesCompat, ResponsesModel,
    ResponsesProvider,
};
use serde::{Deserialize, Serialize};
use startup::run_inner_with_executors_and_settings;
use tau_client::{
    ClientError, ClientHandle, ClientResult, DispatchOutcome, ExtensionBuilder,
    ExtensionDataClient, ManualExtensionRuntime, ManualRuntimePoll, ManualRuntimeWaker,
    RawEventContext, TauExtension,
};
use tau_config::provider_settings::{
    ProviderCredential, ProviderCredentialIdentity, ProviderCredentialReference,
    ProviderCredentialSlot, parse_provider_credential,
};
use tau_config::settings::BuiltinComponentIdentity;
#[cfg(test)]
use tau_proto::PeerOutputWriter;
use tau_proto::{
    ClientKind, ContextItem, Event, EventName, HarnessInputMessage, ModelId, ModelName,
    ProviderBackend, ProviderBackendTransport, ProviderCacheMissDiagnostic, ProviderModelInfo,
    ProviderModelsDeclared, ProviderName, ProviderPromptSubmitted, ProviderResponseFinishedReport,
    ProviderResponseStats, ProviderResponseStatusUpdate, ProviderResponseUpdated,
    ProviderStopReason, SecretValue, ServerOffsetMillis, UnixMillis,
};
use tau_provider::credential_codec;
use tau_provider::local_summary_compaction::ConfigError as SummaryCompactionConfigError;
mod compact_progress;
mod compact_route;
use compact_route::{
    apply_compact_route_downgrades, compact_identity_models, compact_with_local_fallback,
};
use tau_provider::retry_policy::{RetryClass, RetryDecision};
use tau_provider_codex::{
    AttemptOutcome as CodexAttemptOutcome, ChatGptRetryIdentity, CodexError, CodexMode,
    CodexRuntime, CompactOutcome, InferenceProfileIdentity, Prompt as CodexPrompt,
    QuotaProfileIdentity, ResolvedConfig, SemanticProgress as CodexSemanticProgress,
    StreamDeltaEmitter as CodexStreamDeltaEmitter, StreamState as CodexStreamState, StreamUpdate,
    TurnAbort, TurnAbortWaker,
};
pub use tau_provider_responses::Transport as ResponsesTransport;
use worker_report_sink::WorkerReportSink;
#[cfg(test)]
use worker_report_sink::{WorkerReportWaker, prepare_worker_report};

/// `tracing` target for events emitted from this extension.
pub const LOG_TARGET: &str = "provider-builtin";

const EXTENSION_NAME: &str = "tau-ext-provider-builtin";
const CHATGPT_PROVIDER_NAME: &str = "chatgpt";
const PROMPT_CREDENTIAL_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounded control mailbox for the single prompt-credential deadline actor.
const PROMPT_CREDENTIAL_DEADLINE_MAILBOX_CAPACITY: usize = 256;

/// Parsed, immutable provider settings accepted by initial Configure.
type SettingsSnapshot = Arc<Mutex<BuiltinProviderProfiles>>;

#[cfg(test)]
fn test_network_policy() -> tau_provider::OutboundNetworkPolicy {
    tau_provider::OutboundNetworkPolicy::from_environment(BTreeMap::new(), None)
}
/// One built-in provider profile hydrated from settings plus a typed
/// credential.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BuiltinProviderProfile {
    /// Public Responses using an independently issued ChatGPT plan grant.
    ChatgptPlan(chatgpt_plan::ChatGptPlanProfile),
    /// Native subscription OAuth using the public xAI Responses route.
    Grok(GrokProfile),
    /// ChatGPT/Codex OAuth provider using the Responses backend.
    Chatgpt(ChatGptProfile),
    /// Keyless standard Responses over a pinned local socket.
    ForwardedChatgpt(forwarded_chatgpt::ForwardedChatGpt),
    /// OpenAI-compatible Chat Completions provider.
    ChatCompletions(ChatCompletionsProvider),
    /// OpenRouter provider using a wrapped Chat Completions backend.
    #[serde(rename = "openrouter")]
    OpenRouter(OpenRouterProfile),
    /// Generic public API-key Responses provider with explicit transport.
    Responses(ResponsesProvider),
}

impl BuiltinProviderProfile {
    /// Validate profile-wide invariants after serde has decoded its local
    /// fields.
    fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::ChatgptPlan(profile) => profile.validate(),
            Self::Grok(profile) => profile.validate(),
            Self::ChatCompletions(provider) => provider.validate(),
            Self::OpenRouter(profile) => profile.validate(),
            Self::Responses(provider) => provider.validate_reasoning_effort(),
            Self::ForwardedChatgpt(profile) => profile.validate(),
            Self::Chatgpt(_) => Ok(()),
        }
    }

    /// Validate model-local summary limits consistently across compatible
    /// provider families.
    fn validate_local_summary_compaction(&self) -> Result<(), SummaryCompactionConfigError> {
        match self {
            Self::ChatgptPlan(profile) => profile.responses().validate_local_summary_compaction(),
            Self::Grok(profile) => profile.responses().validate_local_summary_compaction(),
            Self::ChatCompletions(provider) => provider
                .models
                .iter()
                .try_for_each(ChatCompletionsModel::validate_local_summary_compaction),
            Self::OpenRouter(profile) => profile
                .models
                .iter()
                .try_for_each(ChatCompletionsModel::validate_local_summary_compaction),
            Self::Responses(provider) => provider.validate_local_summary_compaction(),
            Self::ForwardedChatgpt(_) | Self::Chatgpt(_) => Ok(()),
        }
    }
}

/// Registered built-in providers keyed by filename-derived namespace.
#[derive(Clone, Debug, Default)]
pub struct BuiltinProviderProfiles {
    providers: BTreeMap<ProviderName, BuiltinProviderProfile>,
    /// Explicit authentication selection retained for each parsed profile.
    credentials: BTreeMap<ProviderName, ProviderCredential>,
    /// ChatGPT profiles whose OAuth Secret was positively found absent while
    /// hydrating this prompt-time settings snapshot.
    missing_logins: BTreeSet<ProviderName>,
}

impl BuiltinProviderProfiles {
    /// Clones only one indexed profile and its credential selection.
    fn selected(&self, provider: &ProviderName) -> Self {
        let mut selected = Self::default();
        if let Some(profile) = self.providers.get(provider) {
            selected.providers.insert(provider.clone(), profile.clone());
        }
        if let Some(credential) = self.credentials.get(provider) {
            selected
                .credentials
                .insert(provider.clone(), credential.clone());
        }
        selected
    }

    /// Returns whether credential hydration found this ChatGPT profile logged
    /// out.
    fn missing_login(&self, provider: &ProviderName) -> bool {
        self.missing_logins.contains(provider)
    }

    /// Returns the stored OAuth credential selection for one ChatGPT profile.
    fn chatgpt_credential_reference(
        &self,
        provider: &ProviderName,
    ) -> Option<&ProviderCredentialReference> {
        match self.credentials.get(provider) {
            Some(ProviderCredential::Stored(reference))
                if reference.slot() == ProviderCredentialSlot::OAuth =>
            {
                Some(reference)
            }
            Some(ProviderCredential::Stored(_)) | Some(ProviderCredential::Keyless) | None => None,
        }
    }

    #[cfg(test)]
    fn resolve_initial_quota_backends<R>(
        &mut self,
        mut resolve: impl FnMut(&ModelId, &mut Self) -> Option<R>,
    ) -> Vec<(ProviderName, R)> {
        let models = self
            .providers
            .iter()
            .filter_map(|(provider, profile)| {
                let BuiltinProviderProfile::Chatgpt(profile) = profile else {
                    return None;
                };
                profile
                    .catalog(provider)
                    .into_iter()
                    .next()
                    .map(|model| model.id)
            })
            .collect::<Vec<_>>();
        models
            .into_iter()
            .filter_map(|model| {
                let backend = resolve(&model, self)?;
                Some((model.provider, backend))
            })
            .collect()
    }
}

const PROVIDER_RESPONSE_UPDATE_MIN_INTERVAL: Duration = Duration::from_secs(1);
const QUOTA_FETCH_MIN_INTERVAL: Duration = Duration::from_secs(60);
const QUOTA_REFRESH_INTERVAL: Duration = Duration::from_secs(15 * 60);

#[derive(Clone)]
struct QuotaWindowRecord {
    window: tau_proto::ProviderQuotaWindow,
    updated_sequence: tau_proto::ProviderQuotaSequence,
    /// A sparse patch may inherit a reset, but cannot use it to confirm a
    /// cycle.
    explicit_reset: bool,
}

struct QuotaProfileState {
    identity: QuotaProfileIdentity,
    epoch: tau_proto::ProviderQuotaEpoch,
    sequence: tau_proto::ProviderQuotaSequence,
    windows: BTreeMap<tau_proto::ProviderQuotaWindowKey, QuotaWindowRecord>,
    bindings: BTreeMap<ModelId, tau_proto::ProviderQuotaRouteBinding>,
    fetch_in_flight: bool,
    last_fetch_started: Option<Instant>,
    refresh_generation: u64,
    failure_attempt: u8,
    /// Only this Secret request can act on the current refresh generation.
    credential_read: Option<quota_refresh::Pending>,
    /// Retry budget separate from account usage fetch failures.
    credential_failures: u8,
}

/// Single-runtime-loop quota epoch, merge, and fetch-coalescing owner.
#[derive(Default)]
struct QuotaCoordinator {
    profiles: BTreeMap<ProviderName, QuotaProfileState>,
    next_epoch: u64,
}

impl QuotaCoordinator {
    fn profile_epoch(&self, provider: &ProviderName) -> Option<tau_proto::ProviderQuotaEpoch> {
        self.profiles
            .get(provider)
            .map(|current| current.epoch.clone())
    }

    fn epoch_matches(
        &self,
        provider: &ProviderName,
        epoch: &tau_proto::ProviderQuotaEpoch,
    ) -> bool {
        self.profiles
            .get(provider)
            .is_some_and(|current| &current.epoch == epoch)
    }

    fn ensure_profile(
        &mut self,
        provider: ProviderName,
        identity: impl Into<QuotaProfileIdentity>,
    ) -> Option<Event> {
        let identity = identity.into();
        if self
            .profiles
            .get(&provider)
            .is_some_and(|current| current.identity == identity)
        {
            return None;
        }
        self.next_epoch = self.next_epoch.saturating_add(1);
        let epoch =
            tau_proto::ProviderQuotaEpoch::parse(format!("q-{}-{}", now_ms(), self.next_epoch))
                .expect("generated quota epoch is valid");
        self.profiles.insert(
            provider.clone(),
            QuotaProfileState {
                identity,
                epoch: epoch.clone(),
                sequence: tau_proto::ProviderQuotaSequence::new(1),
                windows: BTreeMap::new(),
                bindings: BTreeMap::new(),
                fetch_in_flight: false,
                last_fetch_started: None,
                refresh_generation: 0,
                failure_attempt: 0,
                credential_read: None,
                credential_failures: 0,
            },
        );
        Some(Event::ProviderQuotaReplaceReported(
            tau_proto::ProviderQuotaReplace {
                provider,
                profile_epoch: epoch,
                sequence: tau_proto::ProviderQuotaSequence::new(1),
                establishes_new_epoch: true,
                windows: Vec::new(),
                route_bindings: Vec::new(),
            },
        ))
    }

    fn clear_profile(&mut self, provider: &ProviderName) -> Option<Event> {
        let current = self.profiles.remove(provider)?;
        Some(Event::ProviderQuotaClearReported(
            tau_proto::ProviderQuotaClear {
                provider: provider.clone(),
                profile_epoch: current.epoch,
                sequence: current.sequence.saturating_next(),
            },
        ))
    }

    fn refresh_delay(&self, provider: &ProviderName) -> Duration {
        let now = UnixMillis::new(now_ms());
        self.profiles
            .get(provider)
            .into_iter()
            .flat_map(|current| current.windows.values())
            .filter_map(|record| record.remaining_seconds(now))
            .map(|seconds| Duration::from_secs(seconds).saturating_add(Duration::from_secs(1)))
            .min()
            .unwrap_or(QUOTA_REFRESH_INTERVAL)
            .min(QUOTA_REFRESH_INTERVAL)
            .max(Duration::from_secs(1))
    }

    fn begin_fetch(
        &mut self,
        provider: &ProviderName,
    ) -> Option<(
        tau_proto::ProviderQuotaEpoch,
        tau_proto::ProviderQuotaSequence,
    )> {
        let current = self.profiles.get_mut(provider)?;
        let now = UnixMillis::new(now_ms());
        let reset_due = current
            .windows
            .values()
            .any(|record| record.remaining_seconds(now) == Some(0));
        if current.fetch_in_flight
            || current.last_fetch_started.is_some_and(|started| {
                started.elapsed() < QUOTA_FETCH_MIN_INTERVAL
                    || (!current.windows.is_empty()
                        && !reset_due
                        && started.elapsed() < QUOTA_REFRESH_INTERVAL)
            })
        {
            return None;
        }
        current.fetch_in_flight = true;
        current.last_fetch_started = Some(Instant::now());
        Some((current.epoch.clone(), current.sequence))
    }

    fn schedule_refresh(
        &mut self,
        provider: &ProviderName,
        epoch: &tau_proto::ProviderQuotaEpoch,
    ) -> Option<u64> {
        let current = self.profiles.get_mut(provider)?;
        if &current.epoch != epoch {
            return None;
        }
        current.credential_read = None;
        current.refresh_generation = current.refresh_generation.saturating_add(1);
        Some(current.refresh_generation)
    }

    fn refresh_is_current(
        &self,
        provider: &ProviderName,
        epoch: &tau_proto::ProviderQuotaEpoch,
        generation: u64,
    ) -> bool {
        self.profiles.get(provider).is_some_and(|current| {
            &current.epoch == epoch && current.refresh_generation == generation
        })
    }

    fn failure_delay(&self, provider: &ProviderName) -> Duration {
        let attempt = self
            .profiles
            .get(provider)
            .map_or(0, |current| current.failure_attempt.min(4));
        QUOTA_FETCH_MIN_INTERVAL
            .saturating_mul(1_u32 << u32::from(attempt))
            .min(QUOTA_REFRESH_INTERVAL)
    }

    fn fail_fetch(&mut self, provider: &ProviderName, epoch: &tau_proto::ProviderQuotaEpoch) {
        if let Some(current) = self.profiles.get_mut(provider)
            && &current.epoch == epoch
        {
            current.fetch_in_flight = false;
            current.failure_attempt = current.failure_attempt.saturating_add(1);
        }
    }

    fn finish_fetch(
        &mut self,
        provider: ProviderName,
        epoch: tau_proto::ProviderQuotaEpoch,
        fetch_start_sequence: tau_proto::ProviderQuotaSequence,
        snapshot: tau_provider_codex::FullQuotaSnapshot,
        observed_at_unix_ms: UnixMillis,
    ) -> Option<Event> {
        let current = self.profiles.get_mut(&provider)?;
        if current.epoch != epoch {
            return None;
        }
        current.fetch_in_flight = false;
        let mut fetched = BTreeMap::new();
        for observation in snapshot.windows {
            let window = full_quota_window(observation, observed_at_unix_ms)?;
            fetched.insert(window.key.clone(), window);
        }
        let mut candidate = current.windows.clone();
        candidate.retain(|key, record| {
            record.updated_sequence > fetch_start_sequence || fetched.contains_key(key)
        });
        for (key, window) in fetched {
            if let Some(record) = candidate.get_mut(&key)
                && record.updated_sequence > fetch_start_sequence
            {
                record.reconcile_timing(&window);
                continue;
            }
            candidate.insert(
                key,
                QuotaWindowRecord {
                    window,
                    updated_sequence: current.sequence.saturating_next(),
                    explicit_reset: true,
                },
            );
        }
        if candidate.len() > tau_proto::MAX_PROVIDER_QUOTA_WINDOWS {
            current.failure_attempt = current.failure_attempt.saturating_add(1);
            return None;
        }
        current.sequence = current.sequence.saturating_next();
        current.failure_attempt = 0;
        let sequence = current.sequence;
        current.windows = candidate;
        Some(Event::ProviderQuotaReplaceReported(
            tau_proto::ProviderQuotaReplace {
                provider,
                profile_epoch: epoch,
                sequence,
                establishes_new_epoch: false,
                windows: current
                    .windows
                    .values()
                    .map(|record| record.window.clone())
                    .collect(),
                route_bindings: current.bindings.values().cloned().collect(),
            },
        ))
    }

    fn merge_rolling(
        &mut self,
        model: ModelId,
        profile_identity: impl Into<QuotaProfileIdentity>,
        observation: tau_provider_codex::RollingQuotaObservation,
        observed_at_unix_ms: UnixMillis,
    ) -> Option<Event> {
        let profile_identity = profile_identity.into();
        let provider = model.provider.clone();
        let current = self.profiles.get_mut(&provider)?;
        if current.identity != profile_identity {
            return None;
        }
        let incoming_keys = observation
            .windows
            .iter()
            .map(|window| tau_proto::ProviderQuotaWindowKey {
                limit_id: window.limit_id.clone(),
                window_id: window.window_id.clone(),
            })
            .collect::<HashSet<_>>();
        let resulting_window_count = current
            .windows
            .keys()
            .filter(|key| !incoming_keys.contains(*key))
            .count()
            .saturating_add(incoming_keys.len());
        let adding_binding =
            observation.active_limit_id.is_some() && !current.bindings.contains_key(&model);
        if observation.windows.len() > tau_proto::MAX_PROVIDER_QUOTA_WINDOWS
            || incoming_keys.len() != observation.windows.len()
            || resulting_window_count > tau_proto::MAX_PROVIDER_QUOTA_WINDOWS
            || (adding_binding && current.bindings.len() >= tau_proto::MAX_PROVIDER_QUOTA_BINDINGS)
            || observation.active_limit_id.is_some() != observation.binding_provenance.is_some()
        {
            return None;
        }
        current.sequence = current.sequence.saturating_next();
        let sequence = current.sequence;
        let mut windows = Vec::new();
        for sparse in observation.windows {
            let key = tau_proto::ProviderQuotaWindowKey {
                limit_id: sparse.limit_id.clone(),
                window_id: sparse.window_id.clone(),
            };
            let previous = current.windows.get(&key).map(|record| &record.window);
            let explicit_reset = sparse.reset_at_unix_seconds.is_some();
            let Some(window) = merge_sparse_quota_window(previous, sparse, observed_at_unix_ms)
            else {
                continue;
            };
            current.windows.insert(
                key,
                QuotaWindowRecord {
                    window: window.clone(),
                    updated_sequence: sequence,
                    explicit_reset,
                },
            );
            windows.push(window);
        }
        let mut route_bindings = Vec::new();
        if let (Some(limit_id), Some(provenance)) =
            (observation.active_limit_id, observation.binding_provenance)
        {
            let binding = tau_proto::ProviderQuotaRouteBinding {
                model: model.clone(),
                limit_ids: vec![limit_id],
                observed_at_unix_ms,
                provenance,
            };
            current.bindings.insert(model, binding.clone());
            route_bindings.push(binding);
        }
        if windows.is_empty() && route_bindings.is_empty() {
            return None;
        }
        Some(Event::ProviderQuotaPatchReported(
            tau_proto::ProviderQuotaPatch {
                provider,
                profile_epoch: current.epoch.clone(),
                sequence,
                windows,
                removed_window_keys: Vec::new(),
                route_bindings,
            },
        ))
    }
}

/// Wrap one provider quota observation in explicitly transient publication
/// metadata.
fn quota_report_message(event: Event) -> HarnessInputMessage {
    // ast-grep-ignore: debug-assert-expression-must-not-mutate
    debug_assert!(matches!(
        event,
        Event::ProviderQuotaReplaceReported(_)
            | Event::ProviderQuotaPatchReported(_)
            | Event::ProviderQuotaClearReported(_)
    ));
    HarnessInputMessage::emit_with_persist(event, false)
}

fn send_cache_refresh_terminal(
    handle: &ClientHandle,
    refresh_id: tau_proto::ProviderCacheRefreshId,
    status: tau_proto::ProviderCacheRefreshStatus,
) -> ClientResult<()> {
    handle.send(HarnessInputMessage::emit_transient(
        Event::ProviderCacheRefreshFinishedReported(tau_proto::ProviderCacheRefreshFinished {
            refresh_id,
            status,
        }),
    ))
}

fn quota_profile_identity(config: &ResolvedConfig) -> QuotaProfileIdentity {
    config.profile_identity()
}

fn responses_profile_identity(config: &ResolvedConfig) -> InferenceProfileIdentity {
    config.inference_identity()
}

/// Process-local correlation identity for one resolved provider backend
/// generation.
///
/// Its opaque hash combines the backend and credential state used by prompt
/// workers, cooldowns, and OAuth recovery. It never crosses a protocol or
/// persistence boundary.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct BackendProfileIdentity {
    /// Opaque hash of the resolved backend generation.
    hash: u64,
}

#[cfg(test)]
impl BackendProfileIdentity {
    /// Constructs a deterministic backend identity for focused state tests.
    fn from_test_value(value: u64) -> Self {
        Self { hash: value }
    }
}

/// Provider epochs and pooled-connection invalidation follow account changes,
/// not the Standard/Lite surface of an individual inference or compact request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProviderGeneration {
    /// Shared across private Responses modes.
    Chatgpt(QuotaProfileIdentity),
    /// Other adapters have one inference identity per provider.
    Other(BackendProfileIdentity),
}

fn provider_generation(backend: &PromptBackend) -> Option<ProviderGeneration> {
    match backend {
        PromptBackend::Responses(config) | PromptBackend::ForwardedChatgpt(config) => {
            Some(ProviderGeneration::Chatgpt(config.profile_identity()))
        }
        _ => backend_profile_identity(backend).map(ProviderGeneration::Other),
    }
}

fn backend_profile_identity(backend: &PromptBackend) -> Option<BackendProfileIdentity> {
    let mut hasher = path_std_collections_hash_map::DefaultHasher::new();
    match backend {
        PromptBackend::ChatGptPlan { profile, .. } => {
            "chatgpt_plan".hash(&mut hasher);
            if let Some(credential) = &profile.credential {
                credential.client_id().hash(&mut hasher);
                credential.subject().hash(&mut hasher);
            }
        }
        PromptBackend::Unavailable { .. } => return None,
        PromptBackend::ForwardedChatgpt(config) | PromptBackend::Responses(config) => {
            responses_profile_identity(config).hash(&mut hasher);
        }
        PromptBackend::ChatCompletions { provider, .. } => {
            "chat_completions".hash(&mut hasher);
            provider.base_url.hash(&mut hasher);
            provider.api_key.hash(&mut hasher);
        }
        PromptBackend::PublicResponses { provider, .. } => {
            "responses".hash(&mut hasher);
            provider.base_url.hash(&mut hasher);
            provider.api_key.hash(&mut hasher);
        }
        PromptBackend::Grok { profile, .. } => {
            "grok".hash(&mut hasher);
            profile.client_id.hash(&mut hasher);
            if let Some(credential) = &profile.credential {
                credential.access_token().hash(&mut hasher);
                credential.subject().hash(&mut hasher);
            }
        }
    }
    Some(BackendProfileIdentity {
        hash: hasher.finish(),
    })
}

fn automatic_retry_identity_matches(
    pinned: Option<&ChatGptRetryIdentity>,
    next: &PromptBackend,
) -> bool {
    match (pinned, next) {
        (Some(pinned), PromptBackend::Responses(next)) => {
            next.matches_chatgpt_retry_identity(pinned)
        }
        (Some(_), PromptBackend::Unavailable { .. }) => true,
        (Some(_), _) => false,
        (None, _) => true,
    }
}

impl QuotaWindowRecord {
    /// Scheduling still needs elapsed resets after display trust expires.
    fn remaining_seconds(&self, now: UnixMillis) -> Option<u64> {
        let remaining = self.window.remaining_seconds_at_timing_anchor?;
        let anchor = self.window.timing_anchor_observed_at_unix_ms?;
        let age = now.get().saturating_sub(anchor.get()).div_ceil(1_000);
        Some(
            u64::try_from(remaining.get())
                .unwrap_or_default()
                .saturating_sub(age),
        )
    }

    /// The rolling update owns usage and its timestamp. Only a full snapshot
    /// for the same cycle can renew its two paired clock observations.
    fn reconcile_timing(&mut self, full: &tau_proto::ProviderQuotaWindow) {
        let rolling = &mut self.window;
        if !compatible_quota_cycle(full, rolling) {
            set_quota_timing(rolling, None);
        } else if self.explicit_reset
            && full.reset_at_unix_seconds.is_some()
            && full.remaining_seconds_at_timing_anchor.is_some()
        {
            set_quota_timing(rolling, Some(full));
        }
    }
}

/// A later absolute timestamp alone cannot prove rollover. Keep unexpected
/// drops and cycle changes neutral until reconciled by a new account read.
fn compatible_quota_cycle(
    previous: &tau_proto::ProviderQuotaWindow,
    next: &tau_proto::ProviderQuotaWindow,
) -> bool {
    previous.window_seconds == next.window_seconds
        && next.used_basis_points.saturating_add(100) >= previous.used_basis_points
        && match (previous.reset_at_unix_seconds, next.reset_at_unix_seconds) {
            (Some(old), Some(new)) => old.get().abs_diff(new.get()) <= 60,
            (None, None) => true,
            _ => false,
        }
}

fn set_quota_timing(
    window: &mut tau_proto::ProviderQuotaWindow,
    source: Option<&tau_proto::ProviderQuotaWindow>,
) {
    window.remaining_seconds_at_timing_anchor =
        source.and_then(|s| s.remaining_seconds_at_timing_anchor);
    window.timing_anchor_observed_at_unix_ms =
        source.and_then(|s| s.timing_anchor_observed_at_unix_ms);
    window.server_offset_ms = source.and_then(|s| s.server_offset_ms);
    window.server_offset_observed_at_unix_ms =
        source.and_then(|s| s.server_offset_observed_at_unix_ms);
}

fn full_quota_window(
    observation: tau_provider_codex::QuotaWindowObservation,
    observed_at_unix_ms: UnixMillis,
) -> Option<tau_proto::ProviderQuotaWindow> {
    let window_seconds = observation.window_seconds?;
    let server_offset_ms = match (
        observation.reset_at_unix_seconds,
        observation.remaining_seconds,
    ) {
        (Some(reset), Some(remaining)) => i128::from(reset.get())
            .checked_sub(i128::from(remaining.get()))?
            .checked_mul(1_000)?
            .checked_sub(i128::from(observed_at_unix_ms.get()))?
            .try_into()
            .ok(),
        _ => None,
    };
    Some(tau_proto::ProviderQuotaWindow {
        key: tau_proto::ProviderQuotaWindowKey {
            limit_id: observation.limit_id,
            window_id: observation.window_id,
        },
        used_basis_points: observation.used_basis_points,
        usage_observed_at_unix_ms: observed_at_unix_ms,
        window_seconds,
        reset_at_unix_seconds: observation.reset_at_unix_seconds,
        remaining_seconds_at_timing_anchor: observation.remaining_seconds,
        timing_anchor_observed_at_unix_ms: observation
            .remaining_seconds
            .map(|_| observed_at_unix_ms),
        server_offset_ms: server_offset_ms.map(ServerOffsetMillis::new),
        server_offset_observed_at_unix_ms: server_offset_ms.map(|_| observed_at_unix_ms),
    })
}

fn merge_sparse_quota_window(
    previous: Option<&tau_proto::ProviderQuotaWindow>,
    sparse: tau_provider_codex::QuotaWindowObservation,
    observed_at_unix_ms: UnixMillis,
) -> Option<tau_proto::ProviderQuotaWindow> {
    let window_seconds = sparse
        .window_seconds
        .or_else(|| previous.map(|window| window.window_seconds))?;
    let reset_at_unix_seconds = sparse
        .reset_at_unix_seconds
        .or_else(|| previous.and_then(|window| window.reset_at_unix_seconds));
    let mut window = tau_proto::ProviderQuotaWindow {
        key: tau_proto::ProviderQuotaWindowKey {
            limit_id: sparse.limit_id,
            window_id: sparse.window_id,
        },
        used_basis_points: sparse.used_basis_points,
        usage_observed_at_unix_ms: observed_at_unix_ms,
        window_seconds,
        reset_at_unix_seconds,
        remaining_seconds_at_timing_anchor: None,
        timing_anchor_observed_at_unix_ms: None,
        server_offset_ms: None,
        server_offset_observed_at_unix_ms: None,
    };
    if let Some(old) = previous
        && compatible_quota_cycle(old, &window)
    {
        set_quota_timing(&mut window, Some(old));
    }
    Some(window)
}

/// Default number of provider prompts allowed to execute concurrently.
const DEFAULT_PROMPT_CONCURRENCY: usize = 16;

/// Environment override for prompt execution concurrency.
const PROMPT_CONCURRENCY_ENV: &str = "TAU_BUILTIN_PROVIDER_PROMPT_CONCURRENCY";

/// Runs setup commands for registered built-in providers.
pub fn run_provider_cli(args: &[String]) -> Result<(), Box<dyn Error>> {
    if args.is_empty()
        || matches!(
            args.first().map(String::as_str),
            Some("help" | "--help" | "-h")
        )
    {
        println!("{PROVIDER_CLI_HELP}");
        return Ok(());
    }
    if matches!(args.first().map(String::as_str), Some("login")) && args.len() != 2 {
        return Err("tau provider login requires exactly one NAME".into());
    }
    let (extension_instance, args) = provider_cli_target(args)?;
    let network = Arc::new(tau_provider::OutboundNetworkPolicy::from_env());
    match args.first().map(String::as_str).unwrap_or("help") {
        "add" => cmd_add(&args[1..], &network, &extension_instance)?,
        "login" => cmd_login(&args[1..], &network, &extension_instance)?,
        "logout" => {
            if !chatgpt_plan::logout(&args[1..], &extension_instance, &network)? {
                grok::logout(&args[1..], &extension_instance)?;
            }
        }
        "remove" | "delete" => cmd_remove(&args[1..], &extension_instance)?,
        "rename" => cmd_rename(&args[1..], &extension_instance)?,
        "list" | "status" => cmd_list(&args[1..], &extension_instance)?,
        "show" => cmd_show(&args[1..], &extension_instance)?,
        "help" | "--help" | "-h" => println!("{PROVIDER_CLI_HELP}"),
        other => return Err(format!("unknown provider subcommand: {other}").into()),
    }
    Ok(())
}

/// Set capture-local build attribution from the executable's existing metadata.
/// This is process-local startup information, not provider configuration or
/// IPC.
pub fn initialize_cache_diagnostic_build(identity: String) {
    tau_provider::cache_diagnostic::initialize_build_identity(identity);
}

fn provider_cli_target(
    args: &[String],
) -> Result<(tau_proto::ExtensionName, Vec<String>), Box<dyn Error>> {
    let mut remaining = args.to_vec();
    let requested = if remaining.first().map(String::as_str) == Some("--extension") {
        if remaining.len() < 2 {
            return Err("--extension requires an exact configured instance name".into());
        }
        let value = remaining.remove(1);
        remaining.remove(0);
        Some(value)
    } else {
        None
    };
    let settings = tau_config::settings::load_harness_settings()?;
    let mut candidates = settings
        .extensions
        .iter()
        .filter_map(|(name, entry)| provider_cli_entry_is_builtin(name, entry).then_some(name))
        .cloned()
        .collect::<Vec<_>>();
    if !settings.extensions.contains_key("provider-builtin") {
        candidates.push("provider-builtin".to_owned());
    }
    candidates.sort();
    candidates.dedup();
    let extension = match requested {
        Some(extension) if candidates.iter().any(|candidate| candidate == &extension) => extension,
        Some(extension) => {
            return Err(format!(
                "extension instance '{extension}' is missing, disabled, or is not the built-in provider component with role 'provider'"
            )
            .into());
        }
        None if candidates
            .iter()
            .any(|candidate| candidate == "provider-builtin") =>
        {
            "provider-builtin".to_owned()
        }
        None => return Err("the default provider-builtin extension is disabled".into()),
    };
    let extension = tau_proto::ExtensionName::parse(extension)
        .map_err(|error| format!("invalid provider extension instance: {error}"))?;
    Ok((extension, remaining))
}

fn cmd_add(
    args: &[String],
    network: &tau_provider::OutboundNetworkPolicy,
    extension_instance: &tau_proto::ExtensionName,
) -> Result<(), Box<dyn Error>> {
    let mut requested_target = None;
    let mut stdout = false;
    let mut kind_args = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--state" => {
                if requested_target
                    .replace(setup_store::ProfileTarget::State)
                    .is_some()
                {
                    return Err("provider add accepts exactly one source flag".into());
                }
            }
            "--config" => {
                if requested_target
                    .replace(setup_store::ProfileTarget::Config)
                    .is_some()
                {
                    return Err("provider add accepts exactly one source flag".into());
                }
            }
            "--output" if args.get(index + 1).map(String::as_str) == Some("-") => {
                if stdout {
                    return Err("provider add accepts --output - only once".into());
                }
                stdout = true;
                index += 1;
            }
            argument if argument.starts_with('-') => {
                return Err(format!("unknown provider add option '{argument}'").into());
            }
            _ => kind_args.push(args[index].clone()),
        }
        index += 1;
    }
    let implicit_state_target = requested_target.is_none() && !stdout;
    let target = match (requested_target, stdout) {
        (Some(setup_store::ProfileTarget::Config), true) => setup_store::ProfileTarget::Stdout,
        (None, false) | (Some(setup_store::ProfileTarget::State), false) => {
            setup_store::ProfileTarget::State
        }
        (Some(setup_store::ProfileTarget::Config), false) => setup_store::ProfileTarget::Config,
        (_, true) => return Err("--output - requires --config".into()),
        (Some(setup_store::ProfileTarget::Stdout), _) => unreachable!(),
    };
    let kind = match kind_args.as_slice() {
        [] => {
            let labels = PROVIDER_KINDS
                .iter()
                .map(|kind| kind.label)
                .collect::<Vec<_>>();
            PROVIDER_KINDS[Select::new()
                .with_prompt("Provider kind")
                .items(&labels)
                .default(0)
                .interact()?]
            .token
        }
        [kind] if PROVIDER_KINDS.iter().any(|known| known.token == kind) => kind,
        [kind] => {
            let valid = PROVIDER_KINDS
                .iter()
                .map(|known| known.token)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!("unknown provider kind '{kind}'; valid kinds: {valid}").into());
        }
        _ => return Err("tau provider add accepts at most one KIND".into()),
    };
    match kind {
        "chatgpt-plan" => chatgpt_plan::add(network, extension_instance, target)?,
        "grok" => grok::add(network, extension_instance, target)?,
        "chatgpt" => cmd_add_chatgpt(network, extension_instance, target, implicit_state_target)?,
        "chat-completions" => cmd_add_chat_completions(extension_instance, target)?,
        "responses" => cmd_add_responses(extension_instance, target)?,
        "openrouter" => cmd_add_openrouter(network, extension_instance, target)?,
        _ => unreachable!("provider kind came from the closed descriptor table"),
    }
    Ok(())
}

fn cmd_add_responses(
    extension_instance: &tau_proto::ExtensionName,
    target: setup_store::ProfileTarget,
) -> Result<(), Box<dyn Error>> {
    let name = prompt_provider_name("responses")?;
    let base_url: String = Input::new()
        .with_prompt("Base URL")
        .default("https://api.openai.com/v1".to_owned())
        .interact_text()?;
    let api_key_source = prompt_api_key(extension_instance, true)?;
    let api_key = api_key_source.value();
    let models_input: String = Input::new()
        .with_prompt("Models (comma-separated)")
        .interact_text()?;
    let models = parse_responses_model_list(&models_input)?;
    let transport_options = match recommended_responses_transport(&base_url) {
        ResponsesTransport::Sse => ["sse", "websocket"],
        ResponsesTransport::Websocket => ["websocket", "sse"],
    };
    let transport = Select::new()
        .with_prompt("Transport")
        .items(&transport_options)
        .default(0)
        .interact()?;
    let transport = match transport_options[transport] {
        "sse" => ResponsesTransport::Sse,
        "websocket" => ResponsesTransport::Websocket,
        _ => unreachable!("transport came from the closed picker choices"),
    };
    save_profile(
        extension_instance,
        &name,
        &BuiltinProviderProfile::Responses(ResponsesProvider {
            standalone_tool_outputs: false,
            cache_diagnostics: Default::default(),
            base_url,
            api_key,
            models,
            tags: Vec::new(),
            max_output_tokens: 8192,
            transport,
            compat: responses::ResponsesCompat::default(),
        }),
        ProviderSetupInput::ApiKey(api_key_source),
        target,
    )?;
    Ok(())
}

fn recommended_responses_transport(base_url: &str) -> ResponsesTransport {
    if base_url.trim_end_matches('/') == "https://api.openai.com/v1" {
        ResponsesTransport::Websocket
    } else {
        ResponsesTransport::Sse
    }
}

fn cmd_add_chatgpt(
    network: &tau_provider::OutboundNetworkPolicy,
    extension_instance: &tau_proto::ExtensionName,
    target: setup_store::ProfileTarget,
    offer_existing_login: bool,
) -> Result<(), Box<dyn Error>> {
    use std::io::IsTerminal as _;

    let store = setup_store::SetupStore::open_default()?;
    cmd_add_chatgpt_in(
        network,
        extension_instance,
        target,
        offer_existing_login,
        &store,
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
    )
}

fn cmd_add_chatgpt_in(
    network: &tau_provider::OutboundNetworkPolicy,
    extension_instance: &tau_proto::ExtensionName,
    target: setup_store::ProfileTarget,
    offer_existing_login: bool,
    store: &setup_store::SetupStore,
    interactive: bool,
) -> Result<(), Box<dyn Error>> {
    if offer_existing_login && !interactive {
        let default_name = ProviderName::new(CHATGPT_PROVIDER_NAME);
        if offer_login_for_existing_config_profile_in(
            network,
            extension_instance,
            &default_name,
            store,
            false,
        )? {
            return Ok(());
        }
    }
    let name = prompt_provider_name("chatgpt")?;
    if offer_existing_login
        && offer_login_for_existing_config_profile_in(
            network,
            extension_instance,
            &name,
            store,
            true,
        )?
    {
        return Ok(());
    }
    let auth = run_openai_codex_login(network)?;
    save_profile(
        extension_instance,
        &name,
        &BuiltinProviderProfile::Chatgpt(ChatGptProfile {
            auth,
            ..Default::default()
        }),
        ProviderSetupInput::ProfileOAuth,
        target,
    )?;
    Ok(())
}

fn offer_login_for_existing_config_profile_in(
    network: &tau_provider::OutboundNetworkPolicy,
    extension_instance: &tau_proto::ExtensionName,
    name: &ProviderName,
    store: &setup_store::SetupStore,
    interactive: bool,
) -> Result<bool, Box<dyn Error>> {
    let snapshot = store.snapshot(extension_instance)?;
    let matching = snapshot
        .profiles
        .iter()
        .filter(|profile| profile.provider == *name)
        .collect::<Vec<_>>();
    let profile = match matching.as_slice() {
        [] => return Ok(false),
        [profile] => *profile,
        _ => {
            return Err(
                format!("provider profile '{name}' is duplicated across config and state").into(),
            );
        }
    };
    if profile.source != setup_store::ProfileSource::Config {
        return Ok(false);
    }
    let (parsed, credential) =
        parse_settings_profile(name, profile.settings()?).map_err(|reason| {
            format!(
                "provider profile '{name}' is invalid: {reason} (source=config, path={})",
                profile.path.display()
            )
        })?;
    if !matches!(parsed, BuiltinProviderProfile::Chatgpt(_)) {
        return Err(format!("provider '{name}' already exists in config").into());
    }
    let ProviderCredential::Stored(reference) = credential else {
        return Err(format!("provider '{name}' is keyless and cannot use ChatGPT").into());
    };
    let needs_login = !snapshot
        .credentials
        .get(&(reference.identity().clone(), ProviderCredentialSlot::OAuth))
        .and_then(|bytes| {
            credential_codec::inspect::<credential_record::ChatGptOAuthCredential>(bytes).ok()
        })
        .is_some_and(|record| record.is_unexpired(now_ms()));
    if !needs_login {
        return Err(format!(
            "provider '{name}' already exists in config and is authenticated; use `{}` to refresh its credentials",
            provider_login_command(extension_instance, name)
        )
        .into());
    }
    if !interactive {
        return Err(format!(
            "provider '{name}' already exists in config and needs authentication; run `{}`",
            provider_login_command(extension_instance, name)
        )
        .into());
    }
    let login = Confirm::new()
        .with_prompt(format!(
            "Provider '{name}' already exists in config and needs authentication. Log in now?"
        ))
        .default(true)
        .interact()?;
    if !login {
        return Err(format!(
            "provider authentication cancelled; run `{}` when ready",
            provider_login_command(extension_instance, name)
        )
        .into());
    }
    login_profile(network, extension_instance, store, name)?;
    Ok(true)
}

fn provider_login_command(
    extension_instance: &tau_proto::ExtensionName,
    name: &ProviderName,
) -> String {
    if extension_instance.as_str() == "provider-builtin" {
        format!("tau provider login {name}")
    } else {
        format!("tau provider --extension {extension_instance} login {name}")
    }
}

fn cmd_login(
    args: &[String],
    network: &tau_provider::OutboundNetworkPolicy,
    extension_instance: &tau_proto::ExtensionName,
) -> Result<(), Box<dyn Error>> {
    let [name] = args else {
        return Err("tau provider login requires exactly one NAME".into());
    };
    let name = ProviderName::try_new(name.clone())
        .map_err(|error| format!("invalid provider namespace '{name}': {error}"))?;
    let store = setup_store::SetupStore::open_default()?;
    login_profile(network, extension_instance, &store, &name)
}

/// Authenticates one existing profile and publishes only its host-local Secret
/// record; the exact source and settings bytes must remain unchanged.
fn login_profile(
    network: &tau_provider::OutboundNetworkPolicy,
    extension_instance: &tau_proto::ExtensionName,
    store: &setup_store::SetupStore,
    name: &ProviderName,
) -> Result<(), Box<dyn Error>> {
    use credential_record::ChatGptOAuthCredential;

    let snapshot = store.snapshot(extension_instance)?;
    let matching = snapshot
        .profiles
        .into_iter()
        .filter(|profile| profile.provider == *name)
        .collect::<Vec<_>>();
    let profile = match matching.as_slice() {
        [] => return Err(format!("provider profile '{name}' is not configured").into()),
        [profile] => profile,
        _ => {
            return Err(
                format!("provider profile '{name}' is duplicated across config and state").into(),
            );
        }
    };
    let (parsed, credential) =
        parse_settings_profile(name, profile.settings()?).map_err(|reason| {
            format!(
                "provider profile '{name}' is invalid: {reason} (source={}, path={})",
                profile.source.label(),
                profile.path.display()
            )
        })?;
    let ProviderCredential::Stored(reference) = credential else {
        return Err(
            format!("provider profile '{name}' is keyless and does not require login").into(),
        );
    };
    let (secret, named_source) = match parsed {
        BuiltinProviderProfile::ChatgptPlan(_) => {
            return chatgpt_plan::login(
                network,
                extension_instance,
                store,
                name,
                profile,
                &reference,
            );
        }
        BuiltinProviderProfile::Grok(profile) => {
            let credential = grok::login(&profile.client_id, network)?;
            (
                setup_store::SecretWrite {
                    path: reference.path().clone(),
                    contents: setup_store::SecretBytes::new(credential.encode()),
                },
                None,
            )
        }
        BuiltinProviderProfile::ForwardedChatgpt(_) => {
            return Err("forwarded providers are keyless".into());
        }
        BuiltinProviderProfile::Chatgpt(_) => {
            let auth = run_openai_codex_login(network)?;
            (
                setup_store::SecretWrite {
                    path: reference.path().clone(),
                    contents: setup_store::SecretBytes::new(credential_codec::encode(
                        &ChatGptOAuthCredential::from(auth),
                    )?),
                },
                None,
            )
        }
        BuiltinProviderProfile::ChatCompletions(_)
        | BuiltinProviderProfile::OpenRouter(_)
        | BuiltinProviderProfile::Responses(_) => {
            prepare_api_key_login(extension_instance, &reference)?
        }
    };
    store.publish_credential(
        extension_instance,
        name,
        profile.source,
        profile.expected_settings()?,
        &secret,
        named_source.as_ref(),
    )?;
    eprintln!(
        "Authenticated provider '{name}' for extension '{extension_instance}'; settings were unchanged."
    );
    Ok(())
}

/// Prepares a direct API key or identifies the named source that publication
/// must resolve.
fn prepare_api_key_login(
    extension_instance: &tau_proto::ExtensionName,
    reference: &ProviderCredentialReference,
) -> Result<
    (
        setup_store::SecretWrite,
        Option<setup_store::NamedSecretSource>,
    ),
    Box<dyn Error>,
> {
    let named_source = reference
        .named_source()
        .map(|source_name| configured_named_secret(extension_instance, source_name))
        .transpose()?;
    let value = if named_source.is_some() {
        String::new()
    } else {
        Password::new().with_prompt("API key").interact()?
    };
    let secret = setup_store::SecretWrite {
        path: reference.path().clone(),
        contents: setup_store::SecretBytes::new(credential_codec::encode(
            &credential_record::ApiKeyCredential::new(value),
        )?),
    };
    Ok((secret, named_source))
}

fn configured_named_secret(
    extension_instance: &tau_proto::ExtensionName,
    source_name: &str,
) -> Result<setup_store::NamedSecretSource, Box<dyn Error>> {
    let Some((name, declaration)) = configured_secrets(extension_instance)?
        .into_iter()
        .find(|(name, _)| name == source_name)
    else {
        return Err(format!("configured named secret '{source_name}' is not declared").into());
    };
    Ok(setup_store::NamedSecretSource { name, declaration })
}

fn cmd_add_chat_completions(
    extension_instance: &tau_proto::ExtensionName,
    target: setup_store::ProfileTarget,
) -> Result<(), Box<dyn Error>> {
    let name = prompt_provider_name("local")?;
    let base_url: String = Input::new()
        .with_prompt("Base URL")
        .default("https://api.openai.com/v1".to_owned())
        .interact_text()?;
    let api_key_source = prompt_api_key(extension_instance, true)?;
    let api_key = api_key_source.value();
    let models_input: String = Input::new()
        .with_prompt("Models (comma-separated)")
        .default("gpt-4o,gpt-4o-mini".to_owned())
        .interact_text()?;
    let models = parse_chat_model_list(&models_input)?;
    let profile = ChatCompletionsProvider {
        application_idle_timeout_secs:
            tau_provider_chat_completions::DEFAULT_APPLICATION_IDLE_TIMEOUT_SECS,
        cache_diagnostics: Default::default(),
        base_url,
        unix_socket: None,
        api_key,
        models,
        max_output_tokens: tau_provider_chat_completions::DEFAULT_MAX_OUTPUT_TOKENS,
        extra_body: BTreeMap::new(),
        tags: Vec::new(),
        compat: chat_completions_add_compat(),
    };
    save_profile(
        extension_instance,
        &name,
        &BuiltinProviderProfile::ChatCompletions(profile),
        ProviderSetupInput::ApiKey(api_key_source),
        target,
    )?;
    Ok(())
}

fn chat_completions_add_compat() -> ChatCompletionsCompat {
    ChatCompletionsCompat {
        max_completion_tokens: false,
        ..ChatCompletionsCompat::openai_defaults()
    }
}

fn cmd_add_openrouter(
    network: &tau_provider::OutboundNetworkPolicy,
    extension_instance: &tau_proto::ExtensionName,
    target: setup_store::ProfileTarget,
) -> Result<(), Box<dyn Error>> {
    let name = prompt_provider_name("openrouter")?;
    let api_key_source = prompt_api_key(extension_instance, false)?;
    let api_key = api_key_source.value();
    let models_input: String = Input::new()
        .with_prompt("Models (comma-separated, or press enter to fetch from OpenRouter)")
        .allow_empty(true)
        .interact_text()?;
    let models = if models_input.trim().is_empty() {
        eprintln!("Fetching models from OpenRouter...");
        fetch_openrouter_models(&api_key, network)?
    } else {
        parse_chat_model_list(&models_input)?
    };
    let profile = OpenRouterProfile {
        api_key,
        models,
        cache_diagnostics: Default::default(),
    };
    save_profile(
        extension_instance,
        &name,
        &BuiltinProviderProfile::OpenRouter(profile),
        ProviderSetupInput::ApiKey(api_key_source),
        target,
    )?;
    Ok(())
}

fn cmd_remove(
    args: &[String],
    extension_instance: &tau_proto::ExtensionName,
) -> Result<(), Box<dyn Error>> {
    let mut source = None;
    let mut name_arg = None;
    for argument in args {
        match argument.as_str() {
            "--config" => {
                if source.replace(setup_store::ProfileSource::Config).is_some() {
                    return Err("provider remove accepts exactly one source flag".into());
                }
            }
            "--state" => {
                if source.replace(setup_store::ProfileSource::State).is_some() {
                    return Err("provider remove accepts exactly one source flag".into());
                }
            }
            value if value.starts_with('-') => {
                return Err(format!("unknown provider remove option '{value}'").into());
            }
            value if name_arg.is_none() => name_arg = Some(value),
            _ => return Err("tau provider remove accepts one NAME".into()),
        }
    }
    let name = match name_arg {
        Some(name) => ProviderName::try_new(name.trim().to_owned())
            .map_err(|error| format!("invalid provider namespace '{name}': {error}"))?,
        None => prompt_provider_name(CHATGPT_PROVIDER_NAME)?,
    };
    if setup_store::SetupStore::open_default()?.remove_from(extension_instance, &name, source)? {
        eprintln!("Removed provider profile '{name}'.");
    } else {
        eprintln!("Provider profile '{name}' was not configured.");
    }
    Ok(())
}

/// Renames one profile file while retaining its opaque credential identity.
fn cmd_rename(
    args: &[String],
    extension_instance: &tau_proto::ExtensionName,
) -> Result<(), Box<dyn Error>> {
    let [old, new] = args else {
        return Err("tau provider rename requires OLD and NEW".into());
    };
    let old = ProviderName::try_new(old.clone())
        .map_err(|error| format!("invalid old provider namespace '{old}': {error}"))?;
    let new = ProviderName::try_new(new.clone())
        .map_err(|error| format!("invalid new provider namespace '{new}': {error}"))?;
    let source =
        setup_store::SetupStore::open_default()?.rename_profile(extension_instance, &old, &new)?;
    eprintln!(
        "Renamed {source_label} provider profile '{old}' to '{new}'; credentials were unchanged.",
        source_label = source.label()
    );
    Ok(())
}

fn cmd_list(
    args: &[String],
    extension_instance: &tau_proto::ExtensionName,
) -> Result<(), Box<dyn Error>> {
    let store = setup_store::SetupStore::open_default()?;
    let stdout = std::io::stdout();
    cmd_list_from_store(args, extension_instance, &store, &mut stdout.lock())
}

fn cmd_list_from_store(
    args: &[String],
    extension_instance: &tau_proto::ExtensionName,
    store: &setup_store::SetupStore,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let source_filter = match args {
        [] => None,
        [flag] if flag == "--all" => None,
        [flag] if flag == "--config" => Some(setup_store::ProfileSource::Config),
        [flag] if flag == "--state" => Some(setup_store::ProfileSource::State),
        _ => return Err("tau provider list accepts one of --all, --config, or --state".into()),
    };
    let setup_store::SetupSnapshot {
        profiles,
        credentials,
    } = store.snapshot(extension_instance)?;
    let mut displayed = 0_usize;
    for profile in profiles
        .into_iter()
        .filter(|profile| source_filter.is_none_or(|wanted| wanted == profile.source))
    {
        let (parsed, credential) = parse_settings_profile(&profile.provider, profile.settings()?)
            .map_err(|reason| {
            format!(
                "provider profile '{}' is invalid: {reason} (source={}, path={})",
                profile.provider,
                profile.source.label(),
                profile.path.display()
            )
        })?;
        displayed += 1;
        let name = &profile.provider;
        let source = profile.source.label();
        match parsed {
            BuiltinProviderProfile::ChatgptPlan(parsed) => {
                writeln!(
                    output,
                    "{name}\tchatgpt-plan\t{source}\t{} models",
                    parsed.models.len()
                )?;
            }
            BuiltinProviderProfile::Grok(parsed) => {
                let ProviderCredential::Stored(reference) = &credential else {
                    return Err("Grok profile has no stored credential".into());
                };
                let status = match credentials
                    .get(&(
                        reference.identity().clone(),
                        ProviderCredentialSlot::GrokOAuth,
                    ))
                    .and_then(|bytes| GrokCredential::inspect(bytes).ok())
                {
                    Some(record) if record.is_expired(now_ms()) => "expired",
                    Some(_) => "logged-in",
                    None => "not-configured",
                };
                writeln!(
                    output,
                    "{name}\tgrok\t{source}\t{status}\t{} models",
                    parsed.models.len()
                )?;
            }
            BuiltinProviderProfile::ForwardedChatgpt(_) => writeln!(
                output,
                "{extension_instance}\t{name}\tforwarded_chatgpt\tkeyless\t{source}"
            )?,
            BuiltinProviderProfile::Chatgpt(_) => {
                let ProviderCredential::Stored(reference) = &credential else {
                    return Err("ChatGPT profile has no stored credential".into());
                };
                let status = match credentials
                    .get(&(reference.identity().clone(), ProviderCredentialSlot::OAuth))
                    .and_then(|bytes| {
                        credential_codec::inspect::<credential_record::ChatGptOAuthCredential>(
                            bytes,
                        )
                        .ok()
                    }) {
                    Some(record) if record.is_unexpired(now_ms()) => "logged-in",
                    Some(_) => "expired",
                    _ => "not-configured",
                };
                let remediation = match status {
                    "expired" | "not-configured" => {
                        format!(
                            "\tlogin: {}",
                            provider_login_command(extension_instance, name)
                        )
                    }
                    _ => String::new(),
                };
                writeln!(
                    output,
                    "{extension_instance}\t{name}\tchatgpt\t{status}\t{source}{remediation}"
                )?;
            }
            BuiltinProviderProfile::ChatCompletions(parsed) => {
                let auth_status = setup_api_key_status(&credentials, &credential);
                let models = parsed
                    .models
                    .iter()
                    .map(|model| model.id.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                writeln!(
                    output,
                    "{extension_instance}\t{name}\tchat_completions\t{}\t{models}\t{auth_status}\t{source}",
                    parsed.base_url
                )?;
            }
            BuiltinProviderProfile::OpenRouter(parsed) => {
                let auth_status = setup_api_key_status(&credentials, &credential);
                let models = parsed
                    .models
                    .iter()
                    .map(|model| model.id.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                writeln!(
                    output,
                    "{extension_instance}\t{name}\topenrouter\thttps://openrouter.ai/api/v1\t{models}\t{auth_status}\t{source}"
                )?;
            }
            BuiltinProviderProfile::Responses(parsed) => {
                let auth_status = setup_api_key_status(&credentials, &credential);
                let models = parsed
                    .models
                    .iter()
                    .map(|model| model.id.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                writeln!(
                    output,
                    "{extension_instance}\t{name}\tresponses\t{}\t{models}\t{auth_status}\t{source}",
                    parsed.base_url
                )?;
            }
        }
    }
    if displayed == 0 {
        writeln!(output, "No providers configured.")?;
    }
    Ok(())
}

fn cmd_show(
    args: &[String],
    extension_instance: &tau_proto::ExtensionName,
) -> Result<(), Box<dyn Error>> {
    let store = setup_store::SetupStore::open_default()?;
    let stdout = std::io::stdout();
    cmd_show_from_store(args, extension_instance, &store, &mut stdout.lock())
}

fn cmd_show_from_store(
    args: &[String],
    extension_instance: &tau_proto::ExtensionName,
    store: &setup_store::SetupStore,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let [name] = args else {
        return Err("tau provider show requires exactly one NAME".into());
    };
    let name = ProviderName::try_new(name.clone())
        .map_err(|error| format!("invalid provider namespace '{name}': {error}"))?;
    let snapshot = store.snapshot(extension_instance)?;
    let Some(profile) = snapshot
        .profiles
        .into_iter()
        .find(|profile| profile.provider == name)
    else {
        return Err(format!("provider profile '{name}' is not configured").into());
    };
    let value: serde_json::Value = serde_json::from_slice(&profile.contents)?;
    writeln!(
        output,
        "source: {}\npath: {}\n{}",
        profile.source.label(),
        profile.path.display(),
        serde_json::to_string_pretty(&value)?
    )?;
    Ok(())
}

fn setup_api_key_status(
    credentials: &std::collections::BTreeMap<
        (ProviderCredentialIdentity, ProviderCredentialSlot),
        Vec<u8>,
    >,
    credential: &ProviderCredential,
) -> &'static str {
    let ProviderCredential::Stored(reference) = credential else {
        return "no-api-key";
    };
    match credentials
        .get(&(reference.identity().clone(), ProviderCredentialSlot::ApiKey))
        .and_then(|bytes| {
            credential_codec::inspect::<credential_record::ApiKeyCredential>(bytes).ok()
        }) {
        Some(record) if record.has_value() => "api-key",
        _ => "no-api-key",
    }
}

fn prompt_provider_name(default: &str) -> Result<ProviderName, Box<dyn Error>> {
    let name: String = Input::new()
        .with_prompt("Provider namespace")
        .default(default.to_owned())
        .interact_text()?;
    ProviderName::try_new(name.trim().to_owned())
        .map_err(|error| format!("invalid provider namespace '{name}': {error}").into())
}

fn parse_chat_model_list(input: &str) -> Result<Vec<ChatCompletionsModel>, Box<dyn Error>> {
    let mut models = Vec::new();
    for raw in input.split(',') {
        let model = raw.trim();
        if model.is_empty() {
            continue;
        }
        models.push(ChatCompletionsModel {
            extra_body: Default::default(),
            effort_overrides: Default::default(),
            id: ModelName::try_new(model.to_owned())?,
            display_name: None,
            context_window: tau_proto::TokenCount::new(128_000),
            max_input_tokens: None,
            max_output_tokens: None,
            compat: None,
            tags: Vec::new(),
            hosted_tool_capabilities: Vec::new(),
            supported_tool_types: vec![tau_proto::ToolType::Function],
            input_modalities: Vec::new(),
            tool_result_modalities: Vec::new(),
            image_limits: None,
            supports_parallel_tool_calls: true,
            local_summary_compaction: None,
            cache_contract: None,
            est_uncached_input_cost_1m_usd: None,
            est_cached_input_cost_1m_usd: None,
            est_cache_write_input_cost_1m_usd: None,
            est_output_cost_1m_usd: None,
            est_cache_storage_cost_1m_token_hour_usd: None,
        });
    }
    if models.is_empty() {
        return Err("at least one model is required".into());
    }
    Ok(models)
}

fn parse_responses_model_list(input: &str) -> Result<Vec<ResponsesModel>, Box<dyn Error>> {
    let models = input
        .split(',')
        .filter_map(|raw| {
            let id = raw.trim();
            (!id.is_empty()).then(|| {
                ModelName::try_new(id.to_owned()).map(|id| ResponsesModel {
                    id,
                    reasoning_effort: None,
                    compat: None,
                    display_name: None,
                    context_window: tau_proto::TokenCount::new(128_000),
                    max_input_tokens: None,
                    max_output_tokens: None,
                    tags: Vec::new(),
                    supports_parallel_tool_calls: true,
                    local_summary_compaction: None,
                    cache_contract: None,
                    est_uncached_input_cost_1m_usd: None,
                    est_cached_input_cost_1m_usd: None,
                    est_cache_write_input_cost_1m_usd: None,
                    est_output_cost_1m_usd: None,
                    est_cache_storage_cost_1m_token_hour_usd: None,
                })
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if models.is_empty() {
        return Err("at least one model is required".into());
    }
    Ok(models)
}

/// Identifies whether an API-key record is direct user input, an intentionally
/// empty keyless profile, or a restart-refreshable configured named secret.
enum ApiKeySource {
    /// A masked terminal prompt supplied the value.
    Direct(SecretValue),
    /// The profile is genuinely keyless.
    Keyless,
    /// Trusted setup materialized this configured secret name.
    ConfiguredNamed {
        /// Exact configured source name serialized into provider settings.
        name: String,
        /// Declaration captured from the targeted extension configuration.
        declaration: tau_config::settings::ExtensionSecretEntry,
    },
    /// The profile explicitly defers binding this source until persistent
    /// startup.
    DeferredNamed {
        /// Exact source name serialized into provider settings.
        name: String,
    },
}

/// Exhaustive credential input accepted by provider profile setup.
enum ProviderSetupInput {
    /// Serialize the OAuth credential already present in a ChatGPT profile.
    ProfileOAuth,
    /// Apply one explicit API-key authority selection to an API-key profile.
    ApiKey(ApiKeySource),
}

impl ApiKeySource {
    /// Return the setup-time value or the empty materialization placeholder.
    fn value(&self) -> String {
        match self {
            Self::Direct(value) => value.expose_secret().to_owned(),
            Self::Keyless | Self::ConfiguredNamed { .. } | Self::DeferredNamed { .. } => {
                String::new()
            }
        }
    }
}

/// Prompt for an API-key authority without ever echoing a secret value.
fn prompt_api_key(
    extension_instance: &tau_proto::ExtensionName,
    allow_keyless: bool,
) -> Result<ApiKeySource, Box<dyn Error>> {
    let named_secrets = configured_secrets(extension_instance)?;
    let mut choices = vec!["Enter API key now"];
    choices.push("Use named secret");
    if allow_keyless {
        choices.push("No API key");
    }
    let selected = choices[Select::new()
        .with_prompt("API key source")
        .items(&choices)
        .default(0)
        .interact()?];
    match selected {
        "Enter API key now" => Ok(ApiKeySource::Direct(SecretValue::new(
            Password::new().with_prompt("API key").interact()?,
        ))),
        "Use named secret" => {
            const ENTER_DEFERRED: &str = "Enter secret name for deferred binding…";
            if named_secrets.is_empty() {
                return prompt_deferred_secret_name();
            }
            let mut names = named_secrets
                .iter()
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();
            names.push(ENTER_DEFERRED.to_owned());
            let index = Select::new()
                .with_prompt("Configured named secret")
                .items(&names)
                .default(0)
                .interact()?;
            if index == named_secrets.len() {
                prompt_deferred_secret_name()
            } else {
                let (name, declaration) = named_secrets[index].clone();
                Ok(ApiKeySource::ConfiguredNamed { name, declaration })
            }
        }
        "No API key" => Ok(ApiKeySource::Keyless),
        _ => unreachable!("API-key source came from the offered picker choices"),
    }
}

/// Prompt for one valid source name to bind only at persistent startup.
fn prompt_deferred_secret_name() -> Result<ApiKeySource, Box<dyn Error>> {
    let name = Input::<String>::new()
        .with_prompt("Secret name for deferred binding")
        .validate_with(|name: &String| validate_deferred_secret_name(name))
        .interact_text()?;
    Ok(ApiKeySource::DeferredNamed { name })
}

/// Validate the opaque source name retained by an explicit deferred binding.
fn validate_deferred_secret_name(name: &str) -> Result<(), String> {
    tau_config::secret_sources::validate_secret_name(name)
        .map_err(|_| "use letters, digits, '.', '_', or '-' (but not '.' or '..')".to_owned())?;
    Ok(())
}

/// Return secret declarations for the exact targeted provider instance.
fn configured_secrets(
    extension_instance: &tau_proto::ExtensionName,
) -> Result<Vec<(String, tau_config::settings::ExtensionSecretEntry)>, Box<dyn Error>> {
    let settings = tau_config::settings::load_harness_settings()?;
    let mut declarations = settings
        .extensions
        .get(extension_instance.as_str())
        .and_then(|entry| entry.secrets.as_ref())
        .map(|secrets| {
            secrets
                .iter()
                .map(|(name, declaration)| (name.clone(), declaration.clone()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    declarations.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(declarations)
}

fn save_profile(
    extension_instance: &tau_proto::ExtensionName,
    name: &ProviderName,
    profile: &BuiltinProviderProfile,
    credential_input: ProviderSetupInput,
    target: setup_store::ProfileTarget,
) -> Result<(), Box<dyn Error>> {
    let ProviderSetupPayload {
        settings,
        credential,
    } = provider_setup_payload(name, profile, credential_input)?;
    let publication = match &credential {
        setup_store::CredentialSetup::Stored { .. } => CredentialPublication::Published,
        setup_store::CredentialSetup::DeferredNamed { .. } => CredentialPublication::Deferred,
        setup_store::CredentialSetup::Keyless => CredentialPublication::Keyless,
    };
    let settings_output = settings.clone();
    let settings_path = setup_store::SetupStore::open_default()?.apply_to(
        &setup_store::ProviderSetupPlan {
            extension_instance: extension_instance.clone(),
            provider: name.clone(),
            settings,
            credential,
        },
        target,
    )?;
    if target == setup_store::ProfileTarget::Stdout {
        write_dotfiles_profile(
            &settings_output,
            publication,
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        )?;
    } else if let Some(settings_path) = settings_path {
        eprintln!(
            "Provider '{name}' registered for extension '{extension_instance}' in {}. Settings: {}",
            match target {
                setup_store::ProfileTarget::State => "state",
                setup_store::ProfileTarget::Config => "config",
                setup_store::ProfileTarget::Stdout => unreachable!(),
            },
            settings_path.display()
        );
    }
    eprintln!("Restart Tau for settings changes to take effect.");
    Ok(())
}

fn write_dotfiles_profile(
    settings: &[u8],
    publication: CredentialPublication,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> path_std_io::Result<()> {
    stdout.write_all(settings)?;
    stdout.write_all(b"\n")?;
    match publication {
        CredentialPublication::Published => writeln!(
            stderr,
            "Published the host-local credential; deploy this config profile before restart."
        )?,
        CredentialPublication::Deferred => writeln!(
            stderr,
            "No host-local credential was written; declare and provide the named secret before restarting Tau."
        )?,
        CredentialPublication::Keyless => writeln!(
            stderr,
            "This keyless profile needs no host-local credential; deploy it before restart."
        )?,
    }
    Ok(())
}

/// User-visible credential publication effect of provider setup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CredentialPublication {
    /// Setup published a complete host-local typed record.
    Published,
    /// Setup wrote only an explicitly deferred named-source binding.
    Deferred,
    /// The profile explicitly needs no credential.
    Keyless,
}

/// Credential-free settings and an exhaustive credential publication plan.
struct ProviderSetupPayload {
    /// Credential-free provider settings.
    settings: Vec<u8>,
    /// Exhaustive keyless or stored credential publication selection.
    credential: setup_store::CredentialSetup,
}

fn provider_setup_payload(
    _name: &ProviderName,
    profile: &BuiltinProviderProfile,
    credential_input: ProviderSetupInput,
) -> Result<ProviderSetupPayload, Box<dyn Error>> {
    use credential_record::ChatGptOAuthCredential;

    let mut settings = serde_json::to_value(profile)?;
    let object = settings
        .as_object_mut()
        .ok_or("provider settings must serialize as an object")?;
    let api_key_source = match (profile, credential_input) {
        (BuiltinProviderProfile::ForwardedChatgpt(_), _) => {
            return Err("forwarded profiles require no setup".into());
        }
        (BuiltinProviderProfile::ChatgptPlan(_), ProviderSetupInput::ProfileOAuth) => None,
        (BuiltinProviderProfile::ChatgptPlan(_), ProviderSetupInput::ApiKey(_)) => {
            return Err("ChatGPT plan setup requires a new sign-in grant".into());
        }
        (BuiltinProviderProfile::Grok(_), ProviderSetupInput::ProfileOAuth) => None,
        (BuiltinProviderProfile::Grok(_), ProviderSetupInput::ApiKey(_)) => {
            return Err("Grok setup requires native OAuth credentials".into());
        }
        (BuiltinProviderProfile::Chatgpt(_), ProviderSetupInput::ProfileOAuth) => None,
        (
            BuiltinProviderProfile::ChatCompletions(_)
            | BuiltinProviderProfile::OpenRouter(_)
            | BuiltinProviderProfile::Responses(_),
            ProviderSetupInput::ApiKey(source),
        ) => Some(source),
        (BuiltinProviderProfile::Chatgpt(_), ProviderSetupInput::ApiKey(_)) => {
            return Err("ChatGPT setup requires profile OAuth credentials".into());
        }
        (
            BuiltinProviderProfile::ChatCompletions(_)
            | BuiltinProviderProfile::OpenRouter(_)
            | BuiltinProviderProfile::Responses(_),
            ProviderSetupInput::ProfileOAuth,
        ) => return Err("API-key provider setup requires an API-key authority".into()),
    };
    let (slot, secret) = match profile {
        BuiltinProviderProfile::ForwardedChatgpt(_) => {
            return Err("forwarded profiles require no setup".into());
        }
        BuiltinProviderProfile::ChatgptPlan(profile) => (
            ProviderCredentialSlot::ChatGptPlan,
            Some(
                profile
                    .credential
                    .as_ref()
                    .ok_or("ChatGPT plan setup requires login")?
                    .encode()?,
            ),
        ),
        BuiltinProviderProfile::Grok(profile) => (
            ProviderCredentialSlot::GrokOAuth,
            Some(
                profile
                    .credential
                    .as_ref()
                    .ok_or("Grok setup requires login")?
                    .encode(),
            ),
        ),
        BuiltinProviderProfile::Chatgpt(profile) => {
            object.remove("auth");
            (
                ProviderCredentialSlot::OAuth,
                Some(credential_codec::encode(&ChatGptOAuthCredential::from(
                    profile.auth.clone(),
                ))?),
            )
        }
        BuiltinProviderProfile::ChatCompletions(profile) => {
            object.remove("api_key");
            object.remove("api_key_secret");
            (
                ProviderCredentialSlot::ApiKey,
                api_key_record(profile.api_key.clone(), api_key_source.as_ref())?,
            )
        }
        BuiltinProviderProfile::OpenRouter(profile) => {
            object.remove("api_key");
            object.remove("api_key_secret");
            (
                ProviderCredentialSlot::ApiKey,
                api_key_record(profile.api_key.clone(), api_key_source.as_ref())?,
            )
        }
        BuiltinProviderProfile::Responses(profile) => {
            object.remove("api_key");
            object.remove("api_key_secret");
            (
                ProviderCredentialSlot::ApiKey,
                api_key_record(profile.api_key.clone(), api_key_source.as_ref())?,
            )
        }
    };
    let keyless = matches!(
        (profile, api_key_source.as_ref()),
        (
            BuiltinProviderProfile::ChatCompletions(_) | BuiltinProviderProfile::Responses(_),
            Some(ApiKeySource::Keyless)
        )
    );
    if matches!(
        (profile, api_key_source.as_ref()),
        (
            BuiltinProviderProfile::OpenRouter(_),
            Some(ApiKeySource::Keyless)
        )
    ) {
        return Err("OpenRouter requires an API key".into());
    }
    let reference = (!keyless)
        .then(|| {
            ProviderCredentialReference::new(
                ProviderCredentialIdentity::random(),
                slot,
                match api_key_source.as_ref() {
                    Some(
                        ApiKeySource::ConfiguredNamed { name, .. }
                        | ApiKeySource::DeferredNamed { name },
                    ) => Some(name.as_str()),
                    None | Some(ApiKeySource::Direct(_) | ApiKeySource::Keyless) => None,
                },
            )
        })
        .transpose()?;
    object.insert(
        "credential".to_owned(),
        reference.as_ref().map_or_else(
            || serde_json::json!({"kind": "none"}),
            ProviderCredentialReference::to_value,
        ),
    );
    Ok(ProviderSetupPayload {
        settings: serde_json::to_vec_pretty(&settings)?,
        credential: match reference {
            None => setup_store::CredentialSetup::Keyless,
            Some(reference)
                if matches!(api_key_source, Some(ApiKeySource::DeferredNamed { .. })) =>
            {
                setup_store::CredentialSetup::DeferredNamed {
                    path: reference.path().clone(),
                }
            }
            Some(reference) => setup_store::CredentialSetup::Stored {
                secret: setup_store::SecretWrite {
                    path: reference.path().clone(),
                    contents: setup_store::SecretBytes::new(
                        secret.ok_or("stored credential setup requires credential bytes")?,
                    ),
                },
                named_source: match api_key_source {
                    Some(ApiKeySource::ConfiguredNamed { name, declaration }) => {
                        Some(setup_store::NamedSecretSource { name, declaration })
                    }
                    None
                    | Some(
                        ApiKeySource::Direct(_)
                        | ApiKeySource::Keyless
                        | ApiKeySource::DeferredNamed { .. },
                    ) => None,
                },
            },
        },
    })
}

/// Serialize an API-key record only for setup paths that publish it now.
fn api_key_record(
    value: String,
    source: Option<&ApiKeySource>,
) -> Result<Option<Vec<u8>>, path_std_io::Error> {
    if matches!(source, Some(ApiKeySource::DeferredNamed { .. })) {
        Ok(None)
    } else {
        credential_codec::encode(&credential_record::ApiKeyCredential::new(value)).map(Some)
    }
}

fn try_load_settings_profiles(
    files: Vec<(ProviderName, Vec<u8>)>,
) -> Result<BuiltinProviderProfiles, ProviderSettingsValidationError> {
    use std::borrow::Cow;

    use tau_config::provider_profile_inheritance::{
        ProfileInheritanceError, resolve_provider_profile,
    };
    use tau_config::provider_settings::MAX_PROVIDER_PROFILE_SNAPSHOT_BYTES;
    let lookup: BTreeMap<_, _> = files
        .iter()
        .map(|(name, bytes)| (name, bytes.as_slice()))
        .collect();
    let mut profiles = BuiltinProviderProfiles::default();
    let mut total = 0_u64;
    for (name, contents) in &files {
        let validation_error = |reason| ProviderSettingsValidationError {
            provider: name.clone(),
            reason,
        };
        let resolved = resolve_provider_profile(name, contents, |parent| {
            lookup
                .get(parent)
                .copied()
                .map(Cow::Borrowed)
                .ok_or(ProfileInheritanceError::MissingParent)
        })
        .map_err(|reason| validation_error(reason.into()))?;
        total = total.saturating_add(resolved.len() as u64);
        if MAX_PROVIDER_PROFILE_SNAPSHOT_BYTES < total {
            return Err(validation_error(ProfileInheritanceError::TooLarge.into()));
        }
        insert_settings_profile(&mut profiles, name.clone(), &resolved)?;
    }
    Ok(profiles)
}

fn insert_settings_profile(
    profiles: &mut BuiltinProviderProfiles,
    name: ProviderName,
    contents: &[u8],
) -> Result<(), ProviderSettingsValidationError> {
    let (profile, credential) = parse_settings_profile(&name, contents).map_err(|reason| {
        ProviderSettingsValidationError {
            provider: name.clone(),
            reason,
        }
    })?;
    profiles.credentials.insert(name.clone(), credential);
    profiles.providers.insert(name, profile);
    Ok(())
}

fn validate_configure_settings(
    settings: &BTreeMap<String, Vec<u8>>,
) -> ClientResult<BuiltinProviderProfiles> {
    let mut files = Vec::with_capacity(settings.len());
    for (file_name, contents) in settings {
        let Some(stem) = file_name.strip_suffix(".json") else {
            return Err(ClientError::handler(
                "provider settings snapshot contains an invalid filename",
            ));
        };
        let name = ProviderName::try_new(stem.to_owned()).map_err(|_| {
            ClientError::handler("provider settings snapshot contains an invalid filename")
        })?;
        files.push((name, contents.clone()));
    }
    try_load_settings_profiles(files).map_err(|error| ClientError::handler(error.to_string()))
}

fn parse_settings_profile(
    name: &ProviderName,
    contents: &[u8],
) -> Result<(BuiltinProviderProfile, ProviderCredential), ProviderSettingsValidationReason> {
    let mut value: serde_json::Value = serde_json::from_slice(contents)
        .map_err(|_| ProviderSettingsValidationReason::InvalidJson)?;
    let object = value
        .as_object_mut()
        .ok_or(ProviderSettingsValidationReason::NotObject)?;
    if object.contains_key("auth")
        || object.contains_key("api_key")
        || object.contains_key("api_key_secret")
    {
        return Err(ProviderSettingsValidationReason::CredentialFieldsPresent);
    }
    reject_obsolete_local_summary_fields(object)?;
    let credential = parse_provider_credential(name, object)
        .map_err(|_| ProviderSettingsValidationReason::InvalidCredentialReference)?;
    object
        .remove("credential")
        .expect("validated reference must be present");
    match &credential {
        ProviderCredential::Keyless
            if object.get("kind").and_then(|v| v.as_str()) == Some("forwarded_chatgpt") => {}
        ProviderCredential::Stored(reference)
            if reference.slot() == ProviderCredentialSlot::ChatGptPlan => {}
        ProviderCredential::Stored(reference)
            if reference.slot() == ProviderCredentialSlot::GrokOAuth => {}
        ProviderCredential::Stored(reference)
            if reference.slot() == ProviderCredentialSlot::OAuth =>
        {
            object.insert("auth".to_owned(), serde_json::json!({}));
        }
        ProviderCredential::Stored(_) | ProviderCredential::Keyless => {
            object.insert("api_key".to_owned(), serde_json::json!(""));
        }
    }
    let profile: BuiltinProviderProfile = serde_json::from_value(value)
        .map_err(|_| ProviderSettingsValidationReason::InvalidProfile)?;
    profile
        .validate_local_summary_compaction()
        .map_err(|error| match error {
            SummaryCompactionConfigError::MaxOutputTokensExceedContextWindow => {
                ProviderSettingsValidationReason::LocalSummaryOutputTokensExceedContextWindow
            }
            SummaryCompactionConfigError::MaxOutputBytesExceedNarrativeLimit => {
                ProviderSettingsValidationReason::LocalSummaryOutputBytesExceedNarrativeLimit
            }
        })?;
    profile
        .validate()
        .map_err(|_| ProviderSettingsValidationReason::InvalidProfile)?;
    let profile_matches_kind = match (&profile, &credential) {
        (BuiltinProviderProfile::ForwardedChatgpt(_), credential) => {
            matches!(credential, ProviderCredential::Keyless)
        }
        (BuiltinProviderProfile::ChatgptPlan(_), ProviderCredential::Stored(reference)) => {
            reference.slot() == ProviderCredentialSlot::ChatGptPlan
        }
        (BuiltinProviderProfile::Grok(_), ProviderCredential::Stored(reference)) => {
            reference.slot() == ProviderCredentialSlot::GrokOAuth
        }
        (BuiltinProviderProfile::Chatgpt(_), ProviderCredential::Stored(reference)) => {
            reference.slot() == ProviderCredentialSlot::OAuth
        }
        (
            BuiltinProviderProfile::ChatCompletions(_)
            | BuiltinProviderProfile::OpenRouter(_)
            | BuiltinProviderProfile::Responses(_),
            ProviderCredential::Stored(reference),
        ) => reference.slot() == ProviderCredentialSlot::ApiKey,
        (
            BuiltinProviderProfile::ChatCompletions(_) | BuiltinProviderProfile::Responses(_),
            ProviderCredential::Keyless,
        ) => true,
        (
            BuiltinProviderProfile::Chatgpt(_)
            | BuiltinProviderProfile::ChatgptPlan(_)
            | BuiltinProviderProfile::OpenRouter(_)
            | BuiltinProviderProfile::Grok(_),
            ProviderCredential::Keyless,
        ) => false,
    };
    if !profile_matches_kind {
        return Err(ProviderSettingsValidationReason::CredentialKindMismatch);
    }
    Ok((profile, credential))
}

fn hydrate_profile_credentials(
    client: &ExtensionDataClient,
    profiles: &mut BuiltinProviderProfiles,
) -> BTreeMap<ProviderName, CredentialObservation> {
    hydrate_profile_credentials_with(profiles, |reference| {
        credential_record::read_for_hydration(reference, |op| {
            client.request(tau_proto::ExtensionDataScope::Secret, op)
        })
    })
}

/// Secret-free evidence used to detect a changed credential generation.
#[derive(Clone, Debug, Eq, PartialEq)]
enum CredentialObservation {
    /// Admission expired without observing a generation. Never publish this.
    TimedOut,
    /// Transient storage failure, not evidence of a newer generation.
    Io,
    /// Secret storage did not return credential bytes for this profile.
    Unavailable,
    /// Secret storage returned this opaque content generation.
    Contents(blake3::Hash),
}

/// Apply the single Secret read for a selected profile, preserving the same
/// missing-login and observation rules as synchronous hydration.
fn hydrate_selected_reply(
    profiles: &mut BuiltinProviderProfiles,
    payload: tau_proto::ExtensionDataResultPayload,
) -> BTreeMap<ProviderName, CredentialObservation> {
    hydrate_profile_credentials_with(profiles, |_| match payload.clone() {
        tau_proto::ExtensionDataResultPayload::Ok { value } => Ok(value),
        tau_proto::ExtensionDataResultPayload::Error { kind, message } => {
            Err(tau_client::ExtensionDataRpcError::Harness { kind, message })
        }
    })
}

/// Hydrates the supplied profiles with credential records returned by Secret
/// storage.
fn hydrate_profile_credentials_with(
    profiles: &mut BuiltinProviderProfiles,
    mut read_secret: impl FnMut(
        &ProviderCredentialReference,
    ) -> Result<
        tau_proto::ExtensionDataValue,
        tau_client::ExtensionDataRpcError,
    >,
) -> BTreeMap<ProviderName, CredentialObservation> {
    let mut observations = BTreeMap::new();
    let names = profiles.providers.keys().cloned().collect::<Vec<_>>();
    for name in names {
        let Some(credential) = profiles.credentials.get(&name).cloned() else {
            profiles.providers.remove(&name);
            continue;
        };
        let ProviderCredential::Stored(ref reference) = credential else {
            continue;
        };
        let result = read_secret(reference);
        let tau_proto::ExtensionDataValue::ReadFile { contents } = (match result {
            Ok(value) => value,
            Err(error) => {
                let observation = if matches!(
                    error,
                    tau_client::ExtensionDataRpcError::Harness {
                        kind: tau_proto::ExtensionDataErrorKind::Io,
                        ..
                    }
                ) {
                    CredentialObservation::Io
                } else {
                    CredentialObservation::Unavailable
                };
                observations.insert(name.clone(), observation);
                if credential_error_means_logged_out(
                    profiles.providers.get(&name),
                    &credential,
                    &error,
                ) {
                    profiles.missing_logins.insert(name.clone());
                }
                tracing::warn!(
                    target: LOG_TARGET,
                    provider = %name,
                    credential_error = credential_hydration_error_category(&error),
                    "skipping provider with unavailable credential"
                );
                profiles.providers.remove(&name);
                continue;
            }
        }) else {
            observations.insert(name.clone(), CredentialObservation::Unavailable);
            tracing::warn!(
                target: LOG_TARGET,
                "skipping provider after unexpected credential result"
            );
            profiles.providers.remove(&name);
            continue;
        };
        observations.insert(
            name.clone(),
            CredentialObservation::Contents(blake3::hash(&contents)),
        );
        let valid = match profiles.providers.get_mut(&name) {
            Some(BuiltinProviderProfile::ForwardedChatgpt(_)) => Err(()),
            Some(BuiltinProviderProfile::ChatgptPlan(profile)) => {
                ChatGptPlanCredential::decode(&contents)
                    .map_err(|_| ())
                    .map(|credential| profile.credential = Some(credential))
            }
            Some(BuiltinProviderProfile::Grok(profile)) => GrokCredential::decode(&contents)
                .map_err(|_| ())
                .map(|credential| profile.credential = Some(credential)),
            Some(BuiltinProviderProfile::Chatgpt(profile)) => {
                credential_codec::decode::<credential_record::ChatGptOAuthCredential>(&contents)
                    .map_err(|_| ())
                    .map(credential_record::ChatGptOAuthCredential::into_auth)
                    .map(|auth| profile.auth = auth)
            }
            Some(BuiltinProviderProfile::ChatCompletions(profile)) => {
                credential_codec::decode::<credential_record::ApiKeyCredential>(&contents)
                    .map_err(|_| ())
                    .map(credential_record::ApiKeyCredential::into_value)
                    .and_then(|value| (!value.trim().is_empty()).then_some(value).ok_or(()))
                    .map(|value| profile.api_key = value)
            }
            Some(BuiltinProviderProfile::OpenRouter(profile)) => {
                credential_codec::decode::<credential_record::ApiKeyCredential>(&contents)
                    .map_err(|_| ())
                    .map(credential_record::ApiKeyCredential::into_value)
                    .and_then(|value| (!value.trim().is_empty()).then_some(value).ok_or(()))
                    .map(|value| profile.api_key = value)
            }
            Some(BuiltinProviderProfile::Responses(profile)) => {
                credential_codec::decode::<credential_record::ApiKeyCredential>(&contents)
                    .map_err(|_| ())
                    .map(credential_record::ApiKeyCredential::into_value)
                    .and_then(|value| (!value.trim().is_empty()).then_some(value).ok_or(()))
                    .map(|value| profile.api_key = value)
            }
            None => continue,
        };
        if valid.is_err() {
            tracing::warn!(
                target: LOG_TARGET,
                "skipping provider with invalid version-zero credential"
            );
            profiles.providers.remove(&name);
        }
    }
    observations
}

/// Returns the closed diagnostic category for a failed Secret hydration read.
fn credential_hydration_error_category(error: &tau_client::ExtensionDataRpcError) -> &'static str {
    match error {
        tau_client::ExtensionDataRpcError::Harness {
            kind: tau_proto::ExtensionDataErrorKind::NotFound,
            ..
        } => "not_found",
        tau_client::ExtensionDataRpcError::Harness {
            kind: tau_proto::ExtensionDataErrorKind::Io,
            ..
        } => "io",
        tau_client::ExtensionDataRpcError::Harness { .. } => "harness",
        tau_client::ExtensionDataRpcError::Client(_) => "client",
        tau_client::ExtensionDataRpcError::Timeout => "timeout",
        tau_client::ExtensionDataRpcError::InputClosed => "input_closed",
        tau_client::ExtensionDataRpcError::Disconnect(_) => "disconnected",
    }
}

/// Returns whether Secret hydration safely proves a ChatGPT profile needs
/// login.
///
/// The harness owns the `NotFound` classification. This intentionally ignores
/// its descriptive message, which can include secret-storage implementation
/// details.
fn credential_error_means_logged_out(
    profile: Option<&BuiltinProviderProfile>,
    credential: &ProviderCredential,
    error: &tau_client::ExtensionDataRpcError,
) -> bool {
    (matches!((profile, credential),
        (Some(BuiltinProviderProfile::Chatgpt(_)), ProviderCredential::Stored(reference))
            if reference.slot() == ProviderCredentialSlot::OAuth
    ) || matches!((profile, credential),
        (Some(BuiltinProviderProfile::Grok(_)), ProviderCredential::Stored(reference))
            if reference.slot() == ProviderCredentialSlot::GrokOAuth
    )) && credential_record_is_missing(error)
}

/// Missing OAuth records alone authorize the local-login remediation.
fn credential_record_is_missing(error: &tau_client::ExtensionDataRpcError) -> bool {
    matches!(
        error,
        tau_client::ExtensionDataRpcError::Harness {
            kind: tau_proto::ExtensionDataErrorKind::NotFound,
            ..
        }
    )
}

fn run_openai_codex_login(
    network: &tau_provider::OutboundNetworkPolicy,
) -> Result<OpenAiAuth, Box<dyn Error>> {
    let (auth_url, expected_state, verifier) = tau_provider_codex::oauth::openai_codex_auth_url();

    eprintln!("\nOpen this URL in your browser:\n");
    eprintln!("{auth_url}");
    tau_term_screen::write_osc8_hyperlink(&mut std::io::stderr(), "Or click here.", &auth_url)?;
    eprintln!();
    eprintln!();
    eprintln!("After logging in, you'll be redirected to a page that won't load.");
    eprintln!("Copy the full URL from your browser's address bar and paste it here:\n");

    std::io::stdout().flush()?;
    let redirect_input: String = Input::new().with_prompt("Redirect URL").interact_text()?;

    let (code, state) = tau_provider_codex::oauth::parse_redirect_url(&redirect_input)
        .map_err(|e| path_std_io::Error::new(path_std_io::ErrorKind::InvalidInput, e))?;

    if state != expected_state {
        return Err("state mismatch — possible CSRF attack or stale URL".into());
    }

    eprintln!("Exchanging code for tokens...");
    let tokens = tau_provider_codex::oauth::openai_codex_exchange(&code, &verifier, network)?;

    eprintln!("Login successful!");
    Ok(OpenAiAuth {
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
        expires_at_ms: tokens.expires_at_ms,
        account_id: tokens.account_id,
    })
}

/// Runs the extension on stdin/stdout.
pub fn run_stdio() -> Result<(), Box<dyn Error>> {
    tau_client::init_logging_for(LOG_TARGET);
    startup_identity::log();
    run(std::io::stdin(), std::io::stdout())
}

/// Runs the extension over arbitrary reader/writer streams.
///
/// The reader is moved to a background thread so retry-backoff sleeps can wake
/// early when the harness disconnects or sends a targeted cancel.
pub fn run<R, W>(reader: R, writer: W) -> Result<(), Box<dyn Error>>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let settings_snapshot = Arc::new(Mutex::new(BuiltinProviderProfiles::default()));
    let profile_snapshot = Arc::clone(&settings_snapshot);
    run_inner_with_configured_settings(
        reader,
        writer,
        BuiltinProviderProfiles::default(),
        move |selected| {
            let profiles = profile_snapshot
                .lock()
                .expect("lock provider settings snapshot");
            selected.map_or_else(|| profiles.clone(), |provider| profiles.selected(provider))
        },
        settings_snapshot,
    )
}

#[cfg(test)]
fn run_with_auth<R, W>(reader: R, writer: W, auth: OpenAiAuth) -> Result<(), Box<dyn Error>>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let profiles = profiles_with_chatgpt_auth(auth);
    let prompt_profiles = profiles.clone();
    run_inner(reader, writer, profiles, move |_| prompt_profiles.clone())
}

#[cfg(test)]
fn profiles_with_chatgpt_auth(auth: OpenAiAuth) -> BuiltinProviderProfiles {
    let provider = ProviderName::new(CHATGPT_PROVIDER_NAME);
    let mut providers = BTreeMap::new();
    providers.insert(
        provider.clone(),
        BuiltinProviderProfile::Chatgpt(ChatGptProfile {
            image_generation: false,
            auth,
            codemode: Default::default(),
            cache_diagnostics: Default::default(),
            ..Default::default()
        }),
    );
    BuiltinProviderProfiles {
        providers,
        credentials: BTreeMap::from([(
            provider,
            ProviderCredential::Stored(
                ProviderCredentialReference::new(
                    ProviderCredentialIdentity::random(),
                    ProviderCredentialSlot::OAuth,
                    None,
                )
                .expect("OAuth credential reference"),
            ),
        )]),
        missing_logins: Default::default(),
    }
}

#[cfg(test)]
fn run_inner<R, W, F>(
    reader: R,
    writer: W,
    startup_profiles: BuiltinProviderProfiles,
    load_prompt_profiles: F,
) -> Result<(), Box<dyn Error>>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    run_inner_with_prompt_executor(
        reader,
        writer,
        startup_profiles,
        load_prompt_profiles,
        prompt_concurrency_limit(),
        production_prompt_executor(),
    )
}

/// Runs the production extension with its startup-stable settings snapshot.
fn run_inner_with_configured_settings<R, W, F>(
    reader: R,
    writer: W,
    startup_profiles: BuiltinProviderProfiles,
    load_prompt_profiles: F,
    settings_snapshot: SettingsSnapshot,
) -> Result<(), Box<dyn Error>>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    run_inner_with_executors_and_settings(
        reader,
        writer,
        load_prompt_profiles,
        prompt_concurrency_limit(),
        RuntimeExecutors {
            prompt: production_prompt_executor(),
            prewarm: production_prewarm_executor(),
        },
        RuntimeStartup {
            profiles: startup_profiles,
            settings_snapshot,
            publish_models_after_configure: true,
        },
    )
}

#[cfg(any(test, feature = "quota-test-support"))]
fn run_inner_with_prompt_executor<R, W, F>(
    reader: R,
    writer: W,
    startup_profiles: BuiltinProviderProfiles,
    load_prompt_profiles: F,
    prompt_concurrency_limit: usize,
    prompt_executor: PromptExecutor,
) -> Result<(), Box<dyn Error>>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    run_inner_with_executors(
        reader,
        writer,
        startup_profiles,
        load_prompt_profiles,
        prompt_concurrency_limit,
        prompt_executor,
        production_prewarm_executor(),
    )
}

#[cfg(any(test, feature = "quota-test-support"))]
fn run_inner_with_executors<R, W, F>(
    reader: R,
    writer: W,
    startup_profiles: BuiltinProviderProfiles,
    load_prompt_profiles: F,
    prompt_concurrency_limit: usize,
    prompt_executor: PromptExecutor,
    prewarm_executor: PrewarmExecutor,
) -> Result<(), Box<dyn Error>>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    run_inner_with_executors_and_settings(
        reader,
        writer,
        load_prompt_profiles,
        prompt_concurrency_limit,
        RuntimeExecutors {
            prompt: prompt_executor,
            prewarm: prewarm_executor,
        },
        RuntimeStartup {
            profiles: startup_profiles,
            settings_snapshot: Arc::new(Mutex::new(BuiltinProviderProfiles::default())),
            publish_models_after_configure: false,
        },
    )
}

/// Finite execution effects injected into the provider runtime.
struct RuntimeExecutors {
    /// Runs one finite prompt attempt.
    prompt: PromptExecutor,
    /// Runs one finite transport prewarm.
    prewarm: PrewarmExecutor,
}

/// Startup profiles and settings supplied to one provider runtime.
struct RuntimeStartup {
    /// Profiles used by test-only static model publication.
    profiles: BuiltinProviderProfiles,
    /// Parsed, immutable settings accepted by initial Configure.
    settings_snapshot: SettingsSnapshot,
    /// Whether production must defer model publication until Configure
    /// resolution.
    publish_models_after_configure: bool,
}

/// Tau-client declaration for the built-in provider peer.
struct ProviderExtension<F> {
    /// Credential-free settings captured from the initial Configure frame.
    settings_snapshot: SettingsSnapshot,
    /// Models declared statically by test-only, non-secret profile loaders.
    startup_profiles: Option<BuiltinProviderProfiles>,
    /// Marker tying the declaration to the runtime state's profile loader type.
    _load_prompt_profiles: PhantomData<fn() -> F>,
}

impl<F> ProviderExtension<F> {
    /// Creates a provider declaration retaining credential-free settings.
    fn new(
        settings_snapshot: SettingsSnapshot,
        startup_profiles: Option<BuiltinProviderProfiles>,
    ) -> Self {
        Self {
            settings_snapshot,
            startup_profiles,
            _load_prompt_profiles: PhantomData,
        }
    }
}

impl<F> TauExtension for ProviderExtension<F>
where
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    type State = ProviderRuntime<F>;

    fn name(&self) -> &'static str {
        EXTENSION_NAME
    }

    fn kind(&self) -> ClientKind {
        ClientKind::Provider
    }

    fn register(self, builder: &mut ExtensionBuilder<Self::State>) {
        builder.build_identity(tau_client::package_build_identity!());
        builder.provider_attempt_admission();
        let settings_snapshot = self.settings_snapshot;
        let startup_profiles = self.startup_profiles;
        let publish_models_after_configure = startup_profiles.is_none();
        let mut configured = false;
        // No past effectful provider events requested: provider work starts
        // from fresh live state. Harness session directory
        // announcements are current-state facts, so replay catch-up is
        // allowed for diagnostics policy only.
        builder
            .configure_raw(move |cx| {
                if configured {
                    return Ok(());
                }
                configured = true;
                let (profiles, mode) = startup::configured_profiles(cx.configure)?;
                tau_provider_codex::configure_request_difference_capture(
                    cx.configure.harness_protocol_version,
                );
                *settings_snapshot
                    .lock()
                    .expect("lock provider settings snapshot") = profiles.clone();
                let provider_count = profiles.providers.len();
                cx.state.configuration.extension_instance =
                    Some(cx.configure.instance_name.clone());
                cx.state.configuration.state_dir = cx.configure.state_dir.clone();
                cx.state
                    .images
                    .tools
                    .configure(&profiles, cx.configure, &cx.handle)?;
                cx.state
                    .searches
                    .configure(&profiles, cx.configure, &cx.handle)?;
                cx.state.configuration.codemode = mode;
                let usable_profiles = if publish_models_after_configure {
                    cx.state
                        .codex_runtime
                        .initialize_cache_diagnostics(profiles.startup_cache_diagnostics());
                    cx.state.load_all_profiles(&cx.handle)?
                } else {
                    profiles.clone()
                };
                cx.state.configuration.exports = forwarding::Exports::start(
                    cx.configure,
                    &profiles,
                    &usable_profiles,
                    cx.state.declared.credential_observations.as_ref(),
                    &cx.handle,
                    cx.state.codex_runtime.network_arc(),
                )?;
                let model_count = models_for_profiles(&usable_profiles).len();
                tracing::info!(
                    target: LOG_TARGET,
                    providers = provider_count,
                    models = model_count,
                    "provider configured"
                );
                Ok(())
            })
            .on_raw_live(
                tau_proto::EventSelector::Exact(EventName::AGENT_PROMPT_PREWARM_REQUESTED),
                handle_provider_delivery::<F>,
            )
            .on_raw_live(
                tau_proto::EventSelector::Exact(EventName::AGENT_CACHE_REFRESH_REQUESTED),
                handle_provider_delivery::<F>,
            )
            .on_raw_live(
                tau_proto::EventSelector::Exact(EventName::AGENT_CACHE_REFRESH_CANCEL_REQUESTED),
                handle_provider_delivery::<F>,
            )
            .on_raw_restore(
                tau_proto::EventSelector::Exact(EventName::HARNESS_SESSION_DIR),
                handle_provider_delivery::<F>,
            )
            .on_raw_live(
                tau_proto::EventSelector::Exact(EventName::HARNESS_SESSION_DIR),
                handle_provider_delivery::<F>,
            )
            .on_raw_live(
                tau_proto::EventSelector::Exact(EventName::UI_CANCEL_PROMPT),
                handle_provider_delivery::<F>,
            )
            .on_raw_live(
                tau_proto::EventSelector::Exact(EventName::SESSION_SHUTDOWN),
                handle_provider_delivery::<F>,
            )
            .on_raw_routed_live(
                tau_proto::EventSelector::Exact(EventName::TOOL_STARTED),
                handle_provider_delivery::<F>,
            )
            .on_raw_live(
                tau_proto::EventSelector::Exact(EventName::TOOL_CANCEL_REQUEST),
                handle_provider_delivery::<F>,
            )
            .on_raw_routed_live(
                tau_proto::EventSelector::Exact(
                    EventName::AGENT_PROVIDER_ATTEMPT_PREPARE_REQUESTED,
                ),
                handle_provider_delivery::<F>,
            )
            .on_raw_routed_live(
                tau_proto::EventSelector::Exact(
                    EventName::AGENT_PROVIDER_ATTEMPT_EXECUTE_REQUESTED,
                ),
                handle_provider_delivery::<F>,
            )
            .on_raw_routed_live(
                tau_proto::EventSelector::Exact(
                    EventName::AGENT_PROVIDER_ATTEMPT_RELEASE_REQUESTED,
                ),
                handle_provider_delivery::<F>,
            )
            .ready_message("builtin provider ready");
        if let Some(profiles) = startup_profiles {
            builder.startup_transient_event(Event::ProviderModelsDeclared(
                ProviderModelsDeclared {
                    models: models_for_profiles(&profiles),
                },
            ));
        }
    }
}

fn handle_provider_delivery<F>(cx: RawEventContext<'_, ProviderRuntime<F>>) -> ClientResult<()>
where
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    if matches!(cx.event(), Event::AgentProviderAttemptPrepareRequested(_))
        && let Some(observation) = cx.state.diagnostics.receipt.current_input.as_mut()
    {
        observation.handler_started();
    }
    let event = cx.event().clone();
    if matches!(event, Event::AgentProviderAttemptPrepareRequested(_))
        && let Some(observation) = cx.state.diagnostics.receipt.current_input.as_mut()
    {
        observation.handler_materialized();
    }
    cx.state.handle_event(event, &cx.handle())
}

fn run_provider_loop<F>(
    runtime: ManualExtensionRuntime<ProviderRuntime<F>>,
) -> Result<(), Box<dyn Error>>
where
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    runtime.select_local_input_observation_path(
        run_provider_loop_inner::<F, true>,
        run_provider_loop_inner::<F, false>,
    )
}

/// Runs the provider loop on the startup-selected observation path.
fn run_provider_loop_inner<F, const OBSERVE_RECEIPT: bool>(
    mut runtime: ManualExtensionRuntime<ProviderRuntime<F>>,
) -> Result<(), Box<dyn Error>>
where
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    loop {
        let handle = runtime.handle();
        runtime
            .state_mut()
            .drain_workers_and_start_prompts(&handle)?;
        if runtime.state().is_finished() {
            runtime.finish()?;
            return Ok(());
        }

        let mut handled_input = false;
        if !runtime.state().input_closed {
            loop {
                match runtime.try_recv() {
                    Ok(ManualRuntimePoll::Message(frame)) => {
                        handled_input = true;
                        runtime
                            .state_mut()
                            .expire_pending_cache_refreshes(Instant::now(), &handle)?;
                        if OBSERVE_RECEIPT
                            && matches!(
                                &frame,
                                tau_proto::HarnessOutputMessage::Deliver(delivery)
                                    if matches!(delivery.event(), Event::AgentProviderAttemptPrepareRequested(_))
                            )
                            && let Some(observation) = runtime.take_local_input_observation()
                        {
                            runtime.state_mut().diagnostics.receipt.current_input =
                                Some(ReceiptObservation::new(observation));
                        }
                        if let tau_proto::HarnessOutputMessage::BlobResult(result) = frame {
                            if let Some(result) = runtime
                                .state_mut()
                                .images
                                .resolution
                                .result(*result, &handle)
                            {
                                runtime
                                    .state_mut()
                                    .handle_image_blob_result(result, &handle)?;
                            }
                            runtime
                                .state_mut()
                                .drain_workers_and_start_prompts(&handle)?;
                            continue;
                        }
                        if let tau_proto::HarnessOutputMessage::ExtensionDataResult(result) = frame
                        {
                            runtime
                                .state_mut()
                                .route_credential_result(*result, &handle)?;
                            runtime
                                .state_mut()
                                .drain_workers_and_start_prompts(&handle)?;
                            continue;
                        }
                        match runtime.dispatch_one(frame)? {
                            DispatchOutcome::Continue => {}
                            DispatchOutcome::Disconnect(_) => {
                                runtime.state_mut().images.tools.abandon_all();
                                runtime.state_mut().searches.abandon();
                                runtime.state_mut().images.resolution.shutdown();
                                runtime.state_mut().cancellation.shutdown();
                                runtime.state_mut().cancel_all_prewarms();
                                let _state = runtime.finish_detached();
                                return Ok(());
                            }
                            DispatchOutcome::StopRequested => {
                                runtime
                                    .state_mut()
                                    .cancel_pending_cache_refreshes(&handle)?;
                                runtime.state_mut().begin_input_shutdown();
                                runtime.finish()?;
                                return Ok(());
                            }
                        }
                        // Preserve source causality before observing a later
                        // queued EOF/shutdown frame. In particular, an
                        // immediately ready keyless admission owns its
                        // submitted transition before input closure.
                        runtime
                            .state_mut()
                            .drain_workers_and_start_prompts(&handle)?;
                    }
                    Ok(ManualRuntimePoll::InputClosed) => {
                        handled_input = true;
                        runtime
                            .state_mut()
                            .cancel_pending_cache_refreshes(&handle)?;
                        runtime.state_mut().begin_input_shutdown();
                        break;
                    }
                    Ok(ManualRuntimePoll::Empty) => break,
                    Err(error) => {
                        handled_input = true;
                        tracing::warn!(target: LOG_TARGET, "provider input reader failed: {error}");
                        runtime
                            .state_mut()
                            .cancel_pending_cache_refreshes(&handle)?;
                        runtime.state_mut().begin_input_shutdown();
                        break;
                    }
                }
            }
        }

        if !runtime.state().input_closed && runtime.state_mut().advance_initial_quota(&handle)? {
            handled_input = true;
        }

        if !handled_input {
            runtime.wait_for_wake();
        }
    }
}

/// Main-loop-owned credentials shared by ordered prompts and independent
/// refreshes.
#[derive(Default)]
struct PromptCredentialAdmissionState {
    /// Public ChatGPT credential operations, independent from legacy Codex.
    chatgpt_plan: chatgpt_plan::runtime::State,
    /// Native Grok exact-generation refresh and Secret continuations.
    grok: grok_runtime::State,
    /// Single bounded timer actor shared by every prompt credential RPC.
    deadlines: Option<PromptCredentialDeadlineScheduler>,
    /// Credential consumers retained in receipt order. Only real prompts share
    /// FIFO eligibility; maintenance must never become their blocking head.
    admissions: VecDeque<PendingPromptAdmission>,
    /// Exact Secret generations currently undergoing prompt-owned OAuth
    /// refresh.
    oauth_refreshes: HashMap<PromptOAuthRefreshKey, PromptOAuthRefresh>,
    /// Next process-local identity assigned to a newly installed OAuth flight.
    next_oauth_refresh_owner: u64,
    /// Correlated Secret CAS/reload continuations for prompt-owned refreshes.
    oauth_rpcs: HashMap<String, PromptOAuthRpc>,
    /// Credential-hydrated startup snapshot retained for initial quota work.
    startup_quota_profiles: Option<BuiltinProviderProfiles>,
    /// Whether the post-Ready initial quota pass consumed its startup snapshot.
    initial_quota_started: bool,
}

/// Enabled-only receipt observation ownership and test network control.
#[derive(Default)]
struct ReceiptObservationState {
    /// Observation currently crossing prompt event dispatch.
    current_input: Option<ReceiptObservation>,
    /// Prevents test fixtures from starting real OAuth network work.
    #[cfg(test)]
    suppress_oauth_worker: bool,
}

/// Provider-owned private diagnostics policy and ephemeral observation state.
#[derive(Default)]
struct ProviderDiagnosticsState {
    /// Per-session provider request capture decision.
    session_debug_allowed: BTreeMap<tau_proto::SessionId, bool>,
    /// Private receipt observation owner.
    receipt: ReceiptObservationState,
    /// Enabled-only worker output queue observation state.
    output_queue: Option<Arc<WorkerQueueState>>,
}

/// Configure-owned identity and startup-stable settings used by the runtime.
#[derive(Default)]
struct ProviderConfigurationState {
    /// Live named-service leases and credential reads.
    exports: forwarding::Exports,
    /// Writable instance root with the same ownership domain as Secret.
    state_dir: Option<std::path::PathBuf>,
    /// Configured extension instance that owns this runtime's Secret scope.
    extension_instance: Option<tau_proto::ExtensionName>,
    /// Per-model codemode policy captured at startup.
    codemode: tau_config::settings::CodemodePolicy,
}

/// Live provider event loop state after the Tau extension handshake completes.
struct ProviderRuntime<F> {
    /// Ordinary image tool calls and correlated blob publication.
    images: provider_images::ProviderImages,
    searches: search_tools::Searches,
    /// Configure-owned runtime identity and startup-stable response modes.
    configuration: ProviderConfigurationState,
    /// Clones either the complete validated settings snapshot or one indexed
    /// provider for runtime auth/model resolution.
    load_prompt_profiles: F,
    /// Maximum number of prompt workers that may run at once.
    prompt_concurrency_limit: usize,
    /// Starts provider backend execution for one prompt job.
    prompt_executor: PromptExecutor,
    /// Runs one finite prewarm attempt outside the provider main loop.
    prewarm_executor: PrewarmExecutor,
    /// Sender used by prompt workers to return frames and completion notices.
    worker_tx: Sender<WorkerMessage>,
    /// Receiver used by the runtime loop to drain worker output.
    worker_rx: Receiver<WorkerMessage>,
    /// Wake handle signaled after workers enqueue output or completion.
    worker_waker: Option<ManualRuntimeWaker>,
    /// Main-loop-owned prompt credential admission and deadline state.
    credential_admission: PromptCredentialAdmissionState,
    /// Content-free requests and bounded single-use finite worker grants.
    provider_admission: provider_admission::ProviderAdmissionState,
    /// Shared ChatGPT backend runtime for prewarm and prompt execution.
    codex_runtime: Arc<CodexRuntime>,
    /// Main-loop ownership and cancellation for prewarm workers.
    prewarm_supervisor: PrewarmSupervisor,
    /// Last resolved account generation for every configured provider
    /// namespace.
    provider_profile_identities: BTreeMap<ProviderName, Option<ProviderGeneration>>,
    /// Last Responses identity used to supervise prewarm transport state.
    prewarm_profile_identities: BTreeMap<ProviderName, QuotaProfileIdentity>,
    /// Cooperative cancellation state shared with prompt workers.
    cancellation: Arc<CancellationState>,
    /// Number of prompt workers currently running.
    active_prompts: usize,
    /// True after the harness input stream disconnects or reaches EOF.
    input_closed: bool,
    /// Generation used to reject worker output and retry outcomes created
    /// before broadcast cancellation.
    cancel_generation: u64,
    /// Single-loop owner for ephemeral provider quota state.
    quota: QuotaCoordinator,
    /// Permanent refresh rejections scoped to exact credential generations.
    oauth_refresh_rejections: OAuthRefreshRejectionCache,
    /// Mode-specific inference identities downgraded after a generic
    /// compact-route 404.
    unavailable_compact_identities: HashSet<InferenceProfileIdentity>,
    /// Latest resolved compaction generation for each exact route.
    compact_profile_identities: HashMap<ModelId, InferenceProfileIdentity>,
    /// Runtime Secret-scope RPC client, installed after startup transport
    /// setup.
    extension_data_client: Option<ExtensionDataClient>,
    /// Latest model declaration and the credential observations it represents.
    declared: DeclaredProviderState,
    /// Private diagnostics policy and observation state.
    diagnostics: ProviderDiagnosticsState,
}

/// Paired snapshots used to decide whether model publication needs replacement.
#[derive(Default)]
struct DeclaredProviderState {
    /// Main-loop issue order, independent of reply delivery or FIFO drain.
    next_read: u64,
    /// Latest synchronous full snapshot, including removed providers.
    all_providers_seq: u64,
    /// Selected observations or retained watermarks for transient I/O failures.
    provider_seq: BTreeMap<ProviderName, u64>,
    /// Credential generations observed when publishing the latest snapshot.
    credential_observations: Option<BTreeMap<ProviderName, CredentialObservation>>,
    /// Latest complete replacement model snapshot published by this runtime.
    models: Option<Vec<ProviderModelInfo>>,
}

impl DeclaredProviderState {
    /// Allocate before a read can be overtaken. Issuing alone confers no
    /// authority.
    fn issue_read(&mut self) -> u64 {
        self.next_read += 1;
        self.next_read
    }

    /// Full snapshots are synchronous; only selected reads can arrive late.
    fn watermark(&self, provider: &ProviderName) -> u64 {
        self.provider_seq
            .get(provider)
            .copied()
            .unwrap_or(self.all_providers_seq)
    }
}

impl<F> ProviderRuntime<F>
where
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    /// Loads every profile for startup and complete declaration work.
    fn load_all_profiles(
        &mut self,
        handle: &ClientHandle,
    ) -> ClientResult<BuiltinProviderProfiles> {
        self.supersede_quota_reads(None);
        let mut profiles = (self.load_prompt_profiles)(None);
        profiles.apply_codemode(&self.configuration.codemode);
        if let Some(client) = &self.extension_data_client {
            let seq = self.declared.issue_read();
            let observations = hydrate_profile_credentials(client, &mut profiles);
            self.images.tools.supersede_credentials(None, &observations);
            self.configuration.exports.observe_sync(
                None,
                &profiles,
                &observations,
                &self.credential_admission,
            );
            self.publish_models_if_changed(seq, &profiles, observations, handle)?;
            if !self.credential_admission.initial_quota_started {
                self.credential_admission.startup_quota_profiles = Some(profiles.clone());
            }
        }
        Ok(profiles)
    }

    /// Loads and hydrates only the selected provider profile at a prompt-like
    /// credential boundary.
    fn load_selected_profile(
        &mut self,
        provider: &ProviderName,
        handle: &ClientHandle,
    ) -> ClientResult<BuiltinProviderProfiles> {
        self.supersede_quota_reads(Some(provider));
        let mut profiles = (self.load_prompt_profiles)(Some(provider));
        profiles.apply_codemode(&self.configuration.codemode);
        if let Some(client) = &self.extension_data_client {
            let seq = self.declared.issue_read();
            let observations = hydrate_profile_credentials(client, &mut profiles);
            self.images
                .tools
                .supersede_credentials(Some(provider), &observations);
            self.configuration.exports.observe_sync(
                Some(provider),
                &profiles,
                &observations,
                &self.credential_admission,
            );
            self.publish_selected_models_if_changed(
                seq,
                provider,
                &profiles,
                observations,
                handle,
            )?;
        }
        Ok(profiles)
    }

    /// Replaces one provider's contribution inside the latest complete model
    /// declaration after selected credential hydration. Returns whether this
    /// read also owns compact-route publication during preparation.
    fn publish_selected_models_if_changed(
        &mut self,
        seq: u64,
        provider: &ProviderName,
        profiles: &BuiltinProviderProfiles,
        observations: BTreeMap<ProviderName, CredentialObservation>,
        handle: &ClientHandle,
    ) -> ClientResult<bool> {
        if seq < self.declared.watermark(provider)
            || observations.get(provider) == Some(&CredentialObservation::Io)
        {
            return Ok(false);
        }
        // Even an unchanged observation supersedes intervening deferred reads.
        self.declared.provider_seq.insert(provider.clone(), seq);
        let models = self.declared.models.as_ref().map_or_else(
            || models_for_profiles(profiles),
            |previous| replace_provider_models(previous, provider, profiles),
        );

        let mut complete_observations = self
            .declared
            .credential_observations
            .clone()
            .unwrap_or_default();
        complete_observations.remove(provider);
        complete_observations.extend(observations);
        self.publish_models_if_changed_from_models(models, complete_observations, handle)?;
        Ok(true)
    }

    /// Publishes one replacement declaration after credential or route
    /// usability changes.
    fn publish_models_if_changed(
        &mut self,
        seq: u64,
        profiles: &BuiltinProviderProfiles,
        mut observations: BTreeMap<ProviderName, CredentialObservation>,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        // Keep the last declaration and issue order for unreadable providers.
        // Never merge credentials back into the profiles used for dispatch.
        self.declared.provider_seq = observations
            .iter()
            .filter(|(_, obs)| **obs == CredentialObservation::Io)
            .map(|(provider, _)| (provider.clone(), self.declared.watermark(provider)))
            .collect();
        self.declared.all_providers_seq = seq;
        let mut models = models_for_profiles(profiles);
        if !self.declared.provider_seq.is_empty() {
            for provider in self.declared.provider_seq.keys() {
                if let Some(previous) = self
                    .declared
                    .credential_observations
                    .as_ref()
                    .and_then(|prior| prior.get(provider))
                {
                    observations.insert(provider.clone(), previous.clone());
                }
            }
            if let Some(previous) = &self.declared.models {
                models.extend(
                    previous
                        .iter()
                        .filter(|model| self.declared.provider_seq.contains_key(&model.id.provider))
                        .cloned(),
                );
                models.sort_by(|left, right| left.id.provider.cmp(&right.id.provider));
            }
        }
        self.publish_models_if_changed_from_models(models, observations, handle)
    }

    /// Publishes a replacement from complete model and credential snapshots.
    fn publish_models_if_changed_from_models(
        &mut self,
        mut models: Vec<ProviderModelInfo>,
        observations: BTreeMap<ProviderName, CredentialObservation>,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        if let Some(previous) = &self.declared.credential_observations {
            let superseded_negative_identities = reconcile_compact_state_after_credential_changes(
                previous,
                &observations,
                &mut self.compact_profile_identities,
                &mut self.unavailable_compact_identities,
            );
            for identity in superseded_negative_identities {
                self.codex_runtime.retire_compact_identity(identity);
            }
        }
        apply_compact_route_downgrades(
            &mut models,
            &self.compact_profile_identities,
            &self.unavailable_compact_identities,
        );
        if !declaration_needs_publication(
            self.declared.models.as_ref(),
            self.declared.credential_observations.as_ref(),
            &models,
            &observations,
        ) {
            return Ok(());
        }
        self.emit_model_declaration(models, handle)?;
        self.declared.credential_observations = Some(observations);
        Ok(())
    }

    /// Emits and remembers one complete model declaration.
    fn emit_model_declaration(
        &mut self,
        models: Vec<ProviderModelInfo>,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        handle.emit_transient(Event::ProviderModelsDeclared(ProviderModelsDeclared {
            models: models.clone(),
        }))?;
        self.declared.models = Some(models);
        Ok(())
    }

    fn set_worker_waker(&mut self, waker: ManualRuntimeWaker) {
        self.credential_admission.deadlines = Some(PromptCredentialDeadlineScheduler::start(
            self.worker_tx.clone(),
            waker.clone(),
        ));
        let _ = self
            .configuration
            .exports
            .runtime
            .set((self.worker_tx.clone(), waker.clone()));
        self.worker_waker = Some(waker);
    }

    /// Rehydrates one provider after its resolver may rotate or adopt an OAuth
    /// credential generation.
    fn observe_selected_oauth_resolution(
        &mut self,
        provider: &ProviderName,
        observes_oauth_refresh: bool,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        observe_oauth_resolution_with(observes_oauth_refresh, || {
            self.load_selected_profile(provider, handle).map(|_| ())
        })
    }

    #[cfg(not(test))]
    fn initialize_quota(&mut self, _handle: &ClientHandle) -> ClientResult<()> {
        // The reactive loop advances this snapshot one provider per round after
        // draining input, so quota orchestration cannot sit ahead of inference.
        self.credential_admission.initial_quota_started = true;
        Ok(())
    }

    #[cfg(test)]
    fn initialize_quota(&mut self, _handle: &ClientHandle) -> ClientResult<()> {
        // Existing runtime tests use stateful profile loaders to model exact
        // prompt-time reload counts. Quota acquisition and reconciliation are
        // covered through the injected parser/coordinator seams instead of
        // introducing an unrelated startup load into those tests.
        Ok(())
    }

    /// Starts best-effort initial quota work for at most one provider.
    ///
    /// Returns whether more startup profiles remain for a later reactive round.
    #[cfg(not(test))]
    fn advance_initial_quota(&mut self, handle: &ClientHandle) -> ClientResult<bool> {
        let Some(mut selected) =
            take_next_initial_quota_profile(&mut self.credential_admission.startup_quota_profiles)
        else {
            return Ok(false);
        };
        if let Some(model) = models_for_profiles(&selected).into_iter().next()
            && let Some(PromptBackend::Responses(config)) = resolve_prompt_backend_without_refresh(
                &model.id,
                &mut selected,
                &mut self.oauth_refresh_rejections,
            )
        {
            let _ = self.ensure_quota_profile(&model.id.provider, &config, handle)?;
        }
        Ok(self.credential_admission.startup_quota_profiles.is_some())
    }

    #[cfg(test)]
    fn advance_initial_quota(&mut self, _handle: &ClientHandle) -> ClientResult<bool> {
        Ok(false)
    }

    fn ensure_quota_profile(
        &mut self,
        provider: &ProviderName,
        config: &ResolvedConfig,
        handle: &ClientHandle,
    ) -> ClientResult<bool> {
        self.reconcile_prewarm_profile(provider, config);
        let identity = quota_profile_identity(config);
        if let Some(event) = self.quota.ensure_profile(provider.clone(), identity) {
            handle.send(quota_report_message(event))?;
        }
        Ok(self.start_quota_fetch_if_due(provider, config))
    }

    fn start_quota_fetch_if_due(
        &mut self,
        provider: &ProviderName,
        config: &ResolvedConfig,
    ) -> bool {
        let Some((profile_epoch, fetch_start_sequence)) = self.quota.begin_fetch(provider) else {
            return false;
        };
        let Some(waker) = self.worker_waker.clone() else {
            self.quota.fail_fetch(provider, &profile_epoch);
            return false;
        };
        let tx = self.worker_tx.clone();
        let provider = provider.clone();
        let runtime = Arc::clone(&self.codex_runtime);
        let config = config.clone();
        thread::spawn(move || {
            let result = runtime.fetch_usage(&config);
            let _ = send_worker_message(
                &tx,
                &waker,
                WorkerMessage::QuotaFetchFinished {
                    provider,
                    profile_epoch,
                    fetch_start_sequence,
                    observed_at_unix_ms: UnixMillis::new(now_ms()),
                    result,
                },
            );
        });
        true
    }

    /// Resolves a prompt whose OAuth state machine already completed, without
    /// re-entering blocking Secret or network refresh work.
    fn resolve_admitted_backend_with_quota(
        &mut self,
        publication_current: bool,
        model: &ModelId,
        profiles: &mut BuiltinProviderProfiles,
        handle: &ClientHandle,
    ) -> ClientResult<PromptBackend> {
        let mut backend = resolve_prompt_backend_without_refresh(
            model,
            profiles,
            &mut self.oauth_refresh_rejections,
        )
        .unwrap_or_else(|| PromptBackend::Unavailable {
            reason: if profiles.missing_login(&model.provider) {
                UnavailableReason::LoginRequired(model.provider.clone())
            } else {
                UnavailableReason::Unknown
            },
        });
        self.attach_chatgpt_plan_session(&mut backend, profiles, &model.provider);
        self.reconcile_provider_profile(&model.provider, provider_generation(&backend));
        if let PromptBackend::Responses(config) | PromptBackend::ForwardedChatgpt(config) = &backend
        {
            if publication_current {
                let identity = config.inference_identity();
                let changed = self
                    .compact_profile_identities
                    .insert(model.clone(), identity)
                    .is_some_and(|previous| previous != identity);
                if changed {
                    let mut models = self.declared.models.as_ref().map_or_else(
                        || models_for_profiles(profiles),
                        |previous| replace_provider_models(previous, &model.provider, profiles),
                    );
                    apply_compact_route_downgrades(
                        &mut models,
                        &self.compact_profile_identities,
                        &self.unavailable_compact_identities,
                    );
                    self.emit_model_declaration(models, handle)?;
                }
            }
            if matches!(&backend, PromptBackend::Responses(_)) {
                let _ = self.ensure_quota_profile(&model.provider, config, handle)?;
            } else {
                self.reconcile_prewarm_profile(&model.provider, config);
            }
        } else {
            self.clear_prewarm_profile(&model.provider);
            if let Some(event) = self.quota.clear_profile(&model.provider) {
                handle.send(quota_report_message(event))?;
            }
        }
        Ok(backend)
    }

    fn schedule_quota_refresh(
        &mut self,
        provider: ProviderName,
        profile_epoch: tau_proto::ProviderQuotaEpoch,
        delay: Duration,
    ) {
        let Some(refresh_generation) = self.quota.schedule_refresh(&provider, &profile_epoch)
        else {
            return;
        };
        let Some(waker) = self.worker_waker.clone() else {
            return;
        };
        let tx = self.worker_tx.clone();
        thread::spawn(move || {
            thread::sleep(delay);
            let _ = send_worker_message(
                &tx,
                &waker,
                WorkerMessage::QuotaRefreshDue {
                    provider,
                    profile_epoch,
                    refresh_generation,
                },
            );
        });
    }

    fn drain_workers_and_start_prompts(&mut self, handle: &ClientHandle) -> ClientResult<()> {
        self.drain_worker_messages(handle)?;
        self.drain_prompt_admissions(handle)?;
        self.grant_provider_attempts(handle)?;
        Ok(())
    }

    fn is_finished(&self) -> bool {
        self.input_closed
            && self.active_prompts == 0
            && self.prewarm_supervisor.is_empty()
            && self.credential_admission.admissions.is_empty()
            && self.credential_admission.oauth_refreshes.is_empty()
            && self.credential_admission.grok.is_idle()
    }

    fn begin_input_shutdown(&mut self) {
        self.input_closed = true;
        self.configuration.exports = Default::default();
        self.provider_admission.clear_unexecuted();
        self.images.tools.abandon_all();
        self.searches.abandon();
        self.images.resolution.shutdown();
        self.cancel_all_prewarms();
        self.cancellation.shutdown();
        // No late Secret reply may resurrect an admission after input shutdown.
        for admission in &mut self.credential_admission.admissions {
            finish_receipt_canceled(&mut admission.receipt_observation);
        }
        self.credential_admission.admissions.clear();
        self.credential_admission.oauth_refreshes.clear();
        self.credential_admission.oauth_rpcs.clear();
        if let Some(deadlines) = &self.credential_admission.deadlines {
            deadlines.cancel_all();
        }
    }

    fn handle_event(&mut self, event: Event, handle: &ClientHandle) -> ClientResult<()> {
        match event {
            Event::ToolStarted(started)
                if self.searches.declarations.contains_key(&started.tool_name) =>
            {
                self.start_search(started, handle)?
            }
            Event::ToolStarted(started) => self.start_image_call(started, handle)?,
            Event::ToolCancelRequest(cancel) => {
                self.searches.cancel(&cancel.target_call_id, handle)?;
                self.images.tools.cancel(&cancel.target_call_id, handle)?
            }
            Event::HarnessSessionDir(session_dir) => self.record_session_debug_policy(session_dir),
            Event::AgentPromptPrewarmRequested(prewarm) => self.prewarm_backend(prewarm, handle)?,
            Event::AgentCacheRefreshRequested(refresh) => {
                self.cache_refresh_backend(refresh, handle)?
            }
            Event::AgentCacheRefreshCancelRequested(cancel) => {
                self.cancel_pending_cache_refresh(&cancel.refresh_id, handle)?;
                self.prewarm_supervisor.cancel_refresh(&cancel.refresh_id);
            }
            Event::AgentProviderAttemptPrepareRequested(request) => {
                self.prepare_provider_attempt(request)?
            }
            Event::AgentProviderAttemptExecuteRequested(execute) => {
                self.execute_provider_attempt(execute, handle)?
            }
            Event::AgentProviderAttemptReleaseRequested(release) => {
                self.release_provider_attempt(&release.admission_id);
            }
            Event::UiCancelPrompt(cancel) => self.handle_cancel_prompt(cancel, handle)?,
            Event::SessionShutdown(_) => self.handle_session_shutdown(handle)?,
            _ => {}
        }
        Ok(())
    }

    fn record_session_debug_policy(&mut self, session_dir: tau_proto::HarnessSessionDir) {
        self.images.tools.session = Some(session_dir.session_id.clone());
        self.diagnostics.session_debug_allowed.insert(
            session_dir.session_id,
            !matches!(session_dir.status, tau_proto::SessionDirStatus::Ephemeral),
        );
    }

    fn prewarm_backend(
        &mut self,
        prewarm: tau_proto::AgentPromptPrewarmRequested,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let requested_provider = prewarm.model.as_ref().map(|model| model.provider.clone());
        let mut profiles = match requested_provider.as_ref() {
            Some(provider) => self.load_selected_profile(provider, handle)?,
            None => BuiltinProviderProfiles::default(),
        };
        let observes_oauth_refresh = requested_provider
            .as_ref()
            .is_some_and(|provider| profiles.chatgpt_credential_reference(provider).is_some());
        let resolved = resolve_prewarm_backend(
            &prewarm,
            &mut profiles,
            &mut self.oauth_refresh_rejections,
            self.codex_runtime.network(),
            self.extension_data_client.as_ref(),
        );
        if let Some(provider) = requested_provider.as_ref() {
            self.observe_selected_oauth_resolution(provider, observes_oauth_refresh, handle)?;
        }
        let Some((model, config)) = resolved else {
            if let Some(provider) = requested_provider {
                self.clear_prewarm_profile(&provider);
            }
            return Ok(());
        };
        self.reconcile_provider_profile(
            &model.provider,
            Some(ProviderGeneration::Chatgpt(config.profile_identity())),
        );
        self.reconcile_prewarm_profile(&model.provider, &config);
        let key = PrewarmKey {
            provider: model.provider,
            agent_id: prewarm.agent_id.clone(),
            refresh_id: None,
        };
        let Some((generation, abort)) = self.prewarm_supervisor.begin(key.clone()) else {
            tracing::debug!(
                target: LOG_TARGET,
                session_id = %prewarm.session_id,
                "skipping prompt prewarm: duplicate or supervisor capacity reached",
            );
            return Ok(());
        };
        let debug_provider_requests = debug_provider_requests_for(
            &prewarm.session_id,
            &self.diagnostics.session_debug_allowed,
        );
        let executor = self.prewarm_executor.clone();
        let runtime = self.codex_runtime.clone();
        let image_resolution = self.image_resolution_client();
        let tx = self.worker_tx.clone();
        let waker = self
            .worker_waker
            .as_ref()
            .expect("provider runtime worker waker is installed before dispatch")
            .clone();
        thread::spawn(move || {
            let _ = executor(PrewarmExecution {
                runtime,
                image_resolution: Some(image_resolution),
                config,
                request: prewarm,
                refresh_id: None,
                debug_provider_requests,
                abort,
            });
            let _ = send_worker_message(
                &tx,
                &waker,
                WorkerMessage::PrewarmDone {
                    key,
                    generation,
                    terminal: None,
                },
            );
        });
        Ok(())
    }
    fn reconcile_provider_profile(
        &mut self,
        provider: &ProviderName,
        identity: Option<ProviderGeneration>,
    ) {
        let changed = reconcile_provider_generation(
            &mut self.provider_profile_identities,
            provider,
            identity,
        );
        self.provider_admission.observe_profile(provider, changed);
        if changed {
            self.prewarm_supervisor.cancel_provider(provider);
            if let Err(error) = self.codex_runtime.invalidate_profile_websockets(provider) {
                tracing::debug!(
                    target: LOG_TARGET,
                    "failed to invalidate websocket pool after profile change: {error}",
                );
            }
        }
    }

    fn reconcile_prewarm_profile(&mut self, provider: &ProviderName, config: &ResolvedConfig) {
        let identity = config.profile_identity();
        let changed = self
            .prewarm_profile_identities
            .insert(provider.clone(), identity)
            .is_some_and(|previous| previous != identity);
        if changed {
            self.prewarm_supervisor.cancel_provider(provider);
            if let Err(error) = self.codex_runtime.invalidate_profile_websockets(provider) {
                tracing::debug!(
                    target: LOG_TARGET,
                    "failed to invalidate websocket pool after profile change: {error}",
                );
            }
        }
    }

    fn clear_prewarm_profile(&mut self, provider: &ProviderName) {
        if self.prewarm_profile_identities.remove(provider).is_some() {
            self.prewarm_supervisor.cancel_provider(provider);
            if let Err(error) = self.codex_runtime.invalidate_profile_websockets(provider) {
                tracing::debug!(
                    target: LOG_TARGET,
                    "failed to invalidate websocket pool after profile removal: {error}",
                );
            }
        }
    }

    fn cancel_all_prewarms(&mut self) {
        self.prewarm_supervisor.cancel_all();
    }

    fn finish_canceled_prompt(
        &mut self,
        agent_prompt_id: &tau_proto::AgentPromptId,
        prompt: &tau_proto::AgentPromptCreated,
        attempt: tau_proto::ProviderAttempt,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let mut frame_writer = handle_report_sink(handle);
        emit_canceled_correlated(
            agent_prompt_id,
            prompt,
            &mut frame_writer,
            None,
            attempt,
            None,
        )
        .map_err(|error| ClientError::handler(error.to_string()))?;
        Ok(())
    }

    /// Finishes canceled finite work without discarding observed spend.
    fn finish_canceled_job(&mut self, job: &PromptJob, handle: &ClientHandle) -> ClientResult<()> {
        self.provider_admission.finish(&job.agent_prompt_id);
        let mut frame_writer = handle_report_sink(handle);
        let mut finished = simple_finished(
            job.agent_prompt_id.clone(),
            job.prompt.agent_id.clone(),
            job.prompt.originator.clone(),
            "(cancelled by harness)",
        );
        finished.backend = job.observed_backend.clone();
        finished.dispatch_to_first_semantic_us = job.dispatch_to_first_semantic_us;
        finished.provider_attempt = job.attempt;
        if let Some(accounting) = &job.terminal_accounting {
            finished.usage = accounting.usage.clone();
            finished.provider_response_id = accounting.provider_response_id.clone();
        }
        emit_finished_backend_response(&mut frame_writer, finished)
            .map_err(|error| ClientError::handler(error.to_string()))
    }

    /// Finishes canceled maintenance; unmaterialized prompt grants have no
    /// provider terminal authority.
    fn finish_canceled_admission(
        &mut self,
        admission: &PendingPromptAdmission,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        match &admission.kind {
            PendingPromptAdmissionKind::Preparation(request) => {
                self.provider_admission.remove_pin(&request.episode_id);
            }
            PendingPromptAdmissionKind::Forward(_) => {}
            PendingPromptAdmissionKind::CacheRefresh {
                refresh, deadline, ..
            } => {
                send_cache_refresh_terminal(
                    handle,
                    refresh.refresh_id.clone(),
                    if *deadline <= Instant::now() {
                        tau_proto::ProviderCacheRefreshStatus::DeadlineExceeded
                    } else {
                        tau_proto::ProviderCacheRefreshStatus::Cancelled
                    },
                )?;
            }
        }
        Ok(())
    }

    /// Starts a fresh selected credential read for each content-free attempt.
    fn start_provider_credential_read(
        &mut self,
        kind: PendingPromptAdmissionKind,
    ) -> ClientResult<()> {
        let mut receipt_observation = match &kind {
            PendingPromptAdmissionKind::Preparation(_) => {
                self.diagnostics.receipt.current_input.take()
            }
            PendingPromptAdmissionKind::Forward(_)
            | PendingPromptAdmissionKind::CacheRefresh { .. } => None,
        };
        if let Some(observation) = receipt_observation.as_mut() {
            observation.handler_dispatched();
        }
        let settings_started = receipt_observation.as_ref().map(|_| Instant::now());
        let provider = kind.model().provider.clone();
        let observation_seq = self.declared.issue_read();
        self.supersede_quota_reads(Some(&provider));
        let profiles = load_fresh_provider_profiles(
            &mut self.load_prompt_profiles,
            &self.configuration.codemode,
            &provider,
        );
        if let (Some(observation), Some(started)) = (receipt_observation.as_mut(), settings_started)
        {
            observation.settings_cloned(started.elapsed(), profiles.providers.len());
        }
        let request_id = if let (Some(ProviderCredential::Stored(reference)), Some(client)) = (
            profiles.credentials.get(&provider),
            self.extension_data_client.as_ref(),
        ) {
            Some(client.start_request(
                tau_proto::ExtensionDataScope::Secret,
                tau_proto::ExtensionDataRequestOp::ReadFile {
                    path: reference.path().clone(),
                },
            )?)
        } else {
            None
        };
        let ready = request_id.is_none();
        if let Some(request_id) = &request_id {
            if let Some(observation) = receipt_observation.as_mut() {
                observation.secret_started();
            }
            self.arm_prompt_credential_timeout(request_id.clone());
        }
        if let PendingPromptAdmissionKind::CacheRefresh {
            refresh, deadline, ..
        } = &kind
            && let Some(deadlines) = &self.credential_admission.deadlines
        {
            deadlines.schedule(format!("cache-refresh:{}", refresh.refresh_id), *deadline);
        }
        self.credential_admission
            .admissions
            .push_back(PendingPromptAdmission {
                observation_seq,
                kind,
                profiles,
                request_id,
                observations: ready.then(BTreeMap::new),
                oauth_refresh: None,
                grok_refresh: None,
                oauth_forced: false,
                receipt_observation,
            });
        Ok(())
    }

    /// Arms the finite deadline for one already-sent credential RPC.
    fn arm_prompt_credential_timeout(&self, request_id: String) -> Instant {
        let deadline = Instant::now() + PROMPT_CREDENTIAL_RPC_TIMEOUT;
        self.credential_admission
            .deadlines
            .as_ref()
            .expect("credential deadline scheduler starts with the runtime waker")
            .schedule(request_id, deadline);
        deadline
    }

    /// Records one asynchronous Secret reply for later FIFO admission.
    ///
    /// Unknown replies belong to another caller-owned extension-data operation
    /// or an invalidated deadline and are deliberately ignored.
    fn handle_extension_data_result(
        &mut self,
        result: tau_proto::ExtensionDataResult,
    ) -> ClientResult<()> {
        if let Some(reply) = self.configuration.exports.reply(&result.request_id) {
            let _ = reply.send(result.result);
            return Ok(());
        }
        if let Some(reply) = self
            .credential_admission
            .chatgpt_plan
            .replies
            .remove(&result.request_id)
        {
            let _ = reply.send(result.result);
            return Ok(());
        }
        if self
            .credential_admission
            .grok
            .result(&result.request_id, &result.result)
        {
            return Ok(());
        }
        if let Some(deadlines) = &self.credential_admission.deadlines {
            deadlines.cancel(result.request_id.clone());
        }
        if let Some(continuation) = self
            .credential_admission
            .oauth_rpcs
            .remove(&result.request_id)
        {
            return self.handle_prompt_oauth_rpc_result(
                &result.request_id,
                continuation,
                result.result,
            );
        }
        let Some(admission) = self
            .credential_admission
            .admissions
            .iter_mut()
            .find(|admission| admission.request_id.as_deref() == Some(&result.request_id))
        else {
            return Ok(());
        };
        let payload = result.result;
        if let Some(observation) = admission.receipt_observation.as_mut() {
            let bytes = match &payload {
                tau_proto::ExtensionDataResultPayload::Ok {
                    value: tau_proto::ExtensionDataValue::ReadFile { contents },
                } => u64::try_from(contents.len()).unwrap_or(u64::MAX),
                _ => 0,
            };
            observation.secret_finished(bytes);
        }
        let observations = hydrate_selected_reply(&mut admission.profiles, payload);
        self.configuration.exports.observe_async(
            &admission.kind.model().provider,
            &result.request_id,
            &admission.profiles,
            &observations,
        );
        // Reject a replacement account before it can trigger OAuth work.
        if let PendingPromptAdmissionKind::Forward(request) = &admission.kind
            && !request.accepts(&observations)
        {
            admission.request_id = None;
            admission.observations = Some(observations);
            return Ok(());
        }
        admission.observations = Some(observations);
        self.stage_grok_refresh(&result.request_id);
        self.stage_prompt_oauth_refresh(&result.request_id);
        if let Some(admission) = self
            .credential_admission
            .admissions
            .iter_mut()
            .find(|admission| admission.request_id.as_deref() == Some(&result.request_id))
        {
            // Consume the correlation only after OAuth staging used it to find
            // the admission. Duplicate/late harness replies are then no-ops.
            admission.request_id = None;
        }
        Ok(())
    }

    /// Advances one prompt OAuth CAS/reload continuation.
    fn handle_prompt_oauth_rpc_result(
        &mut self,
        request_id: &str,
        continuation: PromptOAuthRpc,
        result: tau_proto::ExtensionDataResultPayload,
    ) -> ClientResult<()> {
        let (continuation_key, continuation_owner) = match &continuation {
            PromptOAuthRpc::CompareAndSwap { key, owner }
            | PromptOAuthRpc::Reload { key, owner, .. } => (key, *owner),
        };
        if !self.prompt_oauth_owner_matches(continuation_key, continuation_owner) {
            return Ok(());
        }
        let response_bytes = match &result {
            tau_proto::ExtensionDataResultPayload::Ok {
                value: tau_proto::ExtensionDataValue::ReadFile { contents },
            } => u64::try_from(contents.len()).unwrap_or(u64::MAX),
            _ => 0,
        };
        for admission in &mut self.credential_admission.admissions {
            if admission.oauth_refresh.as_ref() == Some(continuation_key)
                && let Some(observation) = admission.receipt_observation.as_mut()
            {
                observation.secret_finished(response_bytes);
            }
        }
        if let Some(refresh) = self
            .credential_admission
            .oauth_refreshes
            .get_mut(continuation_key)
        {
            refresh.secret_in_flight = false;
        }
        match continuation {
            PromptOAuthRpc::CompareAndSwap { key, owner } => {
                if prompt_oauth_cas_requires_reload(&result) {
                    let read_seq = self.declared.issue_read();
                    self.start_prompt_oauth_rpc(
                        tau_proto::ExtensionDataRequestOp::ReadFile {
                            path: key.path.clone(),
                        },
                        PromptOAuthRpc::Reload {
                            key,
                            owner,
                            read_seq,
                        },
                    )
                } else {
                    self.fail_prompt_oauth_refresh(&key, owner, None, Some(request_id));
                    Ok(())
                }
            }
            PromptOAuthRpc::Reload {
                key,
                owner,
                read_seq,
            } => {
                let matching = self
                    .credential_admission
                    .admissions
                    .iter()
                    .enumerate()
                    .filter(|(_, admission)| admission.oauth_refresh.as_ref() == Some(&key))
                    .map(|(index, admission)| (index, admission.kind.model().provider.clone()))
                    .collect::<Vec<_>>();
                let (authoritative, observation) = match result {
                    tau_proto::ExtensionDataResultPayload::Ok {
                        value: tau_proto::ExtensionDataValue::ReadFile { contents },
                    } => (
                        credential_codec::decode::<credential_record::ChatGptOAuthCredential>(
                            &contents,
                        )
                        .ok()
                        .map(credential_record::ChatGptOAuthCredential::into_auth),
                        Some(CredentialObservation::Contents(blake3::hash(&contents))),
                    ),
                    tau_proto::ExtensionDataResultPayload::Ok { .. }
                    | tau_proto::ExtensionDataResultPayload::Error { .. } => (None, None),
                };
                let adopted = authoritative.is_some();
                if let Some(authoritative) = authoritative {
                    self.complete_prompt_oauth_refresh(&key, owner, authoritative);
                } else {
                    self.configuration
                        .exports
                        .read_failed(&key.provider, request_id);
                    self.fail_prompt_oauth_refresh(&key, owner, None, Some(request_id));
                }
                for (index, provider) in matching {
                    if let Some(observation) = observation.clone()
                        && let Some(admission) = self.credential_admission.admissions.get_mut(index)
                    {
                        let observations = BTreeMap::from([(provider.clone(), observation)]);
                        self.configuration.exports.observe_async(
                            &provider,
                            request_id,
                            &admission.profiles,
                            &observations,
                        );
                        if adopted {
                            admission.observation_seq = read_seq;
                        }
                        admission.observations = Some(observations);
                    }
                }
                Ok(())
            }
        }
    }

    /// Starts or joins the exact-generation OAuth refresh needed by one
    /// hydrated prompt admission.
    fn stage_prompt_oauth_refresh(&mut self, request_id: &str) {
        let Some(index) = self
            .credential_admission
            .admissions
            .iter()
            .position(|admission| admission.request_id.as_deref() == Some(request_id))
        else {
            return;
        };
        let (provider, model) = {
            let admission = &self.credential_admission.admissions[index];
            (
                admission.kind.model().provider.clone(),
                admission.kind.model().clone(),
            )
        };
        let Some(reference) = self.credential_admission.admissions[index]
            .profiles
            .chatgpt_credential_reference(&provider)
            .cloned()
        else {
            return;
        };
        let Some(BuiltinProviderProfile::Chatgpt(profile)) = self.credential_admission.admissions
            [index]
            .profiles
            .providers
            .get(&provider)
        else {
            return;
        };
        let current = profile.auth.clone();
        let identity = prompt_oauth_identity(&model, profile);
        let Some(CredentialObservation::Contents(generation)) =
            self.credential_admission.admissions[index]
                .observations
                .as_ref()
                .and_then(|observations| observations.get(&provider))
        else {
            return;
        };
        let key = PromptOAuthRefreshKey {
            provider: provider.clone(),
            path: reference.path().clone(),
            generation: generation.to_hex().to_string(),
        };
        // Maintenance can share a rotation, but only real prompts spend
        // recovery.
        let may_force = matches!(
            self.credential_admission.admissions[index].kind,
            PendingPromptAdmissionKind::Preparation(_)
        );
        if let Some(refresh) = self.credential_admission.oauth_refreshes.get_mut(&key) {
            let transport_finished = refresh.transport_finished;
            let secret_in_flight = refresh.secret_in_flight;
            let forced = may_force
                && self
                    .oauth_refresh_rejections
                    .take_unauthorized(&provider, identity);
            // Export withdrawal belongs to the flight even if this waiter
            // leaves.
            refresh.forced |= forced;
            self.credential_admission.admissions[index].oauth_refresh = Some(key);
            self.credential_admission.admissions[index].oauth_forced = forced;
            if let Some(observation) = self.credential_admission.admissions[index]
                .receipt_observation
                .as_mut()
            {
                observation.oauth_joined();
                if transport_finished {
                    observation.oauth_transport_finished();
                }
                if secret_in_flight {
                    observation.secret_started();
                }
            }
            return;
        }
        if self
            .oauth_refresh_rejections
            .unauthorized_exhausted(&provider, identity)
            || (!may_force
                && self
                    .oauth_refresh_rejections
                    .is_unauthorized(&provider, identity))
        {
            if let Some(BuiltinProviderProfile::Chatgpt(profile)) =
                self.credential_admission.admissions[index]
                    .profiles
                    .providers
                    .get_mut(&provider)
            {
                profile.auth.access_token.clear();
            }
            return;
        }
        let forced = may_force
            && self
                .oauth_refresh_rejections
                .take_unauthorized(&provider, identity);
        if self
            .oauth_refresh_rejections
            .rejection(&provider, &current)
            .is_some()
        {
            if forced
                && let Some(BuiltinProviderProfile::Chatgpt(profile)) =
                    self.credential_admission.admissions[index]
                        .profiles
                        .providers
                        .get_mut(&provider)
            {
                profile.auth.access_token.clear();
            }
            return;
        }
        let refresh_due = oauth_token_should_refresh(&current.access_token, current.expires_at_ms);
        if !forced && !refresh_due {
            return;
        }
        if current.refresh_token.trim().is_empty() {
            if (forced || oauth_token_is_expired(current.expires_at_ms))
                && let Some(BuiltinProviderProfile::Chatgpt(profile)) =
                    self.credential_admission.admissions[index]
                        .profiles
                        .providers
                        .get_mut(&provider)
            {
                profile.auth.access_token.clear();
            }
            return;
        }
        self.credential_admission.admissions[index].oauth_refresh = Some(key.clone());
        self.credential_admission.admissions[index].oauth_forced = forced;
        if let Some(observation) = self.credential_admission.admissions[index]
            .receipt_observation
            .as_mut()
        {
            observation.oauth_started();
        }
        let refresh_token = current.refresh_token.clone();
        let owner = PromptOAuthRefreshOwner(self.credential_admission.next_oauth_refresh_owner);
        self.credential_admission.next_oauth_refresh_owner = self
            .credential_admission
            .next_oauth_refresh_owner
            .checked_add(1)
            .expect("process-local OAuth flight identity exhausted");
        self.credential_admission.oauth_refreshes.insert(
            key.clone(),
            PromptOAuthRefresh {
                owner,
                current,
                forced,
                transport_finished: false,
                secret_in_flight: false,
            },
        );
        #[cfg(test)]
        if self.diagnostics.receipt.suppress_oauth_worker {
            return;
        }
        let tx = self.worker_tx.clone();
        let waker = self
            .worker_waker
            .as_ref()
            .expect("provider runtime worker waker is installed before prompt admission")
            .clone();
        let runtime = Arc::clone(&self.codex_runtime);
        thread::spawn(move || {
            let result =
                tau_provider_codex::oauth::openai_codex_refresh(&refresh_token, runtime.network());
            let _ = send_worker_message(
                &tx,
                &waker,
                WorkerMessage::PromptOAuthRefreshFinished { key, owner, result },
            );
        });
    }

    /// Reports whether an asynchronous transition still owns the keyed flight.
    fn prompt_oauth_owner_matches(
        &self,
        key: &PromptOAuthRefreshKey,
        owner: PromptOAuthRefreshOwner,
    ) -> bool {
        self.credential_admission
            .oauth_refreshes
            .get(key)
            .is_some_and(|refresh| refresh.owner == owner)
    }

    /// Advances one owner-checked OAuth network completion.
    fn handle_prompt_oauth_refresh_finished(
        &mut self,
        key: PromptOAuthRefreshKey,
        owner: PromptOAuthRefreshOwner,
        result: Result<
            tau_provider_codex::oauth::OAuthTokenRefresh,
            tau_provider_codex::oauth::OAuthError,
        >,
    ) -> ClientResult<()> {
        if !self.prompt_oauth_owner_matches(&key, owner) {
            return Ok(());
        }
        let Some(refresh) = self.credential_admission.oauth_refreshes.get_mut(&key) else {
            return Ok(());
        };
        refresh.transport_finished = true;
        let current = refresh.current.clone();
        for admission in &mut self.credential_admission.admissions {
            if admission.oauth_refresh.as_ref() == Some(&key)
                && let Some(observation) = admission.receipt_observation.as_mut()
            {
                observation.oauth_transport_finished();
            }
        }
        match result {
            Ok(tokens) => match merge_chatgpt_refresh(&current, tokens) {
                Ok(refreshed) => {
                    let contents = credential_codec::encode(
                        &credential_record::ChatGptOAuthCredential::from(refreshed.clone()),
                    )
                    .map_err(|_| {
                        ClientError::handler("could not encode refreshed OAuth credential")
                    })?;
                    self.start_prompt_oauth_rpc(
                        tau_proto::ExtensionDataRequestOp::CompareAndSwapFile {
                            path: key.path.clone(),
                            expected_generation: key.generation.clone(),
                            contents,
                        },
                        PromptOAuthRpc::CompareAndSwap { key, owner },
                    )?;
                }
                Err(_) => self.fail_prompt_oauth_refresh(&key, owner, None, None),
            },
            Err(error) => {
                self.fail_prompt_oauth_refresh(&key, owner, Some(&error), None);
            }
        }
        Ok(())
    }

    /// Applies one failed refresh to every exact-generation waiter.
    fn fail_prompt_oauth_refresh(
        &mut self,
        key: &PromptOAuthRefreshKey,
        owner: PromptOAuthRefreshOwner,
        oauth_error: Option<&tau_provider_codex::oauth::OAuthError>,
        request_id: Option<&str>,
    ) {
        if !self.prompt_oauth_owner_matches(key, owner) {
            return;
        }
        let Some(refresh) = self.credential_admission.oauth_refreshes.remove(key) else {
            return;
        };
        // Never authorize publication from fallback credentials after a
        // failed CAS, invalid rotation or unavailable authoritative reload.
        if oauth_error.is_none()
            || oauth_token_is_expired(refresh.current.expires_at_ms)
            || refresh.forced
        {
            self.configuration.exports.refresh_failed(key, request_id);
        }
        for admission in &mut self.credential_admission.admissions {
            if admission.oauth_refresh.as_ref() != Some(key) {
                continue;
            }
            let model = admission.kind.model();
            let provider = model.provider.clone();
            if let Some(BuiltinProviderProfile::Chatgpt(profile)) =
                admission.profiles.providers.get_mut(&provider)
            {
                let must_replace = admission.oauth_forced
                    || self
                        .oauth_refresh_rejections
                        .is_unauthorized(&provider, prompt_oauth_identity(model, profile));
                profile.auth = refresh.current.clone();
                if let Some(error) = oauth_error {
                    self.oauth_refresh_rejections.record_if_permanent(
                        &provider,
                        &profile.auth,
                        error,
                    );
                }
                if must_replace || oauth_token_is_expired(profile.auth.expires_at_ms) {
                    profile.auth.access_token.clear();
                }
            }
            admission.oauth_refresh = None;
            if let Some(observation) = admission.receipt_observation.as_mut() {
                observation.secret_finished(0);
                observation.oauth_failed();
            }
        }
    }

    /// Adopts an authoritative OAuth record for every exact-generation waiter.
    fn complete_prompt_oauth_refresh(
        &mut self,
        key: &PromptOAuthRefreshKey,
        owner: PromptOAuthRefreshOwner,
        authoritative: OpenAiAuth,
    ) {
        if !self.prompt_oauth_owner_matches(key, owner) {
            return;
        }
        self.credential_admission.oauth_refreshes.remove(key);
        for admission in &mut self.credential_admission.admissions {
            if admission.oauth_refresh.as_ref() != Some(key) {
                continue;
            }
            let model = admission.kind.model();
            let provider = model.provider.clone();
            let mut authoritative_valid = false;
            if let Some(BuiltinProviderProfile::Chatgpt(profile)) =
                admission.profiles.providers.get_mut(&provider)
            {
                let must_replace = admission.oauth_forced
                    || self
                        .oauth_refresh_rejections
                        .is_unauthorized(&provider, prompt_oauth_identity(model, profile));
                let valid =
                    validate_authoritative_rotation(&profile.auth, &authoritative, must_replace)
                        .is_ok();
                if valid {
                    authoritative_valid = true;
                    profile.auth = authoritative.clone();
                    self.oauth_refresh_rejections
                        .clear_refresh_rejection(&provider);
                } else {
                    profile.auth.access_token.clear();
                }
            }
            admission.oauth_refresh = None;
            if let Some(observation) = admission.receipt_observation.as_mut() {
                if authoritative_valid {
                    observation.oauth_refreshed();
                } else {
                    observation.oauth_failed();
                }
            }
        }
    }

    /// Starts one finite Secret RPC and remembers its refresh continuation.
    fn start_prompt_oauth_rpc(
        &mut self,
        op: tau_proto::ExtensionDataRequestOp,
        continuation: PromptOAuthRpc,
    ) -> ClientResult<()> {
        let (continuation_key, continuation_owner) = match &continuation {
            PromptOAuthRpc::CompareAndSwap { key, owner }
            | PromptOAuthRpc::Reload { key, owner, .. } => (key, *owner),
        };
        if !self.prompt_oauth_owner_matches(continuation_key, continuation_owner) {
            return Ok(());
        }
        for admission in &mut self.credential_admission.admissions {
            if admission.oauth_refresh.as_ref() == Some(continuation_key)
                && let Some(observation) = admission.receipt_observation.as_mut()
            {
                observation.oauth_transport_finished();
                observation.secret_started();
            }
        }
        if let Some(refresh) = self
            .credential_admission
            .oauth_refreshes
            .get_mut(continuation_key)
        {
            refresh.secret_in_flight = true;
        }
        let client = self
            .extension_data_client
            .as_ref()
            .expect("production prompt OAuth has an extension-data client");
        let request_id = client.start_request(tau_proto::ExtensionDataScope::Secret, op)?;
        self.arm_prompt_credential_timeout(request_id.clone());
        self.credential_admission
            .oauth_rpcs
            .insert(request_id, continuation);
        Ok(())
    }

    /// Invalidates an OAuth operation after its final prompt waiter disappears.
    fn prune_unreferenced_prompt_oauth(&mut self, key: &PromptOAuthRefreshKey) {
        if prompt_oauth_has_waiter(&self.credential_admission.admissions, key) {
            return;
        }
        self.credential_admission.oauth_refreshes.remove(key);
        let mut canceled = Vec::new();
        self.credential_admission
            .oauth_rpcs
            .retain(|request_id, continuation| {
                let continuation_key = match continuation {
                    PromptOAuthRpc::CompareAndSwap { key, .. }
                    | PromptOAuthRpc::Reload { key, .. } => key,
                };
                let retain = continuation_key != key;
                if !retain {
                    canceled.push(request_id.clone());
                }
                retain
            });
        if let Some(deadlines) = &self.credential_admission.deadlines {
            for request_id in canceled {
                deadlines.cancel(request_id);
            }
        }
    }

    /// Moves every ready head entry into normal prompt admission. A completed
    /// later Secret read remains behind an earlier unresolved prompt, so prompt
    /// eligibility and `ProviderPromptSubmitted` stay FIFO even when the
    /// harness replies out of order.
    fn drain_prompt_admissions(&mut self, handle: &ClientHandle) -> ClientResult<()> {
        self.expire_pending_cache_refreshes(Instant::now(), handle)?;
        loop {
            // Maintenance never owns the prompt FIFO head. Only the first real
            // prompt can become eligible; ready maintenance is independent.
            let mut saw_prompt = false;
            let index = self
                .credential_admission
                .admissions
                .iter()
                .position(|admission| {
                    let maintenance = matches!(
                        admission.kind,
                        PendingPromptAdmissionKind::CacheRefresh { .. }
                            | PendingPromptAdmissionKind::Forward(_)
                    );
                    let eligible = maintenance || !saw_prompt;
                    saw_prompt |= !maintenance;
                    eligible
                        && admission.observations.is_some()
                        && admission.oauth_refresh.is_none()
                        && admission.grok_refresh.is_none()
                });
            let Some(index) = index else { break };
            let mut admission = self
                .credential_admission
                .admissions
                .remove(index)
                .expect("ready admission is queued");
            self.cancel_admission_deadlines(&admission);
            if self.input_closed
                || admission
                    .kind
                    .agent_prompt_id()
                    .is_some_and(|id| self.cancellation.take_canceled(id))
            {
                if let Some(observation) = admission.receipt_observation.take() {
                    observation.finished_before_worker(ReceiptOutcome::Canceled);
                }
                self.finish_canceled_admission(&admission, handle)?;
                continue;
            }
            self.finish_prompt_admission(admission, handle)?;
        }
        Ok(())
    }

    /// Applies a credential-ready transition after it reaches the FIFO
    /// admission head.
    fn finish_prompt_admission(
        &mut self,
        mut admission: PendingPromptAdmission,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let provider = admission.kind.model().provider.clone();
        let observations = admission.observations.unwrap_or_default();
        let read_failure = match observations.get(&provider) {
            Some(CredentialObservation::TimedOut) => Some("provider credential read timed out"),
            Some(CredentialObservation::Io) => Some("provider credential read failed: I/O error"),
            _ => None,
        };
        let publication_current = read_failure.is_none()
            && !matches!(admission.kind, PendingPromptAdmissionKind::Forward(_))
            && self.publish_selected_models_if_changed(
                admission.observation_seq,
                &provider,
                &admission.profiles,
                observations.clone(),
                handle,
            )?;
        // A 401 can overtake a settled waiter in the same worker drain or
        // while the waiter is parked behind an earlier Secret read.
        if let Some(BuiltinProviderProfile::Chatgpt(profile)) =
            admission.profiles.providers.get_mut(&provider)
            && !profile.auth.access_token.trim().is_empty()
            && self.oauth_refresh_rejections.is_unauthorized(
                &provider,
                prompt_oauth_identity(admission.kind.model(), profile),
            )
        {
            profile.auth.access_token.clear();
        }
        match admission.kind {
            PendingPromptAdmissionKind::Forward(request) => {
                request.finish(&admission.profiles, &observations);
                Ok(())
            }
            PendingPromptAdmissionKind::Preparation(request) if let Some(detail) = read_failure => {
                // Fail this attempt without reconciling a fictitious profile
                // removal. Even the first preparation needs an epoch.
                self.provider_admission.observe_profile(&provider, false);
                self.queue_provider_preparation(
                    request,
                    PromptBackend::Unavailable {
                        reason: UnavailableReason::CredentialRead(detail),
                    },
                    admission.receipt_observation.take(),
                    handle,
                )
            }
            PendingPromptAdmissionKind::Preparation(request) => self.finish_provider_preparation(
                request,
                &mut admission.profiles,
                publication_current,
                admission.receipt_observation.take(),
                handle,
            ),
            PendingPromptAdmissionKind::CacheRefresh {
                refresh,
                model,
                deadline,
            } => self.start_admitted_cache_refresh(
                refresh,
                model,
                deadline,
                &mut admission.profiles,
                handle,
            ),
        }
    }

    fn handle_cancel_prompt(
        &mut self,
        cancel: tau_proto::UiCancelPrompt,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        self.cancel_all_prewarms();
        let Some(apid) = cancel.agent_prompt_id else {
            self.provider_admission.clear_unexecuted();
            self.cancellation.cancel_all();
            self.cancel_generation = self.cancel_generation.saturating_add(1);
            while let Some(mut admission) = self.credential_admission.admissions.pop_front() {
                if let (Some(deadlines), Some(request_id)) = (
                    &self.credential_admission.deadlines,
                    admission.request_id.as_ref(),
                ) {
                    deadlines.cancel(request_id.clone());
                }
                finish_receipt_canceled(&mut admission.receipt_observation);
                self.finish_canceled_admission(&admission, handle)?;
            }
            self.credential_admission.oauth_refreshes.clear();
            self.credential_admission.oauth_rpcs.clear();
            self.supersede_quota_reads(None);
            if let Some(deadlines) = &self.credential_admission.deadlines {
                deadlines.cancel_all();
            }
            return Ok(());
        };
        let mut retired = self.provider_admission.cancel(&apid);
        if let Some(index) = self
            .credential_admission
            .admissions
            .iter()
            .position(|admission| admission.kind.agent_prompt_id() == Some(&apid))
            && let Some(mut admission) = self.credential_admission.admissions.remove(index)
        {
            let oauth_refresh = admission.oauth_refresh.clone();
            if let (Some(deadlines), Some(request_id)) = (
                &self.credential_admission.deadlines,
                admission.request_id.as_ref(),
            ) {
                deadlines.cancel(request_id.clone());
            }
            retired = true;
            finish_receipt_canceled(&mut admission.receipt_observation);
            self.finish_canceled_admission(&admission, handle)?;
            if let Some(key) = oauth_refresh {
                self.prune_unreferenced_prompt_oauth(&key);
            }
        }
        // Workers need the wake and commit marker. An unmatched cancel may
        // precede Prepare, but retired admissions have no future consumer.
        if self.provider_admission.is_executing(&apid) || !retired {
            self.cancellation.cancel(apid);
        } else {
            self.cancellation.take_canceled(&apid);
        }
        Ok(())
    }

    /// Cancels every session-owned job during final daemon shutdown.
    fn handle_session_shutdown(&mut self, handle: &ClientHandle) -> ClientResult<()> {
        self.configuration.exports = Default::default();
        self.images.tools.cancel_all(handle)?;
        self.searches.cancel_all(handle)?;
        self.images.resolution.shutdown();
        self.handle_cancel_prompt(
            tau_proto::UiCancelPrompt {
                session_id: tau_proto::SessionId::parse("shutdown")
                    .expect("static session id must be valid"),
                target_agent_id: None,
                agent_prompt_id: None,
            },
            handle,
        )?;
        if let Err(error) = self.codex_runtime.invalidate_all_websockets() {
            tracing::debug!(
                target: LOG_TARGET,
                "failed to invalidate websocket pool after session shutdown: {error}",
            );
        }
        Ok(())
    }

    fn drain_worker_messages(&mut self, handle: &ClientHandle) -> ClientResult<()> {
        self.cancel_unobserved_grok_refreshes();
        let mut drain_observation = WorkerDrainObservation::enabled();
        loop {
            self.expire_pending_cache_refreshes(Instant::now(), handle)?;
            let received = self.worker_rx.try_recv();
            if let (Ok(message), Some(observation)) = (&received, &mut drain_observation) {
                observation.message(matches!(message, WorkerMessage::Output { .. }));
            }
            match received {
                Ok(WorkerMessage::Forward(request)) => {
                    if !self.input_closed {
                        self.start_provider_credential_read(PendingPromptAdmissionKind::Forward(
                            request,
                        ))?;
                    }
                }
                Ok(WorkerMessage::ImageResolveRpc(rpc)) => {
                    self.images.resolution.request(rpc, handle)
                }
                Ok(WorkerMessage::ChatGptPlanSecret(rpc)) => self.start_chatgpt_plan_secret(rpc),
                Ok(WorkerMessage::GrokSecretRequest(rpc)) => {
                    self.start_grok_secret_request(rpc);
                }
                Ok(WorkerMessage::GrokGenerationChanged {
                    key,
                    credential,
                    generation,
                }) => {
                    self.finish_grok_generation_changed(key, credential, generation);
                }
                Ok(WorkerMessage::GrokRefreshFinished {
                    key,
                    observed_generation,
                    authoritative_generation,
                    result,
                }) => {
                    self.finish_grok_refresh(
                        key,
                        observed_generation,
                        authoritative_generation,
                        result,
                    );
                }
                Ok(WorkerMessage::SearchFinished { call_id, result }) => {
                    self.searches.finish(call_id, result, handle)?
                }
                Ok(WorkerMessage::ImageGenerated { call_id, result }) => {
                    self.images.tools.generated(call_id, result, handle)?;
                }
                Ok(WorkerMessage::ImageTimedOut { call_id }) => {
                    self.images.tools.timeout(&call_id, handle)?;
                }
                Ok(WorkerMessage::PromptOAuthRefreshFinished { key, owner, result }) => {
                    self.handle_prompt_oauth_refresh_finished(key, owner, result)?;
                }
                Ok(WorkerMessage::PromptCredentialRpcTimedOut { request_id }) => {
                    if let Some((provider, _)) = self.take_quota_read(&request_id) {
                        self.retry_quota_read(provider);
                        continue;
                    }
                    if let Some(admission) = self
                        .credential_admission
                        .admissions
                        .iter()
                        .find(|a| a.request_id.as_deref() == Some(&request_id))
                    {
                        self.configuration
                            .exports
                            .read_failed(&admission.kind.model().provider, &request_id);
                    }
                    if let Some(PromptOAuthRpc::Reload { key, .. }) =
                        self.credential_admission.oauth_rpcs.get(&request_id)
                    {
                        self.configuration
                            .exports
                            .read_failed(&key.provider, &request_id);
                    }
                    if let Some((key, owner)) = apply_prompt_credential_timeout(
                        &request_id,
                        &mut self.credential_admission.oauth_rpcs,
                        &mut self.credential_admission.admissions,
                    ) {
                        self.fail_prompt_oauth_refresh(&key, owner, None, Some(&request_id));
                    }
                }
                Ok(WorkerMessage::Output {
                    output,
                    output_cost,
                    cancel_generation,
                    agent_prompt_id,
                }) => {
                    if let Some(observation) = output_cost {
                        observation.finish("dequeued");
                    }
                    self.commit_worker_output(output, cancel_generation, &agent_prompt_id, handle)?;
                }
                Ok(WorkerMessage::PromptDone) => {
                    self.active_prompts = self.active_prompts.saturating_sub(1);
                }
                Ok(WorkerMessage::CompactRouteUnavailable { identity }) => {
                    self.reconcile_unavailable_compact_route(identity, handle)?;
                }
                Ok(WorkerMessage::PrewarmDone {
                    key,
                    generation,
                    terminal,
                }) => {
                    self.prewarm_supervisor.complete(&key, generation);
                    if let Some((refresh_id, status)) = terminal {
                        send_cache_refresh_terminal(handle, refresh_id, status)?;
                    }
                }
                Ok(WorkerMessage::Retry {
                    mut job,
                    decision,
                    live_detail,
                    canonical_unauthorized,
                    terminal_backend,
                }) => {
                    self.reconcile_worker_failure(
                        &mut job,
                        &decision,
                        live_detail.as_ref().map(|detail| detail.as_str()),
                        canonical_unauthorized,
                        terminal_backend,
                        handle,
                    )?;
                }
                Ok(WorkerMessage::QuotaRolling {
                    model,
                    profile_identity,
                    observation,
                    observed_at_unix_ms,
                }) => {
                    if let Some(event) = self.quota.merge_rolling(
                        model,
                        profile_identity,
                        observation,
                        observed_at_unix_ms,
                    ) {
                        handle.send(quota_report_message(event))?;
                    }
                }
                Ok(WorkerMessage::QuotaFetchFinished {
                    provider,
                    profile_epoch,
                    fetch_start_sequence,
                    observed_at_unix_ms,
                    result,
                }) => {
                    self.reconcile_quota_fetch(
                        provider,
                        profile_epoch,
                        fetch_start_sequence,
                        observed_at_unix_ms,
                        result,
                        handle,
                    )?;
                }
                Ok(WorkerMessage::QuotaRefreshDue {
                    provider,
                    profile_epoch,
                    refresh_generation,
                }) => {
                    self.refresh_quota_if_current(
                        provider,
                        profile_epoch,
                        refresh_generation,
                        handle,
                    )?;
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return Ok(()),
            }
        }
    }

    /// Arbitrates cancellation before committing a measured worker frame and
    /// releasing admission for its accepted terminal.
    fn commit_worker_output(
        &mut self,
        output: tau_client::PeerOutput,
        cancel_generation: u64,
        agent_prompt_id: &tau_proto::AgentPromptId,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let validated = validate_worker_output_for_commit(
            output,
            cancel_generation,
            self.cancel_generation,
            self.input_closed,
            agent_prompt_id,
            &self.cancellation,
        )?;
        if let Some(output) = validated {
            let output = worker_report_sink::bound_provider_report(
                output,
                tau_client::MAX_OUTBOUND_FRAME_BYTES,
            )?;
            if let HarnessInputMessage::Emit(emit) = output.message()
                && matches!(
                    emit.event.as_ref(),
                    Event::ProviderResponseFinishedReported(_)
                )
            {
                self.provider_admission.finish(agent_prompt_id);
            }
            handle.send_prepared(output)?;
        }
        Ok(())
    }

    /// Reloads current profile ownership before publishing a native-compaction
    /// downgrade; duplicate observations do not republish, and stale ones
    /// retire.
    fn reconcile_unavailable_compact_route(
        &mut self,
        identity: InferenceProfileIdentity,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let mut profiles = self.load_all_profiles(handle)?;
        let observes_oauth_refresh = profiles
            .providers
            .values()
            .any(|profile| matches!(profile, BuiltinProviderProfile::Chatgpt(_)));
        for model in compact_identity_models(&profiles) {
            if let Some(
                PromptBackend::Responses(config) | PromptBackend::ForwardedChatgpt(config),
            ) = resolve_prompt_backend(
                &model,
                &mut profiles,
                &mut self.oauth_refresh_rejections,
                self.codex_runtime.network(),
                self.extension_data_client.as_ref(),
            ) {
                self.compact_profile_identities
                    .insert(model, config.inference_identity());
            }
        }
        if observes_oauth_refresh {
            // This reload can change unrelated providers as well as the failed
            // route.
            profiles = self.load_all_profiles(handle)?;
        }
        if compact_negative_identity_is_owned(identity, &self.compact_profile_identities) {
            let changed = self.unavailable_compact_identities.insert(identity);
            if !changed {
                return Ok(());
            }
            // Full hydration may have retained declarations for unreadable
            // siblings.
            let mut models = self
                .declared
                .models
                .clone()
                .unwrap_or_else(|| models_for_profiles(&profiles));
            apply_compact_route_downgrades(
                &mut models,
                &self.compact_profile_identities,
                &self.unavailable_compact_identities,
            );
            self.emit_model_declaration(models, handle)?;
        } else {
            self.codex_runtime.retire_compact_identity(identity);
        }
        Ok(())
    }

    /// Gives cancellation precedence over a finite worker failure while
    /// retaining the backend reached by the attempt for its terminal report.
    fn reconcile_worker_failure(
        &mut self,
        job: &mut PromptJob,
        decision: &RetryDecision,
        live_detail: Option<&str>,
        canonical_unauthorized: bool,
        terminal_backend: Option<ProviderBackend>,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        if terminal_backend.is_some() {
            job.observed_backend = terminal_backend;
        }
        if self.input_closed
            || job.cancel_generation != self.cancel_generation
            || self.cancellation.is_canceled(&job.agent_prompt_id)
        {
            self.cancellation.take_canceled(&job.agent_prompt_id);
            finish_receipt_canceled(&mut job.receipt_observation);
            self.finish_canceled_job(job, handle)?;
            return Ok(());
        }
        if canonical_unauthorized && let Some(identity) = job.profile_identity {
            self.oauth_refresh_rejections
                .record_unauthorized(job.prompt.model.provider.clone(), identity);
        }
        self.report_finite_failure(job, decision, live_detail, handle)
    }

    /// Publishes a full quota result and schedules its next refresh only while
    /// the captured profile epoch still owns the observation.
    fn reconcile_quota_fetch(
        &mut self,
        provider: ProviderName,
        profile_epoch: tau_proto::ProviderQuotaEpoch,
        fetch_start_sequence: tau_proto::ProviderQuotaSequence,
        observed_at_unix_ms: UnixMillis,
        result: Result<tau_provider_codex::FullQuotaSnapshot, tau_provider_codex::UsageFetchError>,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        match result {
            Ok(snapshot) => {
                let refresh_provider = provider.clone();
                let refresh_epoch = profile_epoch.clone();
                if let Some(event) = self.quota.finish_fetch(
                    provider,
                    profile_epoch,
                    fetch_start_sequence,
                    snapshot,
                    observed_at_unix_ms,
                ) {
                    handle.send(quota_report_message(event))?;
                    let delay = self.quota.refresh_delay(&refresh_provider);
                    self.schedule_quota_refresh(refresh_provider, refresh_epoch, delay);
                } else if self.quota.epoch_matches(&refresh_provider, &refresh_epoch) {
                    let delay = self.quota.failure_delay(&refresh_provider);
                    self.schedule_quota_refresh(refresh_provider, refresh_epoch, delay);
                }
            }
            Err(error) => {
                self.quota.fail_fetch(&provider, &profile_epoch);
                tracing::debug!(
                    target: LOG_TARGET,
                    provider = %provider,
                    "quota reconciliation unavailable: {error}"
                );
                if self.quota.epoch_matches(&provider, &profile_epoch) {
                    let delay = self.quota.failure_delay(&provider);
                    self.schedule_quota_refresh(provider, profile_epoch, delay);
                }
            }
        }
        Ok(())
    }

    fn prompt_worker_context(&self) -> PromptWorkerContext {
        PromptWorkerContext {
            worker_tx: self.worker_tx.clone(),
            worker_waker: self
                .worker_waker
                .as_ref()
                .expect("provider runtime worker waker is installed before dispatch")
                .clone(),
            worker_output_depth: self.diagnostics.output_queue.clone(),
            prompt_executor: self.prompt_executor.clone(),
            cancellation: self.cancellation.clone(),
            codex_runtime: self.codex_runtime.clone(),
            image_resolution: self.image_resolution_client(),
        }
    }

    /// Captures a worker endpoint using the runtime's existing response loop.
    fn image_resolution_client(&self) -> image_resolution::Client {
        self.images.resolution.client(
            self.worker_tx.clone(),
            self.worker_waker
                .as_ref()
                .expect("worker waker installed")
                .clone(),
        )
    }
}

/// Reports whether one exact-generation refresh still has a prompt owner.
fn prompt_oauth_has_waiter(
    admissions: &VecDeque<PendingPromptAdmission>,
    key: &PromptOAuthRefreshKey,
) -> bool {
    admissions
        .iter()
        .any(|admission| admission.oauth_refresh.as_ref() == Some(key))
}

/// Loads the selected profile at the due/manual transition rather than reusing
/// the generation captured by the previous attempt.
fn load_fresh_provider_profiles<F>(
    load_prompt_profiles: &mut F,
    codemode: &tau_config::settings::CodemodePolicy,
    provider: &ProviderName,
) -> BuiltinProviderProfiles
where
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles,
{
    let mut profiles = load_prompt_profiles(Some(provider));
    profiles.apply_codemode(codemode);
    profiles
}

/// Removes at most one provider from the startup quota snapshot. The reactive
/// loop regains control between calls, so newly arrived prompt input is drained
/// before the next provider's best-effort quota work.
fn take_next_initial_quota_profile(
    startup_profiles: &mut Option<BuiltinProviderProfiles>,
) -> Option<BuiltinProviderProfiles> {
    let profiles = startup_profiles.as_mut()?;
    let Some(provider) = profiles.providers.keys().next().cloned() else {
        *startup_profiles = None;
        return None;
    };
    let selected = profiles.selected(&provider);
    profiles.providers.remove(&provider);
    profiles.credentials.remove(&provider);
    profiles.missing_logins.remove(&provider);
    if profiles.providers.is_empty() {
        *startup_profiles = None;
    }
    Some(selected)
}

/// Invalidates one expired Secret correlation. OAuth continuations return their
/// shared key to the caller; initial/retry reads become timed out and
/// ready. Repeated or late notifications are no-ops.
fn apply_prompt_credential_timeout(
    request_id: &str,
    oauth_rpcs: &mut HashMap<String, PromptOAuthRpc>,
    admissions: &mut VecDeque<PendingPromptAdmission>,
) -> Option<(PromptOAuthRefreshKey, PromptOAuthRefreshOwner)> {
    if let Some(continuation) = oauth_rpcs.remove(request_id) {
        return Some(match continuation {
            PromptOAuthRpc::CompareAndSwap { key, owner }
            | PromptOAuthRpc::Reload { key, owner, .. } => (key, owner),
        });
    }
    if let Some(admission) = admissions.iter_mut().find(|admission| {
        admission.request_id.as_deref() == Some(request_id) && admission.observations.is_none()
    }) {
        if let Some(observation) = admission.receipt_observation.as_mut() {
            observation.secret_finished(0);
        }
        tracing::warn!(target: LOG_TARGET, "provider credential read timed out");
        admission.profiles = BuiltinProviderProfiles::default();
        admission.observations = Some(BTreeMap::from([(
            admission.kind.model().provider.clone(),
            CredentialObservation::TimedOut,
        )]));
        admission.request_id = None;
    }
    None
}

/// Both a successful CAS and a generation-mismatch loser must reload the
/// authoritative Secret record before any prompt adopts refreshed OAuth.
fn prompt_oauth_cas_requires_reload(result: &tau_proto::ExtensionDataResultPayload) -> bool {
    matches!(
        result,
        tau_proto::ExtensionDataResultPayload::Ok {
            value: tau_proto::ExtensionDataValue::CompareAndSwapFile,
        } | tau_proto::ExtensionDataResultPayload::Error {
            kind: tau_proto::ExtensionDataErrorKind::GenerationMismatch,
            ..
        }
    )
}

/// Drops stale compact evidence without restoring aliases that share an
/// identity.
fn reconcile_compact_state_after_credential_changes(
    previous: &BTreeMap<ProviderName, CredentialObservation>,
    current: &BTreeMap<ProviderName, CredentialObservation>,
    identities: &mut HashMap<ModelId, InferenceProfileIdentity>,
    unavailable: &mut HashSet<InferenceProfileIdentity>,
) -> Vec<InferenceProfileIdentity> {
    // Each changed provider may own several models on each mode. Retire a
    // generation once and only after its final unchanged alias disappears.
    let mut removed = HashSet::new();
    identities.retain(|model, identity| {
        let keep = previous.get(&model.provider) == current.get(&model.provider);
        if !keep {
            removed.insert(*identity);
        }
        keep
    });
    for retained in identities.values() {
        removed.remove(retained);
    }
    unavailable.retain(|identity| !removed.contains(identity));
    removed.into_iter().collect()
}

/// Returns whether a route-negative result still belongs to any current
/// provider alias sharing its inference identity.
fn compact_negative_identity_is_owned(
    identity: InferenceProfileIdentity,
    identities: &HashMap<ModelId, InferenceProfileIdentity>,
) -> bool {
    identities.values().any(|current| current == &identity)
}

/// Returns whether current local route or credential evidence replaces the last
/// declaration.
fn declaration_needs_publication(
    declared_models: Option<&Vec<ProviderModelInfo>>,
    declared_observations: Option<&BTreeMap<ProviderName, CredentialObservation>>,
    models: &[ProviderModelInfo],
    observations: &BTreeMap<ProviderName, CredentialObservation>,
) -> bool {
    declared_models.is_none_or(|declared| declared.as_slice() != models)
        || declared_observations != Some(observations)
}

/// Runs the authoritative post-resolution observation only for OAuth-backed
/// routes.
fn observe_oauth_resolution_with(
    observes_oauth_refresh: bool,
    rehydrate_and_publish: impl FnOnce() -> ClientResult<()>,
) -> ClientResult<()> {
    if observes_oauth_refresh {
        rehydrate_and_publish()?;
    }
    Ok(())
}

/// Reconciles one provider-wide generation without exporting private hashes.
fn reconcile_provider_generation(
    identities: &mut BTreeMap<ProviderName, Option<ProviderGeneration>>,
    provider: &ProviderName,
    identity: Option<ProviderGeneration>,
) -> bool {
    identities
        .insert(provider.clone(), identity)
        .is_some_and(|previous| previous != identity)
}

/// Revalidates queued worker output at the main-loop serialization boundary.
///
/// Targeted/global cancellation may race after transport output is enqueued.
/// Tentative output is dropped, while a queued successful terminal is replaced
/// with exactly one canceled terminal and consumes the targeted marker.
fn validate_worker_output_for_commit(
    output: tau_client::PeerOutput,
    dispatch_generation: u64,
    current_generation: u64,
    input_closed: bool,
    agent_prompt_id: &tau_proto::AgentPromptId,
    cancellation: &CancellationState,
) -> ClientResult<Option<tau_client::PeerOutput>> {
    let targeted = cancellation.is_canceled(agent_prompt_id);
    if dispatch_generation == current_generation && !input_closed && !targeted {
        return Ok(Some(output));
    }
    if is_intentional_partial_clear_for(output.message(), agent_prompt_id) {
        return Ok(Some(output));
    }
    let HarnessInputMessage::Emit(emit) = output.message() else {
        return Ok(None);
    };
    let Event::ProviderResponseFinishedReported(finished) = emit.event.as_ref() else {
        return Ok(None);
    };
    cancellation.take_canceled(agent_prompt_id);
    let mut canceled = simple_finished(
        finished.agent_prompt_id.clone(),
        finished.agent_id.clone(),
        finished.originator.clone(),
        "(cancelled by harness)",
    );
    canceled.backend = finished.backend.clone();
    canceled.usage = finished.usage.clone();
    canceled.dispatch_to_first_semantic_us = finished.dispatch_to_first_semantic_us;
    canceled.provider_attempt = finished.provider_attempt;
    let canceled = tau_client::PeerOutput::prepare(HarnessInputMessage::emit_transient(
        Event::ProviderResponseFinishedReported(canceled),
    ))?;
    if canceled.encoded_bytes() <= tau_client::MAX_OUTBOUND_FRAME_BYTES {
        return Ok(Some(canceled));
    }
    let mut message = canceled.into_message();
    let HarnessInputMessage::Emit(emit) = &mut message else {
        unreachable!()
    };
    let Event::ProviderResponseFinishedReported(report) = emit.event.as_mut() else {
        unreachable!()
    };
    report.backend = None;
    if let Some(usage) = &mut report.usage {
        usage.model = None;
    }
    Ok(Some(tau_client::PeerOutput::prepare(message)?))
}

fn is_intentional_partial_clear_for(
    message: &HarnessInputMessage,
    agent_prompt_id: &tau_proto::AgentPromptId,
) -> bool {
    matches!(
        message,
        HarnessInputMessage::Emit(emit)
            if matches!(
                emit.event.as_ref(),
                Event::ProviderResponseUpdatedReported(update)
                    if update.agent_prompt_id == *agent_prompt_id
                        && update.status.as_ref().is_some_and(|status| status.clear_response)
            )
    )
}

type PromptExecutor = Arc<dyn Fn(PromptExecution) + Send + Sync + 'static>;

/// Owned inputs for one finite prewarm worker attempt.
struct PrewarmExecution {
    /// Shared ChatGPT runtime and connection pool.
    runtime: Arc<CodexRuntime>,
    /// Shared verified image bytes and bounded Blob RPC.
    image_resolution: Option<image_resolution::Client>,
    /// Resolved immutable backend configuration.
    config: ResolvedConfig,
    /// Owned prefix request received from the harness.
    request: tau_proto::AgentPromptPrewarmRequested,
    /// Existing refresh identity, absent for ordinary prompt prewarm.
    refresh_id: Option<tau_proto::ProviderCacheRefreshId>,
    /// Whether this durable session permits provider request captures.
    debug_provider_requests: bool,
    /// Supervisor-owned cancellation source.
    abort: PrewarmAbort,
}

impl PrewarmExecution {
    /// Checks the original receipt budget at actual worker entry and
    /// completion. A delayed thread start never receives another
    /// execution-relative window.
    fn execute_refresh(
        mut self,
        executor: &PrewarmExecutor,
        deadline: Instant,
        now: impl Fn() -> Instant,
    ) -> tau_proto::ProviderCacheRefreshStatus {
        if deadline <= now() {
            return tau_proto::ProviderCacheRefreshStatus::DeadlineExceeded;
        }
        let status = if tau_provider_codex::TurnAbort::is_aborted(&mut self.abort) {
            tau_proto::ProviderCacheRefreshStatus::Cancelled
        } else {
            executor(self)
        };
        if deadline <= now() {
            tau_proto::ProviderCacheRefreshStatus::DeadlineExceeded
        } else {
            status
        }
    }
}

/// Injected finite prewarm attempt used by production and runtime tests.
type PrewarmExecutor =
    Arc<dyn Fn(PrewarmExecution) -> tau_proto::ProviderCacheRefreshStatus + Send + Sync + 'static>;

struct PromptJob {
    /// Sampler observation carried back on retry-safe failure.
    dispatch_to_first_semantic_us: Option<u64>,
    agent_prompt_id: tau_proto::AgentPromptId,
    debug_provider_requests: bool,
    prompt: tau_proto::AgentPromptCreated,
    backend: PromptBackend,
    /// Immutable account anchor for every automatic retry of this owned prompt.
    pinned_chatgpt_identity: Option<ChatGptRetryIdentity>,
    /// Native Grok account pin, never changed by a rotated bearer.
    pinned_grok_identity: Option<grok::RetryIdentity>,
    /// Inference profile identity used by the next finite attempt.
    profile_identity: Option<BackendProfileIdentity>,
    /// Harness-authoritative ordinal; no logical retry history is retained.
    attempt: tau_proto::ProviderAttempt,
    /// Backend reached by any finite attempt in this logical provider turn.
    observed_backend: Option<ProviderBackend>,
    /// Accounting from this finite attempt, never accumulated retry totals.
    terminal_accounting: Option<tau_provider_codex::ResponseAccounting>,
    ws_pool_delta: Option<tau_proto::WsPoolDelta>,
    /// Runtime global-cancel generation at logical prompt creation.
    cancel_generation: u64,
    /// Enabled-only content-free receipt observation.
    receipt_observation: Option<ReceiptObservation>,
}

/// A shared refresh spans modes, but a 401 rejects only the original
/// resolved backend. Recompute it at settlement for 401s arriving after join.
fn prompt_oauth_identity(model: &ModelId, profile: &ChatGptProfile) -> BackendProfileIdentity {
    backend_profile_identity(&chatgpt_prompt_backend(model, profile))
        .expect("Responses has an identity")
}

/// Keep 401 identity and dispatch on exactly the same resolved configuration.
fn chatgpt_prompt_backend(model: &ModelId, profile: &ChatGptProfile) -> PromptBackend {
    let config = tau_provider_codex::resolved_config_for_provider_model(
        &model.provider,
        &model.model,
        tau_provider_codex::ResolvedCredentials::new(
            profile.auth.access_token.clone(),
            profile.auth.account_id.clone(),
        ),
        profile.responses_mode(model),
    );
    PromptBackend::Responses(config)
}

/// One prompt held at the credential boundary before it is eligible for
/// `ProviderPromptSubmitted`.
///
/// The main loop owns this state.  In particular, a Secret reply only makes an
/// entry ready; [`ProviderRuntime::drain_prompt_admissions`] preserves FIFO
/// submission when replies arrive out of order.
struct PendingPromptAdmission {
    /// Issue order of the observation retained across FIFO waits.
    observation_seq: u64,
    /// Native Grok generation awaited by this admission.
    grok_refresh: Option<grok_runtime::Key>,
    /// The logical prompt transition that owns this credential read.
    kind: PendingPromptAdmissionKind,
    /// The selected credential-free profile plus any hydrated credential.
    profiles: BuiltinProviderProfiles,
    /// Correlation identifier returned by `ExtensionDataClient::start_request`,
    /// or `None` for an immediately ready keyless admission.
    request_id: Option<String>,
    /// Credential generation observations returned with the selected Secret
    /// read.
    observations: Option<BTreeMap<ProviderName, CredentialObservation>>,
    /// Exact OAuth refresh generation awaited before this admission is ready.
    oauth_refresh: Option<PromptOAuthRefreshKey>,
    /// Whether this admission is recovering one canonical unauthorized result.
    oauth_forced: bool,
    /// Enabled-only content-free receipt observation.
    receipt_observation: Option<ReceiptObservation>,
}

/// Prompt ownership returned after an asynchronous credential read.
enum PendingPromptAdmissionKind {
    /// A native publisher waiting for authenticated handshake material.
    Forward(forwarding::chatgpt::Request),
    /// Content-free preparation under harness-owned logical retry scheduling.
    Preparation(tau_proto::ProviderAttemptPreparation),
    /// Optional maintenance shares credential mechanics, never prompt FIFO.
    CacheRefresh {
        /// Original content and terminal correlation.
        refresh: tau_proto::AgentCacheRefreshRequested,
        /// Selected route, validated before starting credential work.
        model: ModelId,
        /// Receipt-relative lifetime, unchanged by credential completion.
        deadline: Instant,
    },
}

impl PendingPromptAdmissionKind {
    /// Returns the prompt identity protected by this admission.
    fn agent_prompt_id(&self) -> Option<&tau_proto::AgentPromptId> {
        match self {
            Self::CacheRefresh { .. } | Self::Forward(_) => None,
            Self::Preparation(request) => Some(&request.agent_prompt_id),
        }
    }

    /// Returns the selected route without manufacturing prompt authority.
    fn model(&self) -> &ModelId {
        match self {
            Self::Forward(request) => &request.model,
            Self::CacheRefresh { model, .. } => model,
            Self::Preparation(request) => &request.model,
        }
    }
}

/// One correlated RPC deadline retained by the credential timer actor.
#[derive(Eq, PartialEq)]
struct PromptCredentialDeadline {
    /// Absolute monotonic deadline.
    due: Instant,
    /// Stable tie-breaker for requests armed at the same instant.
    sequence: u64,
    /// Extension-data correlation invalidated at the deadline.
    request_id: String,
}

impl Ord for PromptCredentialDeadline {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .due
            .cmp(&self.due)
            .then_with(|| other.sequence.cmp(&self.sequence))
    }
}

impl PartialOrd for PromptCredentialDeadline {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Bounded commands accepted by the prompt credential deadline actor.
enum PromptCredentialDeadlineCommand {
    /// Arms one already-issued extension-data request.
    Schedule {
        /// Correlation invalidated when `due` is reached.
        request_id: String,
        /// Absolute monotonic deadline.
        due: Instant,
    },
    /// Invalidates one deadline after a reply or prompt cancellation.
    Cancel(String),
    /// Invalidates every outstanding deadline during session/process shutdown.
    CancelAll,
}

/// Pure min-heap state for prompt credential deadlines.
#[derive(Default)]
struct PromptCredentialDeadlineQueue {
    /// Deadlines ordered earliest first.
    deadlines: BinaryHeap<PromptCredentialDeadline>,
    /// Requests that still own a live deadline.
    active: HashSet<String>,
    /// Stable deadline tie-breaker.
    sequence: u64,
}

impl PromptCredentialDeadlineQueue {
    /// Applies one scheduler command.
    fn apply(&mut self, command: PromptCredentialDeadlineCommand) {
        match command {
            PromptCredentialDeadlineCommand::Schedule { request_id, due } => {
                self.active.insert(request_id.clone());
                self.deadlines.push(PromptCredentialDeadline {
                    due,
                    sequence: self.sequence,
                    request_id,
                });
                self.sequence = self.sequence.wrapping_add(1);
            }
            PromptCredentialDeadlineCommand::Cancel(request_id) => {
                self.active.remove(&request_id);
            }
            PromptCredentialDeadlineCommand::CancelAll => self.active.clear(),
        }
        self.discard_invalid();
    }

    /// Returns all live request ids due at `now`.
    fn pop_due(&mut self, now: Instant) -> Vec<String> {
        self.discard_invalid();
        let mut due = Vec::new();
        while self
            .deadlines
            .peek()
            .is_some_and(|deadline| deadline.due <= now)
        {
            let deadline = self
                .deadlines
                .pop()
                .expect("peeked credential deadline remains present");
            if self.active.remove(&deadline.request_id) {
                due.push(deadline.request_id);
            }
            self.discard_invalid();
        }
        due
    }

    /// Returns the earliest still-live deadline.
    fn next_due(&mut self) -> Option<Instant> {
        self.discard_invalid();
        self.deadlines.peek().map(|deadline| deadline.due)
    }

    /// Removes lazily canceled entries from the heap head.
    fn discard_invalid(&mut self) {
        while self
            .deadlines
            .peek()
            .is_some_and(|deadline| !self.active.contains(&deadline.request_id))
        {
            self.deadlines.pop();
        }
    }
}

/// Owned bounded actor that replaces one sleeping thread per credential RPC.
struct PromptCredentialDeadlineScheduler {
    /// Last command sender; dropping it disconnects the actor.
    commands: Option<SyncSender<PromptCredentialDeadlineCommand>>,
    /// Joinable actor thread.
    actor: Option<thread::JoinHandle<()>>,
}

impl PromptCredentialDeadlineScheduler {
    /// Starts the one process-local credential deadline actor.
    fn start(worker_tx: Sender<WorkerMessage>, worker_waker: ManualRuntimeWaker) -> Self {
        let (commands, receiver) = mpsc::sync_channel(PROMPT_CREDENTIAL_DEADLINE_MAILBOX_CAPACITY);
        let actor = thread::spawn(move || {
            run_prompt_credential_deadline_scheduler(receiver, worker_tx, worker_waker);
        });
        Self {
            commands: Some(commands),
            actor: Some(actor),
        }
    }

    /// Arms one request's absolute deadline.
    fn schedule(&self, request_id: String, due: Instant) {
        let _ = self
            .commands
            .as_ref()
            .expect("live deadline scheduler owns its command sender")
            .send(PromptCredentialDeadlineCommand::Schedule { request_id, due });
    }

    /// Lazily invalidates one request deadline.
    fn cancel(&self, request_id: String) {
        let _ = self
            .commands
            .as_ref()
            .expect("live deadline scheduler owns its command sender")
            .send(PromptCredentialDeadlineCommand::Cancel(request_id));
    }

    /// Invalidates all request deadlines.
    fn cancel_all(&self) {
        let _ = self
            .commands
            .as_ref()
            .expect("live deadline scheduler owns its command sender")
            .send(PromptCredentialDeadlineCommand::CancelAll);
    }
}

impl Drop for PromptCredentialDeadlineScheduler {
    fn drop(&mut self) {
        self.commands.take();
        if let Some(actor) = self.actor.take() {
            let _ = actor.join();
        }
    }
}

/// Runs the prompt credential min-heap and emits only live expired ids.
fn run_prompt_credential_deadline_scheduler(
    commands: Receiver<PromptCredentialDeadlineCommand>,
    worker_tx: Sender<WorkerMessage>,
    worker_waker: ManualRuntimeWaker,
) {
    let mut queue = PromptCredentialDeadlineQueue::default();
    loop {
        let command = match queue.next_due() {
            Some(due) => commands.recv_timeout(
                due.checked_duration_since(Instant::now())
                    .unwrap_or(Duration::ZERO),
            ),
            None => commands
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match command {
            Ok(command) => queue.apply(command),
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                for request_id in queue.pop_due(Instant::now()) {
                    if send_worker_message(
                        &worker_tx,
                        &worker_waker,
                        WorkerMessage::PromptCredentialRpcTimedOut { request_id },
                    )
                    .is_err()
                    {
                        return;
                    }
                }
            }
        }
    }
}

/// Distinguish a transient local RPC failure from rejected credentials.
#[derive(Clone)]
enum UnavailableReason {
    CredentialRead(&'static str),
    LoginRequired(ProviderName),
    Unknown,
}

#[derive(Clone)]
enum PromptBackend {
    /// Public ChatGPT plan provider with a separately selected registration.
    ChatGptPlan {
        /// Profile and admitted account identity.
        profile: Arc<chatgpt_plan::ChatGptPlanProfile>,
        /// Exact selected model from the account-catalog snapshot.
        model_index: usize,
    },
    /// Native OAuth credentials and fixed-origin Grok request policy.
    Grok {
        /// Immutable profile hydrated through Secret storage for this attempt.
        profile: Arc<GrokProfile>,
        /// Exact selected model or alias in the startup snapshot.
        model_index: usize,
    },
    /// Mutable provider profile/model state was unavailable at this attempt.
    Unavailable {
        /// Evidence available at the credential boundary.
        reason: UnavailableReason,
    },
    Responses(ResolvedConfig),
    /// Native Responses without account or quota ownership.
    ForwardedChatgpt(ResolvedConfig),
    ChatCompletions {
        /// One shared immutable route snapshot, including its model catalog.
        provider: Arc<ChatCompletionsProvider>,
        /// Stable position of the selected model in the route snapshot.
        model_index: usize,
    },
    /// Generic public Responses API request using profile-selected SSE or
    /// WebSocket.
    PublicResponses {
        /// One shared immutable route snapshot, including its model catalog.
        provider: Arc<ResponsesProvider>,
        /// Stable position of the selected model in the route snapshot.
        model_index: usize,
    },
}

struct PromptExecution {
    job: PromptJob,
    output_tx: Sender<WorkerMessage>,
    output_waker: ManualRuntimeWaker,
    /// Shared typed-output queue depth for private observations.
    worker_output_depth: Option<Arc<WorkerQueueState>>,
    cancellation: Arc<CancellationState>,
    codex_runtime: Arc<CodexRuntime>,
    /// Shared verified image bytes and bounded Blob RPC.
    image_resolution: image_resolution::Client,
}

struct PromptWorkerContext {
    worker_tx: Sender<WorkerMessage>,
    worker_waker: ManualRuntimeWaker,
    /// Shared typed-output queue depth for private observations.
    worker_output_depth: Option<Arc<WorkerQueueState>>,
    prompt_executor: PromptExecutor,
    cancellation: Arc<CancellationState>,
    codex_runtime: Arc<CodexRuntime>,
    /// Shared verified image bytes and bounded Blob RPC.
    image_resolution: image_resolution::Client,
}

impl PromptExecution {
    fn frame_writer(&self) -> WorkerReportSink {
        WorkerReportSink {
            dispatch_to_first_semantic_us: None,
            tx: self.output_tx.clone(),
            waker: self.output_waker.clone(),
            worker_output_depth: self.worker_output_depth.clone(),
            cancel_generation: self.job.cancel_generation,
            agent_prompt_id: self.job.agent_prompt_id.clone(),
            attempt: self.job.attempt,
        }
    }
}

enum WorkerMessage {
    /// Native publisher requests a fresh credential decision.
    Forward(forwarding::chatgpt::Request),
    /// Prompt or prewarm worker requesting one bounded Blob operation.
    ImageResolveRpc(image_resolution::Rpc),
    /// Public ChatGPT worker requesting an exact Secret operation.
    ChatGptPlanSecret(chatgpt_plan::runtime::Rpc),
    /// Worker observed a different same-account generation before exchange.
    GrokGenerationChanged {
        /// Original exact process-local owner.
        key: grok_runtime::Key,
        /// Validated authoritative replacement, never logged.
        credential: GrokCredential,
        /// Hash of the exact authoritative bytes.
        generation: blake3::Hash,
    },
    /// Existing Secret operation dispatched by the main loop, never a worker.
    GrokSecretRequest(grok_runtime::Rpc),
    /// Retained native worker completed validation and publication.
    GrokRefreshFinished {
        /// Exact process-local generation owner.
        key: grok_runtime::Key,
        /// Exact worker read used for exchange, distinct from
        /// admission/readback.
        observed_generation: Option<String>,
        /// Exact final readback bytes, never substituted for the exchanged
        /// hash.
        authoritative_generation: Option<blake3::Hash>,
        /// Closed outcome; successful credential is never logged.
        result:
            Result<tau_provider_grok::credential::Credential, tau_provider_grok::credential::Error>,
    },
    /// Finite overall availability/generation/publication deadline.
    ImageTimedOut { call_id: tau_proto::ToolCallId },
    /// One finite provider search, with no automatic retry.
    SearchFinished {
        call_id: tau_proto::ToolCallId,
        result: Result<String, &'static str>,
    },
    /// Private original bytes, never serialized into event output.
    ImageGenerated {
        call_id: tau_proto::ToolCallId,
        result: Result<Vec<u8>, tau_provider_codex::image_generation::GenerationError>,
    },
    /// OAuth network result for one exact prompt credential generation.
    PromptOAuthRefreshFinished {
        /// Refresh generation shared by its current waiters.
        key: PromptOAuthRefreshKey,
        /// Process-local owner of the keyed flight.
        owner: PromptOAuthRefreshOwner,
        /// Provider-typed OAuth result, kept inside the provider process.
        result: Result<
            tau_provider_codex::oauth::OAuthTokenRefresh,
            tau_provider_codex::oauth::OAuthError,
        >,
    },
    /// One correlated prompt credential RPC exceeded its finite deadline.
    PromptCredentialRpcTimedOut {
        /// Request correlation to invalidate.
        request_id: String,
    },
    /// One measured typed provider frame awaiting main-loop arbitration and
    /// client-writer serialization.
    Output {
        output: tau_client::PeerOutput,
        /// Enabled-only process-local queue observation.
        output_cost: Option<WorkerOutputObservation>,
        cancel_generation: u64,
        agent_prompt_id: tau_proto::AgentPromptId,
    },
    /// Marker that one prompt worker finished and freed a concurrency slot.
    PromptDone,
    /// A canonical unsupported code disabled native compaction for this
    /// generation.
    CompactRouteUnavailable {
        /// Exact resolved profile generation that observed the rejection.
        identity: InferenceProfileIdentity,
    },
    /// Exact supervised prewarm worker completion.
    PrewarmDone {
        /// Cache owner whose work finished.
        key: PrewarmKey,
        /// Generation captured when the main loop admitted the work.
        generation: u64,
        /// Scheduler terminal emitted only for lifecycle-aware refreshes.
        terminal: Option<(
            tau_proto::ProviderCacheRefreshId,
            tau_proto::ProviderCacheRefreshStatus,
        )>,
    },
    /// Retryable attempt outcome returned with the still-pending logical
    /// prompt.
    Retry {
        /// Finite job transferred only long enough to publish its outcome.
        job: Box<PromptJob>,
        /// Failure category and trusted lower-bound hint; no scheduling policy.
        decision: RetryDecision,
        /// Bounded, redacted provider detail for ordinary live status only.
        live_detail: Option<LiveRetryDetail>,
        /// Whether an exact canonical 401 authorizes forced credential
        /// recovery.
        canonical_unauthorized: bool,
        /// Backend reached by the failed attempt, retained if finite retry
        /// policy synthesizes a terminal.
        terminal_backend: Option<ProviderBackend>,
    },
    /// Sparse quota observation from a supported prompt transport.
    QuotaRolling {
        /// Exact model whose in-band route established applicability.
        model: ModelId,
        /// Secret-free hash of the profile used by this prompt.
        profile_identity: QuotaProfileIdentity,
        /// Provider-normalized sparse rolling observation.
        observation: tau_provider_codex::RollingQuotaObservation,
        /// Original wall-clock observation time.
        observed_at_unix_ms: UnixMillis,
    },
    /// Result of one coalesced full account-usage fetch.
    QuotaFetchFinished {
        /// Provider profile fetched.
        provider: ProviderName,
        /// Epoch captured before starting I/O.
        profile_epoch: tau_proto::ProviderQuotaEpoch,
        /// State sequence captured before starting I/O.
        fetch_start_sequence: tau_proto::ProviderQuotaSequence,
        /// Wall-clock completion time sampled by the acquisition worker.
        observed_at_unix_ms: UnixMillis,
        /// Sanitized full-fetch result.
        result: Result<tau_provider_codex::FullQuotaSnapshot, tau_provider_codex::UsageFetchError>,
    },
    /// Coarse full-refresh wake for a still-current profile epoch.
    QuotaRefreshDue {
        /// Provider profile to refresh.
        provider: ProviderName,
        /// Epoch that scheduled this wake.
        profile_epoch: tau_proto::ProviderQuotaEpoch,
        /// Coalescing generation; only the latest deadline may act.
        refresh_generation: u64,
    },
}

/// Direct typed report destination for provider main-loop helpers.
struct HandleReportSink<'a> {
    /// Client handle that owns admission, ordering, and wire publication.
    handle: &'a ClientHandle,
}

impl ProviderReportSink for HandleReportSink<'_> {
    fn send_report(&mut self, message: HarnessInputMessage) -> ClientResult<()> {
        self.handle.send(message)?;
        Ok(())
    }
}

fn handle_report_sink(handle: &ClientHandle) -> HandleReportSink<'_> {
    HandleReportSink { handle }
}

#[derive(Default)]
struct CancellationState {
    inner: Mutex<CancellationInner>,
    changed: Condvar,
}

#[derive(Default)]
struct CancellationInner {
    canceled_apids: HashSet<tau_proto::AgentPromptId>,
    abort_wakers: HashMap<tau_proto::AgentPromptId, Vec<AbortWakerEntry>>,
    next_abort_waker_id: u64,
    retry_cancel_generation: u64,
    shutdown: bool,
}

#[derive(Clone)]
struct AbortWakerEntry {
    id: u64,
    waker: Arc<dyn Fn() + Send + Sync + 'static>,
}

impl CancellationState {
    fn cancel(&self, apid: tau_proto::AgentPromptId) {
        let wakers = if let Ok(mut inner) = self.inner.lock() {
            inner.canceled_apids.insert(apid.clone());
            inner.abort_wakers.get(&apid).cloned().unwrap_or_default()
        } else {
            Vec::new()
        };
        for waker in wakers {
            (waker.waker)();
        }
        self.changed.notify_all();
    }

    /// Advances broadcast cancellation and wakes every currently registered
    /// backend.
    ///
    /// Registration compares its captured generation under this same mutex, so
    /// either this snapshot contains a waker or a later registration invokes it
    /// immediately. Callbacks run after unlocking to permit safe reentrancy.
    fn cancel_all(&self) {
        let wakers = if let Ok(mut inner) = self.inner.lock() {
            inner.retry_cancel_generation = inner.retry_cancel_generation.saturating_add(1);
            inner
                .abort_wakers
                .values()
                .flat_map(|entries| entries.iter().cloned())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        for waker in wakers {
            (waker.waker)();
        }
        self.changed.notify_all();
    }

    fn shutdown(&self) {
        let wakers = if let Ok(mut inner) = self.inner.lock() {
            inner.shutdown = true;
            inner
                .abort_wakers
                .values()
                .flat_map(|entries| entries.iter().cloned())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        for waker in wakers {
            (waker.waker)();
        }
        self.changed.notify_all();
    }

    fn take_canceled(&self, apid: &tau_proto::AgentPromptId) -> bool {
        self.inner
            .lock()
            .map(|mut inner| inner.canceled_apids.remove(apid) || inner.shutdown)
            .unwrap_or(true)
    }

    fn is_canceled(&self, apid: &tau_proto::AgentPromptId) -> bool {
        self.inner
            .lock()
            .map(|inner| inner.shutdown || inner.canceled_apids.contains(apid))
            .unwrap_or(true)
    }

    fn retry_generation(&self) -> u64 {
        self.inner
            .lock()
            .map(|inner| inner.retry_cancel_generation)
            .unwrap_or(u64::MAX)
    }

    fn register_abort_waker(
        self: &Arc<Self>,
        current_apid: &tau_proto::AgentPromptId,
        cancel_generation: u64,
        waker: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> CancellationAbortWaker {
        let (id, call_now) = if let Ok(mut inner) = self.inner.lock() {
            let id = inner.next_abort_waker_id;
            inner.next_abort_waker_id = inner.next_abort_waker_id.saturating_add(1);
            let call_now = inner.shutdown
                || inner.retry_cancel_generation != cancel_generation
                || inner.canceled_apids.iter().any(|apid| apid == current_apid);
            inner
                .abort_wakers
                .entry(current_apid.clone())
                .or_default()
                .push(AbortWakerEntry {
                    id,
                    waker: Arc::clone(&waker),
                });
            (id, call_now)
        } else {
            (0, true)
        };
        if call_now {
            waker();
        }
        CancellationAbortWaker {
            cancellation: Arc::clone(self),
            apid: current_apid.clone(),
            id,
        }
    }

    fn unregister_abort_waker(&self, apid: &tau_proto::AgentPromptId, id: u64) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if let Some(entries) = inner.abort_wakers.get_mut(apid) {
            entries.retain(|entry| entry.id != id);
            if entries.is_empty() {
                inner.abort_wakers.remove(apid);
            }
        }
    }
}

struct CancellationAbortWaker {
    cancellation: Arc<CancellationState>,
    apid: tau_proto::AgentPromptId,
    id: u64,
}

impl Drop for CancellationAbortWaker {
    fn drop(&mut self) {
        self.cancellation
            .unregister_abort_waker(&self.apid, self.id);
    }
}

impl TurnAbortWaker for CancellationAbortWaker {}

fn prompt_concurrency_limit() -> usize {
    parse_prompt_concurrency(std::env::var(PROMPT_CONCURRENCY_ENV).ok().as_deref())
}

fn parse_prompt_concurrency(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.parse::<usize>().ok())
        .filter(|&value| 0 < value)
        .unwrap_or(DEFAULT_PROMPT_CONCURRENCY)
}

fn debug_provider_requests_for(
    session_id: &tau_proto::SessionId,
    session_debug_allowed: &BTreeMap<tau_proto::SessionId, bool>,
) -> bool {
    session_debug_allowed
        .get(session_id)
        .copied()
        .unwrap_or(false)
}

fn production_prompt_executor() -> PromptExecutor {
    Arc::new(|mut execution| {
        let agent_prompt_id = execution.job.agent_prompt_id.clone();
        let model = execution.job.prompt.model.clone();
        let profile_identity = match &execution.job.backend {
            PromptBackend::Responses(config) => Some(quota_profile_identity(config)),
            _ => None,
        };
        let quota_tx = execution.output_tx.clone();
        let quota_waker = execution.output_waker.clone();
        let mut last_quota = None;
        let mut on_quota = |observation: &tau_provider_codex::RollingQuotaObservation| {
            if last_quota.as_ref() == Some(observation) {
                return;
            }
            last_quota = Some(observation.clone());
            let Some(profile_identity) = profile_identity else {
                return;
            };
            let _ = send_worker_message(
                &quota_tx,
                &quota_waker,
                WorkerMessage::QuotaRolling {
                    model: model.clone(),
                    profile_identity,
                    observation: observation.clone(),
                    observed_at_unix_ms: UnixMillis::new(now_ms()),
                },
            );
        };
        let result = {
            let mut writer = execution.frame_writer();
            let mut retry_ctx = SharedRetryContext {
                cancellation: execution.cancellation.clone(),
                current_apid: agent_prompt_id.clone(),
                cancel_generation: execution.job.cancel_generation,
            };
            let prompt_context = ChatGptPromptExecutionContext {
                image_resolution: Some(&execution.image_resolution),
                debug_provider_requests: execution.job.debug_provider_requests,
                runtime: &execution.codex_runtime,
                prior_backend: execution.job.observed_backend.as_ref(),
                logical_attempt: tau_provider_codex::LogicalAttempt::new(u64::from(
                    execution.job.attempt.get(),
                )),
                compact_route_unavailable: &|identity| {
                    let _ = send_worker_message(
                        &execution.output_tx,
                        &execution.output_waker,
                        WorkerMessage::CompactRouteUnavailable { identity },
                    );
                },
            };
            let result = handle_prompt_backend(
                &agent_prompt_id,
                &execution.job.backend,
                &execution.job.prompt,
                &mut writer,
                &mut retry_ctx,
                prompt_context,
                &mut on_quota,
            );
            execution.job.dispatch_to_first_semantic_us = writer.dispatch_to_first_semantic_us;
            result
        };
        match result {
            Ok(Some(retry)) => {
                execution.job.terminal_accounting = retry.terminal_accounting;
                execution.job.ws_pool_delta = retry.ws_pool_delta;
                let _ = send_worker_message(
                    &execution.output_tx,
                    &execution.output_waker,
                    WorkerMessage::Retry {
                        job: Box::new(execution.job),
                        decision: retry.decision,
                        live_detail: retry.live_detail,
                        canonical_unauthorized: retry.canonical_unauthorized,
                        terminal_backend: retry.terminal_backend,
                    },
                );
            }
            Ok(None) => {}
            Err(_error) => {
                tracing::warn!(
                    target: LOG_TARGET,
                    "prompt worker failed to emit provider response"
                );
            }
        }
    })
}

fn production_prewarm_executor() -> PrewarmExecutor {
    Arc::new(|mut execution| {
        handle_resolved_prewarm(
            &execution.request,
            &execution.config,
            &execution.runtime,
            execution.refresh_id.as_ref(),
            execution.debug_provider_requests,
            &mut execution.abort,
            execution.image_resolution.as_ref(),
        )
    })
}

fn start_prompt_job(mut job: PromptJob, active_prompts: &mut usize, context: &PromptWorkerContext) {
    *active_prompts += 1;
    if let Some(observation) = job.receipt_observation.as_mut() {
        observation.spawning();
    }
    let mut execution = PromptExecution {
        job,
        output_tx: context.worker_tx.clone(),
        output_waker: context.worker_waker.clone(),
        worker_output_depth: context.worker_output_depth.clone(),
        cancellation: context.cancellation.clone(),
        codex_runtime: context.codex_runtime.clone(),
        image_resolution: context.image_resolution.clone(),
    };
    let executor = context.prompt_executor.clone();
    let done_tx = context.worker_tx.clone();
    let done_waker = context.worker_waker.clone();
    let dispatcher = tracing::dispatcher::get_default(Clone::clone);
    thread::spawn(move || {
        tracing::dispatcher::with_default(&dispatcher, || {
            if let Some(observation) = execution.job.receipt_observation.take() {
                observation.worker_started();
            }
            executor(execution);
            let _ = send_worker_message(&done_tx, &done_waker, WorkerMessage::PromptDone);
        });
    });
}

/// Closes and removes one enabled-only observation on a canceled ownership
/// path.
fn finish_receipt_canceled(observation: &mut Option<ReceiptObservation>) {
    if let Some(observation) = observation.take() {
        observation.finished_before_worker(ReceiptOutcome::Canceled);
    }
}

fn send_worker_message(
    tx: &Sender<WorkerMessage>,
    waker: &ManualRuntimeWaker,
    message: WorkerMessage,
) -> Result<(), ()> {
    // Helper-based worker messages preserve the same enqueue-before-wake order
    // as `WorkerReportSink`, so the main loop may block only after checking the
    // corresponding channel.
    tx.send(message).map_err(|_| ())?;
    waker.wake();
    Ok(())
}

/// Consume one provider work envelope and discard its transport-only tool
/// reuse reference without cloning the owned prompt payload.
fn materialize_prompt(mut prompt: tau_proto::AgentPromptCreated) -> tau_proto::AgentPromptCreated {
    prompt.tools_ref = None;
    prompt
}

fn trace_provider_prompt(
    prompt: &tau_proto::AgentPromptCreated,
    agent_prompt_id: &tau_proto::AgentPromptId,
) {
    if !tracing::enabled!(target: LOG_TARGET, tracing::Level::TRACE) {
        return;
    }
    let context_items: usize = prompt
        .context
        .blocks
        .iter()
        .map(|block| match block {
            tau_proto::ContextBlock::UserInput(block) => block.items.len(),
            tau_proto::ContextBlock::AssistantResponse(block) => block.output_items.len(),
            tau_proto::ContextBlock::ToolResults(block) => block.items.len(),
        })
        .sum();
    tracing::trace!(
        target: LOG_TARGET,
        agent_prompt_id = %agent_prompt_id,
        system_prompt_present = !prompt.system_prompt.is_empty(),
        context_blocks = prompt.context.blocks.len(),
        context_items,
        tools = prompt.tools.len(),
        tools_ref_present = prompt.tools_ref.is_some(),
        "provider prompt received; content omitted"
    );
}

fn write_prompt_submitted<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    originator: &tau_proto::PromptOriginator,
    writer: &mut S,
) -> Result<(), Box<dyn Error>> {
    writer.send_report(HarnessInputMessage::emit_transient(
        Event::ProviderPromptSubmittedReported(ProviderPromptSubmitted {
            agent_prompt_id: agent_prompt_id.clone(),
            originator: originator.clone(),
        }),
    ))?;
    Ok(())
}

fn finish_canceled<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    writer: &mut S,
) -> Result<(), Box<dyn Error>> {
    tracing::debug!(
        target: LOG_TARGET,
        agent_prompt_id = %agent_prompt_id,
        "skipping provider request — already canceled by harness",
    );
    writer.send_report(HarnessInputMessage::emit_transient(
        Event::ProviderResponseFinishedReported(simple_finished(
            agent_prompt_id.clone(),
            prompt.agent_id.clone(),
            prompt.originator.clone(),
            "(cancelled by harness)",
        )),
    ))?;
    Ok(())
}

fn simple_finished(
    agent_prompt_id: tau_proto::AgentPromptId,
    agent_id: tau_proto::AgentId,
    originator: tau_proto::PromptOriginator,
    text: impl Into<String>,
) -> ProviderResponseFinishedReport {
    ProviderResponseFinishedReport {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id,
        agent_id,
        output_items: Vec::new(),
        stop_reason: ProviderStopReason::Error,
        error: Some(text.into()),
        failure_kind: None,
        context_limit_telemetry: None,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        originator,
        usage: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: None,
        provider_attempt: Default::default(),
        provider_response_id: None,
        ws_pool_delta: None,
    }
}

fn stop_reason_from_output_items(output_items: &[ContextItem]) -> ProviderStopReason {
    if output_items
        .iter()
        .any(|item| matches!(item, ContextItem::ToolCall(_)))
    {
        ProviderStopReason::ToolCalls
    } else {
        ProviderStopReason::EndTurn
    }
}

struct SharedRetryContext {
    cancellation: Arc<CancellationState>,
    current_apid: tau_proto::AgentPromptId,
    cancel_generation: u64,
}

impl TurnAbort for SharedRetryContext {
    fn is_aborted(&mut self) -> bool {
        self.cancellation.retry_generation() != self.cancel_generation
            || self.cancellation.is_canceled(&self.current_apid)
    }

    fn register_waker(
        &mut self,
        waker: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Box<dyn TurnAbortWaker> {
        Box::new(self.cancellation.register_abort_waker(
            &self.current_apid,
            self.cancel_generation,
            waker,
        ))
    }
}

fn resolve_prompt_backend(
    model: &ModelId,
    profiles: &mut BuiltinProviderProfiles,
    refresh_rejections: &mut OAuthRefreshRejectionCache,
    network: &tau_provider::OutboundNetworkPolicy,
    extension_data_client: Option<&ExtensionDataClient>,
) -> Option<PromptBackend> {
    if matches!(
        profiles.providers.get(&model.provider),
        Some(BuiltinProviderProfile::Chatgpt(_))
    ) {
        resolve_responses_backend(
            model,
            profiles,
            refresh_rejections,
            network,
            extension_data_client,
        )
        .map(PromptBackend::Responses)
    } else {
        resolve_prompt_backend_without_refresh(model, profiles, refresh_rejections)
    }
}

/// Resolves an already-hydrated prompt profile without performing OAuth I/O.
fn resolve_prompt_backend_without_refresh(
    model: &ModelId,
    profiles: &mut BuiltinProviderProfiles,
    refresh_rejections: &mut OAuthRefreshRejectionCache,
) -> Option<PromptBackend> {
    let Some(profile) = profiles.providers.get_mut(&model.provider) else {
        refresh_rejections.clear(&model.provider);
        return None;
    };
    match profile {
        BuiltinProviderProfile::ChatgptPlan(profile) => {
            chatgpt_plan::resolve_backend(model, profile)
        }
        BuiltinProviderProfile::Grok(profile) => grok::resolve_backend(model, profile),
        BuiltinProviderProfile::ForwardedChatgpt(profile) => {
            profile.config(model).map(PromptBackend::ForwardedChatgpt)
        }
        BuiltinProviderProfile::Chatgpt(profile) => {
            if profile.auth.access_token.trim().is_empty()
                || oauth_token_is_expired(profile.auth.expires_at_ms)
            {
                return None;
            }
            Some(chatgpt_prompt_backend(model, profile))
        }
        BuiltinProviderProfile::ChatCompletions(provider) => {
            refresh_rejections.clear(&model.provider);
            let model_index = provider
                .models
                .iter()
                .position(|configured| configured.id == model.model)?;
            let provider = Arc::new(std::mem::take(provider));
            Some(PromptBackend::ChatCompletions {
                provider,
                model_index,
            })
        }
        BuiltinProviderProfile::OpenRouter(profile) => {
            refresh_rejections.clear(&model.provider);
            let provider = std::mem::take(profile).into_chat_completions();
            let model_index = provider
                .models
                .iter()
                .position(|configured| configured.id == model.model)?;
            Some(PromptBackend::ChatCompletions {
                provider: Arc::new(provider),
                model_index,
            })
        }
        BuiltinProviderProfile::Responses(provider) => {
            refresh_rejections.clear(&model.provider);
            let model_index = provider
                .models
                .iter()
                .position(|configured| configured.id == model.model)?;
            let provider = Arc::new(std::mem::take(provider));
            Some(PromptBackend::PublicResponses {
                provider,
                model_index,
            })
        }
    }
}

fn resolve_responses_backend(
    model: &ModelId,
    profiles: &mut BuiltinProviderProfiles,
    refresh_rejections: &mut OAuthRefreshRejectionCache,
    network: &tau_provider::OutboundNetworkPolicy,
    extension_data_client: Option<&ExtensionDataClient>,
) -> Option<ResolvedConfig> {
    let credential_reference = profiles
        .chatgpt_credential_reference(&model.provider)
        .cloned();
    let Some(profile) = profiles.providers.get_mut(&model.provider) else {
        refresh_rejections.clear(&model.provider);
        return None;
    };
    match profile {
        BuiltinProviderProfile::Chatgpt(profile) => {
            let mode = profile.responses_mode(model);
            let credential_reference = credential_reference?;
            resolve_chatgpt_backend(
                model,
                &credential_reference,
                &mut profile.auth,
                mode,
                refresh_rejections,
                network,
                extension_data_client,
            )
            .map(|config| {
                config.with_application_idle_timeout_secs(profile.application_idle_timeout_secs)
            })
        }
        BuiltinProviderProfile::ForwardedChatgpt(_)
        | BuiltinProviderProfile::ChatCompletions(_)
        | BuiltinProviderProfile::ChatgptPlan(_)
        | BuiltinProviderProfile::Grok(_)
        | BuiltinProviderProfile::OpenRouter(_)
        | BuiltinProviderProfile::Responses(_) => {
            refresh_rejections.clear(&model.provider);
            None
        }
    }
}

fn resolve_chatgpt_backend(
    model: &ModelId,
    credential_reference: &ProviderCredentialReference,
    auth_store: &mut OpenAiAuth,
    mode: CodexMode,
    refresh_rejections: &mut OAuthRefreshRejectionCache,
    network: &tau_provider::OutboundNetworkPolicy,
    extension_data_client: Option<&ExtensionDataClient>,
) -> Option<ResolvedConfig> {
    resolve_chatgpt_backend_with_refresh(
        model,
        &model.provider,
        credential_reference,
        auth_store,
        mode,
        refresh_rejections,
        |provider, credential_reference, rejections, force| {
            refresh_chatgpt_credentials_rpc(
                provider,
                credential_reference,
                rejections,
                force,
                network,
                extension_data_client,
            )
        },
    )
}

fn resolve_chatgpt_backend_with_refresh(
    model: &ModelId,
    provider_name: &ProviderName,
    credential_reference: &ProviderCredentialReference,
    auth_store: &mut OpenAiAuth,
    mode: CodexMode,
    refresh_rejections: &mut OAuthRefreshRejectionCache,
    refresh: impl FnOnce(
        &ProviderName,
        &ProviderCredentialReference,
        &mut OAuthRefreshRejectionCache,
        bool,
    ) -> Result<OpenAiAuth, RefreshCredentialsError>,
) -> Option<ResolvedConfig> {
    let current_config = tau_provider_codex::resolved_config_for_provider_model(
        &model.provider,
        &model.model,
        tau_provider_codex::ResolvedCredentials::new(
            auth_store.access_token.clone(),
            auth_store.account_id.clone(),
        ),
        mode,
    );
    let current_identity = backend_profile_identity(&PromptBackend::Responses(current_config));
    if current_identity
        .is_some_and(|identity| refresh_rejections.unauthorized_exhausted(provider_name, identity))
    {
        return None;
    }
    let forced = current_identity
        .is_some_and(|identity| refresh_rejections.take_unauthorized(provider_name, identity));
    let refresh_due =
        oauth_token_should_refresh(&auth_store.access_token, auth_store.expires_at_ms)
            && !auth_store.refresh_token.trim().is_empty();
    if forced || refresh_due || refresh_rejections.contains(provider_name) {
        match refresh(
            provider_name,
            credential_reference,
            refresh_rejections,
            forced,
        ) {
            Ok(refreshed) => {
                *auth_store = refreshed;
            }
            Err(error @ RefreshCredentialsError::Storage(_)) => {
                tracing::debug!(
                    target: LOG_TARGET,
                    provider = %provider_name,
                    %error,
                    "ChatGPT credential refresh details"
                );
                tracing::warn!(
                    target: LOG_TARGET,
                    "failed to refresh ChatGPT credentials"
                );
                if forced {
                    auth_store.access_token.clear();
                }
            }
            Err(
                error @ (RefreshCredentialsError::IdentityMismatch
                | RefreshCredentialsError::RejectedGeneration),
            ) => {
                tracing::debug!(
                    target: LOG_TARGET,
                    provider = %provider_name,
                    %error,
                    "ChatGPT credential refresh details"
                );
                tracing::warn!(
                    target: LOG_TARGET,
                    "failed to refresh ChatGPT credentials"
                );
                auth_store.access_token.clear();
            }
            Err(
                RefreshCredentialsError::OAuth { credentials, error }
                | RefreshCredentialsError::Suppressed { credentials, error },
            ) => {
                *auth_store = *credentials;
                tracing::debug!(
                    target: LOG_TARGET,
                    provider = %provider_name,
                    %error,
                    "ChatGPT credential refresh details"
                );
                tracing::warn!(
                    target: LOG_TARGET,
                    "failed to refresh ChatGPT credentials"
                );
                if forced {
                    auth_store.access_token.clear();
                }
            }
        }
    }
    if auth_store.access_token.trim().is_empty() || oauth_token_is_expired(auth_store.expires_at_ms)
    {
        return None;
    }

    Some(tau_provider_codex::resolved_config_for_provider_model(
        &model.provider,
        &model.model,
        tau_provider_codex::ResolvedCredentials::new(
            auth_store.access_token.clone(),
            auth_store.account_id.clone(),
        ),
        mode,
    ))
}

/// Closed result category for one Secret RPC used by OAuth credential refresh.
enum OAuthCredentialStorageError {
    /// The Secret RPC failed for a reason other than a CAS race.
    Unavailable,
    /// Another refresher replaced the credential after its initial read.
    GenerationMismatch,
}

fn refresh_chatgpt_credentials_rpc(
    provider_name: &ProviderName,
    credential_reference: &ProviderCredentialReference,
    refresh_rejections: &mut OAuthRefreshRejectionCache,
    force: bool,
    network: &tau_provider::OutboundNetworkPolicy,
    extension_data_client: Option<&ExtensionDataClient>,
) -> Result<OpenAiAuth, RefreshCredentialsError> {
    let client = extension_data_client.ok_or_else(|| {
        RefreshCredentialsError::Storage(path_std_io::Error::new(
            path_std_io::ErrorKind::PermissionDenied,
            "Secret RPC is unavailable",
        ))
    })?;
    refresh_chatgpt_credentials_with(
        provider_name,
        credential_reference,
        refresh_rejections,
        force,
        |operation| {
            client
                .request(tau_proto::ExtensionDataScope::Secret, operation)
                .map_err(|error| match error {
                    tau_client::ExtensionDataRpcError::Harness {
                        kind: tau_proto::ExtensionDataErrorKind::GenerationMismatch,
                        ..
                    } => OAuthCredentialStorageError::GenerationMismatch,
                    tau_client::ExtensionDataRpcError::Client(_)
                    | tau_client::ExtensionDataRpcError::Harness { .. }
                    | tau_client::ExtensionDataRpcError::InputClosed
                    | tau_client::ExtensionDataRpcError::Disconnect(_)
                    | tau_client::ExtensionDataRpcError::Timeout => {
                        OAuthCredentialStorageError::Unavailable
                    }
                })
        },
        |refresh_token| tau_provider_codex::oauth::openai_codex_refresh(refresh_token, network),
    )
}

fn refresh_chatgpt_credentials_with(
    provider_name: &ProviderName,
    credential_reference: &ProviderCredentialReference,
    refresh_rejections: &mut OAuthRefreshRejectionCache,
    force: bool,
    mut request: impl FnMut(
        tau_proto::ExtensionDataRequestOp,
    ) -> Result<tau_proto::ExtensionDataValue, OAuthCredentialStorageError>,
    refresh: impl FnOnce(
        &str,
    ) -> Result<
        tau_provider_codex::oauth::OAuthTokenRefresh,
        tau_provider_codex::oauth::OAuthError,
    >,
) -> Result<OpenAiAuth, RefreshCredentialsError> {
    let path = credential_reference.path().clone();
    let value = request(tau_proto::ExtensionDataRequestOp::ReadFile { path: path.clone() })
        .map_err(|_| {
            RefreshCredentialsError::Storage(path_std_io::Error::other(
                "could not read OAuth credential through Secret RPC",
            ))
        })?;
    let tau_proto::ExtensionDataValue::ReadFile { contents } = value else {
        return Err(RefreshCredentialsError::Storage(path_std_io::Error::other(
            "unexpected OAuth credential read result",
        )));
    };
    let record: credential_record::ChatGptOAuthCredential = credential_codec::decode(&contents)
        .map_err(|_| {
            RefreshCredentialsError::Storage(path_std_io::Error::new(
                path_std_io::ErrorKind::InvalidData,
                "invalid version-zero OAuth credential",
            ))
        })?;
    let current = record.into_auth();
    if let Some(error) = refresh_rejections.rejection(provider_name, &current) {
        return Err(RefreshCredentialsError::Suppressed {
            credentials: Box::new(current),
            error,
        });
    }
    if !refresh_required(&current, force)? {
        refresh_rejections.clear_refresh_rejection(provider_name);
        return Ok(current);
    }
    let tokens = match refresh(&current.refresh_token) {
        Ok(tokens) => tokens,
        Err(error) => {
            refresh_rejections.record_if_permanent(provider_name, &current, &error);
            return Err(RefreshCredentialsError::OAuth {
                credentials: Box::new(current),
                error,
            });
        }
    };
    let refreshed = merge_chatgpt_refresh(&current, tokens)?;
    let replacement = credential_codec::encode(&credential_record::ChatGptOAuthCredential::from(
        refreshed.clone(),
    ))
    .map_err(|_| {
        RefreshCredentialsError::Storage(path_std_io::Error::other(
            "could not encode refreshed OAuth credential",
        ))
    })?;
    let expected_generation = blake3::hash(&contents).to_hex().to_string();
    match request(tau_proto::ExtensionDataRequestOp::CompareAndSwapFile {
        path: path.clone(),
        expected_generation,
        contents: replacement,
    }) {
        Ok(tau_proto::ExtensionDataValue::CompareAndSwapFile) => {
            if force && refreshed.access_token == current.access_token {
                return Err(RefreshCredentialsError::RejectedGeneration);
            }
            refresh_rejections.clear_refresh_rejection(provider_name);
            Ok(refreshed)
        }
        Ok(_) => Err(RefreshCredentialsError::Storage(path_std_io::Error::other(
            "unexpected OAuth credential CAS result",
        ))),
        Err(OAuthCredentialStorageError::GenerationMismatch) => {
            // A concurrent rotating refresh may have won CAS. Reload and use
            // its complete generation rather than retrying the
            // now-consumed token.
            let value =
                request(tau_proto::ExtensionDataRequestOp::ReadFile { path }).map_err(|_| {
                    RefreshCredentialsError::Storage(path_std_io::Error::other(
                        "OAuth credential CAS failed and reload was unavailable",
                    ))
                })?;
            let tau_proto::ExtensionDataValue::ReadFile { contents } = value else {
                return Err(RefreshCredentialsError::Storage(path_std_io::Error::other(
                    "unexpected OAuth credential reload result",
                )));
            };
            let record: credential_record::ChatGptOAuthCredential =
                credential_codec::decode(&contents).map_err(|_| {
                    RefreshCredentialsError::Storage(path_std_io::Error::new(
                        path_std_io::ErrorKind::InvalidData,
                        "invalid reloaded version-zero OAuth credential",
                    ))
                })?;
            let authoritative = record.into_auth();
            validate_authoritative_rotation(&current, &authoritative, force)?;
            refresh_rejections.clear_refresh_rejection(provider_name);
            Ok(authoritative)
        }
        Err(OAuthCredentialStorageError::Unavailable) => Err(RefreshCredentialsError::Storage(
            path_std_io::Error::other("OAuth credential CAS failed"),
        )),
    }
}

fn refresh_required(current: &OpenAiAuth, force: bool) -> Result<bool, RefreshCredentialsError> {
    if current.refresh_token.trim().is_empty() {
        return if force {
            Err(RefreshCredentialsError::RejectedGeneration)
        } else {
            Ok(false)
        };
    }
    Ok(force || oauth_token_should_refresh(&current.access_token, current.expires_at_ms))
}

fn validate_authoritative_rotation(
    current: &OpenAiAuth,
    authoritative: &OpenAiAuth,
    force: bool,
) -> Result<(), RefreshCredentialsError> {
    let current_identity = chatgpt_account_identity(current)?;
    let authoritative_identity = chatgpt_account_identity(authoritative)?;
    if current_identity.is_none() || authoritative_identity != current_identity {
        return Err(RefreshCredentialsError::IdentityMismatch);
    }
    if force && authoritative.access_token == current.access_token {
        return Err(RefreshCredentialsError::RejectedGeneration);
    }
    Ok(())
}

fn chatgpt_account_identity(auth: &OpenAiAuth) -> Result<Option<String>, RefreshCredentialsError> {
    let stored = auth
        .account_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned);
    let claim = tau_provider_codex::oauth::jwt_openai_account_id(&auth.access_token)
        .filter(|value| !value.trim().is_empty());
    if stored.is_some() && claim.is_some() && stored != claim {
        return Err(RefreshCredentialsError::IdentityMismatch);
    }
    Ok(stored.or(claim))
}

fn merge_chatgpt_refresh(
    current: &OpenAiAuth,
    tokens: tau_provider_codex::oauth::OAuthTokenRefresh,
) -> Result<OpenAiAuth, RefreshCredentialsError> {
    let expected_account = chatgpt_account_identity(current)?;
    let replaced_access = tokens.access_token.is_some();
    let access_token = tokens
        .access_token
        .unwrap_or_else(|| current.access_token.clone());
    let account_id = if replaced_access {
        tokens
            .account_id
            .or_else(|| tau_provider_codex::oauth::jwt_openai_account_id(&access_token))
    } else {
        expected_account.clone()
    };
    if expected_account.is_none() || account_id != expected_account {
        return Err(RefreshCredentialsError::IdentityMismatch);
    }
    Ok(OpenAiAuth {
        access_token,
        refresh_token: tokens
            .refresh_token
            .unwrap_or_else(|| current.refresh_token.clone()),
        expires_at_ms: tokens.expires_at_ms.unwrap_or(current.expires_at_ms),
        account_id,
    })
}

fn oauth_token_should_refresh(access_token: &str, expires_at_ms: u64) -> bool {
    let now_ms = now_ms();
    if let Some(issued_at_ms) = jwt_issued_at_ms(access_token) {
        let lifetime_ms = expires_at_ms.saturating_sub(issued_at_ms);
        let refresh_at_ms = issued_at_ms.saturating_add(lifetime_ms / 2);
        if refresh_at_ms <= now_ms {
            return true;
        }
    }
    expires_at_ms <= now_ms.saturating_add(duration_millis_u64(Duration::from_secs(5 * 60)))
}

fn oauth_token_is_expired(expires_at_ms: u64) -> bool {
    expires_at_ms <= now_ms()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn duration_millis_u64(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

fn jwt_issued_at_ms(jwt: &str) -> Option<u64> {
    tau_provider_codex::oauth::jwt_issued_at_ms(jwt)
}

fn resolve_prewarm_backend(
    prewarm: &tau_proto::AgentPromptPrewarmRequested,
    profiles: &mut BuiltinProviderProfiles,
    refresh_rejections: &mut OAuthRefreshRejectionCache,
    network: &tau_provider::OutboundNetworkPolicy,
    extension_data_client: Option<&ExtensionDataClient>,
) -> Option<(ModelId, ResolvedConfig)> {
    let Some(model) = prewarm.model.as_ref() else {
        tracing::debug!(
            target: LOG_TARGET,
            agent_id = %prewarm.agent_id,
            "skipping prompt prewarm: no selected model",
        );
        return None;
    };
    if let Some(BuiltinProviderProfile::ForwardedChatgpt(profile)) =
        profiles.providers.get(&model.provider)
    {
        return profile.config(model).map(|config| (model.clone(), config));
    }
    let Some(config) = resolve_responses_backend(
        model,
        profiles,
        refresh_rejections,
        network,
        extension_data_client,
    ) else {
        tracing::debug!(
            target: LOG_TARGET,
            agent_id = %prewarm.agent_id,
            model = %model,
            "skipping prompt prewarm: unsupported backend",
        );
        return None;
    };
    Some((model.clone(), config))
}

/// Emits a successful final response unless a concurrent cancellation won.
struct CancellationFinishPolicy {
    /// Transient detail emitted when tentative output must be cleared.
    detail: &'static str,
    /// Whether the cancellation terminal retains backend/attempt correlation.
    retain_correlation: bool,
}

/// Emits a successful final response unless a concurrent cancellation won.
fn finish_backend_attempt<R, S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    writer: &mut S,
    retry_ctx: &mut R,
    finished: ProviderResponseFinishedReport,
    has_partial_output: bool,
    cancellation: CancellationFinishPolicy,
) -> Result<Option<PromptAttemptRetry>, Box<dyn Error>>
where
    R: TurnAbort,
{
    if TurnAbort::is_aborted(retry_ctx) {
        clear_partial_backend_response(
            agent_prompt_id,
            prompt,
            writer,
            has_partial_output,
            cancellation.detail,
        )?;
        if cancellation.retain_correlation {
            emit_canceled_correlated(
                agent_prompt_id,
                prompt,
                writer,
                finished.backend,
                finished.provider_attempt,
                finished.usage,
            )?;
        } else {
            finish_canceled(agent_prompt_id, prompt, writer)?;
        }
        return Ok(None);
    }
    emit_finished_backend_response(writer, finished)?;
    Ok(None)
}

/// Emits a terminal backend result after clearing any rendered partial
/// response.
fn finish_terminal_attempt<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    writer: &mut S,
    finished: ProviderResponseFinishedReport,
    has_partial_output: bool,
) -> Result<Option<PromptAttemptRetry>, Box<dyn Error>> {
    clear_partial_backend_response(
        agent_prompt_id,
        prompt,
        writer,
        has_partial_output,
        "provider stream ended with an error; discarding partial output",
    )?;
    emit_finished_backend_response(writer, finished)?;
    Ok(None)
}

/// Returns retry evidence after clearing any rendered partial response.
fn finish_retry_attempt<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    writer: &mut S,
    decision: RetryDecision,
    has_partial_output: bool,
    terminal_backend: Option<ProviderBackend>,
) -> Result<Option<PromptAttemptRetry>, Box<dyn Error>> {
    clear_partial_backend_response(
        agent_prompt_id,
        prompt,
        writer,
        has_partial_output,
        "provider stream interrupted after partial output; preparing retry",
    )?;
    Ok(Some(PromptAttemptRetry {
        decision,
        live_detail: None,
        canonical_unauthorized: false,
        terminal_backend,
        terminal_accounting: None,
        ws_pool_delta: None,
    }))
}

/// Finishes a cancellation after clearing any rendered partial response.
fn finish_canceled_attempt<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    writer: &mut S,
    has_partial_output: bool,
    backend: Option<ProviderBackend>,
    provider_attempt: tau_proto::ProviderAttempt,
) -> Result<Option<PromptAttemptRetry>, Box<dyn Error>> {
    finish_canceled_attempt_with_usage(
        agent_prompt_id,
        prompt,
        writer,
        has_partial_output,
        backend,
        provider_attempt,
        None,
    )
}

/// Clear tentative output without losing counters that the backend already
/// returned.
fn finish_canceled_attempt_with_usage<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    writer: &mut S,
    has_partial_output: bool,
    backend: Option<ProviderBackend>,
    provider_attempt: tau_proto::ProviderAttempt,
    usage: Option<tau_proto::ProviderTokenUsage>,
) -> Result<Option<PromptAttemptRetry>, Box<dyn Error>> {
    clear_partial_backend_response(
        agent_prompt_id,
        prompt,
        writer,
        has_partial_output,
        "request canceled; discarding partial provider output",
    )?;
    emit_canceled_correlated(
        agent_prompt_id,
        prompt,
        writer,
        backend,
        provider_attempt,
        usage,
    )?;
    Ok(None)
}

/// Emit one cancellation terminal while retaining attempt correlation.
fn emit_canceled_correlated<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    writer: &mut S,
    backend: Option<ProviderBackend>,
    provider_attempt: tau_proto::ProviderAttempt,
    usage: Option<tau_proto::ProviderTokenUsage>,
) -> Result<(), Box<dyn Error>> {
    let mut finished = simple_finished(
        agent_prompt_id.clone(),
        prompt.agent_id.clone(),
        prompt.originator.clone(),
        "(cancelled by harness)",
    );
    finished.backend = backend;
    finished.usage = usage;
    finished.provider_attempt = provider_attempt;
    emit_finished_backend_response(writer, finished)?;
    Ok(())
}

/// Clears partial provider text only when the backend reported semantic output.
fn clear_partial_backend_response<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    writer: &mut S,
    has_partial_output: bool,
    detail: &str,
) -> Result<(), Box<dyn Error>> {
    if has_partial_output {
        emit_chat_completions_partial_clear(agent_prompt_id, prompt, detail, writer)?;
    }
    Ok(())
}

/// Submits one terminal provider response report.
fn emit_finished_backend_response<S: ProviderReportSink>(
    writer: &mut S,
    finished: ProviderResponseFinishedReport,
) -> Result<(), Box<dyn Error>> {
    writer.send_report(HarnessInputMessage::emit_transient(
        Event::ProviderResponseFinishedReported(finished),
    ))?;
    Ok(())
}

fn emit_chat_completions_partial_clear<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    text: &str,
    writer: &mut S,
) -> Result<(), Box<dyn Error>> {
    writer.send_report(HarnessInputMessage::emit_transient(
        Event::ProviderResponseUpdatedReported(ProviderResponseUpdated {
            agent_prompt_id: agent_prompt_id.clone(),
            agent_id: prompt.agent_id.clone(),
            deltas: Vec::new(),
            compaction: None,
            status: Some(ProviderResponseStatusUpdate {
                text: text.to_owned(),
                clear_response: true,
                retry: None,
                native_tool: None,
            }),
            response_stats: None,
            originator: prompt.originator.clone(),
        }),
    ))?;
    Ok(())
}

/// Shared immutable inputs for one ChatGPT provider prompt attempt.
#[derive(Clone, Copy)]
struct ChatGptPromptExecutionContext<'a> {
    /// Shared resolver; absent only for direct adapter/guard tests.
    image_resolution: Option<&'a image_resolution::Client>,
    /// Whether durable-session policy permits provider debug captures.
    debug_provider_requests: bool,
    /// Shared ChatGPT transport runtime and WebSocket pool.
    runtime: &'a CodexRuntime,
    /// Backend reached by an earlier finite attempt in this logical turn.
    prior_backend: Option<&'a ProviderBackend>,
    /// One-based finite-attempt ordinal owned by this prompt execution.
    logical_attempt: tau_provider_codex::LogicalAttempt,
    /// Publishes a process-local capability downgrade to the main loop.
    compact_route_unavailable: &'a dyn Fn(InferenceProfileIdentity),
}

/// Only the owning adapter can construct a displayable retry diagnosis.
enum LiveRetryDetail {
    Codex(tau_provider_codex::RedactedProviderDetail),
    ChatCompletions(tau_provider_chat_completions::RetryDetail),
}

impl LiveRetryDetail {
    fn as_str(&self) -> &str {
        match self {
            Self::Codex(detail) => detail.as_str(),
            Self::ChatCompletions(detail) => detail.as_str(),
        }
    }
}

/// Retry evidence returned by one finite provider attempt.
struct PromptAttemptRetry {
    /// Closed scheduler decision.
    decision: RetryDecision,
    /// Bounded provider detail for ordinary live status only.
    live_detail: Option<LiveRetryDetail>,
    /// Canonical provider 401 authority for exact-generation credential
    /// recovery.
    canonical_unauthorized: bool,
    /// Backend reached by this attempt for a synthesized retry-budget terminal.
    terminal_backend: Option<ProviderBackend>,
    /// Last-attempt accounting, never an accumulated retry total.
    terminal_accounting: Option<tau_provider_codex::ResponseAccounting>,
    ws_pool_delta: Option<tau_proto::WsPoolDelta>,
}

fn handle_compact_prompt<R, S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    config: &ResolvedConfig,
    prompt: &tau_proto::AgentPromptCreated,
    request: &CodexPrompt<'_>,
    writer: &mut S,
    retry_ctx: &mut R,
    execution: ChatGptPromptExecutionContext<'_>,
) -> Result<Option<PromptAttemptRetry>, Box<dyn Error>>
where
    R: TurnAbort,
{
    let mut progress = compact_progress::CompactProgress::default();
    let target = ResponseUpdateTarget {
        agent_prompt_id,
        agent_id: &prompt.agent_id,
        originator: &prompt.originator,
    };
    let outcome = execution.runtime.compact_numbered_with_progress(
        agent_prompt_id,
        execution.logical_attempt,
        config,
        tau_provider_codex::CompactPrompt {
            request,
            summary_time: prompt.summary_time.unwrap_or_default(),
        },
        retry_ctx,
        &mut |count| progress.emit(count, &target, writer, Instant::now()),
    );
    if matches!(outcome, CompactOutcome::Finished { .. }) {
        progress.flush(&target, writer);
    }
    let outcome = compact_with_local_fallback(outcome, execution.compact_route_unavailable, || {
        execution.runtime.local_compact_numbered(
            agent_prompt_id,
            execution.logical_attempt,
            config,
            request,
            prompt.summary_time.unwrap_or_default(),
            retry_ctx,
        )
    });
    match outcome {
        CompactOutcome::Finished {
            output_items,
            input_bytes,
            usage,
        } => {
            let mut finished = compact_finished_response(
                agent_prompt_id,
                prompt,
                backend_descriptor(config, ProviderBackendTransport::Websocket, false),
                output_items,
                usage,
                execution.logical_attempt.provider_attempt(),
            );
            finished.compaction_input_bytes = Some(input_bytes);
            writer.send_report(HarnessInputMessage::emit_transient(
                Event::ProviderResponseFinishedReported(finished),
            ))?;
            Ok(None)
        }
        CompactOutcome::Retry {
            decision,
            backend_reached,
            accounting,
        } => Ok(Some(PromptAttemptRetry {
            decision,
            live_detail: None,
            canonical_unauthorized: false,
            terminal_accounting: accounting,
            ws_pool_delta: None,
            terminal_backend: observed_backend(
                backend_reached.then(|| {
                    backend_descriptor(config, ProviderBackendTransport::Websocket, false)
                }),
                execution.prior_backend,
            ),
        })),
        CompactOutcome::Canceled { backend_reached } => finish_canceled_attempt(
            agent_prompt_id,
            prompt,
            writer,
            false,
            observed_backend(
                backend_reached.then(|| {
                    backend_descriptor(config, ProviderBackendTransport::Websocket, false)
                }),
                execution.prior_backend,
            ),
            tau_proto::ProviderAttempt::ONE,
        ),
        CompactOutcome::Terminal {
            error,
            backend_reached,
        } => {
            let backend = backend_descriptor(config, ProviderBackendTransport::Websocket, false);
            let observed =
                observed_backend(backend_reached.then_some(backend), execution.prior_backend);
            finish_error(
                agent_prompt_id,
                prompt,
                observed.as_ref(),
                error,
                None,
                execution.debug_provider_requests,
                execution.logical_attempt.provider_attempt(),
                writer,
            )?;
            Ok(None)
        }
        CompactOutcome::RouteUnavailable {
            error,
            newly_downgraded,
            profile_identity,
            backend_reached,
        } => {
            if newly_downgraded {
                (execution.compact_route_unavailable)(profile_identity);
            }
            let backend = backend_descriptor(config, ProviderBackendTransport::Websocket, false);
            let observed =
                observed_backend(backend_reached.then_some(backend), execution.prior_backend);
            finish_error(
                agent_prompt_id,
                prompt,
                observed.as_ref(),
                error,
                None,
                execution.debug_provider_requests,
                execution.logical_attempt.provider_attempt(),
                writer,
            )?;
            Ok(None)
        }
    }
}

fn compact_finished_response(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    backend: tau_proto::ProviderBackend,
    output_items: Vec<tau_proto::ContextItem>,
    usage: Option<tau_proto::ProviderTokenUsage>,
    provider_attempt: tau_proto::ProviderAttempt,
) -> ProviderResponseFinishedReport {
    ProviderResponseFinishedReport {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        agent_prompt_id: agent_prompt_id.clone(),
        agent_id: prompt.agent_id.clone(),
        output_items,
        stop_reason: ProviderStopReason::EndTurn,
        error: None,
        failure_kind: None,
        context_limit_telemetry: None,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        originator: prompt.originator.clone(),
        usage,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: Some(backend),
        provider_attempt,
        provider_response_id: None,
        ws_pool_delta: None,
    }
}

fn handle_prompt<R, S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    config: &ResolvedConfig,
    prompt: &tau_proto::AgentPromptCreated,
    writer: &mut S,
    retry_ctx: &mut R,
    execution: ChatGptPromptExecutionContext<'_>,
    on_quota: &mut impl FnMut(&tau_provider_codex::RollingQuotaObservation),
) -> Result<Option<PromptAttemptRetry>, Box<dyn Error>>
where
    R: TurnAbort,
{
    let request = CodexPrompt {
        system_prompt: &prompt.system_prompt,
        context: &prompt.context,
        tools: &prompt.tools,
        hosted_tools: &prompt.hosted_tools,
        params: prompt.model_params,
        tool_choice: prompt.tool_choice,
        compaction: prompt.compaction,
        originator: &prompt.originator,
        session_id: &prompt.session_id,
        agent_id: &prompt.agent_id,
        debug_provider_requests: execution.debug_provider_requests,
    };

    if prompt.operation == tau_proto::PromptOperation::StandaloneCompaction {
        return handle_compact_prompt(
            agent_prompt_id,
            config,
            prompt,
            &request,
            writer,
            retry_ctx,
            execution,
        );
    }

    let originator = prompt.originator.clone();
    let transport_taken = ProviderBackendTransport::Websocket;
    let mut backend_reached = false;
    let mut ws_pool_delta = None;
    let mut response_update_emitter = RateLimitedResponseUpdateEmitter::new();
    let mut on_update = |update: StreamUpdate<'_>| match update {
        StreamUpdate::CompactionProgress(_) => {}
        StreamUpdate::Connecting => {
            emit_chatgpt_connecting_update(agent_prompt_id, &prompt.agent_id, &originator, writer);
        }
        StreamUpdate::Dispatched(at) => {
            backend_reached = true;
            response_update_emitter.mark_dispatched(at);
        }
        StreamUpdate::Response(state) => {
            if let Some(observation) = state.quota_observation() {
                on_quota(observation);
            }
            response_update_emitter.emit_if_due(
                agent_prompt_id,
                &prompt.agent_id,
                &originator,
                state,
                writer,
            );
        }
    };
    let outcome = execution.runtime.run_attempt_numbered(
        agent_prompt_id,
        execution.logical_attempt,
        config,
        &request,
        retry_ctx,
        &mut on_update,
    );
    if let CodexAttemptOutcome::Finished(dispatch) = &outcome {
        response_update_emitter.emit_terminal_flush(
            agent_prompt_id,
            &prompt.agent_id,
            &originator,
            &dispatch.state,
            writer,
        );
    }
    match outcome {
        CodexAttemptOutcome::Finished(dispatch) => {
            ws_pool_delta = dispatch.ws_pool_delta;
            let backend = backend_descriptor(
                config,
                transport_taken,
                dispatch.state.stale_chain_fallback(),
            );
            finish_stream(
                &prompt.session_id,
                agent_prompt_id,
                prompt,
                &request,
                &backend,
                dispatch.state,
                dispatch.debug_capture,
                ws_pool_delta,
                execution.debug_provider_requests,
                execution.logical_attempt.provider_attempt(),
                writer,
            )?
        }
        CodexAttemptOutcome::Canceled { progress } => {
            if progress == CodexSemanticProgress::Parsed {
                emit_chat_completions_partial_clear(
                    agent_prompt_id,
                    prompt,
                    "request canceled; discarding partial provider output",
                    writer,
                )?;
            }
            return finish_canceled_attempt(
                agent_prompt_id,
                prompt,
                writer,
                false,
                observed_backend(
                    backend_reached.then(|| {
                        backend_descriptor(config, ProviderBackendTransport::Websocket, false)
                    }),
                    execution.prior_backend,
                ),
                tau_proto::ProviderAttempt::ONE,
            );
        }
        CodexAttemptOutcome::Retry {
            decision,
            progress,
            live_detail,
            canonical_unauthorized,
            accounting,
            ws_pool_delta,
        } => {
            if progress == CodexSemanticProgress::Parsed {
                emit_chat_completions_partial_clear(
                    agent_prompt_id,
                    prompt,
                    "provider stream interrupted after partial output; preparing retry",
                    writer,
                )?;
            }
            return Ok(Some(PromptAttemptRetry {
                decision,
                live_detail: live_detail.map(LiveRetryDetail::Codex),
                canonical_unauthorized,
                terminal_accounting: accounting,
                ws_pool_delta,
                terminal_backend: observed_backend(
                    backend_reached.then(|| {
                        backend_descriptor(config, ProviderBackendTransport::Websocket, false)
                    }),
                    execution.prior_backend,
                ),
            }));
        }
        CodexAttemptOutcome::Terminal {
            error,
            progress,
            backend_reached,
        } => {
            if progress == CodexSemanticProgress::Parsed {
                emit_chat_completions_partial_clear(
                    agent_prompt_id,
                    prompt,
                    "provider stream ended with an error; discarding partial output",
                    writer,
                )?;
            }
            if let Some(repetition) = error.repetition() {
                emit_repetition_detected_update(
                    agent_prompt_id,
                    &prompt.agent_id,
                    &originator,
                    repetition,
                    writer,
                );
            }
            let backend = backend_descriptor(config, transport_taken, false);
            let observed =
                observed_backend(backend_reached.then_some(backend), execution.prior_backend);
            finish_error(
                agent_prompt_id,
                prompt,
                observed.as_ref(),
                error,
                ws_pool_delta,
                execution.debug_provider_requests,
                execution.logical_attempt.provider_attempt(),
                writer,
            )?
        }
    }
    Ok(None)
}

fn emit_chatgpt_connecting_update<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    agent_id: &tau_proto::AgentId,
    originator: &tau_proto::PromptOriginator,
    writer: &mut S,
) {
    let update = ProviderResponseUpdated {
        agent_prompt_id: agent_prompt_id.clone(),
        agent_id: agent_id.clone(),
        deltas: Vec::new(),
        compaction: None,
        status: Some(ProviderResponseStatusUpdate {
            text: "Connecting to provider…".to_owned(),
            clear_response: false,
            retry: None,
            native_tool: None,
        }),
        response_stats: None,
        originator: originator.clone(),
    };
    let _ = writer.send_report(HarnessInputMessage::emit_transient(
        Event::ProviderResponseUpdatedReported(update),
    ));
}

/// Samples ChatGPT streaming progress according to
/// `SPEC-provider-response-streaming`.
struct RateLimitedResponseUpdateEmitter {
    delta_emitter: CodexStreamDeltaEmitter,
    started_at: Instant,
    last_update_emitted_at: Option<Instant>,
    last_stats_sample: tau_proto::ProviderResponseStatsSample,
    emitted_non_empty_sample: bool,
    /// Immutable elapsed duration captured at the first qualifying parser
    /// state.
    first_semantic_output_elapsed: Option<Duration>,
    /// Last hosted-search activity state successfully published.
    web_search_active: Option<bool>,
    /// Last hosted-search lifecycle revision successfully published.
    web_search_lifecycle_revision: u64,
}

struct ResponseUpdateTarget<'a> {
    agent_prompt_id: &'a tau_proto::AgentPromptId,
    agent_id: &'a tau_proto::AgentId,
    originator: &'a tau_proto::PromptOriginator,
}

impl RateLimitedResponseUpdateEmitter {
    fn new() -> Self {
        Self::new_at(Instant::now())
    }

    fn new_at(started_at: Instant) -> Self {
        Self {
            delta_emitter: CodexStreamDeltaEmitter::default(),
            started_at,
            last_update_emitted_at: None,
            last_stats_sample: tau_proto::ProviderResponseStatsSample::default(),
            emitted_non_empty_sample: false,
            first_semantic_output_elapsed: None,
            web_search_active: None,
            web_search_lifecycle_revision: 0,
        }
    }

    /// Aligns public elapsed time to the backend's typed dispatch boundary.
    fn mark_dispatched(&mut self, dispatched_at: Instant) {
        if self.last_update_emitted_at.is_none() {
            self.started_at = dispatched_at;
        }
    }

    fn emit_if_due<S: ProviderReportSink>(
        &mut self,
        agent_prompt_id: &tau_proto::AgentPromptId,
        agent_id: &tau_proto::AgentId,
        originator: &tau_proto::PromptOriginator,
        state: &CodexStreamState,
        writer: &mut S,
    ) {
        let target = ResponseUpdateTarget {
            agent_prompt_id,
            agent_id,
            originator,
        };
        self.emit_at(&target, state, writer, Instant::now(), false);
    }

    fn emit_terminal_flush<S: ProviderReportSink>(
        &mut self,
        agent_prompt_id: &tau_proto::AgentPromptId,
        agent_id: &tau_proto::AgentId,
        originator: &tau_proto::PromptOriginator,
        state: &CodexStreamState,
        writer: &mut S,
    ) {
        let target = ResponseUpdateTarget {
            agent_prompt_id,
            agent_id,
            originator,
        };
        self.emit_at(&target, state, writer, Instant::now(), true);
    }

    fn emit_at<S: ProviderReportSink>(
        &mut self,
        target: &ResponseUpdateTarget<'_>,
        state: &CodexStreamState,
        writer: &mut S,
        now: Instant,
        terminal_flush: bool,
    ) {
        if self.first_semantic_output_elapsed.is_none() && state.has_timed_semantic_output() {
            let elapsed = now.saturating_duration_since(self.started_at);
            self.first_semantic_output_elapsed = Some(elapsed);
            writer.observe_first_semantic(elapsed);
        }
        let response_stats = self.response_stats_at(state, now);
        let first_non_empty_sample =
            !self.emitted_non_empty_sample && response_stats.current.response_bytes_received > 0;
        let native_tool =
            state
                .web_search_lifecycle()
                .and_then(|(revision, call_id, active, action)| {
                    (self.web_search_lifecycle_revision < revision).then(|| {
                        tau_proto::ProviderNativeToolStatusUpdate {
                            call_id: call_id.to_owned(),
                            tool_name: tau_proto::ToolName::new("web_search"),
                            display: tau_proto::ToolUseState {
                                status: if active {
                                    tau_proto::ToolUseStatus::InProgress
                                } else {
                                    tau_proto::ToolUseStatus::Success
                                },
                                ..action.cloned().unwrap_or_default()
                            },
                            phase: if active {
                                tau_proto::ProviderNativeToolPhase::Started
                            } else {
                                tau_proto::ProviderNativeToolPhase::Completed
                            },
                        }
                    })
                });
        if !terminal_flush
            && !first_non_empty_sample
            && native_tool.is_none()
            && self.last_update_emitted_at.map_or_else(
                || {
                    response_stats.current.response_bytes_received == 0
                        && now.saturating_duration_since(self.started_at)
                            < PROVIDER_RESPONSE_UPDATE_MIN_INTERVAL
                },
                |last| now.saturating_duration_since(last) < PROVIDER_RESPONSE_UPDATE_MIN_INTERVAL,
            )
        {
            return;
        }
        let activity_transition = if state.web_search_active() {
            (self.web_search_active != Some(true)).then_some(true)
        } else {
            (self.web_search_active == Some(true)).then_some(false)
        };
        let status = (activity_transition.is_some() || native_tool.is_some()).then(|| {
            ProviderResponseStatusUpdate {
                text: if state.web_search_active() {
                    "Using web…".to_owned()
                } else {
                    "Web activity complete…".to_owned()
                },
                clear_response: false,
                retry: None,
                native_tool: native_tool.clone(),
            }
        });
        if emit_chatgpt_stream_update(
            target,
            state,
            &mut self.delta_emitter,
            response_stats,
            status,
            writer,
        ) {
            self.last_stats_sample = response_stats.current;
            self.last_update_emitted_at = Some(now);
            self.emitted_non_empty_sample |= response_stats.current.response_bytes_received > 0;
            if let Some(active) = activity_transition {
                self.web_search_active = Some(active);
            }
            if native_tool.is_some()
                && let Some((revision, _, _, _)) = state.web_search_lifecycle()
            {
                self.web_search_lifecycle_revision = revision;
            }
        }
    }

    fn response_stats_at(&self, state: &CodexStreamState, now: Instant) -> ProviderResponseStats {
        let current = tau_proto::ProviderResponseStatsSample {
            response_bytes_received: state.response_bytes_received(),
            elapsed_micros: now
                .saturating_duration_since(self.started_at)
                .as_micros()
                .min(u128::from(u64::MAX)) as u64,
        };
        ProviderResponseStats {
            current,
            previous: self.last_stats_sample,
            first_semantic_output_elapsed_micros: self
                .first_semantic_output_elapsed
                .map(|duration| duration.as_micros().min(u128::from(u64::MAX)) as u64),
        }
    }
}

fn emit_chatgpt_stream_update<S: ProviderReportSink>(
    target: &ResponseUpdateTarget<'_>,
    state: &CodexStreamState,
    delta_emitter: &mut CodexStreamDeltaEmitter,
    response_stats: ProviderResponseStats,
    status: Option<ProviderResponseStatusUpdate>,
    writer: &mut S,
) -> bool {
    // RATE-LIMIT GUARDRAIL — DO NOT CALL THIS DIRECTLY FROM UPSTREAM CHUNKS.
    // provider.response_updated is a bus/event-log event, not a per-chunk
    // callback. After the first prompt update, progress/byte updates MUST be
    // batched and emitted no faster than PROVIDER_RESPONSE_UPDATE_MIN_INTERVAL
    // (1s) per prompt. A byte change is NOT a reason to emit early. Only
    // `RateLimitedResponseUpdateEmitter` may bypass this for the first
    // non-empty progress sample and for a terminal flush immediately before
    // the turn is closed.
    let deltas = delta_emitter.deltas(state);
    let compaction = state.compaction_update();
    if deltas.is_empty()
        && compaction.is_none()
        && response_stats.current == response_stats.previous
        && status.is_none()
    {
        return false;
    }
    let Ok(()) = writer.send_report(HarnessInputMessage::emit_transient(
        Event::ProviderResponseUpdatedReported(ProviderResponseUpdated {
            agent_prompt_id: target.agent_prompt_id.clone(),
            agent_id: target.agent_id.clone(),
            deltas,
            compaction,
            status,
            response_stats: Some(response_stats),
            originator: target.originator.clone(),
        }),
    )) else {
        return false;
    };
    true
}

fn maybe_debug_submit_provider_response(
    session_id: &tau_proto::SessionId,
    response: &ProviderResponseFinishedReport,
    debug_provider_requests: bool,
    capture: Option<&tau_provider_codex::CodexDebugCapture>,
) {
    tau_provider_codex::submit_response_debug(
        session_id,
        debug_provider_requests,
        response,
        capture,
    );
}

#[allow(clippy::too_many_arguments)]
fn finish_stream<S: ProviderReportSink>(
    session_id: &tau_proto::SessionId,
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    request: &CodexPrompt<'_>,
    backend: &ProviderBackend,
    state: CodexStreamState,
    debug_capture: tau_provider_codex::CodexDebugCapture,
    ws_pool_delta: Option<tau_proto::WsPoolDelta>,
    debug_provider_requests: bool,
    provider_attempt: tau_proto::ProviderAttempt,
    writer: &mut S,
) -> Result<(), Box<dyn Error>> {
    let token_counts = state.token_counts();
    let input_tokens = token_counts.input;
    let cached_tokens = token_counts.cached;
    let output_tokens = token_counts.output;
    tracing::debug!(
        target: LOG_TARGET,
        agent_prompt_id = %agent_prompt_id,
        input_tokens,
        cached_tokens,
        output_tokens,
        "provider response token usage"
    );
    let usage = state.usage();
    let provider_response_id = state.response_id().map(str::to_owned);
    let requests_continuation = state.requests_continuation();
    let output_items = state.into_output_items();
    // Executable calls retain the ordinary closed tool-round continuation.
    // A message phase never supplies response-level continuation authority.
    let stop_reason = match stop_reason_from_output_items(&output_items) {
        ProviderStopReason::EndTurn if requests_continuation => ProviderStopReason::Continue,
        stop_reason => stop_reason,
    };
    let finished = ProviderResponseFinishedReport {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: agent_prompt_id.clone(),
        agent_id: prompt.agent_id.clone(),
        stop_reason,
        error: None,
        failure_kind: None,
        context_limit_telemetry: None,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        output_items,
        originator: prompt.originator.clone(),
        usage,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: Some(backend.clone()),
        provider_response_id,
        ws_pool_delta,
        provider_attempt,
    };
    maybe_debug_submit_provider_response(
        session_id,
        &finished,
        debug_provider_requests,
        Some(&debug_capture),
    );
    let diagnostic = cache_miss_diagnostic(prompt, request, &finished);
    if let Some(diagnostic) = diagnostic {
        writer.send_report(HarnessInputMessage::emit_transient(
            Event::ProviderCacheMissDiagnosticReported(diagnostic),
        ))?;
    }
    writer.send_report(HarnessInputMessage::emit_transient(
        Event::ProviderResponseFinishedReported(finished),
    ))?;
    Ok(())
}

fn cache_miss_diagnostic(
    prompt: &tau_proto::AgentPromptCreated,
    request: &CodexPrompt<'_>,
    response: &ProviderResponseFinishedReport,
) -> Option<ProviderCacheMissDiagnostic> {
    let previous_input_tokens = request.context.blocks.iter().rev().find_map(|block| {
        let tau_proto::ContextBlock::AssistantResponse(block) = block else {
            return None;
        };
        block
            .provider_response_id
            .as_ref()
            .and(block.usage.as_ref())
            .map(|usage| usage.prompt_sent_tokens)
    })?;
    let input_tokens = response.usage.as_ref()?.prompt_sent_tokens;
    let cached_tokens = response.usage.as_ref()?.prompt_cached_tokens;
    const PROMPT_CACHE_CHUNK_TOKENS: u64 = 512;
    let cacheable_input_tokens = previous_input_tokens.min(input_tokens);
    let cacheable_input_tokens =
        cacheable_input_tokens / PROMPT_CACHE_CHUNK_TOKENS * PROMPT_CACHE_CHUNK_TOKENS;
    if cacheable_input_tokens == 0 || cacheable_input_tokens < cached_tokens.saturating_mul(2) {
        return None;
    }
    Some(ProviderCacheMissDiagnostic {
        agent_prompt_id: response.agent_prompt_id.clone(),
        model: prompt.model.clone(),
        originator: response.originator.clone(),
        tool_choice: request.tool_choice,
        ws_pool_delta: response.ws_pool_delta,
        input_tokens,
        cached_tokens,
        previous_input_tokens,
        cacheable_input_tokens,
        corrected_cache_efficiency: cached_tokens as f32 / cacheable_input_tokens as f32,
    })
}

#[allow(clippy::too_many_arguments)]
fn finish_error<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    prompt: &tau_proto::AgentPromptCreated,
    backend: Option<&ProviderBackend>,
    error: CodexError,
    ws_pool_delta: Option<tau_proto::WsPoolDelta>,
    debug_provider_requests: bool,
    provider_attempt: tau_proto::ProviderAttempt,
    writer: &mut S,
) -> Result<(), Box<dyn Error>> {
    let accounting = error.response_accounting().cloned().unwrap_or_default();
    let finished = ProviderResponseFinishedReport {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        automatic_compaction_decision: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,

        agent_prompt_id: agent_prompt_id.clone(),
        agent_id: prompt.agent_id.clone(),
        output_items: Vec::new(),
        stop_reason: if error.repetition().is_some() {
            ProviderStopReason::RepetitionDetected
        } else {
            ProviderStopReason::Error
        },
        error: Some(bounded_provider_error(&format!("LLM error: {error}"))),
        failure_kind: error.failure_kind(),
        error_category: Some(error.error_category()),
        context_limit_telemetry: None,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        originator: prompt.originator.clone(),
        usage: accounting.usage,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: backend.cloned(),
        provider_attempt,
        provider_response_id: accounting.provider_response_id,
        ws_pool_delta,
    };
    maybe_debug_submit_provider_response(
        &prompt.session_id,
        &finished,
        debug_provider_requests,
        None,
    );
    writer.send_report(HarnessInputMessage::emit_transient(
        Event::ProviderResponseFinishedReported(finished),
    ))?;
    Ok(())
}

fn emit_repetition_detected_update<S: ProviderReportSink>(
    agent_prompt_id: &tau_proto::AgentPromptId,
    agent_id: &tau_proto::AgentId,
    originator: &tau_proto::PromptOriginator,
    repetition: &tau_provider::StreamRepetition,
    writer: &mut S,
) {
    let text = bounded_provider_error(&format!(
        "provider stream repetition detected; aborting response ({repetition})"
    ));
    let _ = writer.send_report(HarnessInputMessage::emit_transient(
        Event::ProviderResponseUpdatedReported(ProviderResponseUpdated {
            agent_prompt_id: agent_prompt_id.clone(),
            agent_id: agent_id.clone(),
            deltas: Vec::new(),
            compaction: None,
            status: Some(ProviderResponseStatusUpdate {
                text,
                clear_response: true,
                retry: None,
                native_tool: None,
            }),
            response_stats: None,
            originator: originator.clone(),
        }),
    ));
}

fn bounded_provider_error(text: &str) -> String {
    const MAX_CHARS: usize = 512;
    let mut out = text.chars().take(MAX_CHARS).collect::<String>();
    if text.chars().nth(MAX_CHARS).is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
fn models_for_auth(auth: &OpenAiAuth) -> Vec<ProviderModelInfo> {
    models_for_profiles(&profiles_with_chatgpt_auth(auth.clone()))
}

#[cfg(test)]
mod openai_tests;
#[cfg(test)]
mod tests;
