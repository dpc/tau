# ARCH-tau-ext-utils: tau-ext-utils architecture

`tau-ext-utils` is a first-party utility extension. It owns the model-visible
`timer` tool in the `timer` group, the provider-independent blob consumer
tools `view_image(key)` and `read_audio(key)`, and a default-enabled `papercut` diagnostic reporter.
The internal `read_image` and `read_audio` tools share the existing directed Blob download state machine on
the main loop. It rejects descriptors above the 8 MiB source limit before
collecting bytes, verifies complete size and digest, and either decodes
the raster image or identifies the audio MIME type off-loop. At most eight
media calls and pending canceled allocations are active, counting prepared
uploads as well as downloads; only one decode runs at a time. The exact decoder cancellation token prevents a
late completion from claiming a reused call id.

The captured harness invocation policy alone selects prepared output storage.
Inline preserves the existing typed bytes without another put. Blob uploads
the exact prepared encoded bytes through the existing Begin/Write/Finalize flow
and emits reference-only content only after verifying the final size and digest.
This never substitutes the original blob key or changes crop/profile metadata.
Live `tool.cancel_request` cancels the matching invocation; canonical
`tool.cancelled` remains an idempotent retirement signal. Cancellation and shutdown close reads and abort uploads best effort, including
late allocation responses under their captured session. Cancellation or lost
acknowledgment may leave shared committed bytes; errors never retry preparation
or silently fall back to inline output.

Production persistent invocations use Blob when the harness captures durable
scoped authority. Ephemeral/memory-only invocations retain Inline; the utility
does not promote them because shared Blob storage happens to be available.
See [SPEC-typed-image-tool-results](../../../specs/SPEC-typed-image-tool-results.md).

The reporter is declared unless its configured instance sets
`papercut.enable: false`; ordinary global and role tool policy still controls
its effective visibility.

The independent `papercut_history.enable: true` switch declares three otherwise
absent history tools: metadata-only `papercut_list`, single-report
`papercut_read`, and whole-active-file `papercut_archive`. Their registration
defaults off for every role, and their distinct `papercut_history` group prevents
ordinary reporter-group grants from authorizing history; exact role grants or an
explicit history-group grant are required. All use the
reporter's authenticated User-scope instance and the same locked active file
as the operator CLI. List returns numbered metadata and a complete-file generation.
Read requires a one-based index and that expected generation, and returns only the
selected report. Stale generations and invalid indices fail. Archive requires the
listed generation; callers should read all listed reports first. The extension
validates the current snapshot and the shared v1 record contract before requesting
conditional archival. The generation identifies bytes; it does not prove semantic review.
The harness checks the same generation under the reporter's append lock, renames
to the first unused numbered archive without replacement, and syncs the directory.
A concurrent append makes archival fail rather than archive a different snapshot.
These tools neither enumerate nor delete the private archives.

The dedicated inspection bootstrap runs before timer state, timezone discovery
or extension-data clients exist. It shares the ordinary configured tool
registration constructor, including groups, prompt fragments and
`papercut.enable`; no timer or papercut operation runs. See
[SPEC-extension-declaration-inspection](../../../specs/SPEC-extension-declaration-inspection.md).

`papercut` accepts only a bounded report string and uses the existing
per-instance `ExtensionDataScope::User` `AppendFile` RPC to append one
newline-terminated v1 JSONL record to its owned `papercuts.jsonl` relative
filename. The shared `PapercutRecord` type defines this v1 contract for the
reporter and the developer CLI. The harness resolves it to
`<tau-state>/ext/<configured-std-utils-instance>/papercuts.jsonl` and
serializes User-scope appends across harness processes sharing that state root
and instance. The record attributes the report from the routed tool caller and
current live `session.started` fact; it never accepts model-supplied
attribution. It is best-effort diagnostic data, not timer or journal state:
memory-only storage denial, quota, RPC failure, and a final-shutdown race can
leave the observation unrecorded. The call completes without telling the agent
whether the append succeeded; failures appear in diagnostics and in the UI, not
as an actionable agent result. The reporter does not retry. Ephemeral sessions
append to the same durable file. Papercut calls are
live-only and never replay-append. Existing per-session papercut files remain
historical blobs and are not migrated.

The approved narrow operator exception from task 149f lets `tau dev papercut
list` and `clear` read only the normal `std-utils` instance's canonical file.
It does not select arbitrary extension data or exposes other extension payloads. Both
commands use the ordinary Tau state root or their explicit `--state-dir`;
absent standard-instance storage is an empty history, and clear with the matching
generation is a successful zero-record no-op. They take the same extension-directory lock as `AppendFile`.
List reports the generation of the exact bytes it renders. Clear validates and
atomically renames the complete file to the first unused numbered archive only
if the listed generation still matches under the lock. It reports the locked
record count and archive path; list remains active-only. Appenders released
after the archive create a fresh active file. Archives preserve the original
private bytes indefinitely without enumeration, expiration, or automatic deletion. Malformed,
unsupported, oversized, symlinked, non-regular, or unrenderable active records
fail closed and remain intact, and clear never replaces an occupied archive path.
This exception uses the explicit semantics approval in
[GATE-persistence-and-extension-interface-change-approval](../../../specs/GATE-persistence-and-extension-interface-change-approval.md).

The extension uses deferred startup so it can validate this closed
per-instance configuration before dynamically declaring its tools and prompt
fragments. This preserves normal configured prefix scoping and avoids exposing
papercut or its prompt when explicitly disabled.

Timers are session-scoped operational state, not a separate durable database. The
extension reconstructs active timers by folding catch-up input:

1. replayed `tool.started` for `timer` records the original call arguments by
   `call_id`;
2. replayed successful `tool.result` / `provider.tool_result` applies the
   schedule/cancel mutation from those original arguments;
3. replayed timer-created `agent.prompt_submitted` and `agent.prompt_steered`
   events remove
   one-shot timers or advance periodic timers, including prompts queued while an
   agent was busy;
4. non-replay `agent.replay_complete` gates firing, so overdue restored timers do
   not submit prompts until the owning agent's catch-up has reached its boundary.

A successful replayed schedule supersedes the same ID even if a previous
one-shot's prompt is still queued. Live calls still reject active duplicates.
On protocol 29.3 and later, `ctx_id` is `timer:<id>:<count>.<tag>` with
`.<next_micros>` appended for fixed intervals or `.<collected_micros>` for
wall-clock schedules. Replay takes the maximum count and progress timestamp
independently, so delayed or reordered prompts preserve live progress.
Older readers that expect a suffix only for intervals ignore new tagged
wall-clock wakes and can repeat them.
The 32 lowercase hex digits correlate the full tool call ID (or preset start,
previous end and ID) with the authenticated firing extension name, independent
of the restoring name. This rejects stale or copied tags, not deliberate
forgery by trusted extensions. Tagged prompts require extension provenance
and, where supported, `timer_fired`.

Peers without timer provenance use `timer:<id>:<count>`. Numeric extension or
harness-internal wakes lack generation checks and advance intervals by prompt
timestamp. Downgrading utils itself to Tau v0.4.1 can repeat fired timers
because that reader ignores tagged wakes.

Timer wakeups use the narrow `extension.internal_prompt_submit_request`, which
has no user-message class, is sent explicitly with `Emit.persist=false`, and
carries typed `timer` activation provenance plus explicit zero delivery advice.
The timer schedule determines when to fire; the fired reminder is due from its
decoded-frame receipt rather than defaulting to a passive internal notice.
The optional provenance leaves configured-extension authority unchanged and
lets the harness copy an exact content-free classification into
`agent.activation_queued`. The harness remains the only component that
publishes `agent.prompt_submitted`; the extension never forges transcript prompt facts.
See
[SPEC-internal-prompt-submit-requests](../../../specs/SPEC-internal-prompt-submit-requests.md).
Periodic timers coalesce downtime into one internal prompt and advance the next
fire time beyond the current wall clock. Relative schedules retain their
existing initial-delay and optional fixed-interval behavior. Daily wall-clock
schedules instead carry one exact `HH:MM` time: `utc=true` uses UTC, while the
default resolves the running host's local timezone. They use the first matching
instant strictly after scheduling, skip nonexistent spring-forward times, and
choose the earlier instant for repeated fall-back times. Multiple overdue daily
occurrences coalesce into one prompt with an exact count. An optional weekday
restricts this same civil-time recurrence to matching dates, rather than
approximating a week as a fixed interval. Calendar-distance and
timezone-transition work bounds that count independently of elapsed days.
Cron schedules share the wall-clock semantics and active state. The runtime
counts missed cron occurrences by calendar date and timezone transition instead
of scanning elapsed minutes.
Replayed schedule and prompt facts recalculate future instants using the running
host configuration. Wall-clock wakes record the time through which collection
accounted for occurrences. Using this floor instead of the canonical prompt
timestamp prevents repeats after a clock rollback and skips when recording
is delayed. Wakes without that suffix still use the prompt timestamp.

The runtime reads one Jiff system-timezone snapshot per refresh cycle and uses
that same snapshot for every local timer calculation in the cycle. Jiff discovers
platform host configuration, including Unix `TZ` overrides and regular or linked
`/etc/localtime` TZif rules, and caches discovery process-wide for approximately
five minutes. While local timers are active, the timer runtime polls that source
on a 60-second monotonic cadence; host configuration changes therefore affect
timers after Jiff's cache expires. Already-due deadlines fire before
reinterpretation; replaying agents wait for their boundary; transient lookup
failure retains accepted restored state for a later refresh. No timezone name or
database version enters durable timer state.

For Clank ticket `3y67`, the user approved the pre-cron timer interface and its
local-time, DST, missed-fire, and recovery semantics. The approval covered
registration at `tool.started`,
due-before-reinterpretation ordering, prompt timestamps as the backward-clock
progress floor, retained unresolved state after transient discovery failure, and
Jiff's approximately five-minute system-discovery cache. The user separately
approved using collection progress for new tagged wall-clock wakes while
retaining the prompt-time fallback. These approvals satisfy
[GATE-persistence-and-extension-interface-change-approval](../../../specs/GATE-persistence-and-extension-interface-change-approval.md).

Once replay succeeds for an agent and any pending preset installation finishes,
the extension declares `timer_scheduled` exactly when the agent's reconstructed
timer map is nonempty. A one-shot firing removes that timer from the map; a
periodic firing leaves it in place. The extension emits replacement declarations
after map mutations, and the harness clears source, agent-unload, and
final-shutdown contributions. The extension tracks scheduled timers separately
from active tool calls.

On live `session.started` and `session.shutdown` events, the extension clears all
active timer state. On `session.agent_unloaded`, it evicts only that agent's
in-memory timers and releases their quota. On reload, the extension reconstructs
the agent's timers from durable replay facts within the existing per-agent and
per-session caps. Timers in memory take priority: if a replayed timer-tool
schedule would exceed either cap, the extension rejects it, logs a content-free
warning, and leaves the loaded timers intact.
Schedule requests
reject duplicate active ids instead of acting as implicit updates. The default
safety floor is 10 seconds for one-shot delays and 60 seconds for fixed recurring
intervals. Existing per-agent and per-session bounds also cover wall-clock timers.

## Timer tool display

Timer tool result/error display metadata is derived from validated `TimerAction`
values for valid calls, so compact UI lines can show action and timing details
without re-parsing untrusted strings. If argument parsing fails, display falls
back only to whitelisted action labels (`schedule`, `cancel`, `list`) plus
sanitized timer ids, bounded numeric fields, and separately validated wall-clock
timing. For a malformed schedule, the fallback can show daily, weekly, or cron
timing if the timing arguments together form a valid wall-clock schedule.
Unknown actions and invalid timer
ids are not echoed into `ToolUseState.args`. Successful list displays report the
bounded number of returned timers as the standard match counter. Schedule and
successful cancel need no additional chip because their validated action
arguments already identify the mutation; a static `not active` chip distinguishes
an idempotent cancel from one that removed a timer without exposing reminder text.
Successful schedule displays show the submitted reminder in the standard
full-mode text payload. List and cancel displays omit reminder text.
