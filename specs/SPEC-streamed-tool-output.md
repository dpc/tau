# SPEC-streamed-tool-output: Ordered tool source and completion receipts

## Record justification

This contract spans producer batching, configured-report admission, canonical
persistence, context folding, scheduling, waits, recovery lookup, and generic UI
presentation; no single implementation area can own it.

## Source and completion

Tool text and injected source framing follow
[SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md).
This record owns source custody, ordering, and lifecycle behavior.

Tools opt into ordered text output with the `tool:output-stream` declaration tag.
An explicit `monitor: true` opts a single harness-owned Python `exec`
invocation into ordered text output. The harness fixes the policy from the
prompt and call so argument repair or interception cannot change the decision
before execution. It records the exact opted-in output-item indices on the canonical
provider declaration. Registry changes, silence, admission failure, and restart
do not change that declaration's policy. Image-capable tool declarations retain
their ordinary native foreground image closure rather than entering this text lane.

The live worker sends nonblank monitor text through the authenticated
`notify(text)` callback. The harness derives identity and sequence from the
active `exec` invocation and applies the limits and publication order for
configured output. The harness acknowledges admission, not delivery.
Monitor feeds exclude media and user-answer helpers. Replay does not restore
worker state.

Configured Tool, Core, and Provider extensions may report incremental text only
for their own current routed invocation and connection generation. Provider
authority covers its own tools, not general shell authority. The transient
`tool.output_reported` report crosses ordinary interception and commit before
validation; peers cannot author canonical `tool.output_updated` facts.
Canonical updates identify the exact declaration occurrence and item index,
not just a reusable display call ID. They are immutable and must-pass.

An invocation's accepted updates have contiguous zero-based sequence numbers.
Identical retries have no second effect; gaps, conflicting duplicates,
empty heartbeats, foreign reports, and late reports do not become source facts.
Accepted canonical updates retain order through parked publication, semantic
admission retry, deferred native rounds, and deferred inference context.
Completion does not supersede or discard accepted updates. The harness holds its
terminal behind them. The terminal owns the last source occurrence; it is not
another update event.

The harness delivers every accepted source occurrence once. A foreground terminal
folds its own deferred typed batches and separately bounded final capture into
one native tool result, preserving the real success, error, or cancellation
status. It emits neither a completion receipt nor a duplicate source envelope.
Background reservation, not elapsed time or the number of batches, chooses the
background lane; a reserved placeholder wins even before it commits. A selected
foreground terminal cannot background while waiting behind accepted updates.
Source already assigned to the background lane never moves back to native output.
Historical committed stream-receipt terminals keep their original projection.

Background source and historical stream-receipt source use the registered
`tool_output` envelope as standalone ToolData; the
[provider mapping](../docs/context-authority.md#provider-mapping) determines
its wire carrier. Its ordered attributes identify
the call and whether the occurrence is terminal (`terminal` boolean), followed
by `omitted_bytes` only when nonzero.
Tool-output status belongs in the canonical text headers, not envelope attributes.
Cancellation retains `status: canceled` and any available output as payload,
including a genuinely empty tail. Unavailable capture retains its diagnostic
reason instead of appearing empty. This presentation spelling does not change
durable `cancelled` outcome variants; model-visible wait receipts use `canceled`.
Tool identity and sequence remain in canonical metadata and validation, not the
model-facing header. The envelope body contains untrusted tool data. Final source
precedes background completion settlement. Historical stream receipts remain
successful synchronization results whose `outcome` identifies the terminal status.
Non-opted foreground tools retain native output, including images.

Successful background `exec` images belong to the same attributed ToolData
message as the final text, after its timed envelope.

All background tools place their final bounded source at the canonical terminal,
independently of a later wait or notification. Completion notices carry only
control and correlation. Successful waits carry `cause` (the source call ID) and
`outcome`, without source payload. A target error
or cancellation does not make synchronization itself fail. Plural waits keep
request order and existing atomic consumption, ownership, generation, and
rollback rules. Invalid waits still fail normally.

Ordinary background placeholders are typed tool responses with `tool_call_id` and any
existing delegation metadata. The status is `running-in-background` unless an
outer `exec` is still in its VM queue when the harness reserves the placeholder.
In that case the placeholder reports `status: queued-in-background`, `vm_id`
and `active_tool_call_id`. The latter names the call active on that VM at
reservation, not necessarily the previous call in queue order.
Both statuses use the same background completion and wait rules.

`cancel` returns `status: ok` only to
acknowledge acceptance of the request, not terminal completion. Completion notices
retain their durable scheduling role but have no model-visible projection when
canonical terminal source already supplies completion. A legacy or recovery
completion without terminal source retains a visible session notice. Text grammar
belongs to
[SPEC-tau-proto-provider-data](../crates/tau-proto/specs/SPEC-tau-proto-provider-data.md);
semantic carrier framing belongs to
[SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes).

The canonical background-error terminal records error or cancellation as a typed
outcome, separate from its causal observation. A routed producer's accepted
cancellation remains cancelled even if the harness observed no cancellation
request; its cause may remain `Unknown`. Live and restored waits read that
outcome rather than infer it from an error message.

## Scheduling and suppression

Incremental source is ordinary activating tool-origin input. It can wake an idle
agent or interrupt an eligible wait without consuming the source completion.
The harness captures the source on receipt. It measures a partial update's wake
delay from receipt of the original accepted report. The delay starts at ten
seconds. Whenever an inference checkpoint includes new partial output from a
live `shell:exec` call, the harness doubles that call's delay for subsequent
updates, up to five minutes. Several updates delivered together count once.
Unsolicited background-completion notices keep their five-second delay from
receipt of the original terminal result. Retries and later updates leave earlier
deadlines in place. Independently authorized turns can include the source sooner.

A short delay can batch partial output with a tool's final result, giving the
agent more context in one turn. When every call in a native tool round returns a
real final result, native continuation remains immediate. Explicit completion
waits also settle immediately when their requested completion is available; the
unsolicited-notice deadline does not delay settlement.

Incremental source never cancels active provider inference. Existing background
policy and foreground continuation barriers remain in force; opting in does not force a
tool into the background or bypass `BackgroundSupport::Never`.

When native foreground completion absorbs deferred updates, native continuation
fulfills their exact occurrence wakes before the aggregate materializes, including
on cold replay before another dispatch. Other calls' deferred inputs and background
wake obligations retain their order and authority.

`wait.complete_only` defaults to false and applies to exact, plural, bare, and
timed-input waits. While the wait owns its registration or retained settlement,
it masks nonterminal tool-output wake causes for that agent, including causes
already queued before registration. Capture and ordered context placement
continue. Human input, messages, timers, and actual terminal notification causes
remain eligible. Retiring the wait retires its mask.

Final source is nonactivating. Existing foreground continuation,
background disposition, correlated completion notice, and dedicated
self-compaction ownership remain responsible for terminal activation. No
synthetic final-source replay wake duplicates that authority.

## Provisional native rounds

Ordinary minimum-foreground calls remain provisionally native after dispatch.
Their fallback deadline is dispatch plus the greater of fifteen seconds and the
declared minimum. The current default minimum is two seconds; the fifteen-second
fallback does not add a three-second placeholder grace.

For `exec`, set `wait_seconds` to an integer from 1 to 1440 to override the
15-second quiet fallback for that invocation. `1` is an alias for `2`. Tau sets
the fallback at dispatch and defers the call's own runtime reminders until the
call moves into the background. Input eligibility and the round's
earliest-fallback rule still apply. At expiry, Tau applies the existing
backgrounding rules without canceling the snippet or joining its children.

The short default gives fast calls a chance to complete natively before they
become eligible for backgrounding. The reduction from five seconds to two shortened
the eligibility delay for slower calls; explicit per-tool policies remain
authoritative. Reaching the minimum permits, but does not force, a transition:
independently ready input or the separate fallback can trigger the transition,
subject to the existing round blockers below. Fast real completion never waits for
the minimum.

Independently ready input may close the whole safely closable round sooner, once
every unfinished call is eligible for backgrounding. A call's minimum constrains
its own transition, not unrelated already-safe turns. The oldest fallback may
close the round once every remaining call is eligible. An unfinished
foreground-only call, pending typed image, accepted native terminal, queued
invocation or reserved publication keeps its existing owner and blocks closure.
The private `print_image` child runs outside the provider round. The harness
can background the outer `exec` while it prepares or verifies the image.
Blocked fallback deadlines do not cause timer polling; owner transitions recheck
overdue work. Declared instant-background calls, including special compaction
acknowledgments, retain their existing behavior. Waits remain native and use
their ordinary interruption terminal rather than a background placeholder.

A real terminal arriving before the harness reserves a placeholder for
publication wins the native lane and removes the need for a placeholder.
Reservation is the irreversible cutoff, not physical provider dispatch or network
send: a terminal arriving after reservation takes the background lane even if
publication or inference is delayed. Each placeholder and terminal commits
independently and atomically; published history is never rewritten to hide
backgrounding. Compaction and provider-dispatch authority remain unchanged.

The delay gives sibling tools, or the same tool, time to finish so the next turn
has more useful results. An independently ready input can still continue the
round sooner once each minimum is satisfied. A round containing only completed
real results needs no grace and continues immediately.

## Bounded custody and recovery

Incremental payload is limited to 8 KiB per update, 64 updates and 64 KiB per
invocation. A separate 8 KiB final rendering retains a bounded prefix and recent
diagnostics with explicit omitted-rendered-byte accounting. Streamed canonical
terminals carry that typed capture rather than retaining the full producer
payload beside it. Small coherent process-outcome metadata remains available to
trace consumers; oversized display metadata is replaced with a bounded generic
text display. Wait custody retains completion metadata, not source captures.

The harness admits at most 32 captured invocations per agent and 64 globally
before execution effects. A slot remains occupied until completion and all
accepted source occurrences materialize, even if another foreground sibling
keeps their context deferred. Absorbed native occurrences resolve to their shared
result aggregate only when that aggregate materializes. The final allowance is
not reapplied to accepted incremental bytes during composition. Owner teardown
releases custody. Cold restore
blocks new captured invocations while genuinely deferred source or unresolved
restorable calls remain; it does not reconstruct processes or mint capture slots
for historical off-branch background placeholders.

These limits govern captured source and queued source context, not all harness
memory. Pre-effect capacity rejections have fixed, tiny final/receipt control
metadata and no process or capture slot. Their cardinality is separately bounded
by the existing finite canonical declaration and one-open-round rules. Persistence
staging applies finite frame/byte limits and reserves separate capacity for
terminal/control work rather than letting incremental output consume it all.

There is no dedicated output lookup tool. Use ordinary shell commands to inspect
saved output through the terminal's temporary-file path, when available. Use
existing best-effort compaction transcript archives to inspect accepted source
in replaced semantic windows, as described in
[SPEC-compaction-and-context-recovery](SPEC-compaction-and-context-recovery.md).
Neither route recovers omitted raw bytes or expired temporary files.

Normal semantic journal/replay rules apply. Accepted source survives replay;
unaccepted reports, omitted raw bytes, and temporary saved-output files have no
stronger durability promise. Restart never reruns a command to reconstruct
output. Genuine deferred incremental input follows existing queued-input
recovery, including one supersession of a dispatch-uncertain owner. Final-only
source does not supply that authority. This change does not close the existing
background-terminal-before-completion-notice crash gap or add fsync guarantees.

## Shell cadence

`shell` and `exec_command` enable streaming by default. Per-call `stream: false`
suppresses intermediate source and its cadence deadlines while preserving
bounded capture, terminal source, and available cancellation diagnostics.
This suppresses source in both model context and UI output; separate UI
lifecycle progress remains enabled.

With streaming enabled, pending text flushes after 15 seconds without new
output or 30 seconds since the oldest pending output, whichever comes first.
Each batch resets those clocks. Silence produces no nonterminal update; reaching
a size limit never causes an early flush. Partial lines and split UTF-8 are
handled without inventing line boundaries. Actual completion flushes the final
tail immediately, even when it is empty.

Available cancellation tails follow the same final-source path without
repeating earlier accepted batches. An available tail may be empty; an absent
tail explicitly means unavailable.

When publisher capacity is exhausted, the producer retains one bounded,
immutable sealed batch and continues draining pipes into a bounded recent tail.
A bounded capacity registration made before effects wakes the producer when
admission can be retried. No fixed timer triggers retries, and ordinary pipe
activity does not repeatedly retry a sealed batch. After process draining ends,
final publication uses a checked, acknowledged send ordered behind accepted
detached reports.

The producer continues draining output and executing the command when output
exceeds an allowance. It preserves recent diagnostics and reports omissions
rather than cancelling the process. A private saved-output spool has an
independent finite cap and truthful complete, truncated, or unavailable metadata;
it is not durable storage. Shell VCR replay preserves accepted batch order and
relative timing without executing the command.

This refines
[SPEC-terminal-tool-reports-and-canonical-outcomes](SPEC-terminal-tool-reports-and-canonical-outcomes.md)
and
[SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes).
