//! Process boundary for the first-class, non-interactive one-shot command.

pub(crate) mod response_schema;
#[cfg(test)]
mod tests;

use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use std::{fmt, thread as path_std_thread};

use serde::Serialize;
use tau_harness::SessionLaunchStatus;
use tau_proto::{AgentId, SessionId};

use crate::cli_progress::{Progress, progress_writer};
use crate::cli_timeout::{DEFAULT_RESPONSE_TIMEOUT, parse_timeout};
use crate::daemon::{DaemonCliOverrides, daemon_output_for_session, resolve_daemon};
use crate::{CliError, PromptStdinError, prompt_stdin, terminal_text};

/// Startup defaults for a fresh session, independent of session persistence.
#[derive(Clone, Copy, clap::ValueEnum)]
enum Nested {
    /// Use forwarded providers, explicit inputs and disposable Tau directories.
    Isolated,
    /// Resolve configuration, discovery and directories as usual.
    Inherit,
}

/// Options for one fresh non-interactive session.
#[derive(clap::Args)]
pub struct ExecArgs {
    /// Literal UTF-8 task; use `-` to read stdin through EOF.
    #[arg(value_name = "PROMPT")]
    prompt: String,
    /// Select the agent role (uses the normal startup default if omitted).
    #[arg(short = 'r', long)]
    pub(crate) role: Option<String>,
    /// Select comma-separated configuration profiles before CLI overrides.
    #[arg(long, value_name = "PROFILE")]
    pub(crate) profile: Option<String>,
    /// Defaults to isolated when TAU_FORWARDED_CONFIG_DIR is present, otherwise
    /// inherit.
    #[arg(long, value_enum)]
    nested: Option<Nested>,
    /// Omit session persistence; agent transcripts still use the selected
    /// storage.
    #[arg(long)]
    pub(crate) ephemeral: bool,
    /// Emit one JSON result instead of plain answer text.
    #[arg(long)]
    json: bool,
    /// Require JSON matching this schema; send it to the agent and allow
    /// up to two additional correction turns with normal tool access.
    #[arg(long, value_name = "FILE")]
    require_response_schema: Option<PathBuf>,
    /// Write content-free performance JSONL to a new file after shutdown.
    #[arg(long, value_name = "PATH")]
    accounting_file: Option<PathBuf>,
    /// Deadline including stdin and harness startup, before shutdown grace.
    ///
    /// Use a positive duration in ms, s, m, or h; bare numbers are seconds.
    #[arg(long, default_value = DEFAULT_RESPONSE_TIMEOUT, value_parser = parse_timeout)]
    timeout: Duration,
}

/// Failure at the process boundary of a non-interactive invocation.
#[derive(Debug)]
pub enum ExecError {
    /// No usable literal prompt could be read.
    Input(String),
    /// The harness refused a corrective prompt.
    CorrectionRejected(String),
    /// All settled answers failed the requested output contract.
    SchemaMismatch(String),
    /// The requested deadline elapsed.
    Timeout(Option<String>),
    /// SIGINT or SIGTERM interrupted the invocation.
    Interrupted,
    /// The peer connection ended before the owned turn finished.
    Disconnected(String),
    /// The turn settled without a successful terminal provider result.
    MissingResult,
    /// The initial prompt was canceled.
    Canceled(String),
    /// The daemon did not exit cleanly after the turn.
    Shutdown(io::Error),
    /// The requested accounting file could not be published.
    Accounting(io::Error),
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CorrectionRejected(message)
            | Self::SchemaMismatch(message)
            | Self::Input(message)
            | Self::Disconnected(message)
            | Self::Canceled(message) => f.write_str(message),
            Self::Timeout(detail) => {
                f.write_str("exec deadline elapsed")?;
                if let Some(detail) = detail {
                    write!(f, ": {detail}")?;
                }
                Ok(())
            }
            Self::Interrupted => f.write_str("exec interrupted"),
            Self::MissingResult => f.write_str("turn settled without a terminal answer"),
            Self::Accounting(error) => write!(f, "exec accounting export failed: {error}"),
            Self::Shutdown(error) => write!(f, "exec teardown failed: {error}"),
        }
    }
}

/// Deadline and signal state shared by the process owner and the protocol
/// worker.
#[derive(Clone)]
pub(crate) struct ExecControl {
    /// Monotonic invocation origin, including input and startup.
    started: Instant,
    /// Absolute cutoff across input, startup, admission, and execution.
    deadline: Instant,
    /// Signal handlers set this flag without running cleanup in signal context.
    interrupted: Arc<AtomicBool>,
    /// Ordered stderr notices from the private UI worker.
    pub(crate) notices: Option<mpsc::Sender<Progress>>,
    /// Last content-free observation, available even if the worker stalls.
    pub(crate) progress: Arc<Mutex<Option<String>>>,
}

impl ExecControl {
    /// Start the invocation deadline before any blocking work.
    pub(crate) fn new(timeout: Duration) -> Self {
        let started = Instant::now();
        Self {
            started,
            deadline: started + timeout,
            interrupted: Arc::new(AtomicBool::new(false)),
            notices: None,
            progress: Arc::default(),
        }
    }

    /// Check cancellation immediately before submitting work or accepting a
    /// result.
    pub(crate) fn remaining(&self) -> Result<Duration, CliError> {
        if self.interrupted.load(Ordering::Relaxed) {
            return Err(CliError::Exec(ExecError::Interrupted));
        }
        self.deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| {
                CliError::Exec(ExecError::Timeout(crate::locked(&self.progress).clone()))
            })
    }

    /// Complete requested export even on failure. The turn deadline no longer
    /// applies, but a signal during export must still prevent success.
    fn finish_with_accounting(
        &self,
        result: Result<(), CliError>,
        export: impl FnOnce() -> io::Result<()>,
    ) -> Result<(), CliError> {
        let accounting = export();
        let result = if result.is_ok() && self.interrupted.load(Ordering::Relaxed) {
            Err(CliError::Exec(ExecError::Interrupted))
        } else {
            result
        };
        match accounting {
            Ok(()) => result,
            Err(error) if result.is_err() => {
                let diagnostic = ExecError::Accounting(error).to_string();
                let _ = writeln!(
                    io::stderr(),
                    "{}",
                    terminal_text::sanitize_terminal_body(&diagnostic)
                );
                result
            }
            Err(error) => Err(CliError::Exec(ExecError::Accounting(error))),
        }
    }

    /// Receive without letting a blocked worker or unrelated events hide a
    /// signal.
    pub(crate) fn receive<T>(&self, rx: &mpsc::Receiver<T>) -> Result<T, CliError> {
        loop {
            let wait = self.remaining()?.min(Duration::from_millis(25));
            match rx.recv_timeout(wait) {
                Ok(value) => return Ok(value),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(CliError::Exec(ExecError::Disconnected(
                        "exec worker or daemon disconnected".to_owned(),
                    )));
                }
            }
        }
    }
}

/// Private roots retained through daemon teardown, including on error.
struct Scratch {
    /// Remove only this tree on drop, never an explicit override.
    _root: tempfile::TempDir,
    /// Whether log setup writes into this tree and must finish before cleanup.
    owns_state: bool,
}

/// State retained through CLI startup so JSON can include partial identities.
pub(crate) struct ExecRun {
    /// Input and output options from the command line.
    args: ExecArgs,
    /// Set once when selecting isolated startup.
    scratch: Option<Scratch>,
    /// Cancellation and deadline for this invocation.
    control: ExecControl,
    /// Registered signal handlers, removed after output.
    signal_handlers: Vec<signal_hook::SigId>,
    /// Fresh session, once named.
    session_id: Option<SessionId>,
    /// Effective retained root, when resolved and representable in JSON.
    state_dir: Option<String>,
    /// Agent authenticated by the correlated admission result.
    agent_id: Arc<OnceLock<AgentId>>,
    /// Prepared output contract, moved into the protocol worker on startup.
    schema: Option<response_schema::ResponseSchema>,
    /// Captured final answer after a successful turn.
    answer: Option<String>,
}

impl ExecRun {
    /// Start the deadline before reading stdin or resolving settings.
    pub(crate) fn new(args: ExecArgs) -> Self {
        Self {
            control: ExecControl::new(args.timeout),
            args,
            scratch: None,
            signal_handlers: Vec::new(),
            session_id: None,
            state_dir: None,
            agent_id: Arc::new(OnceLock::new()),
            answer: None,
            schema: None,
        }
    }

    /// Supply isolated defaults before freezing the process-wide directory
    /// selection.
    pub(crate) fn configure_startup(
        &mut self,
        harness: &mut crate::cli::HarnessArgs,
    ) -> Result<(), CliError> {
        if self.scratch.is_some() {
            return Ok(());
        }
        let forwarded = std::env::var_os("TAU_FORWARDED_CONFIG_DIR");
        let isolated = match self.args.nested {
            Some(Nested::Isolated) => true,
            Some(Nested::Inherit) => false,
            None => forwarded.is_some(),
        };
        if isolated {
            // TMPDIR can be too long for the session's Unix socket, even
            // before adding a random directory and the runtime subdirectory.
            use std::fs::Permissions;
            use std::os::unix::fs::PermissionsExt;
            let scratch = tempfile::Builder::new()
                .prefix("t")
                .permissions(Permissions::from_mode(0o700))
                .tempdir_in("/tmp")?;
            let root = scratch.path();
            let owns_state = harness.harness_state_dir.is_none();
            harness.harness_config_dir.get_or_insert_with(|| {
                forwarded
                    .filter(|p| !p.is_empty())
                    .map(Into::into)
                    .unwrap_or_else(|| root.join("config"))
            });
            harness
                .harness_state_dir
                .get_or_insert_with(|| root.join("state"));
            harness
                .harness_cache_dir
                .get_or_insert_with(|| root.join("cache"));
            harness
                .harness_runtime_dir
                .get_or_insert_with(|| root.join("r"));
            self.scratch = Some(Scratch {
                _root: scratch,
                owns_state,
            });
        }
        Ok(())
    }

    /// Whether to exclude ambient startup inputs from this invocation.
    pub(crate) fn isolated(&self) -> bool {
        self.scratch.is_some()
    }

    /// Install signal handling and acquire the literal prompt before startup.
    pub(crate) fn prepare(&mut self) -> Result<(), CliError> {
        use signal_hook::consts::{SIGINT, SIGTERM};
        for signal in [SIGINT, SIGTERM] {
            self.signal_handlers.push(signal_hook::flag::register(
                signal,
                self.control.interrupted.clone(),
            )?);
        }
        if self.args.prompt == "-" {
            self.args.prompt = self.await_io(|| {
                let mut prompt = String::new();
                io::stdin().read_to_string(&mut prompt).map_err(|error| {
                    CliError::Exec(ExecError::Input(format!(
                        "cannot read UTF-8 prompt: {error}"
                    )))
                })?;
                Ok(prompt)
            })?;
        }
        if self.args.prompt.is_empty() {
            return Err(CliError::Exec(ExecError::Input(
                "prompt is empty".to_owned(),
            )));
        }
        if let Some(path) = self.args.require_response_schema.clone() {
            let schema = self.await_io(move || response_schema::ResponseSchema::load(&path))?;
            schema.instruct(&mut self.args.prompt);
            self.schema = Some(schema);
        }
        self.control.remaining()?;
        Ok(())
    }

    /// Bound input and settings I/O before an owned harness exists.
    pub(crate) fn await_io<T: Send + 'static>(
        &self,
        operation: impl FnOnce() -> Result<T, CliError> + Send + 'static,
    ) -> Result<T, CliError> {
        self.control.remaining()?;
        let (tx, rx) = mpsc::sync_channel(1);
        path_std_thread::Builder::new()
            .name("tau-exec-io".to_owned())
            .spawn(move || {
                let _ = tx.send(operation());
            })?;
        let result = self.control.receive(&rx)?;
        self.control.remaining()?;
        result
    }

    /// Capture the effective root after path initialization, even if startup
    /// fails.
    pub(crate) fn capture_state_dir(&mut self) {
        if self.args.json
            && !self
                .scratch
                .as_ref()
                .is_some_and(|scratch| scratch.owns_state)
        {
            self.state_dir = std::path::absolute(tau_session_inspect::default_state_dir())
                .ok()
                .and_then(|path| path.into_os_string().into_string().ok());
        }
    }

    /// Spawn, drive, and reap exactly one owned harness.
    pub(crate) fn run(
        &mut self,
        session_id: SessionId,
        role: Option<&str>,
        overrides: DaemonCliOverrides<'_>,
        ephemeral: bool,
    ) -> Result<(), CliError> {
        // Unlike the delivery ACK in `tau message`, exec progress is
        // best-effort. A broken or undrained stderr must not prevent
        // accounting, isolated cleanup or delivery of a successful answer.
        let Ok((notices, written)) = progress_writer(Progress::report) else {
            return self.run_with_notices(session_id, role, overrides, ephemeral, None);
        };
        let result = self.run_with_notices(session_id, role, overrides, ephemeral, Some(notices));
        let _ = written.recv_timeout(Duration::from_millis(100));
        result
    }

    fn run_with_notices(
        &mut self,
        session_id: SessionId,
        role: Option<&str>,
        overrides: DaemonCliOverrides<'_>,
        ephemeral: bool,
        notices: Option<mpsc::Sender<Progress>>,
    ) -> Result<(), CliError> {
        self.session_id = Some(session_id.clone());
        self.control.remaining()?;
        let storage_mode = crate::daemon::storage_mode_from_ephemeral(ephemeral);
        let status = SessionLaunchStatus::New;
        let output_session = session_id.clone();
        let prepare_output =
            move || daemon_output_for_session(output_session.as_str(), storage_mode, status);
        // A detached worker could recreate private directories after cleanup.
        // Only caller-supplied storage may contain a blocking log target.
        let output = if self
            .scratch
            .as_ref()
            .is_some_and(|scratch| scratch.owns_state)
        {
            let output = prepare_output()?;
            self.control.remaining()?;
            output
        } else {
            self.await_io(prepare_output)?
        };
        let mut daemon = resolve_daemon(
            false,
            session_id.as_str(),
            status,
            Some(output.for_one_shot()),
            role,
            overrides,
            storage_mode,
        )?;
        let initial_ui = daemon
            .take_initial_ui_stdio()
            .expect("exec owns initial UI");
        let role = role.map(str::to_owned);
        let schema = self.schema.take();
        let prompt = std::mem::take(&mut self.args.prompt);
        let mut control = self.control.clone();
        control.notices = notices;
        let agent_id = self.agent_id.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let worker = path_std_thread::Builder::new()
            .name("tau-exec-client".to_owned())
            .spawn(move || {
                let result = prompt_stdin::run_exec(
                    initial_ui,
                    &session_id,
                    role.as_deref(),
                    prompt,
                    schema.as_ref(),
                    &control,
                    &agent_id,
                );
                let _ = tx.send(result);
            });
        let (result, requested_shutdown) = match worker {
            Err(error) => (Err(error.into()), false),
            Ok(_) => match self.control.receive(&rx) {
                Ok(result) => result,
                // The protocol worker sees the same cutoff and can request
                // canonical shutdown if its connection is still responsive.
                Err(error) => (
                    Err(error),
                    rx.recv_timeout(Duration::from_millis(100))
                        .is_ok_and(|(_, requested)| requested),
                ),
            },
        };
        let shutdown = daemon.reap_one_shot(requested_shutdown);
        self.answer = Some(result?);
        if self.control.interrupted.load(Ordering::Relaxed) {
            return Err(CliError::Exec(ExecError::Interrupted));
        }
        shutdown.map_err(|error| CliError::Exec(ExecError::Shutdown(error)))
    }

    /// Project the reaped journals while isolated state is still alive.
    fn export_accounting(&self) -> io::Result<()> {
        use tau_session_inspect::{
            AgentTraceFormat, DescendantSelection, default_agents_dir, prepare_agent_trace,
        };

        let (Some(path), Some(agent_id)) = (&self.args.accounting_file, self.agent_id.get()) else {
            return Ok(());
        };
        let mut trace = prepare_agent_trace(
            &default_agents_dir(),
            agent_id,
            DescendantSelection::Include,
            AgentTraceFormat::AgentPerformanceJsonl,
        )
        .map_err(io::Error::other)?;
        let mut file =
            tempfile::NamedTempFile::new_in(path.parent().unwrap_or_else(|| Path::new(".")))?;
        trace.copy_to(&mut file)?;
        file.persist_noclobber(path).map_err(|error| error.error)?;
        Ok(())
    }

    /// Write exactly one result after the worker and daemon are done.
    pub(crate) fn finish(self, result: Result<(), CliError>) -> Result<(), CliError> {
        let result = self
            .control
            .finish_with_accounting(result, || self.export_accounting());
        if self.args.json {
            let invocation_elapsed_us = self.control.started.elapsed().as_micros();
            let mut stdout = io::stdout().lock();
            let error = result.as_ref().err().map(|error| ExecResultError {
                kind: error_kind(error),
                message: error.to_string(),
            });
            let report = ExecResult {
                invocation_elapsed_us,
                state_dir: self.state_dir.as_deref(),
                ephemeral: self.args.ephemeral,
                ok: result.is_ok(),
                session_id: self.session_id.as_ref(),
                agent_id: self.agent_id.get(),
                answer: result.is_ok().then_some(self.answer.as_deref()).flatten(),
                error,
            };
            if stdout.is_terminal() {
                // JSON already quotes C0 controls. Escape the remaining control
                // and formatting characters without changing decoded values.
                let json = serde_json::to_string(&report).map_err(io::Error::other)?;
                write_terminal_json(&mut stdout, &json)?;
            } else {
                serde_json::to_writer(&mut stdout, &report).map_err(io::Error::other)?;
            }
            writeln!(stdout)?;
            stdout.flush()?;
        } else if result.is_ok() {
            let mut stdout = io::stdout().lock();
            let answer = self
                .answer
                .as_deref()
                .expect("successful exec has an answer");
            if !answer.is_empty() {
                if stdout.is_terminal() && self.args.require_response_schema.is_some() {
                    write_terminal_json(&mut stdout, answer)?;
                    writeln!(stdout)?;
                } else if stdout.is_terminal() {
                    writeln!(stdout, "{}", terminal_text::sanitize_terminal_body(answer))?;
                } else {
                    writeln!(stdout, "{answer}")?;
                }
            }
            stdout.flush()?;
        }
        result.map_err(|error| {
            if io::stderr().is_terminal() {
                CliError::Participant(terminal_text::sanitize_terminal_body(&error.to_string()))
            } else {
                error
            }
        })
    }
}

fn write_terminal_json(stdout: &mut impl Write, json: &str) -> io::Result<()> {
    let mut start = 0;
    for (index, ch) in json.char_indices() {
        // A literal CR can only be JSON whitespace outside strings.
        if ch == '\r' {
            stdout.write_all(&json.as_bytes()[start..index])?;
            stdout.write_all(b" ")?;
            start = index + 1;
        } else if !matches!(ch, '\t' | '\n')
            && (ch.is_control() || tau_proto::requires_visible_escape(ch))
        {
            stdout.write_all(&json.as_bytes()[start..index])?;
            for word in ch.encode_utf16(&mut [0; 2]) {
                write!(stdout, "\\u{word:04x}")?;
            }
            start = index + ch.len_utf8();
        }
    }
    stdout.write_all(&json.as_bytes()[start..])?;
    Ok(())
}

impl Drop for ExecRun {
    fn drop(&mut self) {
        for id in self.signal_handlers.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

/// Single stdout object, with only the IDs established before the result.
#[derive(Serialize)]
struct ExecResult<'a> {
    /// Elapsed through shutdown and optional accounting export.
    invocation_elapsed_us: u128,
    /// Retained storage root, not a guarantee of journal creation.
    #[serde(skip_serializing_if = "Option::is_none")]
    state_dir: Option<&'a str>,
    /// Whether the invocation skips persistent session membership.
    ephemeral: bool,
    /// Whether the owned turn produced a successful terminal response and
    /// settled.
    ok: bool,
    /// Allocated session identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a SessionId>,
    /// Admitted agent identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_id: Option<&'a AgentId>,
    /// Exact final semantic answer on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    answer: Option<&'a str>,
    /// Stable category and diagnostic on failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ExecResultError>,
}

/// Machine-readable failure with a human-readable detail.
#[derive(Serialize)]
struct ExecResultError {
    /// Category for callers to branch on.
    kind: &'static str,
    /// Diagnostic for logs or display.
    message: String,
}

fn error_kind(error: &CliError) -> &'static str {
    match error {
        CliError::Exec(error) => match error {
            ExecError::CorrectionRejected(_) => "prompt_failed",
            ExecError::SchemaMismatch(_) => "response_schema_mismatch",
            ExecError::Input(_) => "invalid_input",
            ExecError::Timeout(_) => "timeout",
            ExecError::Interrupted => "interrupted",
            ExecError::Disconnected(_) => "disconnected",
            ExecError::MissingResult => "missing_result",
            ExecError::Canceled(_) => "canceled",
            ExecError::Accounting(_) => "accounting_failed",
            ExecError::Shutdown(_) => "shutdown_failed",
        },
        CliError::PromptStdin(error) => match error {
            PromptStdinError::AdmissionTimeout { .. } => "admission_timeout",
            PromptStdinError::Rejected { .. } => "admission_rejected",
            PromptStdinError::PromptFailed { .. } => "prompt_failed",
            PromptStdinError::ExecutionFailed { .. } => "provider_failed",
        },
        CliError::Io(_) => "io",
        _ => "startup_failed",
    }
}
