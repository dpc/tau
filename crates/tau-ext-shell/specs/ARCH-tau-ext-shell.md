# ARCH-tau-ext-shell: tau-ext-shell architecture

`tau-ext-shell` owns Tau's local filesystem and subprocess tools. It must avoid process-global cwd changes after startup: concurrent tool workers resolve paths against per-agent state instead.

`blob_export` reads a regular file or encodes a directory off the protocol loop under
the same remembered workdir authority, then the main loop drives one typed
Blob upload operation at a time. `blob_import` drives a verified typed download on
that loop and hands the completed bounded bytes to a shell worker, which creates
an original-basename mode-0600 file inside a fresh mode-0700 private parent, a
generic private fallback file, or validates and extracts a standard tar+zstd
directory archive on the shell host. `tau-blob` owns the directory codec.
Verified immutable directory MIME selects extraction. Ordinary archive file
exports remain files even when their bytes match a directory export.
Export binds filename and effective MIME before upload and returns only kind and
reference. Import returns recorded MIME after identity verification. File kind
and exposed path are independent of private-parent cleanup ownership.
Exact request correlation and complete Blob
frame validation precede transfer-state acceptance; cancellation submits
Abort/Close best-effort and suppresses the normal tool result.
Cancellation observed while packing a directory reports a cancelled terminal
before any upload starts.
Verified originals waiting for or executing temp-file writes share a separate
512 MiB hard admission budget. A separate reservation spans preparation,
transfer and result publication: at most 128 MiB concurrently or one larger
configured original alone. On temporary reservation contention, new transfers
wait briefly in the bounded scheduler queue instead of occupying workers.
An admitted import retains its queue slot until it can schedule the final
local write, even when new preparations fill the queue. The accepted Configure
policy sets independent stored and expanded limits, each defaulting to 32 MiB.
Workers observe cancellation and
shutdown and attempt best-effort removal of unreported files and directory
trees; removal may fail.

Image inspection is not shell-owned. `std-utils` consumes stored originals by
canonical blob reference, so no-shell roles can inspect an already-permitted blob
without inheriting workdir, import, or local filesystem authority.

## Shared sockets

With `socket_publish` enabled, the shell can publish any reachable absolute
Unix stream socket path or TCP destination. At setup, the shell checks only
the target's syntax. On each open, a bounded stream worker resolves names and
dials from the extension's namespace. The shell sets up capabilities off the
dispatch loop. Each exposure or forward has its own control for admission and
revocation.
Before scheduling a tool job, the shell captures the current loaded caller.
Retirement invalidates pending commits and releases controls; replay cannot
recreate the controls. The shell owns the Unix paths on its execution host.
The harness owns transport authority; see
[ARCH-tau-harness](../../tau-harness/specs/ARCH-tau-harness.md).

## Forwarded providers

The shell owns the client-facing Unix listeners and keyless profiles for the
configured publisher/export pairs on its execution host. The shell service
produces both directly, outside extension state. Each listener serves one broker
registration. On withdrawal or shell shutdown, the shell retires the
corresponding paths and streams. Replacements use fresh paths. The provider
retains credentials and policy. Commands sharing the environment can reach the
same endpoints.

## Per-agent instance workdir metadata

The extension instance name from `configure.instance_name` defines the workdir
metadata key: `ext_<instance>_cwd`. The built-in core shell instance therefore
uses `ext_core-shell_cwd`. If multiple shell instances are configured, each uses
its own instance-derived key and keeps an independent cwd map.

An absent key initializes from the validated process cwd frozen after startup
configuration. The CLI and harness do not seed a built-in instance or copy paths
between namespaces. The extension publishes transient
`agent.metadata_set_request` events; committed harness-authored
`agent.metadata_set` / `agent.metadata_unset` facts are the source of truth. The
extension updates its in-memory cache only after seeing those events, publishes
fresh `agent_context.workdir` after each committed change, and emits
`extension.context_ready` only after publishing the initial cwd context for a
loaded agent. Both publications use `persist=false` wire metadata and commit before
the harness updates prompt projection or releases readiness. Metadata values are
inheritable so child agents start in the parent's remembered workdir. Stored
stale or malformed values remain
authoritative and fail closed until an explicit absolute setter repairs them.
See
[SPEC-agent-metadata-requests-and-canonical-facts](../../../specs/SPEC-agent-metadata-requests-and-canonical-facts.md).

The initial default write carries a fresh mutation id for that load. A matching
refusal while readiness still depends on the write ends the connection so the
harness can release its wait.

If a matching `AgentMetadataSetRejected` arrives before the echo, the setter
returns an error or honors a pending cancellation. The cwd stays unchanged.
The rejection must match the agent, key, and mutation id.
A pending setter retains its matching live metadata echo until discovery
installation. A delayed acknowledgement uses that echo and the latest
cancellation state, even if another write has since changed the cached cwd.

Persistent setters reject canonical paths that cannot round-trip through
UTF-8 metadata before reserving a change. On Unix, the getter and passive
context require directory search permission, not permission to list entries.

Every tool invocation snapshots the committed workdir at admission. Relative
resolution, command execution, and directory-lock setup retain that snapshot
through queueing and lock waits. Generic call-level `bash.cwd` and
ChatGPT-facing `exec_command.workdir` remain invocation-only overrides and
never emit metadata. The latter is distinct from the persistent top-level
`workdir(path)` read/set transaction governed by
[SPEC-per-agent-extension-workdirs](../../../specs/SPEC-per-agent-extension-workdirs.md).

## tau-client runtime boundary

The shell extension uses `tau-client` for protocol startup, exact
subscriptions, configuration error reporting, replay/live dispatch filtering,
and serialized output. Shell-specific policy remains local: cwd folding,
session/agent lifecycle cleanup, directory-lock scheduling, tool cancellation,
and `StartAgentResult` correlation are owned by `ShellRuntime`.

Worker and scheduler output goes through a shell-local `Output` adapter. Optional
progress and diagnostics use `ClientHandle::send_detached` in production, so
they do not block worker threads on protocol flush. Sole model-tool terminals,
user-shell completion, session and per-agent discovery, correlated context,
prerequisite metadata, and readiness use checked ordered writes instead. The
extension retains tool ownership until checked terminal flush and retains a
workdir-setter reservation through its canonical metadata echo and, for a loaded
agent, the installed-discovery acknowledgement until the correlated terminal
flushes. A failure in mandatory output
wakes and exits the extension loop, allowing disconnect cleanup to release
harness waiters rather than leaving a connected provider with missing
settlement. Configure-time tool
re-registration deliberately uses synchronous
`register_local_tool`: tau-client buffers that declaration behind static startup
defaults and flushes the configured override before `Ready`. Tests can use an
mpsc-backed adapter for direct state-machine coverage.

Before mandatory tool-terminal output, ext-shell measures the complete encoded
report envelope. If optional structured UI diff data alone makes a successful
or partially successful file-mutation report too large, ext-shell replaces only
that diff with an explicit truncation marker. If necessary, it uses a shorter
marker, then omits the diff payload entirely. The model-visible success or
error, changed-file summary/details, display status, and path/range arguments
take precedence over the optional diff. If the report still exceeds the cap
without the diff, mandatory output fails.

## User-shell execution and completion

Model `bash` and `exec_command` opt into
[SPEC-streamed-tool-output](../../../specs/SPEC-streamed-tool-output.md).
Streaming defaults on; per-call `stream: false` suppresses intermediate source
and its deadlines, while retaining bounded capture, final output, and spooling.
This suppresses source in both model context and UI; UI lifecycle progress
remains enabled. The optional `stream` parameter is a deliberate Tau-only
extension: verified Codex revision `81b995a6c9a4c978f399775cfa5ce50702368749`
has no matching control, and Tau needs per-call suppression of unwanted
intermediate context without adopting Codex's session/polling interface.
This is the documented divergence under
[REQ-model-trained-tool-compatibility](../../../specs/REQ-model-trained-tool-compatibility.md).

When enabled, worker-local capture forms immutable ordered batches after 15 seconds idle
or 30 seconds from the first pending output, never on size alone. Bounded rolling
buffers retain recent diagnostics, report omissions, and keep draining both
streams without cancelling execution on overflow. A checked final flush follows
earlier accepted reports. The producer retains available cancellation tails
without repeating accepted batches; an unavailable tail does not erase them.
Writer pressure uses a bounded capacity token reserved before effects and an
event-driven wake, with no retry timer. The producer retains one bounded,
immutable sealed frame while continuing to drain pipes into its bounded recent
tail. Unix capacity callbacks own both
ends of a nonblocking wake pipe; non-Unix callbacks use the existing coalesced
output channel. The producer uses an explicitly ordered checked send to flush
final output after accepted detached frames.
The optional saved-output spool is capped at 16 MiB and reports incompleteness
truthfully. For completed direct model commands, saved-output metadata reports
whether the saved output is complete, partial, or unavailable, regardless of
native body truncation. This also applies when the final harness capture omits
bytes or earlier live batches leave only a terminal tail.
User-shell endpoints
and non-model adapters retain their existing separate lifecycle.

Model shell tools and user `!`/`!!` commands share isolation and output capture.
The generic tool `bash` (internal `shell`) uses `bash -c` on PATH; `exec_command`
and user commands use `sh -c`. Explicit `shell.command` and `shell.prefix` apply
to every surface. See [SPEC-tau-ext-shell-stdio](SPEC-tau-ext-shell-stdio.md) for
terminal formatting and [SPEC-tau-ext-shell-process-lifecycle](SPEC-tau-ext-shell-process-lifecycle.md)
for foreground observation, cancellation and reaping.

The default `read(path, offset?, limit?)` returns unnumbered text starting
at the 1-based offset. Direct and nested calls use the same caps: the
requested line count, 2,000 lines, and 15 KiB. The reader uses the same
line flags as shell output. The `next_offset` header gives the first unseen
line. If the first line is too large to fit, use the shell to read a slice
of the original file. The reader does not save output to a separate file.

Inside `exec`, numbered `read`, `ls`, `find`, `grep`, and coordinate `edit` mismatch
recovery use a 1 MiB limit for rendered UTF-8 text in place of the direct-call
preview limits. The limit includes request-limit notices and the mismatch
diagnostic. Input, range, match, entry, and context limits still apply.
`grep` keeps long headings and lines; `find` and `ls` keep path records whole.
Only overflow of the selected string triggers a request for a temporary file.
On overflow, the string contains a prefix and saved-output metadata with the
path or a notice that saved output is unavailable.

Direct numbered `read`, `grep`, `find`, `ls`, edit-recovery, and user `!` / `!!` UI surfaces
use a 10 KiB visible bound. Model `bash` / `exec_command` uses a 15 KiB
native `output` body bound. Small result metadata is deliberately outside that
budget, which does not cap fully rendered provider text. Each preserves its
native rendering and metadata. For `exec` command children, the shell also collects
the split streams defined by
[SPEC-terminal-tool-reports-and-canonical-outcomes](../../../specs/SPEC-terminal-tool-reports-and-canonical-outcomes.md).
For these calls, ext-shell spools output only when the split streams exceed
their shared 1 MiB limit. Streaming and preview omissions do not affect that
decision. For the other surfaces, ext-shell spools output when a cap truncates
it. The private temporary artifact holds at most 16 MiB of the ordered native
rendering. Complete saved artifacts use `full_output_path`; artifacts
that hit the saved cap use `saved_output_path` plus explicit incomplete
metadata. Ordinary expiration requires both 32 later relevant ext-shell calls
and 15 minutes, with cleanup triggered by a relevant call. Graceful shutdown
remains unconditional. Startup-call cleanup independently removes provably dead
crash leftovers older than 15 minutes.
On Unix, each artifact directory is mode `0300`, each file is mode `0600`, and
an owner lock prevents crash cleanup from touching a live process's artifacts.
Platforms where ext-shell cannot enforce equivalent privacy report
`saved_output_unavailable: true` instead of publishing a path.

At the shared spawn boundary for model and user shell commands, ext-shell
applies the terminal defaults in
[SPEC-tau-ext-shell-stdio](SPEC-tau-ext-shell-stdio.md). The pager policy clears
inherited `LESS` and sets `MANPAGER` and `BAT_PAGER` to `cat` before applying
`shell.extra_env`. After overrides, it protects `PAGER`, `GIT_PAGER`,
`GH_PAGER`, `JJ_PAGER`, `SYSTEMD_PAGER` and `NEXTEST_PAGER` with `cat`.
`shell.non_interactive_pager: false` disables the pager defaults.

An optional `shell.allowlist` provides a best-effort command/cwd guardrail for
model `bash`, ChatGPT-facing `exec_command`, and user `!`/`!!`. It is not a
sandbox or security boundary. Absence preserves unrestricted execution; an
explicit empty list denies all. Each rule conjunctively binds an absolute
canonical-workdir glob to exactly one raw submitted shell-language command matcher:
the existing `command` glob or a `command_regex` regular expression. Any complete
matching pair allows execution. Both match the whole raw command case-sensitively;
regexes receive implicit absolute anchors, including across newlines. Workdir `*`
stays within one path component while `**` crosses components; command globs retain
globset grammar and treat separators and newlines as ordinary characters.
Each rule may include an exact operator-authored `description` of at most 1,024
UTF-8 bytes. Descriptions are presentation-only and do not affect matching.
Authorization uses bounded matcher compilation and occurs before
process spawn. It does not inspect the configured shell/wrapper, environment,
`PATH`, shell expansion, or resolved executables. Denials disclose each typed
command matcher with its paired workdir and optional description so an agent can
choose a permitted command. Generated denial text never includes the submitted
denied command. Descriptions are model-visible and appear in denial diagnostics,
so operators must not put secrets in them.
The in-process `grep` tool does not participate in shell allowlist checks.
Startup does not prevalidate user shell commands or configured shell/wrapper programs.

When an allowlist is present, the shell instance declares enforcement in its
transient `shell.allowlist` fragment. The fragment lists the effective typed
command/workdir selector pairs and their optional descriptions. The shell
sorts and deduplicates complete entries for display, keeping identical
selectors with different descriptions distinct. This leaves authored-rule
matching unchanged. For an explicit empty allowlist, the fragment displays
`none (all shell commands are denied)`. If the allowlist is removed, the shell
publishes an empty fragment in that slot. The shared `shell.workdir` fragment
stays static. The shell applies JSON escaping to selector strings, including
brace escapes, to keep authored glob syntax literal in the prompt.

For `!instance`/`!!instance` work, the extension owns a transient request registry,
process nonce, duplicate tombstones, cancellation flags, and running snapshots.
It accepts only live authenticated UI requests for its configured name and
nonce. The shared `tau-shell-interaction` protocol carries opaque custom events;
the harness never selects an executor or interprets a terminal.

Admission reserves the ID but waits for a live harness acknowledgement of a
generic activity lease before acceptance or worker scheduling. Cancellation
remains sticky while waiting. For `!`, the extension releases the hold after
terminal publication. For `!!`, it waits for the append to report success or failure. Unknown
outcomes do not release or retry automatically; disconnect retires all holds.
See [SPEC-extension-activity-leases](../../../specs/SPEC-extension-activity-leases.md).

Running recovery holds the active registry lock through the checked row sends,
then releases it before the completion marker. Workers remove entries before
sending terminals, so a terminal cannot overtake its recovery row.

The extension sends the checked terminal before requesting an activating context
append for `!!`. The agent view uses model-shell line capture and final rendering
limits. The formatted recovery file is separate from the plain UI spill.
For `!`, the extension sends the terminal without requesting a context append.
The append outcome is independent of execution and never causes a rerun.
Path completion uses bounded extension-host filesystem traversal
and the selected agent's committed workdir on a cheap lane, without launching
a shell or evaluating its wrapper.
See [SPEC-extension-owned-shell-interaction](../../../specs/SPEC-extension-owned-shell-interaction.md).

## Scheduler and shutdown ordering

The manual loop puts calls in later phases, including workdir setters, in a
separate bounded queue before admitting them to workers. The loop handles
cancellation in that queue and preserves the admission cwd. Workers wake the
loop after the last scoped output handle drops. A workdir setter also waits for
its metadata transaction to finish. The loop keeps only the latest response
cursor per agent and any older scopes that are still draining.
See [SPEC-tau-ext-shell-directory-locking](SPEC-tau-ext-shell-directory-locking.md).

Tool invocations run through a fixed native-thread `WorkScheduler` with bounded
priority queues. The scheduler owns worker threads and sender clones used to
publish protocol messages. Dropping the scheduler is therefore a deterministic
shutdown boundary: queued work is discarded, workers are woken, and already
running jobs are joined before drop returns.

Every admitted model tool call except the dedicated workdir-setter transaction
has one bounded cancellation lifecycle from scheduler enqueue through terminal
reporting. Scheduler dequeue, directory-lock waiting and acquisition, and
dispatch transfer the same lifecycle authority. Cancellation and effect start
race through one atomic transition: cancellation first emits one cancelled
terminal and prevents process spawn or filesystem mutation; effect start first
retains active shell/search cancellation without promising rollback. Terminal
reporting removes the live registry entry rather than retaining call-id
tombstones. UI `!` / `!!` commands keep their separate cancellation path.
On tracked completion the shell also settles parked calls that have not
reached the scheduler, since the delegate can remain loaded.

Long-running read-only search tools that run after dequeuing (`grep` / `find`)
also register cancellation handles while active. Tool cancellation and runtime
shutdown signal those handles so filesystem traversal and buffered grep reads
can stop before scheduler drop waits for worker threads to exit. Grep cancellation
is cooperative; it cannot interrupt a blocked filesystem call or executing matcher.

At every session or process shutdown path, including explicit
`session_shutdown`, `disconnect`, EOF, reader decode errors, and output
shutdown errors, ext-shell must shut down `DirLockManager` and cancel queued or
running work. Retire tool lifecycles before sweeping locks so even workers
that register late see retirement. Cleanup releases manual locks and cancels queued lock waiters so
worker jobs blocked in lock acquisition can exit. On process termination paths,
only after this cleanup should `WorkScheduler` be dropped and the tau-client
manual runtime be finished so the protocol writer can flush and join.

## Tool tags

`tau-ext-shell` tags tools with neutral capability metadata such as
`shell:edit:line`, `shell:edit:replace`, `shell:edit:apply_patch`, `shell:exec:generic`,
`shell:exec:shell_command`, and `shell:workdir`. The extension must not decide which
model gets which
surface; `workdir` carries `shell:workdir`. The harness interprets these tags together with provider-published
model tags and role configuration. The exact-text implementation retains its
internal `replace` identity for configuration and extension lifecycle events,
but advertises the provider-visible `edit` alias. Its routed `tool.started`
and terminal reports therefore use `replace`, while its provider definition,
model call, and canonical terminal use `edit`. The line-coordinate
implementation also remains internally `edit`, so prompt construction rejects
a policy that enables both implementations together. `write` shares
the mutation and style tags of `replace`. It creates missing parent
directories and replaces the target atomically with the supplied UTF-8
bytes. Reads and both mutations apply a 10 MiB limit to existing files.
Text edits search the original snapshot literally after normalizing line endings and
excluding the initial BOM. Only a missing target triggers Unicode and
whitespace normalization. The replacement affects only the matched span;
unchanged, ambiguous or overlapping edits fail the batch.

## Skill and instruction discovery

`tau-ext-shell` discovers project AGENTS.md files and Markdown skills on its
execution host. It excludes user roots, even when a project is under HOME.
The harness captures user files on its own host. A project catalog contains
sampled skill metadata, including entries that lost a collision, and captured
instruction text. The shell keeps the corresponding file registry private.
Project skill roots come from ancestor `.agents/skills` and
`.agents.local/skills` directories.
`tau-skills` follows symlinks for skill roots, nested skill directories,
root-level Markdown skill files, and directory-level `SKILL.md` files. It
tracks canonical directories and stops traversing a branch when it reaches a
directory it has already seen.
Because the shell extension registers as a session context provider, it publishes
one complete session snapshot followed by `extension.session_context_ready` for
each `session.started`. For every `session.agent_loaded`, it publishes one
complete snapshot correlated to that load's `agent_initialization_id`, then
correlated workdir context and readiness. Replay defers this sequence until the
per-agent replay boundary so restored metadata wins over process defaults.
The shell stores each manual lock grant's receipt as noninheritable agent
metadata. When tracked-start cleanup releases a live grant, the shell uses the
receipt to append a passive advisory through
[SPEC-passive-extension-context](../../../specs/SPEC-passive-extension-context.md).
During agent load, the shell uses outstanding receipts from earlier owner
incarnations before signaling per-agent readiness. Both paths use the receipt's
grant identity. The shell retires the receipt on ordinary unlock or once it
gets an acknowledgment for the advisory. If the append remains unconfirmed,
the shell keeps the receipt for a later load without blocking initialization
indefinitely.
Keep project skill behavior in step with harness-owned user skill behavior.
Document intentional differences in
[SPEC-session-discovery-declarations-and-readiness](../../../specs/SPEC-session-discovery-declarations-and-readiness.md).
Both refresh on activity; only project roots follow the agent's shell workdir.
The shell uses the remembered cwd for the per-agent scan. For a canonical cwd
refresh correlated by the harness, the shell scans on its execution host and
replies under the same load identity. If project roots are unavailable, the
shell returns a diagnostic without changing user context.
Loaded workdir setters hold their reservation through the metadata echo until
the installed discovery ACK, even if cancelled. The harness owns
discovery readiness regardless of the setter's foreground or background lifetime.
The shell serves bounded reads only for catalogs the harness has acknowledged.
Each scan stages a fresh registry. If a soft refresh fails, the shell keeps the
last accepted registry. Disconnect and unload invalidate the corresponding reads.
All discovery publications use `persist=false` metadata and the ordering required by
[SPEC-session-discovery-declarations-and-readiness](../../../specs/SPEC-session-discovery-declarations-and-readiness.md).
The shell declares its `shell.workdir` and `shell.allowlist` prompt fragments
as transient. The harness commits those declarations before activating prompt
assembly state, as specified by
[SPEC-prompt-fragment-declarations-and-projection](../../../specs/SPEC-prompt-fragment-declarations-and-projection.md).
The harness owns skill-name validation at the protocol boundary, canonical
winner selection among announced candidates from all sources, model/user
invocation filtering, and `:skill` prompt expansion policy.
