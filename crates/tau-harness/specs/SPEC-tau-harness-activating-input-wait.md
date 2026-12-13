# SPEC-tau-harness-activating-input-wait: Activating Input Wait

## Record justification

Activating-input waits span tool argument and display handling, event-loop waiter state, canonical input queueing and activation classification, lifecycle cancellation, and cold restore, so no one implementation area can own the complete contract.

## Activating-input waits

`wait({"timeout_minutes":N})` is a runtime-only, target-scoped suspension inside
an existing tool round. `N` must be a positive CBOR integer; zero, negatives,
fractions, and other types are errors. `harness.yaml` silently clamps `N` to
the inclusive `wait_timeout_minimum_minutes` and
`wait_timeout_maximum_minutes` bounds before duration conversion; they default
to one and 1,440 minutes. Both are positive whole-minute values, with a
65,535-minute maximum because persisted wait registrations store the effective
timeout as `u16`. The legacy `any_input` field is explicitly rejected. The
deadline starts when the event loop registers the waiter.
Configuration retains the two raw scalar keys through layering and validation,
then the harness carries one validated `WaitTimeoutBounds` policy to argument
normalization and duration conversion.

It completes when canonical input for that agent has passed its normal
acceptance boundary and is queued with inference activation:
user or extension prompts, internal/timer prompts, peer-agent messages and canonical external-message facts, later model-visible watch notifications, loop-guard pivots,
and unsuppressed activating background-completion prompts. Passive restore or
background notices, progress, replay-only traffic, foreground sibling results,
and input for another agent do not wake it. If its deadline is processed first,
it instead completes normally with `timed_out: true` and warning/`timeout` UI
metadata. After the third consecutive activating-input timeout without a status
report or substantive tool admission, that result also carries one bounded
`advice` string telling the agent to finish the current turn and rely on a
message or trigger to wake it instead of repeatedly calling `wait`. This advice
does not require permission to report status. The harness emits it once per
no-progress run unless the agent has a current Waiting status. It never rejects or shortens a
wait. Event-loop processing order
decides races exactly once.

The provider-owned generic tool display shows the effective bound as compact
`Nm` arguments, including the configured upper clamp (1,440 minutes by default).
Argument-free waits retain their
existing empty argument display. Live progress and retained/replayed result or
error blocks preserve the same bounded label. Cancellation retains the same
bounded label in its optional complete-replacement generic display descriptor.
The label is static metadata, not a countdown or
elapsed/remaining-time update.

Queueing and waiter registration both execute on the harness event-loop thread.
Starting a wait first checks the same per-agent trigger-ready activation predicate;
otherwise it registers one waiter. Canonical queueing first stores the input, but
only its selected runtime deadline removes that agent's waiter. This level-triggered invariant covers both
queue-before-register and register-before-queue without polling. Wakeup neither
dequeues input nor consumes a background completion, and the content-free result
only promises that input is available.

Input-wait notification is distinct from background-result arbitration. Exact
and bare waits consume a matching already-completed result before its queued
completion prompt can preempt them. Plural exact waits reserve every requested
target and suppress each member's undelivered completion prompt until the whole
set settles or the reservation is released. A different unsuppressed completion
prompt is ordinary activating input and interrupts background waits in either
queue/register order; a wait that consumed or reserved the completion produces no
prompt to wake an input waiter.

Delivery readiness wins equality with an activating-input timeout. Exact tool
waits select wait-tool delay; bare background and activating-input waits select
wait-any delay. An authenticated visible user prompt with omitted delivery
advice uses a five-second wait-tool delay. Completion before that cut coalesces
the prompt; expiry interrupts the wait once with the typed activating-input result.

UI `queue-prompt` input uses `when_quiescent` activation rather than a deadline.
It can independently activate an idle agent or interrupt its sole input-only
wait, but not while another owned call, inference, provisional round, retained
publication, or compaction owns work. Bare background waits are not input-only
waits. Eligibility follows current ownership, not readiness retained from an
earlier idle cut. Independently authorized same-turn continuations can ingest this input
even while unrelated background calls run. Queueing does not create a second
queue or a new crash-durable acceptance guarantee. UI `submit-prompt` instead
uses explicit zero delay, including for exact tool waits.

An exactly empty visible-user `submit-prompt` manually flushes already admitted
pending context without creating a prompt fact or empty provider envelope. Its
explicit zero-delay advice makes the current selected-branch cohort eligible,
including queued input, pull-only advice and admitted passive completion notices.
Future occurrences retain their source policy. With nothing deliverable pending,
the flush starts no turn. It excludes review-held and unadmitted content,
off-branch wakes and suppressed tool updates, and does not materialize separate
restore bookkeeping. Ordinary inference, tool-round and compaction ownership
still determine the safe delivery cut. Flush admission has the same runtime-only
dependent-work boundary as other UI interaction publication. Completion previews
still accept before submitting. Empty queue actions and whitespace-only CLI input
remain no-ops rather than flushes.

An interrupted background wait remains a successful scheduling result with
LF-separated `interrupted` and `cause` headers and no payload.
The `interrupted` value names the typed activating input: `partial_tool_output`,
`user`,
`agent_message`, `external_message`, `internal_prompt`, `timer`,
`watch_notification`, `loop_guard`, `completion`, or `other`.
For tool input, `cause` is the actual activating call ID, not the wait target.
For non-tool input, `cause` is the existing activation observation ID. When
historical correlation is missing, `cause` is `unavailable`, not an invented identity.
Queued, installed, and exclusively claimed waits retain the same source identity;
payload text cannot select either reason or cause. Mode remains UI metadata only.
Singular interruption consumes no target completion.
Plural interruption atomically releases every target reservation, consumes no
member, preserves completed-member FIFO order, and restores only undelivered
completion notices that the reservation suppressed. Each notice remains bound to
its exact source `ToolCallRef` and canonical terminal. Reused display IDs do not
coalesce notice obligations: suppression, restoration, and FIFO consumption affect
only the matching generation's queued notice.

## Selector-free waits

Within a provider response, Tau dispatches all non-wait calls before wait
calls. It preserves the relative order within each group and keeps the
original declaration identities.

Only a selector-free wait declared in a provider response uses this join.
At dispatch, it snapshots the owner's outstanding non-wait provider calls:
pending foreground calls, running background calls, and current unconsumed
completions. Ordinary foreground calls that have returned need no receipt.
Direct extension wait requests use the existing FIFO behavior.

Tau rejects the entire join if it has more than 64 members. If the snapshot
includes a pending foreground call or has multiple members, Tau uses the
plural transaction below in lexical call-ID order and retains wait-any
advice. A sole running background call keeps the singular receipt unless
Tau has retained superseded generations after rollback. In that case, Tau
uses the plural transaction to join the running call. If the snapshot
contains only one unconsumed background completion, Tau uses the singular
FIFO. A lone foreground receipt released by an interrupted join uses a
one-member plural transaction.

Tau can still collect superseded generations retained after rollback through
the singular FIFO, but those generations cannot satisfy a join ahead of
running work. If nothing is running or collectible, the wait fails.

## Plural exact waits

`wait({"tool_call_ids":[...]})` selects a distinct transactional wait-all mode.
The array contains one through 64 nonempty valid `ToolCallId` strings, contains
no duplicates, and is mutually exclusive with `tool_call_id` and
`timeout_minutes`. A one-member array retains plural result and durable
correlation shapes.

The event loop resolves the complete request-order list to exact stable
declaration occurrences before changing runtime state. An unknown or
foreign-owned ID produces the same error. A malformed, duplicate, unknown,
foreign, consumed, foreground-returned, already-reserved, or otherwise
unwaitable member rejects the whole invocation without consuming output,
reserving a member, moving a completion FIFO node, or suppressing a notice.
Successful preflight reserves every member atomically, so later display-ID reuse
cannot retarget the installed set. Exact and plural reservations outrank bare
waits.

Already-completed background members remain retained while reserved. Pending
members may reach their canonical result, error, or cancellation terminal in
foreground or background. A member error never fails fast. The wait settles only
after every member has a canonical terminal and returns this successful native
CBOR envelope in request order:

```text
results:
  - cause: <member ID>
    outcome: completed
  - cause: <member ID>
    outcome: error
```

Each member contains a synchronization receipt without a source body.
Cancellation uses `outcome: cancelled` in the same successful receipt shape.
Accepted text remains in the canonical ordered source stream. Wait does not
provide an output reader; shell overflow paths and existing best-effort
compaction transcript archives provide ordinary inspection routes. See
[SPEC-streamed-tool-output](../../../specs/SPEC-streamed-tool-output.md).
Invalid invocation, ownership, reservation, and wait-operation failures remain
tool errors. The runtime consumes all member completion receipts atomically only
after the wait terminal publishes successfully. If that terminal append rejects,
the harness retains and retries
the exact preallocated terminal; a later terminal for a reused display ID cannot
commit the pending plural settlement or clear the newer generation's notice
ownership.

An unrelated trigger-ready activation interrupts the plural wait; member
completion does not. Event-loop order decides the final-member, activation,
cancellation, and manual-compaction races once. Wait-call cancellation and a
manual-compaction claim preserve set atomicity; rollback restores every
reservation, FIFO position, and only still-undelivered suppressed notice.
Unload, final shutdown, and cold restart drop the runtime reservation. Cold
restart does not recreate the wait and uses ordinary interrupted-tool repair,
while every member terminal remains recoverable by its original owner.

Cold restore treats a background receipt as consumed when a successful singular
or plural native `wait` result on the owner's selected branch identifies its
earlier terminal unambiguously. The wait invocation observation establishes
native attribution; only the canonical result establishes consumption. If
attribution is missing or the wait was interrupted, the receipt stays available.

The foreground wait keeps `AgentTurnState::ToolsRunning`; it introduces no
suspended lifecycle state, watcher idle notification, or idle/running watch
edge. Live UI reconnect does not
affect it. Unload, cancellation, or final shutdown drops it, with event-loop
ordering deciding races exactly once. Cold restore does not recreate a waiter:
the unresolved foreground tool follows standard interrupted-tool repair while
durably accepted prompt activation remains available through normal replay.
Agent-message replay reconstructs one payload-free wake for each uncovered
activating durable occurrence. A node-less wake remains dormant behind its exact
inference or tool barrier; checkpoint ancestry suppresses already-covered wakes,
as specified by
[SPEC-agent-message-delivery](../../../specs/SPEC-agent-message-delivery.md).

UI `:compact` may exclusively claim an activating-input wait only when it is
the target's sole remaining foreground call. The claim removes the deadline
from ordinary arbitration until one canonical cancelled terminal commits or
its append fails. A committed cancellation closes the tool round before manual
compaction starts; queued input remains available afterward. Append failure
restores the original waiter and deadline while retaining the separately
durable queued compaction intent. Cancellation or teardown clears only the
transient wait claim. Repeated requests coalesce while the cancellation is
pending, and event-loop order
decides whether input, timeout, cancellation, or the compaction claim wins.
This locally refines the manual-compaction contract in
[SPEC-compaction-and-context-recovery](../../../specs/SPEC-compaction-and-context-recovery.md).

## Authorization boundary

Activating-input waits are scheduling, not a new input authority. They wake only
after canonical admitted input is recorded or queued for that exact target
agent, using harness-owned inference-activation classification. Raw extension
traffic, replayed message facts, asserted publisher metadata, and another agent's
input cannot wake them. Both bounded scheduling results disclose no activating
payload: `input_available: true` reports accepted input and `timed_out: true`
reports expiry, with only the optional harness-authored repeated-wait `advice`
described above. External payload, sender, and provenance remain
in ordinary recorded message-fact context and are never rewrapped as
harness-authored tool output.
Wait registration is runtime-only harness state: cancellation, target unload,
and final shutdown remove it, and cold recovery uses ordinary
unresolved-tool repair rather than reviving stale scheduling authority.

The harness also writes content-free, best-effort observations for installed
wait registrations, accepted activation queue items, and wait settlement.
Random observation IDs link an active or immediate outcome to its exact
registration, activation, source terminal, and wait terminal where those facts
survive. Observation append failure never changes registration, wakeup,
timeout, cancellation, teardown, or continuation. Replay never reinstalls or
settles a waiter; omitted facts remain explicitly incomplete or unresolved in
trace projection.
