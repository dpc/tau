//! Harness startup inputs, store opening, role loading, and base assembly.
//!
//! This module constructs runtime state without changing the event sequencing
//! owned by [`Harness`]. Persistence and extension-interface semantics remain
//! governed by
//! [GATE-persistence-and-extension-interface-change-approval](../../../../
//! specs/GATE-persistence-and-extension-interface-change-approval.md).

use std::sync::Arc;

use super::provider_usage_writer::ProviderUsageWriter;
use super::*;
use crate::codemode::Runtime as CodemodeRuntime;

/// Select the namespace once, before admitting any clients. Never treat a
/// missing projected socket as a request to create a local namespace.
fn blob_socket(enabled: bool) -> Result<Option<PathBuf>, HarnessError> {
    if !enabled {
        return Ok(None);
    }
    let name = tau_client::blob_socket::ENV;
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(Some)
        .ok_or_else(|| {
            HarnessError::Participant(format!("use_forwarded_blobs requires an absolute {name}"))
        })
}

/// Immutable construction inputs shared across configured harness startup
/// stages.
struct HarnessConstructionInputs {
    /// Pre-claim stderr to publish after durable session creation.
    startup_log: Option<std::fs::File>,
    /// Initial session reason and persistence policy.
    launch: HarnessSessionLaunch,
    /// Owned startup sources; absent when user discovery is also suppressed.
    environment: Option<SecretSources>,
    /// Additional explicitly configured user instruction and skill roots.
    extra_agents_dirs: Vec<PathBuf>,
    /// Whether the agent store is process-local independently of extension
    /// storage.
    memory_only_agent_store: bool,
    /// Absolute canonical project root captured for this harness startup.
    project_root: PathBuf,
}
/// One in-process tool extension to spawn alongside the echo provider during
/// tests.
#[cfg(any(test, feature = "echo-agent"))]
pub(crate) struct InProcessTool {
    pub(crate) name: &'static str,
    /// Namespace supplied in the initial Configure, as for supervised tools.
    pub(crate) tool_prefix: Option<tau_proto::ToolNamePrefix>,
    pub(crate) runner: fn(UnixStream, UnixStream, PathBuf) -> Result<(), String>,
}
struct HarnessBaseParts {
    /// Fully initialized central runtime I/O ownership.
    runtime_io: RuntimeIoState,
    /// Fully initialized session binding and persistence ownership.
    session_runtime: SessionRuntimeState,
    /// Effective startup configuration retained by the harness.
    config: HarnessConfigState,
    /// Inclusive effective bounds for activating-input `wait` calls.
    input_wait_timeout_bounds: tau_config::settings::WaitTimeoutBounds,
    /// Approved disabled-by-default Provider cache refresh policy.
    provider_cache_refresh: tau_config::settings::ProviderCacheRefresh,
    /// Loaded system prompt templates keyed by template name.
    system_prompt_templates: HashMap<String, String>,
}
struct ConfiguredHarnessStartup {
    /// Session root used for stores, debug logs, and supervised extension logs.
    sessions_dir: PathBuf,
    /// Secrets and optional-extension skip state resolved before extension
    /// spawn.
    extension_secrets: ResolvedExtensionSecrets,
    /// Missing configured startup role warning to surface after clients attach.
    missing_default_role: Option<MissingDefaultRole>,
    /// Bounded prompt-template discovery failures captured before clients
    /// attach.
    prompt_template_load_warnings: Vec<String>,
    /// Timestamp used for startup tracing.
    started_at: Instant,
}
struct StartupRoles {
    /// Effective roles loaded from harness settings.
    available_roles: HashMap<String, tau_config::settings::AgentRole>,
    /// Runtime role overrides loaded from settings.
    role_overrides: HashMap<String, tau_config::settings::AgentRole>,
    /// Startup role selected after fallback handling.
    selected_role: String,
    /// Role groups visible to clients.
    available_role_groups: Vec<tau_proto::HarnessRoleGroup>,
    /// Warning emitted when the configured default role was unavailable.
    missing_default_role: Option<MissingDefaultRole>,
    /// Model selected for the startup role before provider metadata arrives.
    selected_model: Option<ModelId>,
}
struct StartupHarnessParts {
    /// Runtime state directory for this harness.
    state_dir: PathBuf,
    /// Loaded system prompt templates keyed by template name.
    system_prompt_templates: HashMap<String, String>,
    /// Session store with the eager session not yet loaded.
    store: SessionStore,
    /// Per-agent transcript store.
    agent_store: AgentStore,
    /// Unique lifecycle owner injected into both durable stores.
    persistence_owner: Option<Arc<tau_core::SemanticPersistenceOwner>>,
    /// Session id the harness is initially bound to.
    eager_session_id: String,
    /// Launch reason and persistence policy.
    launch: HarnessSessionLaunch,
    /// Effective harness settings.
    harness_settings: tau_config::settings::HarnessSettings,
    /// Startup role selection state.
    roles: StartupRoles,
    /// Absolute canonical project root captured for this harness startup.
    project_root: PathBuf,
}

impl Harness {
    /// Enables the test-only echo tool explicitly for every configured role.
    #[cfg(any(test, feature = "echo-agent"))]
    pub(crate) fn enable_echo_tool_for_tests(&mut self) {
        let echo = tau_proto::ToolName::new("echo");
        for role in self.config.available_roles.values_mut() {
            if !role.enable_tools.iter().any(|tool| tool == &echo) {
                role.enable_tools.push(echo.clone());
            }
        }
    }
    /// Bind both managed recovery and subscriber fallback reads to this startup
    /// project.
    fn bind_agent_load_policy(
        owner: Option<&tau_core::SemanticPersistenceOwner>,
        root: &Path,
        policy: &tau_config::settings::AgentLoadPolicy,
    ) {
        if let Some(owner) = owner {
            let root = root.to_owned();
            let policy = policy.clone();
            owner.bind_agent_load_policy(move |source| {
                source == root
                    || policy
                        .allow_project_roots
                        .iter()
                        .any(|glob| glob.matches(source))
            });
        }
    }
    fn from_base_parts(mut parts: HarnessBaseParts) -> Self {
        let initial_session_id = parts.session_runtime.current_session_id.clone();
        parts.session_runtime.agent_store.bind_trace_origin(
            initial_session_id.clone(),
            &parts.session_runtime.project_root,
        );
        let mut provider_runtime = ProviderRuntimeState::new(parts.provider_cache_refresh);
        if !parts.session_runtime.storage_mode.is_memory_only() {
            provider_runtime.usage_writer =
                ProviderUsageWriter::start(parts.session_runtime.state_dir.clone());
        }
        let harness = Self {
            runtime_io: parts.runtime_io,
            session_runtime: parts.session_runtime,
            config: parts.config,
            tool_routing: ToolRoutingState {
                registry: ToolRegistry::new(),
                action_registry: ActionRegistry::new(),
                internal_tool_handlers: Vec::new(),
                hidden_internal_tools: HashSet::new(),
                tool_runtime: ToolRuntimeState::default(),
            },
            agent_runtime: AgentRuntimeState {
                agent_registry: AgentRegistryState {
                    agents: HashMap::new(),
                    agent_routes: HashMap::new(),
                    next_runtime_incarnation: 1,
                    next_initialization_id: 1,
                    accounting_runtime_id: accounting_runtime_id(rand::random::<u64>()),
                    id_rng: StdRng::from_entropy(),
                    creator_topology: AgentCreatorTopology::default(),
                    cost_ledger: AgentCostLedger::default(),
                    precommitted_starts: HashSet::new(),
                    session_loaded: HashSet::new(),
                    session_ever_loaded: HashSet::new(),
                    roster_loaded: HashSet::new(),
                    roster_ever_loaded: HashSet::new(),
                    roster_durable_ever_loaded: HashSet::new(),
                    roster_valid: true,
                    pending_operator_unloads: HashMap::new(),
                    #[cfg(test)]
                    unload_result_after_retirement: false,
                    navigation_modes: HashMap::new(),
                    stopped_ids: HashSet::new(),
                    restored_unavailable: HashMap::new(),
                    pending_builtin_delegates: HashMap::new(),
                    pending_start_requests: VecDeque::new(),
                    start_coordinator: StartCoordinator::new(),
                },
                agent_watch: AgentWatchState::default(),
                subagents: SubagentToolState::with_input_wait_timeout_bounds(
                    parts.input_wait_timeout_bounds,
                ),
                agent_runtime_indicators: HashMap::new(),
            },
            prompt_coordination: PromptCoordinationState {
                provider_admission: Default::default(),
                prompt_runtime: PromptRuntimeState::default(),
                compaction_runtime: CompactionRuntimeState::default(),
                standalone_accounting: StandaloneExecutionAccountingState::default(),
                context_discovery: ContextDiscoveryState::new(
                    initial_session_id,
                    parts.system_prompt_templates,
                ),
                pending_notices: PendingPromptNoticeState::default(),
                canceled_prompts: HashSet::new(),
            },
            ui_runtime: UiRuntimeState::default(),
            peer_messaging: PeerMessagingState::default(),
            extensions: ExtensionRuntimeState::default(),
            provider_runtime,
        };
        if let Some(owner) = harness.session_runtime.persistence_owner.as_ref() {
            let tx = harness.runtime_io.tx.clone();
            owner.set_operational_wake(Arc::new(move || {
                let _ = tx.send(HarnessEvent::Command(
                    HarnessCommand::SemanticPersistenceProgress,
                ));
            }));
        }
        harness
    }
    #[cfg(any(test, feature = "echo-agent"))]
    pub(crate) fn new_with_provider(
        state_dir: impl Into<PathBuf>,
        dirs: tau_config::settings::TauDirs,
        provider_runner: ProviderRunner,
        tools: Vec<InProcessTool>,
        eager_session_id: &str,
        eager_session_start_reason: tau_proto::SessionStartReason,
        storage_mode: crate::HarnessStorageMode,
    ) -> Result<Self, HarnessError> {
        Self::new_with_provider_and_internal_tools(
            state_dir,
            dirs,
            provider_runner,
            tools,
            TestProviderHarnessStartup {
                session_id: eager_session_id,
                reason: eager_session_start_reason,
                storage_mode,
                internal_tool_handlers: Vec::new(),
                #[cfg(test)]
                before_session_init: None,
            },
        )
    }
    #[cfg(any(test, feature = "echo-agent"))]
    pub(crate) fn new_with_provider_and_internal_tools(
        state_dir: impl Into<PathBuf>,
        dirs: tau_config::settings::TauDirs,
        provider_runner: ProviderRunner,
        tools: Vec<InProcessTool>,
        startup: TestProviderHarnessStartup<'_>,
    ) -> Result<Self, HarnessError> {
        Self::start_with_provider(state_dir, dirs, provider_runner, tools, startup, ())
            .map(|(h, _)| h)
    }

    #[cfg(any(test, feature = "echo-agent"))]
    pub(crate) fn start_with_provider<A>(
        state_dir: impl Into<PathBuf>,
        dirs: tau_config::settings::TauDirs,
        provider_runner: ProviderRunner,
        tools: Vec<InProcessTool>,
        startup: TestProviderHarnessStartup<'_>,
        admission: A,
    ) -> Result<(Self, A), HarnessError> {
        let TestProviderHarnessStartup {
            session_id: eager_session_id,
            reason: eager_session_start_reason,
            storage_mode,
            internal_tool_handlers,
            #[cfg(test)]
            before_session_init,
        } = startup;
        let launch = HarnessSessionLaunch {
            mode: HarnessSessionLaunchMode::from_reason(eager_session_start_reason),
            storage_mode,
        }
        .validate()?;
        let storage_mode = launch.storage_mode;
        let state_dir = state_dir.into();
        let harness_settings = crate::settings::load_harness_settings_without_environment(&dirs)
            .map_err(|error| HarnessError::Participant(error.to_string()))?;
        let blob_socket = blob_socket(
            harness_settings.startup.use_forwarded_blobs && !storage_mode.is_memory_only(),
        )?;
        let sessions_dir = tau_config::settings::sessions_dir_of(&state_dir);
        let (tx, rx) = mpsc::channel();
        let (component_ingress, component_ingress_tx) =
            ComponentIngress::new(tx.clone(), ComponentIngressCapacity::One);
        let bus = EventBus::new();
        // Lazy: only the eager session's tree is needed up front
        // (loaded below via `store.load_session`); other sessions
        // load on first access. Avoids a startup walk over every
        // historical session dir.
        let (store, agent_store, persistence_owner) =
            Self::open_startup_stores(&state_dir, &sessions_dir, storage_mode, false)?;

        let project_root = if storage_mode.is_memory_only() {
            if state_dir.is_dir() {
                state_dir.canonicalize()?
            } else {
                state_dir
                    .parent()
                    .ok_or_else(|| {
                        HarnessError::Participant("test state directory has no parent".to_owned())
                    })?
                    .canonicalize()?
            }
        } else {
            let project_root = state_dir.join("test-project");
            std::fs::create_dir_all(&project_root)?;
            project_root.canonicalize()?
        };
        let (system_prompt_templates, prompt_template_load_warnings) =
            load_system_prompt_templates(dirs.config_dir.as_deref());
        let LoadedRoles {
            roles: available_roles,
            role_overrides,
            selected_role,
            role_groups: available_role_groups,
            missing_default_role,
        } = load_roles(&harness_settings);
        let custom_prompts = harness_settings
            .custom_prompts
            .iter()
            .map(|prompt| tau_proto::HarnessCustomPrompt {
                id: prompt.id.clone(),
                text: prompt.text.clone(),
            })
            .collect();
        if available_roles.is_empty() {
            return Err(HarnessError::Participant(
                "no roles are enabled; enable at least one role in harness.yaml or with --enable-role <role>".to_owned(),
            ));
        }
        let selected_model = select_model_for_role(
            &harness_settings.provider_aliases,
            &HashMap::new(),
            &available_roles,
            &selected_role,
        );
        Self::bind_agent_load_policy(
            persistence_owner.as_deref(),
            &project_root,
            &harness_settings.agent_history.load,
        );
        let mut store = store;
        let mut launch = launch;
        if storage_mode.is_durable() {
            let status = Self::prepare_selected_session(
                &mut store,
                &agent_store,
                eager_session_id,
                launch.mode,
            )?;
            launch.mode = launch.mode.resolve(status);
        } else if launch.mode.is_resume() {
            let _ = store.lock_and_load_existing_session(eager_session_id)?;
        } else {
            let _ = store.lock_and_load_session(eager_session_id)?;
        }
        if launch.mode.is_resume() {
            Self::create_resumed_harness_log_after_lock(
                &sessions_dir,
                eager_session_id,
                storage_mode,
            )?;
        }
        crate::retention_cleanup::spawn_retention_cleanup(
            crate::retention_cleanup::RetentionCleanup {
                harness_tx: tx.clone(),
                memory_only: storage_mode.is_memory_only(),
                blob_retention: harness_settings.blob_retention(),
                local_blobs: blob_socket.is_none(),
                state_dir: state_dir.clone(),
                sessions_dir: sessions_dir.clone(),
                session_persistence: storage_mode.session_persistence(),
                agent_persistence: if storage_mode.is_memory_only() {
                    tau_core::AgentPersistenceMode::Ephemeral
                } else {
                    tau_core::AgentPersistenceMode::Durable
                },
                current_session: SessionId::parse(eager_session_id)
                    .expect("known-safe SessionId must be valid"),
                session_retention: harness_settings.session_retention(),
                agent_retention: harness_settings.agent_retention(),
                diagnostic_retention: harness_settings.diagnostic_retention(),
            },
        );
        let harness = Self::from_base_parts(HarnessBaseParts {
            runtime_io: RuntimeIoState {
                ui_alerts: None,
                codemode: CodemodeRuntime::new(&harness_settings.startup.codemode),
                blobs: None,
                sharing: None,
                blob_socket,
                sockets: Default::default(),
                tx,
                rx,
                component_ingress_tx,
                component_ingress,
                pending_runtime_event: None,
                turn_floor_release: None,
                transcripts: idle_transcript::Sweep::new(),
                delegates: Default::default(),
                idle_session: IdleSession::new(harness_settings.session_idle_shutdown()),
                #[cfg(test)]
                runtime_event_receive_cut: None,
                bus,
                event_log: EventLog::new(),
                replayable_harness_notices: Vec::new(),
                protocol_version_skew_warned: HashSet::new(),
                last_live_egress_lag_warning: None,
                live_egress_lag_warning_active: false,
                debug_log: None,
                debug_log_poisoned: false,
                provider_terminal_timing: Default::default(),
                publication: PublicationState::default(),
            },
            session_runtime: SessionRuntimeState {
                retired_storage: Default::default(),
                message_routing: Default::default(),
                history: Default::default(),
                persistence_owner,
                state_dir: state_dir.clone(),
                store,
                agent_store,
                storage_mode,
                exact_socket_session_required: false,
                project_root,
                current_session_id: eager_session_id
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                current_session_generation: SessionGeneration::default(),
                current_session_start_reason: launch.mode.reason(),
                publishing_timer_presets: false,
                retry_timer_presets: false,
                session_started_delivered: None,
                binding_started_at: None,
                pending_timer_presets: Default::default(),
                shutdown_published: false,
                lifecycle_messages: Vec::new(),
                user_interaction_order: HashMap::new(),
                next_user_interaction_order: 1,
                turn_state: TurnState::Idle,
                current_session_state: CurrentSessionState::default(),
            },
            config: HarnessConfigState {
                provider_settings_snapshots: BTreeMap::new(),
                accepted_harness_settings: harness_settings.clone(),
                available_roles,
                disabled_role_reasons: HashMap::new(),
                available_role_groups,
                custom_prompts,
                role_overrides,
                tool_policy: harness_settings.tool_policy.clone(),
                selected_role,
                selected_model,
                agent_id_template: harness_settings.agent_id_template.clone(),
                agent_display_name_template: harness_settings.agent_display_name_template.clone(),
            },
            input_wait_timeout_bounds: harness_settings.wait_timeout_bounds(),
            provider_cache_refresh: harness_settings.provider_cache_refresh,
            system_prompt_templates,
        });

        harness
            .finish_startup(admission, |harness, _| {
                if storage_mode.is_durable() {
                    // Debug log lives next to the eager-init session's events
                    // file so the session dir stays self-contained:
                    // `events.cbor` + `events.jsonl` + `meta.json` + `lock`.
                    let _ = harness.enable_debug_log(&sessions_dir.join(eager_session_id))?;
                }

                harness.install_internal_tool_handlers(internal_tool_handlers);
                let session_start_reason = harness.session_runtime.current_session_start_reason;
                let resumed = session_start_reason == tau_proto::SessionStartReason::Resume;
                let required_restore_roles = if resumed {
                    harness.required_tool_roles_before_restore()?
                } else {
                    Vec::new()
                };
                if resumed && required_restore_roles.is_empty() {
                    harness.rehydrate_agents_from_session()?;
                } else if !resumed {
                    harness.restore_existing_session_accounting_without_runtime_rehydration();
                }
                harness.publish_current_session_dir();

                let own_pid = std::process::id();
                let mut next_iid = instance_id_factory();

                // Provider
                let provider_spawn = spawn_in_process(
                    "provider",
                    ClientKind::Provider,
                    provider_runner,
                    &harness.runtime_io.tx,
                    &harness.runtime_io.component_ingress_tx,
                )?;
                let provider_conn_id = provider_spawn.connection_id.clone();
                harness
                    .extensions
                    .staged_connects
                    .push_back(ExtensionConnectCommand {
                    entry: ExtensionEntry {
                        name: tau_proto::ExtensionName::parse("provider").expect(
                            "built-in provider name must satisfy the extension identifier grammar",
                        ),
                        instance_id: next_iid(),
                        connection_id: provider_conn_id,
                        kind: ClientKind::Provider,
                        peer_capabilities: Default::default(),
                        build_identity: None,
                        tool_prefix: None,
                        require: true,
                        respawn_allowed: true,
                        pid: Some(own_pid),
                        in_process_thread: Some(provider_spawn.thread),
                        supervised_config: None,
                        secrets: BTreeMap::new(),
                        absent_optional_secrets: Default::default(),
                        restart_attempt: 0,
                        state: ExtensionState::Spawning,
                        protocol_io: provider_spawn.protocol_io,
                    },
                    origin: ConnectionOrigin::Supervised,
                    writer_tx: provider_spawn.writer_tx,
                    initialized_ack: provider_spawn.initialized_ack,
                    supervised_writer: None,
                    replaces: None,
                });

                // Caller-supplied in-process tools.
                for tool in tools {
                    let project_root = harness.session_runtime.project_root.clone();
                    let tool_spawn = spawn_in_process(
                        tool.name,
                        ClientKind::Tool,
                        move |reader, writer| (tool.runner)(reader, writer, project_root),
                        &harness.runtime_io.tx,
                        &harness.runtime_io.component_ingress_tx,
                    )?;
                    let conn_id = tool_spawn.connection_id.clone();
                    harness
                        .extensions
                        .staged_connects
                        .push_back(ExtensionConnectCommand {
                        entry: ExtensionEntry {
                            name: tau_proto::ExtensionName::parse(tool.name).expect(
                                "built-in tool name must satisfy the extension identifier grammar",
                            ),
                            instance_id: next_iid(),
                            connection_id: conn_id,
                            kind: ClientKind::Tool,
                            peer_capabilities: Default::default(),
                            build_identity: None,
                            tool_prefix: tool.tool_prefix,
                            require: true,
                            respawn_allowed: true,
                            pid: Some(own_pid),
                            in_process_thread: Some(tool_spawn.thread),
                            supervised_config: None,
                            secrets: BTreeMap::new(),
                            absent_optional_secrets: Default::default(),
                            restart_attempt: 0,
                            state: ExtensionState::Spawning,
                            protocol_io: tool_spawn.protocol_io,
                        },
                        origin: ConnectionOrigin::Supervised,
                        writer_tx: tool_spawn.writer_tx,
                        initialized_ack: tool_spawn.initialized_ack,
                        supervised_writer: None,
                        replaces: None,
                    });
                }

                harness.queue_staged_connects()?;
                harness.wait_for_extensions_ready()?;
                harness.emit_unavailable_role_model_warnings();
                harness.emit_main_priority_warnings();
                harness.emit_prompt_template_configuration_warnings(prompt_template_load_warnings);
                #[cfg(test)]
                harness.register_harness_tools();
                harness.publish_delegate_roles_context();
                harness.check_config_exists();
                harness.emit_missing_default_role(missing_default_role);
                #[cfg(test)]
                if let Some(before_session_init) = before_session_init {
                    before_session_init(harness);
                }

                for role in &required_restore_roles {
                    harness
                        .validate_required_tools_for_role(role)
                        .map_err(HarnessError::Participant)?;
                }
                if !required_restore_roles.is_empty() {
                    harness.rehydrate_agents_from_session()?;
                }
                harness.validate_startup_required_tools()?;

                // Eager session init for the default session. INTENTIONAL —
                // do NOT "simplify" this to lazy-on-first-prompt.
                //
                // Reasons this is a design choice, not dead weight:
                //
                // 1. **Pre-warm AGENTS.md and skill discovery.** The default
                //    session is the fallback when a caller (embedded or socket)
                //    doesn't specify one, and even when callers pick their own
                //    `chat-<ts>` id they still benefit: ext-shell has already
                //    walked the user agent roots + the cwd ancestor chain once,
                //    so the second init is cache-warm.
                //
                // 2. **Surface discovery before the first prompt.** The CLI
                //    prints "loaded: …" as events arrive; doing this at startup
                //    gives the user visible confirmation that their AGENTS.md
                //    was found — before they type anything — instead of
                //    bundling that feedback into the first agent response.
                //
                // 3. **Fail loudly at startup, not mid-first-turn.** If a
                //    provider hangs or the discovery logic panics, the process
                //    hits `SessionInitTimeout` here rather than appearing to
                //    accept the first prompt and then silently stalling.
                //
                // Every past agent that touched this code has "noticed" that
                // the CLI uses `chat-<ts>` session ids and concluded the eager
                // init is wasted work. It isn't. Please resist the urge.
                harness.start_session_init(
                    eager_session_id
                        .parse::<tau_proto::SessionId>()
                        .expect("known-safe SessionId must be valid"),
                    session_start_reason,
                );
                harness.wait_for_session_init()?;
                harness.activate_replayed_prompt_occurrences();
                harness.ensure_selected_role_available_after_required_skill_validation()?;
                if resumed {
                    harness.resume_restored_manual_compactions();
                    harness.finalize_restored_standalone_costs();
                }
                Ok(())
            })
            .map(|(h, _, a)| (h, a))
    }
    /// Creates a harness from configuration, spawning real child processes.
    pub(crate) fn from_config(
        config: &Config,
        state_dir: impl Into<PathBuf>,
        dirs: tau_config::settings::TauDirs,
        eager_session_id: &str,
        eager_session_start_reason: tau_proto::SessionStartReason,
        storage_mode: crate::HarnessStorageMode,
        environment: Option<SecretSources>,
    ) -> Result<Self, HarnessError> {
        let mut initial_client_error_stream = None;
        Self::start_with_admission(
            config,
            state_dir,
            dirs,
            eager_session_id,
            HarnessSessionLaunch {
                mode: HarnessSessionLaunchMode::from_reason(eager_session_start_reason),
                storage_mode,
            },
            HarnessStartupInputs {
                admission: (),
                exit_on_disconnect: false,
                initial_client: None,
                internal_tool_handlers: Vec::new(),
                environment: environment.map(Ok),
                extra_agents_dirs: Vec::new(),
                memory_only_agent_store: false,
                project_root: std::env::current_dir()?.canonicalize()?,
                extension_stderr_mirror: None,
                #[cfg(test)]
                before_session_init: None,
            },
            &mut initial_client_error_stream,
        )
        .map(|(harness, _, _)| harness)
    }
    /// Keep the listener alive on success but withdraw it before closing
    /// transports on startup failure. Embedded callers have no admission.
    fn finish_startup<A>(
        mut self,
        admission: A,
        setup: impl FnOnce(&mut Self, &mut Option<ConnectionId>) -> Result<(), HarnessError>,
    ) -> Result<(Self, Option<ConnectionId>, A), HarnessError> {
        let mut initial_client_id = None;
        if let Err(error) = setup(&mut self, &mut initial_client_id) {
            drop(admission);
            self.send_startup_disconnect_to_initial_client(initial_client_id.as_ref(), &error);
            self.abort_startup();
            return Err(error);
        }
        Ok((self, initial_client_id, admission))
    }

    pub(crate) fn start_with_admission<A>(
        config: &Config,
        state_dir: impl Into<PathBuf>,
        dirs: tau_config::settings::TauDirs,
        eager_session_id: &str,
        launch: HarnessSessionLaunch,
        startup_inputs: HarnessStartupInputs<A>,
        initial_client_error_stream: &mut Option<InitialClientStartupErrorOutput>,
    ) -> Result<(Self, Option<ConnectionId>, A), HarnessError> {
        let launch = launch.validate()?;
        tracing::debug!(target: "tau_harness::startup", eager_session_id, "constructing harness from config");
        let state_dir = state_dir.into();
        let HarnessStartupInputs {
            admission,
            exit_on_disconnect,
            mut initial_client,
            internal_tool_handlers,
            environment,
            extra_agents_dirs,
            memory_only_agent_store,
            project_root,
            extension_stderr_mirror,
            #[cfg(test)]
            before_session_init,
        } = startup_inputs;
        let (harness, startup) = Self::build_configured_harness(
            config,
            state_dir,
            dirs,
            eager_session_id,
            HarnessConstructionInputs {
                startup_log: match &mut initial_client {
                    Some(InitialClient::Stdio { startup_log }) => startup_log.take(),
                    _ => None,
                },
                launch,
                environment: environment.transpose()?,
                extra_agents_dirs,
                memory_only_agent_store,
                project_root,
            },
        )?;
        harness.finish_startup(admission, |harness, initial_client_id| {
            harness.extensions.stderr_mirror = extension_stderr_mirror;
            harness.ui_runtime.exit_on_disconnect = exit_on_disconnect;
            harness.install_internal_tool_handlers(internal_tool_handlers);

            let session_start_reason = harness.session_runtime.current_session_start_reason;
            let resumed = session_start_reason == tau_proto::SessionStartReason::Resume;
            let required_restore_roles = if resumed {
                harness.required_tool_roles_before_restore()?
            } else {
                Vec::new()
            };
            if resumed && required_restore_roles.is_empty() {
                harness.rehydrate_agents_from_session()?;
            } else if !resumed {
                harness.restore_existing_session_accounting_without_runtime_rehydration();
            }
            *initial_client_id =
                harness.accept_initial_client(initial_client, initial_client_error_stream)?;
            if initial_client_id.is_some() {
                harness.wait_for_initial_ui_subscribe()?;
            }
            harness.publish_current_session_dir();
            harness.emit_extension_startup_diagnostics(&config.extension_startup_diagnostics);
            harness.emit_extension_startup_diagnostics(&startup.extension_secrets.diagnostics);

            harness.spawn_configured_extensions(
                config,
                &startup.sessions_dir,
                eager_session_id,
                &startup.extension_secrets,
                startup.started_at,
            )?;
            harness.wait_for_extensions_ready()?;
            harness.emit_unavailable_role_model_warnings();
            harness.emit_main_priority_warnings();
            harness.emit_prompt_template_configuration_warnings(startup.prompt_template_load_warnings);
            tracing::debug!(target: "tau_harness::startup", elapsed_ms = startup.started_at.elapsed().as_millis(), "extensions ready");
            #[cfg(test)]
            harness.register_harness_tools();
            harness.publish_delegate_roles_context();
            tracing::debug!(target: "tau_harness::startup", elapsed_ms = startup.started_at.elapsed().as_millis(), "harness tools registered");
            if !config.explicit_harness_config {
                harness.check_config_exists();
            }
            harness.emit_missing_default_role(startup.missing_default_role);
            tracing::debug!(target: "tau_harness::startup", elapsed_ms = startup.started_at.elapsed().as_millis(), "config checks complete");
            #[cfg(test)]
            if let Some(before_session_init) = before_session_init {
                before_session_init(harness);
            }

            for role in &required_restore_roles {
                harness
                    .validate_required_tools_for_role(role)
                    .map_err(HarnessError::Participant)?;
            }
            if !required_restore_roles.is_empty() {
                harness.rehydrate_agents_from_session()?;
            }
            harness.validate_startup_required_tools()?;

            harness.start_session_init(
                eager_session_id
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                session_start_reason,
            );
            tracing::debug!(target: "tau_harness::startup", elapsed_ms = startup.started_at.elapsed().as_millis(), "session init started");
            harness.wait_for_session_init()?;
            harness.ensure_selected_role_available_after_required_skill_validation()?;
            harness.activate_replayed_prompt_occurrences();
            if resumed {
                harness.resume_restored_manual_compactions();
                harness.finalize_restored_standalone_costs();
            }
            tracing::debug!(target: "tau_harness::startup", elapsed_ms = startup.started_at.elapsed().as_millis(), "session init complete");
            Ok(())
        })
    }
    fn build_configured_harness(
        config: &Config,
        state_dir: PathBuf,
        dirs: tau_config::settings::TauDirs,
        eager_session_id: &str,
        construction: HarnessConstructionInputs,
    ) -> Result<(Self, ConfiguredHarnessStartup), HarnessError> {
        let startup_started_at = Instant::now();
        let sessions_dir = tau_config::settings::sessions_dir_of(&state_dir);
        let (harness, missing_default_role, extension_secrets, prompt_template_load_warnings) =
            Self::open_configured_harness(
                config,
                state_dir,
                sessions_dir.clone(),
                dirs,
                eager_session_id,
                construction,
            )?;
        Ok((
            harness,
            ConfiguredHarnessStartup {
                sessions_dir,
                extension_secrets,
                missing_default_role,
                prompt_template_load_warnings,
                started_at: startup_started_at,
            },
        ))
    }
    pub(super) fn resolve_startup_extension_secrets(
        config: &Config,
        state_dir: &Path,
        secret_sources: &SecretSources,
        provider_bound_names: &BTreeMap<String, BTreeSet<String>>,
    ) -> Result<ResolvedExtensionSecrets, HarnessError> {
        resolve_extension_secrets_excluding(config, state_dir, secret_sources, provider_bound_names)
            .map_err(Into::into)
    }
    fn open_configured_harness(
        config: &Config,
        state_dir: PathBuf,
        sessions_dir: PathBuf,
        dirs: tau_config::settings::TauDirs,
        eager_session_id: &str,
        construction: HarnessConstructionInputs,
    ) -> Result<
        (
            Self,
            Option<MissingDefaultRole>,
            ResolvedExtensionSecrets,
            Vec<String>,
        ),
        HarnessError,
    > {
        let HarnessConstructionInputs {
            startup_log,
            launch,
            environment,
            extra_agents_dirs,
            memory_only_agent_store,
            project_root,
        } = construction;
        let startup_started_at = Instant::now();
        let sharing = crate::sharing::validate_startup(
            &config.harness_settings.startup,
            &state_dir,
            launch.storage_mode.is_memory_only(),
        )
        .map_err(|error| HarnessError::Participant(error.to_string()))?;
        // Let durable stores create and sync missing state directory entries.
        if memory_only_agent_store
            && launch.storage_mode == crate::HarnessStorageMode::SessionEphemeral
        {
            std::fs::create_dir_all(&state_dir)?;
        }
        tracing::debug!(target: "tau_harness::startup", elapsed_ms = startup_started_at.elapsed().as_millis(), "opening session store");
        let (store, agent_store, persistence_owner) = Self::open_startup_stores(
            &state_dir,
            &sessions_dir,
            launch.storage_mode,
            memory_only_agent_store,
        )?;
        tracing::debug!(target: "tau_harness::startup", elapsed_ms = startup_started_at.elapsed().as_millis(), "session store opened");
        let ignore_startup_environment = environment.is_none();
        let secret_sources = environment.unwrap_or_default();
        let ProviderStartupSnapshot {
            settings: provider_settings_snapshots,
            bound_names: provider_bound_names,
            diagnostics: provider_diagnostics,
            skipped_extensions: provider_skipped_extensions,
        } = if launch.storage_mode.is_memory_only() {
            provider_startup::snapshot_memory_only_provider_settings(
                config,
                dirs.config_dir.as_deref(),
                &state_dir,
            )?
        } else {
            provider_startup::snapshot_and_materialize_named_provider_credentials(
                config,
                dirs.config_dir.as_deref(),
                &state_dir,
                &secret_sources,
            )?
        };
        let mut extension_secrets = Self::resolve_startup_extension_secrets(
            config,
            &state_dir,
            &secret_sources,
            &provider_bound_names,
        )?;
        extension_secrets.diagnostics.extend(provider_diagnostics);
        extension_secrets
            .skipped_extensions
            .extend(provider_skipped_extensions);
        let harness_settings = config.harness_settings.clone();
        let roles = Self::load_startup_roles(&harness_settings)?;
        let (system_prompt_templates, prompt_template_load_warnings) =
            load_system_prompt_templates(dirs.config_dir.as_deref());
        let missing_default_role = roles.missing_default_role.clone();
        let session_retention = harness_settings.session_retention();
        let agent_retention = harness_settings.agent_retention();
        let diagnostic_retention = harness_settings.diagnostic_retention();
        let storage_mode = launch.storage_mode;
        let retention_state_dir = state_dir.clone();
        tracing::debug!(target: "tau_harness::startup", selected_model = ?roles.selected_model, elapsed_ms = startup_started_at.elapsed().as_millis(), "harness settings loaded");
        let mut harness = Self::assemble_startup_harness(StartupHarnessParts {
            state_dir,
            system_prompt_templates,
            store,
            agent_store,
            persistence_owner,
            eager_session_id: eager_session_id.to_owned(),
            launch,
            harness_settings,
            roles,
            project_root,
        })?;
        if let Some(mut pending) = startup_log {
            use std::io::{Error, Seek as _};

            // Only this child knows that Create succeeded. Keep the final
            // descriptor in the daemon so logging survives UI detachment.
            let path = crate::harness_log_path(&sessions_dir, eager_session_id);
            std::fs::create_dir_all(path.parent().expect("session log parent"))?;
            let mut log = OpenOptions::new().create(true).append(true).open(path)?;
            let _stderr = std::io::stderr().lock();
            rustix::stdio::dup2_stderr(&log).map_err(Error::from)?;
            pending.rewind()?;
            std::io::copy(&mut pending, &mut log)?;
        }
        if let Some(plan) = sharing {
            harness.runtime_io.sharing =
                Some(plan.join(&retention_state_dir, config.harness_settings.blob_limits)?);
        }
        harness.config.provider_settings_snapshots = provider_settings_snapshots;
        if !ignore_startup_environment {
            // Keep HOME intact for shell-side project discovery: it excludes
            // the user's roots when the workdir is below their home directory.
            let ambient = std::env::var_os(crate::EXPLICIT_AGENTS_DIRS_ONLY_ENV).is_none();
            let environment = ambient
                .then(|| std::env::var_os("TAU_AGENTS_DIRS"))
                .flatten();
            let extra_agents_dirs = environment
                .iter()
                .flat_map(std::env::split_paths)
                .chain(extra_agents_dirs)
                .filter(|path| !path.as_os_str().is_empty())
                .map(std::path::absolute)
                .collect::<Result<Vec<_>, _>>()?;
            for path in &extra_agents_dirs {
                if path.to_str().is_none()
                    || path
                        .canonicalize()
                        .is_ok_and(|resolved| resolved.to_str().is_none())
                {
                    return Err(HarnessError::Participant(format!(
                        "additional agents directory {path:?} must have a UTF-8 path (TAU_AGENTS_DIRS or --agents-dir)"
                    )));
                }
            }
            harness.capture_user_roots(dirs::home_dir(), ambient, extra_agents_dirs);
        }
        harness.extensions.enabled_names = config
            .extensions
            .keys()
            .cloned()
            .chain(
                config
                    .extension_startup_diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.extension.clone()),
            )
            .collect();
        harness.prepare_initial_session_storage(
            &sessions_dir,
            eager_session_id,
            startup_started_at,
        )?;
        crate::retention_cleanup::spawn_retention_cleanup(
            crate::retention_cleanup::RetentionCleanup {
                harness_tx: harness.runtime_io.tx.clone(),
                memory_only: storage_mode.is_memory_only(),
                blob_retention: harness.config.accepted_harness_settings.blob_retention(),
                local_blobs: harness.runtime_io.blob_socket.is_none(),
                state_dir: retention_state_dir,
                sessions_dir: sessions_dir.clone(),
                session_persistence: storage_mode.session_persistence(),
                agent_persistence: if storage_mode.is_memory_only() || memory_only_agent_store {
                    tau_core::AgentPersistenceMode::Ephemeral
                } else {
                    tau_core::AgentPersistenceMode::Durable
                },
                current_session: SessionId::parse(eager_session_id)
                    .expect("known-safe SessionId must be valid"),
                session_retention,
                agent_retention,
                diagnostic_retention,
            },
        );
        Ok((
            harness,
            missing_default_role,
            extension_secrets,
            prompt_template_load_warnings,
        ))
    }
    fn open_startup_stores(
        state_dir: &Path,
        sessions_dir: &Path,
        storage_mode: crate::HarnessStorageMode,
        memory_only_agent_store: bool,
    ) -> Result<
        (
            SessionStore,
            AgentStore,
            Option<Arc<tau_core::SemanticPersistenceOwner>>,
        ),
        HarnessError,
    > {
        let durable_session = !storage_mode.is_ephemeral();
        let durable_agents = !storage_mode.is_memory_only() && !memory_only_agent_store;
        let persistence_owner = (durable_session || durable_agents)
            .then(|| {
                tau_core::SemanticPersistenceOwner::new(Default::default())
                    .map(Arc::new)
                    .map_err(|error| HarnessError::Participant(error.to_string()))
            })
            .transpose()?;
        let store = if storage_mode.is_ephemeral() {
            SessionStore::open_ephemeral(sessions_dir)?
        } else {
            SessionStore::open_managed(
                sessions_dir,
                persistence_owner
                    .as_ref()
                    .expect("durable session has owner")
                    .clone(),
            )?
        };
        let agent_store = if storage_mode.is_memory_only() || memory_only_agent_store {
            AgentStore::open_memory_only(state_dir.join("agents"))
        } else {
            AgentStore::open_managed(
                state_dir.join("agents"),
                persistence_owner
                    .as_ref()
                    .expect("durable agent has owner")
                    .clone(),
            )?
        };
        Ok((store, agent_store, persistence_owner))
    }
    fn load_startup_roles(
        harness_settings: &tau_config::settings::HarnessSettings,
    ) -> Result<StartupRoles, HarnessError> {
        let LoadedRoles {
            roles: available_roles,
            role_overrides,
            selected_role,
            role_groups: available_role_groups,
            missing_default_role,
        } = load_roles(harness_settings);
        if available_roles.is_empty() {
            return Err(HarnessError::Participant(
                "no roles are enabled; enable at least one role in harness.yaml or with --enable-role <role>".to_owned(),
            ));
        }
        let selected_model = select_model_for_role(
            &harness_settings.provider_aliases,
            &HashMap::new(),
            &available_roles,
            &selected_role,
        );
        Ok(StartupRoles {
            available_roles,
            role_overrides,
            selected_role,
            available_role_groups,
            missing_default_role,
            selected_model,
        })
    }
    /// Admits selected persisted state before agent recovery or startup
    /// publication.
    fn prepare_selected_session(
        store: &mut SessionStore,
        agents: &AgentStore,
        session_id: &str,
        mode: HarnessSessionLaunchMode,
    ) -> Result<tau_core::SessionPreparationStatus, HarnessError> {
        let reset_incompatible =
            matches!(mode, HarnessSessionLaunchMode::CreateOrResetIncompatible);
        if reset_incompatible && agents.is_memory_only() {
            return Err(HarnessError::Participant(
                "session reset requires durable agent storage".to_owned(),
            ));
        }
        let may_restore = matches!(
            mode,
            HarnessSessionLaunchMode::Resume
                | HarnessSessionLaunchMode::CreateOrResume
                | HarnessSessionLaunchMode::CreateOrResetIncompatible
        );
        let startup =
            (!agents.is_memory_only() && may_restore).then(|| tau_core::SessionStartupAdmission {
                agents_dir: agents.agents_dir().to_path_buf(),
                reset_incompatible,
            });
        let status = store.prepare_session_for_startup(session_id, mode.preparation(), startup)?;
        if let tau_core::SessionPreparationStatus::Reset { previous_protocol } = status {
            let previous = previous_protocol.map_or_else(
                || "unmarked legacy".to_owned(),
                |version| version.to_string(),
            );
            eprintln!(
                "tau: reset session {session_id}: journal wire protocol {previous}, harness {}; created fresh session",
                tau_proto::PROTOCOL_VERSION
            );
        }
        Ok(status)
    }

    fn assemble_startup_harness(mut parts: StartupHarnessParts) -> Result<Self, HarnessError> {
        let blob_socket = blob_socket(
            parts.harness_settings.startup.use_forwarded_blobs
                && !parts.launch.storage_mode.is_memory_only(),
        )?;
        Self::bind_agent_load_policy(
            parts.persistence_owner.as_deref(),
            &parts.project_root,
            &parts.harness_settings.agent_history.load,
        );
        if parts.launch.storage_mode.is_durable() {
            let status = Self::prepare_selected_session(
                &mut parts.store,
                &parts.agent_store,
                &parts.eager_session_id,
                parts.launch.mode,
            )?;
            parts.launch.mode = parts.launch.mode.resolve(status);
        } else if parts.launch.mode.is_resume() {
            let _ = parts
                .store
                .lock_and_load_existing_session(&parts.eager_session_id)?;
        } else {
            let _ = parts.store.lock_and_load_session(&parts.eager_session_id)?;
        }
        if parts.launch.mode.is_resume() {
            let sessions_dir = parts.store.sessions_dir().to_path_buf();
            Self::create_resumed_harness_log_after_lock(
                &sessions_dir,
                &parts.eager_session_id,
                parts.launch.storage_mode,
            )?;
        }
        let (tx, rx) = mpsc::channel();
        let (component_ingress, component_ingress_tx) =
            ComponentIngress::new(tx.clone(), ComponentIngressCapacity::One);
        let bus = EventBus::new();
        let custom_prompts = parts
            .harness_settings
            .custom_prompts
            .iter()
            .map(|prompt| tau_proto::HarnessCustomPrompt {
                id: prompt.id.clone(),
                text: prompt.text.clone(),
            })
            .collect();
        Ok(Self::from_base_parts(HarnessBaseParts {
            runtime_io: RuntimeIoState {
                ui_alerts: None,
                codemode: CodemodeRuntime::new(&parts.harness_settings.startup.codemode),
                blobs: None,
                sharing: None,
                blob_socket,
                sockets: Default::default(),
                tx,
                rx,
                component_ingress_tx,
                component_ingress,
                pending_runtime_event: None,
                turn_floor_release: None,
                transcripts: idle_transcript::Sweep::new(),
                delegates: Default::default(),
                idle_session: IdleSession::new(parts.harness_settings.session_idle_shutdown()),
                #[cfg(test)]
                runtime_event_receive_cut: None,
                bus,
                event_log: EventLog::new(),
                replayable_harness_notices: Vec::new(),
                protocol_version_skew_warned: HashSet::new(),
                last_live_egress_lag_warning: None,
                live_egress_lag_warning_active: false,
                debug_log: None,
                debug_log_poisoned: false,
                provider_terminal_timing: Default::default(),
                publication: PublicationState::default(),
            },
            session_runtime: SessionRuntimeState {
                retired_storage: Default::default(),
                message_routing: Default::default(),
                history: Default::default(),
                persistence_owner: parts.persistence_owner,
                state_dir: parts.state_dir,
                store: parts.store,
                agent_store: parts.agent_store,
                storage_mode: parts.launch.storage_mode,
                exact_socket_session_required: false,
                project_root: parts.project_root,
                current_session_id: parts
                    .eager_session_id
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                current_session_generation: SessionGeneration::default(),
                current_session_start_reason: parts.launch.mode.reason(),
                publishing_timer_presets: false,
                retry_timer_presets: false,
                session_started_delivered: None,
                binding_started_at: None,
                pending_timer_presets: Default::default(),
                shutdown_published: false,
                lifecycle_messages: Vec::new(),
                user_interaction_order: HashMap::new(),
                next_user_interaction_order: 1,
                turn_state: TurnState::Idle,
                current_session_state: CurrentSessionState::default(),
            },
            config: HarnessConfigState {
                provider_settings_snapshots: BTreeMap::new(),
                accepted_harness_settings: parts.harness_settings.clone(),
                available_roles: parts.roles.available_roles,
                disabled_role_reasons: HashMap::new(),
                available_role_groups: parts.roles.available_role_groups,
                custom_prompts,
                role_overrides: parts.roles.role_overrides,
                tool_policy: parts.harness_settings.tool_policy.clone(),
                selected_role: parts.roles.selected_role,
                selected_model: parts.roles.selected_model,
                agent_id_template: parts.harness_settings.agent_id_template.clone(),
                agent_display_name_template: parts
                    .harness_settings
                    .agent_display_name_template
                    .clone(),
            },
            input_wait_timeout_bounds: parts.harness_settings.wait_timeout_bounds(),
            provider_cache_refresh: parts.harness_settings.provider_cache_refresh,
            system_prompt_templates: parts.system_prompt_templates,
        }))
    }
    /// Creates the relay target while the session store retains resume
    /// ownership. The parent CLI subsequently opens this file without `create`.
    fn create_resumed_harness_log_after_lock(
        sessions_dir: &Path,
        session_id: &str,
        storage_mode: crate::HarnessStorageMode,
    ) -> Result<(), HarnessError> {
        if !storage_mode.is_durable() {
            return Ok(());
        }
        let harness_log = crate::harness_log_path(sessions_dir, session_id);
        if let Some(parent) = harness_log.parent() {
            std::fs::create_dir_all(parent)?;
        }
        drop(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(harness_log)?,
        );
        Ok(())
    }
    pub(super) fn prepare_initial_session_storage(
        &mut self,
        sessions_dir: &Path,
        eager_session_id: &str,
        startup_started_at: Instant,
    ) -> Result<(), HarnessError> {
        if self.session_runtime.storage_mode.is_ephemeral() {
            return Ok(());
        }
        // Commit canonical existence before creating session-owned diagnostics.
        // The creating lock and directory remain incomplete scaffolding if this
        // replacement fails.
        self.session_runtime
            .store
            .record_session_meta(eager_session_id)?;
        tracing::debug!(target: "tau_harness::startup", elapsed_ms = startup_started_at.elapsed().as_millis(), "session metadata recorded");
        let _ = self.enable_debug_log(&sessions_dir.join(eager_session_id))?;
        tracing::debug!(target: "tau_harness::startup", elapsed_ms = startup_started_at.elapsed().as_millis(), "debug event log enabled");
        Ok(())
    }
}
