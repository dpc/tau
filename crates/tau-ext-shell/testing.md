# Testing tau-ext-shell

This document owns the evolving test catalog for shell tools. Behavioral authority
remains in the applicable Linked Specs.

`manual_admission_snapshot_survives_holder_release` covers admission-time
ancestor/descendant snapshots for manual and automatic holders in both backends,
including escaped newline paths and cancellation after holder release.
`explicit_wait_stream_precedes_acquisition_or_cancellation` checks the explicit
tool emits one sequence-zero nonterminal source before acquisition or cancellation.
`dir_lock_stream_retries_capacity_and_closes_on_disconnect` saturates the real
tau-client detached FIFO with a gated writer, then cancels the registered waiter
and releases the holder while the source waits for capacity. It checks that the
source precedes the cancelled terminal after drain, or that the publisher exits
promptly on writer disconnect.
Generic stream ordering, replay, and `complete_only` suppression remain governed
by [SPEC-streamed-tool-output](../../specs/SPEC-streamed-tool-output.md).

`nested_stream_retains_aggregate_and_nonzero_exit_beside_terminal_tail` holds a real shell after it streams a batch and before it exits with code 7. The test checks that the nested result includes the aggregate and that the direct model-visible tail does not repeat streamed bytes.

## Provider forwarding

`src/tests/forwarding.rs` uses a simulated broker to test both command
environments, discovery, broker capacity errors, half-close, cancellation,
withdrawal, and replacement. `../tau/tests/provider_forwarding.rs` runs a
nested Tau client with the generated profile, a real broker, and a local fake
upstream. Both suites run without credentials.

## Protocol and UI

`dispatched_failures_render_identifiers_and_explanations` drives real dispatch
through the shared model renderer. It checks malformed types and control-bearing
rejected arguments, stable error identifiers, payload explanations, and separate
UI labels. Existing partial-patch, saved-output, cancellation, lock-progress and
terminal-budget fixtures retain their outcome and UI evidence while error
diagnostics move from headers into payloads.

Blob round-trip coverage checks that model-facing `blob_export` results keep the bare
key and that `blob_import` and `blob_export` status links carry the original filename.
Import accepts a bare key, URI, or Markdown autolink through `BlobReference`.

User-endpoint tests distinguish execution intent from live authenticated activity
acquisition acknowledgement. They check that effects wait for acknowledgement,
cancellation stays sticky, and the hold lasts through context settlement. Harness lifecycle tests
cover ownership, idempotency, interception, UI detach, disconnect, and idle-only
shutdown inhibition.

Registration tests assert model-visible schemas and validate provider-owned
examples with `tau_proto::validate_tool_examples`; custom/freeform examples receive
separate semantic coverage. Runtime tests lock startup subscriptions and
publications before `Ready`. UI tests assert `ToolUseState` progress and terminal
projection, including inferred directory-lock modes.
`registered_shell_tools_keep_safe_identity_when_cancelled` queues each registered
shell tool (including aliases and optional sockets) and checks the standalone
cancellation label. Wire tests check pending blob transfers, exact replacements
and patch byte sizes before effects, plus command and socket cancellation.
`disabled_updates_retain_final_output_past_publication_deadlines` checks that
disabled publication preserves terminal diagnostics from both pipes.
`disabled_streaming_retains_terminal_output` covers both shell
surfaces on exit, cancellation, and saved-output truncation.
`malformed_stream_control_prevents_shell_execution` rejects
non-boolean controls before spawning.
`shell_tool_reports_nonzero_exit_as_command_status` checks that the real
extension reports a nonzero exit as a neutral `exit: 7` chip beside `ok`, while
preserving the process facts in the result. Signal and timeout results retain
their distinct error labels. CLI terminal projection tests cover these labels
in foreground results and error severity in background and wait rows.
Real filesystem `find` tests require UI match counts to equal the raw result's
returned-record count for ordinary, limited, and empty searches; limit notices
and sentinel matches do not increase that count.
Native read/list/search/shell display tests also require visible limit or
truncation qualifiers and selected recovery metadata in full mode. They check
that displays preserve the command body without duplicating file contents or
stdout. The generic CLI sample-catalog test renders producer-exported synthetic
descriptors at narrow and normal widths in compact/full modes and checks the
existing theme roles.

`pi_read` and `pi_write` tests check continuation headers, line flags,
page bounds, byte preservation and symlink targets. The harness exercises
a write/read/edit cycle with the real Python worker and checks that
alternative edit arguments conform to the strict schema after conversion.

The internal `replace` / provider-visible `edit` tests cover strict object
shape, alias registration, snapshot-wide exact and fuzzy matching, all-or-nothing
failure, BOM and mixed-line-ending preservation, local inserted line endings,
compact results, no-op rejection, and the ordinary durable structured
diff for changed UTF-8 files. Harness lifecycle coverage preserves visible
`edit` requests and terminals while ext-shell receives and reports `replace`.

`apply_patch` success results use a canonical map with `format: status path...`
and an `output` body of escaped `A`/`M`/`D` path records, grouped in that order.
Lifecycle tests assert the exact canonical rendering for single-file, multi-file,
and escaped-path patches, without the old prose preamble.
The native `apply_patch` declaration uses the Codex single-environment Lark
grammar. Parser and filesystem tests cover updates without a first `@@`
marker, including after a move. They also cover explicit markers on later
chunks, end-of-file markers, and rejection of empty chunks.
The offline fixtures in `src/tools/apply_patch/tests/codex.rs` compare which
patches Tau and `codex-cli 0.174.0 --codex-run-as-apply-patch` accept or reject
and what bytes they leave on disk. These fixtures test the raw handler, where
Codex accepts forms outside the generation grammar, including a literal EOF
heredoc and an empty Add File. To protect existing files, Tau rejects Add File
and Move to when the destination already exists, including self-moves. The
`entry_exists` probe checks metadata without reading the target
or following a final symlink, so even a dangling link counts as occupied.
Tau rejects Environment ID because it targets a single environment.
Harness worker tests call the same patch handler through `tools.apply_patch(patch=...)`.
They cover alias routing, partial changes, manual locks, and intercepted starts.
`apply_patch` tests retain path-labelled UI-only diffs for every changed file,
including single-file updates, add/modify/delete multi-file patches, moves,
escaped paths, and partial failures. CLI rendering tests require exactly one
path header per changed file before its hunks.
Complete-terminal frame tests measure the exact transient emit envelope at the
shared 8 MiB boundary, including producer output after local-to-wire tool-name
scoping. They require singular edit/replace and path-labelled apply-patch UI
diffs to become explicit truncation markers when space allows, while success,
partial-failure details, display facts, and changed paths remain intact.
Exact-cap cases cover compact markers and omission of the diff payload when
even a compact marker cannot fit.

Workdir coverage includes initialization, replay precedence, malformed state,
setter admission/commit/cancellation, concurrent rejection, and call-local
`cwd`/`workdir` behavior. Runtime discovery tests cover explicit initial cwd,
canonical committed-value scans, same-path deletion, unavailable roots, and
installed-ACK setter reservations through cancellation. Harness discovery tests
cover source/agent isolation, superseded tokens, timeout/disconnect fallback,
required-skill repair, source reconnection, and both retained prompt phases.
Endpoint tests cover explicit instance selection, stale-session/process rejection,
targeted execution, owner-bound cancellation, bounded IDs, duplicate execution
rejection, and exactly one terminal result. Capture tests compare interleaved UI output,
formatted agent output without stream labels, and the bounded recovery file.
Recovery tests check that a racing worker sends its terminal after its
running row and that the next snapshot omits the finished command.
Prompt coverage asserts the shell-owned declaration and prose, default/prefixed
and unavailable rendering, effective-capability and contributor filtering,
shared-fragment coalescing/lifecycle, and the cold-resume prompt oracle.
User-shell producers emit opaque `shellux.reply` events rather than first-party
`_reported` frames. Generic harness tests cover immutable publisher identity,
agent-scoped debug suppression, and passive append commit/failure and replay.
The production endpoint E2E test submits duplicate intent with two UIs observing.
It checks for one durable activating append and one provider response to the
resulting `ToolData`.
Schema tests check that `exec_command` requires `cmd` and accepts `workdir`,
while `bash` requires `command` and accepts `cwd`. The generic write probe
uses Bash array syntax to check the default interpreter.
Blob coverage drives fake correlated export and import RPC responses, proves
original-byte equality and private imported-file permissions, asserts
minimal `kind`/`blob` export and `path`/`size`/recorded-MIME import header
projections, passes the exported bare key directly into import, and passes
the returned path as an ordinary filesystem artifact; image inspection consumes
the same reference directly through `std-utils`.
Canonical keys have 24 lowercase hex digits and no algorithm label. Coverage
also checks rejection of deprecated full `blake3:` keys.
The same protocol roundtrip covers nested directory export and key-only import.
Argument tests cover equivalent bare-key, plain URI, and Markdown autolink
imports before transfer scheduling. Registration tests verify the shared schema
pattern accepts those same three forms and rejects malformed or full64hex keys.
Codec tests cover deterministic bytes, empty/binary members, exact stored and
expanded bounds, link/path/type rejection, tar endings and zstd corruption.
Worker tests cover canceled/failed extraction cleanup and aggregate reservation
release; storage tests cover larger chunked originals, restart and configured
Begin/Open rejection.
Terminal display coverage keeps the export source or import destination path,
verified byte size, and canonical blob URI visible in the status line without
displaying file contents.
the removed GPT `cwd` spelling appears only in an explicitly named legacy
compatibility test.
Allowlist coverage distinguishes absent from empty configuration, validates
strict paired absolute-workdir/raw-command glob or regex rules, exercises glob
separator/multiline semantics and regex implicit absolute anchors, and rejects
cross-rule mixing. It locks the `jj (?:log|show [a-z]{6,32})` regex at the 5/6/32/33
boundaries plus bad characters, whitespace, newlines, options, arguments, and shell
operators. Configuration coverage rejects invalid, both, neither, case-insensitive,
and resource-bounded matchers. Integration tests cover generic `bash`, ChatGPT
`exec_command`, and both user context modes, including typed-pair disclosure and
proof that denial does not spawn. Description coverage locks the 1,024-byte UTF-8
boundary, exact omission, JSON/control/Unicode and prompt-brace escaping, complete-entry
prompt de-duplication, authored denial ordering, prompt republication, and generated
model/user denial privacy.

## Processes, locking, and scheduling

`failed_delegate_sees_released_lock_on_same_loaded_followup` has a tracked
delegate acquire a real shell lock and then encounter a provider failure.
The test checks that cleanup releases the lock and that the notice does not
start a prompt. It also checks that the next prompt to the same loaded
delegate contains exactly one lock-loss notice naming the directory.

`delegate_return_settles_background_edit_waiting_on_parent_lock` checks that
a prevented edit settles on the loaded delegate’s background route.

The `response_barriers` tests pause real workers at manual and automatic lock
handoffs. They cover parallel sibling calls and consecutive regions, plus
rejected and canceled barriers, ordinary errors, replacement grants, and
recovery in a later response.

Wait-diagnostic tests cover manual and automatic lock holders, parent/child
overlap, earlier queued blockers, and cancellation in both lock backends.
Full-dispatch tests check the bounded automatic-holder message with
large command payloads.

Process tests check shared spawn defaults for agent tools and user `!` and
`!!` commands. They check that direct stdout uses a terminal sized at 120 columns
by 40 rows on Linux, Android and macOS and a pipe elsewhere. They also check
non-TTY upstream stdout in a pipeline, no controlling terminal on Unix, null
stdin, `TERM=dumb` and separate stderr capture. Other cases
cover poll readiness, termination classification, timeout, cancellation,
signals, bounded capture, truncation, and descendants retaining output
endpoints after foreground exit. Unix-only helpers are gated and may skip
when unavailable.

Model shell calls have no local execution deadline. Harness cancellation
scheduling regressions cover replacement, immediate expiry, frozen capability,
ownership, completion races, and the distinction between informational updates
and effective cooperative requests. Shell lifecycle tests cover cancellation
before effect start and after output, plus natural completion without a timeout.
The Unix `shell_spawn` tests inject transient and permanent start errors,
checking bounded retries, cancellation, and one execution despite a nonzero
exit.
On Unix, a synthetic always-ready reader checks bounded passes and exact tail
capture on resume. A live writer exercises cancellation and the post-exit drain.
Closed-output tests pause before reap to check cancellation ordering and before
the first exit observation to check that a late cancellation preserves status
without signalling or releasing the PID.

Saved-output regressions cover representative native numbered read/list/user-shell
renderings under the 10 KiB visible cap and the model-shell native `output`
body under the 15 KiB cap, the 16 MiB hard cap,
honest complete/incomplete metadata, exact-path privacy,
ordinary expiration only after both 32 later relevant calls and 15 minutes,
unconditional graceful shutdown, and startup cleanup that removes only an old
dead Tau-owned artifact while retaining old live-owner and unrelated temporary
directories. Remaining manual verification should exercise the explicit
saved-output-unavailable fallback and caller-local grep/find/edit-recovery
rendering.
`exec_shell_split_capture` checks split streams at the shared cap and overflow recovery.
The pager tests use repository fixtures so they do not depend on host pager
configuration. They verify that protected pager values win over ordinary
overrides and that inherited `LESS`, `MANPAGER` and `BAT_PAGER` are reset
without displacing explicit settings. They also cover the opt-out, pager
stalls after EOF, timeouts and parity between agent and user commands.
The dedicated grep regressions exercise in-process matching, ignore overrides,
explicit symlink and special-file policy, Unicode/BOM/invalid-byte rendering,
the global extra-match sentinel, search-buffer exhaustion and cooperative read
cancellation without relying on an installed `rg` executable.
Other targets cover equivalent foreground and bounded-drain behavior;
Windows-only changes are compiled for Windows when practical. See
[`SPEC-tau-ext-shell-process-lifecycle`](specs/SPEC-tau-ext-shell-process-lifecycle.md).

`overlapping_unlock_retires_only_the_publishing_grant` races ordinary unlock
against immediate and queued receipt publication on both backends. Replay
should report a lost replacement grant, never the unlocked one.

Directory-lock tests cover manual and automatic lifecycle, ancestry conflicts,
path-local FIFO fairness, same-owner rules, cancellation, cleanup, force unlock,
backend parity, lease reaping, reconfiguration, cross-instance identity, adaptive
polling, and predicate-backed same-process wakeups. Both backends exercise
coverage loss, partial self-conflict, cancellation and backend swaps while
automatic calls wait. A runtime test checks that disabling filesystem locks
cancels a queued shell before dispatch. See
[`SPEC-tau-ext-shell-directory-locking`](specs/SPEC-tau-ext-shell-directory-locking.md).
The harness cold-repair regression runs the real shell. It cuts the journal at
a foreground shell call with a manual grant outstanding, then checks the first
automatic provider prompt for the uncertainty error and the manual lock
advisory. Shell protocol tests cover replay, retirement, and unconfirmed
appends.


Scheduler tests cover bounded admission, queued cancellation, drop, worker wakeup,
running-work joins, and cancellation after search work starts. Deterministic
handoff barriers also cancel after scheduler dequeue and after automatic-lock
acquisition but before effect start; both regressions require no mutation and
exactly one cancelled terminal. The response-order tests also pause before
automatic waiter registration and progress submission to verify FIFO and
barrier release on both backends. Retirement tests cover late automatic
waiters and unphased manual grants on unload, delegate exit and shutdown.
They release a blocker after retirement but before cleanup and check that the
queued manual update exits without a grant or receipt.
Large-argument ownership regressions use 1–8 MiB shell and edit calls to require
one queued payload allocation, argument-free error/workdir correlation, bounded
lock-wait snapshots, and unchanged local-to-wire terminal names.

## Discovery

Blob transfer tests import using only the reference and require restored safe
basenames, private-parent cleanup, unchanged bytes, mode-0600 files, and distinct
mode-0700 parents. Legacy or unsafe names use a generic fallback. Metadata coverage
checks explicit MIME precedence, inference, absent types, bounds and immutable
metadata identity across store restart and protected reads.

AGENTS.md tests cover ancestor and local ordering, size caps, user roots before
project roots, and trusted symlink following. Skill tests cover project/user and
XDG/legacy precedence, collisions through `tau-skills`, supported symlink forms,
and canonical-directory cycle detection.
Protocol coverage feeds deterministic complete session and correlated per-agent
skill/AGENTS.md snapshots and asserts `persist=false` metadata plus
snapshot-before-context-before-readiness ordering. It also covers rapid
multi-agent initialization, session-only collision diagnostics, and checked
discovery-output failure escaping dispatch so connection teardown can release
waiters.

## Mandatory output lifecycle

Production-runner regressions force writer flush failures for sole model-tool
terminals, user-shell completion, and the live workdir setter metadata
prerequisite. Each requires the failure to escape the manual extension loop so
harness disconnect cleanup can settle retained ownership. Focused workdir tests
require a correlated canonical echo to snapshot, but not consume, the setter
reservation; only successful checked terminal publication releases it.
Production FIFO regressions also block the real writer, observe actual exhaustion
of tau-client's 64-frame detached queue, and then cover model result, ordinary
error, directory-lock error, cancellation, normal and scheduler-rejected
`!!` user-shell completion, and the complete workdir
prerequisite/echo/terminal transaction. Each asserts exactly one correlated
reported terminal or prerequisite. Tau-client tests independently prove checked
synchronous output remains ordered and cannot starve behind continuous optional
output.
Harness test-provider fixtures use the `echo-agent`-gated empty discovery policy;
their child-process regression poisons `HOME` with a user skill and verifies the
fixture does not discover it. Production extension runners always use environment
discovery.

## `apply_patch` recovery and shell accounting

Direct shell overflow tests check the native 15 KiB body budget and the
smaller harness final-rendering budget. The final capture must retain a truthful
complete, partial, or unavailable saved-output header, including after earlier
live batches. Ordinary file reads verify exact saved text and UTF-8 boundaries.

`apply_patch` regressions keep expected-context mismatch headers single-line,
place bounded multiline recovery in `details.output`, and combine that recovery
with truthful `partial_changes` plus UI-only diffs when a later hunk fails after
an earlier mutation. Partial summaries, structured changes and diffs follow
execution order. Only completed moves include a source (`from` in the data,
`M <from> -> <dest>` in the summary). A failed source removal leaves an
`A <dest>` entry instead. Display-state coverage requires successful and partially
successful patches to name the first changed path, append `,…` for multiple
distinct paths, and report the distinct count as `NF`; failures before any
filesystem effect leave both fields absent.

The `bash` and model-visible `exec_command` accounting tests construct exact
rendered records for both streams, including line-ending and UTF-8
flags, and separators. They require `total_bytes` and saved artifacts to equal
that rendered UTF-8 form and to differ deliberately from raw process-byte
length where markers expand it.

## Shared sockets

Run the shell socket tests and the harness test
`shared_socket_shell_two_roots`. The harness test drives two real shells
over CBOR and loopback-only Iroh. It checks separate publish and forward
opt-ins and owner-only controls. It verifies that attaching does not probe the
target and covers binary half-close over a Unix target, TCP by hostname,
withdrawal, and agent unload. You can run the harness test without a production
identity or discovery service.

The shell wire tests check that the extension rejects malformed targets before
broker setup. They also cover non-loopback numeric addresses and retirement
during setup.
