//! Extension lifecycle tracking and the spawn helpers used to start both
//! supervised child-process and in-process extensions.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::Instant;
use std::{fs as path_std_fs, io as path_std_io};

use tau_client::ProtocolIoMeter;
use tau_config::settings::InvalidExtensionName;
#[cfg(not(test))]
use tau_config::settings::{TauRuntimeSocketAccess, TauStateAccess};
use tau_core::ConnectionOrigin;
use tau_proto::{ClientKind, SessionId};

use crate::error::{ExtensionSpawnError, HarnessError};
use crate::event::{
    ComponentIngressSender, HarnessEvent, SupervisedWriterHandle, WriterCommand,
    spawn_reader_thread_after_initialized, spawn_supervised_writer_thread_with_isolation_tempdir,
    spawn_writer_thread,
};
use crate::extension_isolation_tempdir::ExtensionIsolationTempDir;
use crate::extension_stderr_mirror::{
    ExtensionStderrIdentity, ExtensionStderrLogger, ExtensionStderrMirror,
};
use crate::prompt::chrono_free_date;
use crate::settings::ExtensionConfig;

/// Lifecycle phase of a configured extension. Drives the
/// `extensions_all_ready()` gate that keeps user prompts queued until
/// every desired extension has finished its handshake.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExtensionState {
    /// Process spawned (or in-process thread started); no
    /// `LifecycleHello` seen yet.
    Spawning,
    /// `LifecycleHello` received; waiting for the extension to finish
    /// announcing tools/skills and emit `LifecycleReady`.
    Handshaking,
    /// `LifecycleReady` received; the extension is fully online.
    Ready,
    /// The connection dropped after at least reaching `Spawning`.
    /// Fresh prompts continue with the remaining live providers.
    Disconnected,
}

/// One admitted extension instance and its live routing state.
pub(crate) struct ExtensionEntry {
    /// Self-reported build identity from this connection's admitted Hello.
    pub(crate) build_identity: Option<tau_proto::BuildIdentity>,
    /// Stable configured extension identity.
    pub(crate) name: tau_proto::ExtensionName,
    /// Run-local extension instance identity.
    pub(crate) instance_id: tau_proto::ExtensionInstanceId,
    /// Allocated live routing identity.
    pub(crate) connection_id: tau_proto::ConnectionId,
    /// Authenticated protocol client kind.
    pub(crate) kind: ClientKind,
    /// Optional protocol authorities declared in the authenticated handshake.
    pub(crate) peer_capabilities: std::collections::BTreeSet<tau_proto::PeerCapability>,
    /// Immutable structural tool prefix assigned to this instance.
    pub(crate) tool_prefix: Option<tau_proto::ToolNamePrefix>,
    /// Whether startup requires this extension to initialize successfully.
    pub(crate) require: bool,
    /// Whether an unexpected supervised disconnect may be respawned.
    pub(crate) respawn_allowed: bool,
    /// PID of supervised child process, or current process for in-process.
    pub(crate) pid: Option<u32>,
    /// In-process extension thread handle (for bounded join on shutdown).
    pub(crate) in_process_thread: Option<InProcessThreadHandle>,
    /// Original config for supervised extensions. Present only for
    /// out-of-process children that the harness can respawn.
    pub(crate) supervised_config: Option<ExtensionConfig>,
    /// Resolved secret values authorized for this extension. Values must not be
    /// logged.
    pub(crate) secrets: std::collections::BTreeMap<String, tau_proto::SecretValue>,
    /// Instance-scoped optional absences retained across supervised respawns.
    pub(crate) absent_optional_secrets: std::collections::BTreeSet<String>,
    /// Number of restart attempts performed by the harness.
    pub(crate) restart_attempt: u32,
    /// Current lifecycle state. See `extensions_all_ready` for how this
    /// gates dispatch.
    pub(crate) state: ExtensionState,
    /// Protocol frame byte/count counters for this extension connection.
    pub(crate) protocol_io: ProtocolIoMeter,
}

/// Private one-shot ack that lets an extension reader start forwarding frames
/// after the harness has installed its bus and lifecycle state.
pub(crate) type ExtensionInitializedAck = Sender<()>;

/// Internal request for the harness loop to install an extension connection.
pub(crate) struct ExtensionConnectCommand {
    /// Lifecycle entry to insert once the bus connection exists.
    pub(crate) entry: ExtensionEntry,
    /// Bus metadata origin to report for the connection.
    pub(crate) origin: ConnectionOrigin,
    /// Writer channel owned by the bus connection sink.
    pub(crate) writer_tx: Sender<WriterCommand>,
    /// Ack that releases the reader after state installation completes.
    pub(crate) initialized_ack: ExtensionInitializedAck,
    /// Retained writer ownership for supervised child cleanup.
    pub(crate) supervised_writer: Option<SupervisedWriterHandle>,
    /// Previous connection id to replace when this is a supervised respawn.
    pub(crate) replaces: Option<tau_proto::ConnectionId>,
}

/// Result of spawning an in-process extension transport.
#[cfg_attr(not(any(test, feature = "echo-agent")), allow(dead_code))]
pub(crate) struct InProcessSpawn {
    /// Connection id assigned before the reader thread starts.
    pub(crate) connection_id: tau_proto::ConnectionId,
    /// Writer channel to install in the bus from the harness loop.
    pub(crate) writer_tx: Sender<WriterCommand>,
    /// In-process extension thread handle to join during shutdown.
    pub(crate) thread: InProcessThreadHandle,
    /// Ack that releases the reader after state installation completes.
    pub(crate) initialized_ack: ExtensionInitializedAck,
    /// Protocol frame byte/count counters shared by this extension connection.
    pub(crate) protocol_io: ProtocolIoMeter,
}

/// Result of spawning a supervised extension transport.
pub(crate) struct SupervisedSpawn {
    /// Connection id assigned before the reader thread starts.
    pub(crate) connection_id: tau_proto::ConnectionId,
    /// Writer channel to install in the bus from the harness loop.
    pub(crate) writer_tx: Sender<WriterCommand>,
    /// OS process id of the supervised child.
    pub(crate) child_pid: u32,
    /// Ack that releases the reader after state installation completes.
    pub(crate) initialized_ack: ExtensionInitializedAck,
    /// Retained writer ownership for child cleanup and joining.
    pub(crate) writer: SupervisedWriterHandle,
    /// Protocol frame byte/count counters shared by this extension connection.
    pub(crate) protocol_io: ProtocolIoMeter,
}

/// In-process runner ownership for bounded shutdown joins.
pub(crate) struct InProcessThreadHandle {
    /// Runner thread that owns the extension's in-process work.
    thread: JoinHandle<Result<(), String>>,
}

/// Result of trying to join an in-process runner during shutdown.
pub(crate) enum InProcessJoinOutcome {
    /// The runner returned successfully and was joined.
    Completed,
    /// The runner returned an extension error and was joined.
    Failed(String),
    /// The runner panicked and was joined.
    Panicked,
    /// The runner was still alive at the shutdown deadline and was detached.
    TimedOut,
    /// The detached reaper stopped before reporting whether it joined the
    /// runner.
    ReaperLost,
}

impl InProcessThreadHandle {
    /// Moves the runner into a detached join reaper.
    ///
    /// The reaper proves a completed join without letting a runner's final
    /// destructors block the harness shutdown thread. An error means that
    /// creating the reaper dropped and detached the runner handle.
    pub(crate) fn start_join(self) -> path_std_io::Result<InProcessThreadJoin> {
        let (result_tx, result_rx) = mpsc::sync_channel(1);
        let spawn = thread::Builder::new()
            .name("tau-in-process-runner-join".to_owned())
            .spawn(move || {
                let outcome = match self.thread.join() {
                    Ok(Ok(())) => InProcessJoinOutcome::Completed,
                    Ok(Err(error)) => InProcessJoinOutcome::Failed(error),
                    Err(_) => InProcessJoinOutcome::Panicked,
                };
                let _ = result_tx.send(outcome);
            });
        spawn.map(|_| InProcessThreadJoin { result: result_rx })
    }
}

/// Detached join-reaper completion retained only until the shutdown deadline.
pub(crate) struct InProcessThreadJoin {
    /// Reaper result channel proving actual runner thread termination.
    result: Receiver<InProcessJoinOutcome>,
}

#[cfg(test)]
thread_local! {
    /// Deadlines actually exhausted by runners on this shutdown thread.
    pub(crate) static JOIN_TIMEOUTS: std::cell::RefCell<Vec<Instant>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl InProcessThreadJoin {
    /// Waits through `deadline` for a reaper to prove that the runner joined.
    ///
    /// Timeout drops this receiver and detaches shutdown management along with
    /// its runner. Rust cannot safely force-cancel either thread, so they can
    /// retain resources until their host process exits.
    pub(crate) fn wait_until(self, deadline: Instant) -> InProcessJoinOutcome {
        match self
            .result
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(outcome) => outcome,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                #[cfg(test)]
                JOIN_TIMEOUTS.with_borrow_mut(|timeouts| timeouts.push(deadline));
                InProcessJoinOutcome::TimedOut
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => InProcessJoinOutcome::ReaperLost,
        }
    }
}

static NEXT_EXTENSION_CONNECTION_ID: AtomicU64 = AtomicU64::new(0);

fn next_extension_connection_id() -> tau_proto::ConnectionId {
    let next = NEXT_EXTENSION_CONNECTION_ID.fetch_add(1, Ordering::Relaxed) + 1;
    tau_proto::ConnectionId::parse(format!("ext-conn-{next}"))
        .expect("generated extension connection id must satisfy the connection identifier grammar")
}

#[cfg_attr(not(any(test, feature = "echo-agent")), allow(dead_code))]
pub(crate) fn spawn_in_process<F>(
    _name: &str,
    _kind: ClientKind,
    run: F,
    _tx: &Sender<HarnessEvent>,
    ingress_tx: &ComponentIngressSender,
) -> Result<InProcessSpawn, HarnessError>
where
    F: FnOnce(UnixStream, UnixStream) -> Result<(), String> + Send + 'static,
{
    // Two unidirectional pairs so dropping one end cleanly EOFs the
    // other — no shared clones keeping the socket alive.
    let (ext_read, harness_write) = UnixStream::pair()?; // harness → extension
    let (harness_read, ext_write) = UnixStream::pair()?; // extension → harness

    let connection_id = next_extension_connection_id();
    let protocol_io = ProtocolIoMeter::default();
    let writer_tx = spawn_writer_thread(harness_write, Some(protocol_io.clone()));

    let (initialized_tx, initialized_rx) = mpsc::channel();
    spawn_reader_thread_after_initialized(
        connection_id.clone(),
        harness_read,
        ingress_tx.clone(),
        initialized_rx,
    );

    let thread = thread::spawn(move || run(ext_read, ext_write));
    Ok(InProcessSpawn {
        connection_id,
        writer_tx,
        thread: InProcessThreadHandle { thread },
        initialized_ack: initialized_tx,
        protocol_io,
    })
}

/// Per-session log directory: `<sessions_dir>/<session_id>/logs/`.
/// Holds the harness daemon's own tracing output (`tau-harness.log`)
/// plus one file per spawned extension. Lives next to `events.jsonl`
/// so a session dir is self-contained for post-mortems.
pub fn session_logs_dir(sessions_dir: &Path, session_id: &str) -> PathBuf {
    sessions_dir.join(session_id).join("logs")
}

/// Path of the per-session, per-extension stderr log:
/// `<sessions_dir>/<session_id>/logs/<name>.log`.
///
/// Extension names come from user-authored config, so validate the name before
/// treating it as a harness-owned path component.
pub(crate) fn extension_stderr_log_path(
    sessions_dir: &Path,
    session_id: &str,
    name: &str,
) -> Result<PathBuf, InvalidExtensionName> {
    tau_config::settings::validate_extension_name(name)?;
    Ok(session_logs_dir(sessions_dir, session_id).join(format!("{name}.log")))
}

/// Path of the per-session harness daemon log:
/// `<sessions_dir>/<session_id>/logs/tau-harness.log`. The CLI and daemon
/// route stderr here so tracing lands alongside the per-extension logs.
pub fn harness_log_path(sessions_dir: &Path, session_id: &str) -> PathBuf {
    session_logs_dir(sessions_dir, session_id).join("tau-harness.log")
}

fn supervised_command(
    config: &ExtensionConfig,
    kind: &ClientKind,
    stderr_log_path: Option<&Path>,
    state_dir: &Path,
    memory_only: bool,
    provider_settings: &std::collections::BTreeMap<String, Vec<u8>>,
) -> Result<(Command, Option<ExtensionIsolationTempDir>), HarnessError> {
    let (mut command, empty_mask) =
        isolated_supervised_command(config, kind, state_dir, memory_only, provider_settings)?;
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    if stderr_log_path.is_some() {
        command.stderr(Stdio::piped());
    } else {
        command.stderr(Stdio::inherit());
    }
    Ok((command, empty_mask))
}

fn isolated_supervised_command(
    config: &ExtensionConfig,
    kind: &ClientKind,
    state_dir: &Path,
    memory_only: bool,
    provider_settings: &std::collections::BTreeMap<String, Vec<u8>>,
) -> Result<(Command, Option<ExtensionIsolationTempDir>), HarnessError> {
    use tau_config::settings::ExtensionFilesystemIsolation;
    match config.extension_filesystem_isolation {
        ExtensionFilesystemIsolation::Harness => {
            harness_isolated_command(config, kind, state_dir, memory_only, provider_settings)
        }
        ExtensionFilesystemIsolation::External => {
            if !memory_only {
                prepare_instance_state(state_dir, &config.name)?;
            }
            let mut command = configured_command(config);
            crate::extension_launcher::configure_external_command(&mut command)?;
            Ok((command, None))
        }
    }
}

/// Constructs the complete configured argv in the caller's filesystem view.
fn configured_command(config: &ExtensionConfig) -> Command {
    let mut command = Command::new(&config.command);
    command.args(&config.args);
    if let Some(cwd) = &config.cwd {
        command.current_dir(cwd);
    }
    command
}

/// Resolve the working directory before constructing the isolation mounts.
fn isolated_cwd(config: &ExtensionConfig) -> Result<PathBuf, HarnessError> {
    config
        .cwd
        .clone()
        .map_or_else(std::env::current_dir, Ok)
        .and_then(|path| path.canonicalize())
        .map_err(|source| spawn_error(config, source))
}

/// Keep cwd resolution and OS spawn errors equally informative and secret-safe.
fn spawn_error(config: &ExtensionConfig, source: path_std_io::Error) -> HarnessError {
    HarnessError::ExtensionSpawn(ExtensionSpawnError::new(
        &config.name,
        &config.command,
        config.cwd.as_deref(),
        source,
    ))
}

fn harness_isolated_command(
    config: &ExtensionConfig,
    kind: &ClientKind,
    state_dir: &Path,
    memory_only: bool,
    provider_settings: &std::collections::BTreeMap<String, Vec<u8>>,
) -> Result<(Command, Option<ExtensionIsolationTempDir>), HarnessError> {
    #[cfg(test)]
    {
        let _ = (kind, state_dir, memory_only, provider_settings);
        Ok((configured_command(config), None))
    }

    #[cfg(not(test))]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let tau_state_access = if memory_only {
            TauStateAccess::Hidden
        } else {
            config.tau_state_access
        };
        let runtime_socket_root = crate::runtime_dir::prepare_harnesses_dir()?;
        let settings_root =
            prepare_provider_settings_mount(state_dir, &config.name, kind, memory_only)?;
        let cwd = isolated_cwd(config)?;
        let state_root = if memory_only {
            state_dir
                .exists()
                .then(|| state_dir.canonicalize())
                .transpose()?
        } else {
            prepare_instance_state(state_dir, &config.name)?;
            Some(state_dir.canonicalize()?)
        };
        if state_root
            .as_ref()
            .is_some_and(|target| cwd.starts_with(target))
        {
            return Err(HarnessError::Participant(format!(
                "extension `{}` cwd must not be at or below masked Tau state",
                config.name
            )));
        }
        if config.tau_runtime_socket_access == TauRuntimeSocketAccess::Hidden
            && cwd.starts_with(&runtime_socket_root)
        {
            return Err(HarnessError::Participant(format!(
                "extension `{}` cwd must not be at or below masked Tau runtime sockets",
                config.name
            )));
        }
        let empty_mask = ExtensionIsolationTempDir::new()?;
        let outer_mask = empty_mask.path().join("outer");
        let runtime_socket_mask = empty_mask.path().join("runtime-sockets");
        let staging_root = empty_mask.path().join("staging");
        std::fs::create_dir(&outer_mask)?;
        std::fs::create_dir(&runtime_socket_mask)?;
        std::fs::create_dir(&staging_root)?;
        let state_root_ref = state_root.as_deref();
        let own_target = (!memory_only).then(|| {
            state_root
                .as_ref()
                .expect("persistent state root")
                .join("ext")
                .join(&config.name)
        });
        let settings_target = settings_root.as_ref().map(|path| {
            state_root.as_ref().expect("persistent state root").join(
                path.strip_prefix(state_dir)
                    .expect("provider settings below state"),
            )
        });
        for target in [&own_target, &settings_target].into_iter().flatten() {
            let relative = target
                .strip_prefix(state_root.as_ref().expect("persistent state root"))
                .expect("isolation target below state");
            std::fs::create_dir_all(outer_mask.join(relative))?;
        }
        std::fs::set_permissions(
            empty_mask.path(),
            path_std_fs::Permissions::from_mode(0o700),
        )?;
        let mut command = Command::new(&config.command);
        command.args(&config.args).current_dir("/");
        let stage_source = |target: Option<&Path>| {
            target.map(|target| {
                staging_root.join(
                    target
                        .strip_prefix(
                            state_root
                                .as_ref()
                                .expect("mount target requires state root"),
                        )
                        .expect("mount target below state"),
                )
            })
        };
        let own_source = stage_source(own_target.as_deref());
        let settings_source = settings_target
            .as_ref()
            .map(|_| empty_mask.path().join("provider-profile-snapshot"));
        if let Some(settings_source) = &settings_source {
            materialize_provider_settings_snapshot(settings_source, provider_settings)?;
        }
        let secret_mask_target = state_root.as_ref().map(|root| root.join("secrets"));
        crate::extension_launcher::configure_command(
            &mut command,
            crate::extension_launcher::IsolationPlan {
                isolation_root: empty_mask.path(),
                state_root: state_root_ref,
                tau_state_access,
                outer_mask: &outer_mask,
                runtime_socket_mask: &runtime_socket_mask,
                staging_root: &staging_root,
                secret_mask_target: secret_mask_target.as_deref(),
                own_state: own_source.as_deref().zip(own_target.as_deref()).map(
                    |(source, target)| crate::extension_launcher::MountPlan { source, target },
                ),
                provider_settings: settings_source
                    .as_deref()
                    .zip(settings_target.as_deref())
                    .map(|(source, target)| crate::extension_launcher::MountPlan {
                        source,
                        target,
                    }),
                runtime_socket_root: &runtime_socket_root,
                tau_runtime_socket_access: config.tau_runtime_socket_access,
                cwd: &cwd,
            },
        )
        .map_err(HarnessError::Participant)?;
        Ok((command, Some(empty_mask)))
    }
}

fn materialize_provider_settings_snapshot(
    root: &Path,
    settings: &std::collections::BTreeMap<String, Vec<u8>>,
) -> path_std_io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::create_dir(root)?;
    for (name, contents) in settings {
        let path = root.join(name);
        std::fs::write(&path, contents)?;
        std::fs::set_permissions(&path, path_std_fs::Permissions::from_mode(0o400))?;
    }
    std::fs::set_permissions(root, path_std_fs::Permissions::from_mode(0o500))?;
    Ok(())
}

fn prepare_provider_settings_mount(
    state_dir: &Path,
    extension_name: &str,
    kind: &ClientKind,
    memory_only: bool,
) -> Result<Option<PathBuf>, HarnessError> {
    if memory_only || kind != &ClientKind::Provider {
        return Ok(None);
    }
    let settings_root =
        tau_config::settings::extension_provider_settings_dir_of(state_dir, extension_name)
            .map_err(|error| HarnessError::Participant(error.to_string()))?;
    // This is a mount point for the frozen snapshot, not a new discovery.
    // Even legacy profiles are presented at the same stable location.
    create_private_state_tree(
        state_dir,
        settings_root
            .strip_prefix(state_dir)
            .expect("instance below state"),
    )?;
    Ok(Some(settings_root))
}

/// Preserve harness-owned storage checks and permissions independently of
/// mounts.
fn prepare_instance_state(state_dir: &Path, name: &str) -> Result<(), HarnessError> {
    std::fs::create_dir_all(state_dir)?;
    prepare_secret_state(state_dir, name)?;
    create_private_state_tree(state_dir, &PathBuf::from("ext").join(name))
}

/// Prepare the private Secret hierarchy before either startup publication or
/// spawn.
pub(crate) fn prepare_secret_state(state_dir: &Path, name: &str) -> Result<(), HarnessError> {
    create_private_state_tree(state_dir, &PathBuf::from("secrets/ext").join(name))
}

fn create_private_state_tree(root: &Path, relative: &Path) -> Result<(), HarnessError> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match path_std_fs::DirBuilder::new().mode(0o700).create(&current) {
            Ok(()) => {}
            Err(error) if error.kind() == path_std_io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let metadata = std::fs::symlink_metadata(&current)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(HarnessError::Participant(
                "extension private state path crosses a non-directory".to_owned(),
            ));
        }
        std::fs::set_permissions(&current, path_std_fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "component ingress and control lanes have deliberately separate lifecycle ownership"
)]
pub(crate) fn spawn_supervised(
    config: &ExtensionConfig,
    kind: ClientKind,
    session_id: &SessionId,
    stderr_log_path: Option<PathBuf>,
    tx: &Sender<HarnessEvent>,
    ingress_tx: &ComponentIngressSender,
    state_dir: &Path,
    memory_only: bool,
    provider_settings: &std::collections::BTreeMap<String, Vec<u8>>,
    stderr_mirror: Option<&ExtensionStderrMirror>,
    generation: u32,
) -> Result<SupervisedSpawn, HarnessError> {
    let (mut command, empty_mask) = supervised_command(
        config,
        &kind,
        stderr_log_path.as_deref(),
        state_dir,
        memory_only,
        provider_settings,
    )?;
    scrub_secret_environment(&mut command);
    command.env_remove(crate::EXPLICIT_AGENTS_DIRS_ONLY_ENV);
    command.env_remove(tau_config::settings::TAU_EXTENSION_TAU_STATE_ACCESS_ENV);
    configure_shared_data(&mut command);
    command.env("TAU_SESSION_ID", session_id.as_str());
    let mut child = command
        .spawn()
        .map_err(|source| spawn_error(config, source))?;
    let child_pid = child.id();
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| HarnessError::Participant("missing stdin".to_owned()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| HarnessError::Participant("missing stdout".to_owned()))?;

    if let (Some(log_path), Some(stderr)) = (stderr_log_path, child.stderr.take()) {
        let identity = ExtensionStderrIdentity::new(
            tau_proto::ExtensionName::parse(config.name.clone())
                .expect("validated extension config name must remain canonical"),
            generation,
            child_pid,
        );
        spawn_extension_stderr_logger(
            config.name.clone(),
            stderr,
            log_path,
            stderr_mirror.map(|mirror| mirror.logger(identity)),
        );
    }

    let connection_id = next_extension_connection_id();
    let protocol_io = ProtocolIoMeter::default();
    let (writer_tx, writer) = spawn_supervised_writer_thread_with_isolation_tempdir(
        connection_id.clone(),
        stdin,
        child,
        Some(protocol_io.clone()),
        tx.clone(),
        empty_mask,
    );

    let (initialized_tx, initialized_rx) = mpsc::channel();
    spawn_reader_thread_after_initialized(
        connection_id.clone(),
        stdout,
        ingress_tx.clone(),
        initialized_rx,
    );

    Ok(SupervisedSpawn {
        connection_id,
        writer_tx,
        child_pid,
        initialized_ack: initialized_tx,
        writer,
        protocol_io,
    })
}

/// Remove every OS-native named-secret key from a supervised child's inherited
/// environment without attempting Unicode conversion.
fn scrub_secret_environment(command: &mut Command) {
    for key in std::env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| tau_config::secret_sources::is_secret_environment_key(key))
    {
        command.env_remove(key);
    }
}

/// Advertise examples without requiring the child to share our filesystem.
fn configure_shared_data(command: &mut Command) {
    const KEY: &str = "TAU_SHARE_DATA_DIR";
    let runtime = std::env::var_os(KEY);
    let directory = shared_data_dir(
        runtime.as_deref().map(Path::new),
        option_env!("TAU_DEFAULT_SHARE_DATA_DIR").map(Path::new),
        std::env::current_exe().ok().as_deref(),
    );
    if let Some(directory) = directory {
        command.env(KEY, directory);
    } else {
        command.env_remove(KEY);
    }
}

/// Never resolve relative overrides against a harness or extension workdir.
fn shared_data_dir(
    runtime: Option<&Path>,
    built: Option<&Path>,
    exe: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = runtime.or(built) {
        return path.is_absolute().then(|| path.to_owned());
    }
    // Some platforms report the launch symlink rather than the package binary.
    let resolved = exe.and_then(|path| path.canonicalize().ok());
    if let Some(bin) = resolved
        .as_deref()
        .or(exe)
        .and_then(Path::parent)
        .filter(|dir| dir.ends_with("bin"))
    {
        return Some(bin.parent()?.join("share/tau"));
    }
    #[cfg(debug_assertions)]
    return Some(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)?
            .join("share"),
    );
    #[cfg(not(debug_assertions))]
    None
}

/// Read an extension's stderr line-by-line and append each line
/// verbatim to `log_path`. Extensions are expected to use
/// `tau_client::init_logging_for` (or any other `tracing`-based
/// formatter), which already emits its own timestamps and levels —
/// adding our own prefix would double up the metadata. The thread
/// exits naturally when stderr closes (i.e. the child exits), so
/// callers don't need to track the join handle.
fn spawn_extension_stderr_logger(
    name: String,
    stderr: std::process::ChildStderr,
    log_path: PathBuf,
    mirror: Option<ExtensionStderrLogger>,
) {
    thread::spawn(move || {
        run_extension_stderr_logger(&name, stderr, &log_path, mirror, &mut path_std_io::stderr());
    });
}

/// Drains one extension stderr reader while writing its authoritative raw log
/// when setup succeeds.
fn run_extension_stderr_logger(
    name: &str,
    stderr: impl path_std_io::Read,
    log_path: &Path,
    mirror: Option<ExtensionStderrLogger>,
    diagnostics: &mut impl path_std_io::Write,
) {
    use std::io::{BufReader, Write};

    let mut reader = BufReader::new(stderr);
    if let Some(parent) = log_path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        let _ = writeln!(
            diagnostics,
            "tau: failed to create extension log dir {}: {e}",
            parent.display()
        );
        let mut discard = std::io::sink();
        drain_extension_stderr(&mut reader, &mut discard, None);
        return;
    }
    let mut file = match path_std_fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
    {
        Ok(f) => f,
        Err(e) => {
            let _ = writeln!(
                diagnostics,
                "tau: failed to open extension log {}: {e}",
                log_path.display()
            );
            let mut discard = std::io::sink();
            drain_extension_stderr(&mut reader, &mut discard, None);
            return;
        }
    };

    let _ = writeln!(
        file,
        "--- {} (pid={}) attached at {} ---",
        name,
        std::process::id(),
        chrono_free_date()
    );
    let _ = file.flush();

    drain_extension_stderr(&mut reader, &mut file, mirror);
    let _ = writeln!(
        file,
        "--- {} stderr closed at {} ---",
        name,
        chrono_free_date()
    );
    let _ = file.flush();
}

/// Drains arbitrary child stderr to the authoritative raw sink before
/// nonblocking mirror admission.
fn drain_extension_stderr(
    reader: &mut impl path_std_io::Read,
    raw: &mut impl path_std_io::Write,
    mut mirror: Option<ExtensionStderrLogger>,
) {
    let mut buf = [0u8; 4096];
    let mut reached_eof = false;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                reached_eof = true;
                break;
            }
            Ok(n) => {
                let write_succeeded = raw.write_all(&buf[..n]).is_ok();
                let flush_succeeded = raw.flush().is_ok();
                if write_succeeded && flush_succeeded {
                    if let Some(mirror) = &mut mirror {
                        mirror.feed(&buf[..n]);
                    }
                } else if let Some(mirror) = &mut mirror {
                    mirror.disable();
                }
            }
            Err(_) => break,
        }
    }
    if reached_eof {
        if let Some(mirror) = &mut mirror {
            mirror.finish();
        }
    } else if let Some(mirror) = &mut mirror {
        mirror.disable();
    }
}

#[cfg(test)]
mod tests;
