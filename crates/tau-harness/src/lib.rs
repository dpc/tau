//! Harness daemon: manages extensions, routing, session state, and
//! serves socket clients.
//!
//! Each connection has a reader thread and a writer thread.  All
//! reader threads feed one shared `mpsc::channel`.  The harness event
//! loop blocks on `rx.recv()` and dispatches instantly.  The bus
//! delivers outgoing events by sending to per-connection writer
//! channels (non-blocking).  Writer threads drain their channel and
//! write to the stream; on channel close they run the shutdown
//! sequence for that connection.
//!
//! Event publication/replay and durable session behavior are specified by
//! `SPEC-tau-harness-event-processing` and `SPEC-tau-harness-session-state`.

// The downstream handlers normally link the non-test harness. Compile the
// actual implementation against this test harness for real worker workflows.
#[cfg(all(test, feature = "codemode-integration-tests"))]
extern crate self as tau_harness;
#[cfg(all(test, feature = "codemode-integration-tests"))]
#[path = "../../tau-harness-tools/src/lib.rs"]
mod worker_builtins;

mod discovery_tool_display;
pub mod message_arguments;
mod message_tool_display;
mod message_tool_receipt;
pub mod papercut_storage;
pub mod response_schema;
pub mod runtime_dir;
pub mod ui_alert;
pub use discovery_tool_display::{DiscoveryKind, discovery_tool_display};
pub use message_tool_display::{message_tool_display, peer_review_release_display};
pub use message_tool_receipt::message_committed_receipt;

/// Maximum bytes accepted for one extension-owned data file.
///
/// Extension-data requests and local operators use this shared limit before
/// allocating file contents.
pub const EXTENSION_DATA_MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

mod agent;
mod agent_cleanup;
mod agent_cost_ledger;
mod agent_creator_topology;
mod agent_discovery;
mod background_completion_outcome;
mod blob_store;
pub use blob_store::{SessionStageReport, download_local_blob, stage_session};
mod blob_worker;
mod client_writer_lifecycle;
#[cfg(test)]
mod client_writer_lifecycle_tests;
mod codemode;
pub use codemode::{PYTHON_WORKER_ARG, SCHEME_WORKER_ARG, register_codemode_workers};
mod compaction_recall;
mod daemon;
mod debug_log;
mod dedup;
mod diagnostic_cleanup;
mod discovery;
mod discovery_workdir_source;
mod error;
mod event;
mod event_log;
mod extension;
mod extension_isolation_tempdir;
mod extension_launcher;
mod extension_stderr_mirror;
mod format;
mod harness;
mod history_reader;
mod image_verification;
mod internal_envelope;
mod internal_self_extension;
pub mod internal_tools;
mod model;
#[cfg(feature = "output-length-test-barrier")]
pub mod output_length_test_barrier;
mod prompt;
mod provider_cache_residency;
mod provider_capture_writer;
mod retention_cleanup;
mod retention_fs;
mod secrets;
mod self_info_tool;
mod session_cleanup;
mod session_init_deadline;
mod settings;
mod sharing;
pub use sharing::{fetch_shared_blob, run_sharing_worker, sharing_public_id};
mod shutdown_tool;
mod tool_turn;
mod trace_export;
mod turn;
pub mod version;

pub fn dump_initial_prompt(
    out_path: &std::path::Path,
    user_message: &str,
) -> Result<(), HarnessError> {
    harness::Harness::dump_initial_prompt(out_path, user_message)
}

pub use tau_core::{
    AgentEntry, AgentTree, SessionMeta, create_state_directory, list_session_metas,
    session_is_locked,
};
pub use tau_proto::AgentId;

pub use crate::agent::WorkStatusReport;

pub(crate) fn parse_agent_id(value: impl AsRef<str>) -> AgentId {
    AgentId::parse(value.as_ref()).expect("harness stores only valid agent ids")
}

/// Build a validated connection identifier used by test modules.
#[cfg(test)]
pub(crate) fn test_connection_id(value: impl AsRef<str>) -> tau_proto::ConnectionId {
    tau_proto::ConnectionId::parse(value.as_ref())
        .expect("test connection id must satisfy the identifier grammar")
}

/// Build a validated extension name used by test modules.
#[cfg(test)]
pub(crate) fn test_extension_name(value: impl AsRef<str>) -> tau_proto::ExtensionName {
    tau_proto::ExtensionName::parse(value.as_ref())
        .expect("test extension name must satisfy the identifier grammar")
}

#[cfg(feature = "provider-test-support")]
pub use crate::daemon::run_embedded_message_with_test_provider;
pub use crate::daemon::{
    BootstrapId, BootstrapPromptOptions, CreateOrExistingSessionServeOptions,
    CreateSessionServeOptions, EPHEMERAL_ENV, EXPLICIT_AGENTS_DIRS_ONLY_ENV, EmbeddedOptions,
    ExistingSessionServeOptions, FixedSessionServeOptions, HarnessEnvironment, HarnessStorageMode,
    INITIAL_UI_INTRODUCTION_NOTICE_ENV, InteractionOutcome, MEMORY_ONLY_AGENT_STORE_ENV,
    MEMORY_ONLY_ENV, ServeOptions, SessionLaunchStatus, get_daemon_rendered_system_prompt,
    get_daemon_rendered_tool_definitions, run_component_with_cli_options,
    run_component_with_internal_tools_and_initial_ui_stdio,
    run_create_or_existing_session_component_with_internal_tools,
    run_create_session_component_with_internal_tools, run_daemon, run_daemon_with_internal_tools,
    run_daemon_with_sources, run_embedded_message, run_embedded_message_with_options,
    run_embedded_message_with_options_and_internal_tools, run_embedded_message_with_sources,
    run_embedded_message_with_trace, run_existing_session_component_with_internal_tools,
    send_daemon_message, send_daemon_message_with_trace,
};
#[cfg(any(test, feature = "echo-agent"))]
pub use crate::daemon::{
    run_daemon_with_echo, run_daemon_with_echo_on_listener, run_embedded_message_with_echo,
};
pub use crate::error::{ExtensionSpawnError, HarnessError};
pub use crate::extension::{harness_log_path, session_logs_dir};
pub use crate::format::{format_extension_event, format_tool_progress};
pub use crate::harness::{
    AgentToolCall, Harness, inspection_settings_files, normalized_wait_timeout_minutes,
};
pub use crate::internal_tools::{
    AgentOwnedInternalToolCall, InternalToolHandler, InternalToolHandlers, InternalToolHost,
};
pub use crate::settings::{
    EXTENSION_CLI_OVERRIDES_ENV, ExtensionConfig, HARNESS_CONFIG_CLI_OVERRIDES_ENV,
    ROLE_CLI_OVERRIDES_ENV, STARTUP_ROLE_ENV, builtin_extensions,
    resolve_extensions_with_environment_and_cli_overrides, resolve_inspection_extensions,
    validate_cli_overrides, validate_cli_overrides_with_source,
    validate_extension_environment_and_cli_overrides,
    validate_extension_environment_and_cli_overrides_with_source,
};
