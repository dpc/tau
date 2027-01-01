# SPEC-provider-attempt-retries: Harness-owned provider retries

## Record justification

Retry ownership spans provider credential admission and workers, harness scheduling and publication, and core durable replay, so no single implementation artifact owns the contract.

## Attempts and logical work

The harness owns logical retries for ordinary inference and standalone compaction.
A provider executes one finite attempt and reports either a terminal response or
a retryable failure. Provider-native repair within that attempt remains local;
it does not authorize another logical attempt. Repetition and deterministic
request rejection do not gain retry authority.

A retryable failure is not an accepted assistant response. The harness commits
`ProviderAttemptFailed`, which closes the materialized attempt without creating
an assistant node, releases its deferred inputs, and records one exact successor
obligation. The failure and obligation share one durable boundary. An append
failure retains the same completion for publication; it cannot dispatch another
attempt first.

Every successor has a fresh prompt ID but retains the original retry episode,
captured model and operation, and cumulative failure count. Ordinary inference
materializes the latest eligible selected head only after admission. Newly
arrived messages and tool results can reach the successor rather than
waiting behind a retained stale prompt. Standalone successors retain the
original transaction and fixed compaction cut; a retry is not a new compaction
request. Output-length continuation identity remains independent of the retry
ordinal.

Failure usage and provider response IDs are response-local accounting evidence,
not successful context or provider continuation authority. Missing usage stays
unknown. Canonical failed-attempt facts capture the harness-selected price rates
and estimated cost when usage is available. Standalone execution accounting
retains its separate canonical ownership and must not be charged again from the
failed-attempt fact. See
[SPEC-provider-execution-reports-and-canonical-facts](SPEC-provider-execution-reports-and-canonical-facts.md).

## Content-free admission

A provider advertising `ProviderAttemptAdmission` receives a content-free
preparation request identifying the exact admission, agent, session, episode,
attempt, model, operation, and initial, automatic, or manual mode. It refreshes
selected mutable settings and credentials before reporting `Prepared`.
`Prepared` identifies the provider's current profile epoch but reserves no worker
slot. `Ready` grants one bounded execution slot. Only then may the harness
materialize and send the prompt through `Execute`.

Admission grants are exact-source, connection-incarnation, session-generation,
and request-scoped. A stale grant cannot authorize a replacement prompt.
`Execute` consumes a grant once; duplicate or released grants cannot dispatch
paid work. `Release`, cancellation, disconnect, and shutdown retire unused
reservations. Waiting work carries metadata rather than a materialized context.
The builtin provider does not also consume the ordinary prompt-created observer
event as execution authority.

Providers report opaque process-local profile epochs, not credentials or
credential-derived identifiers. Automatic successors retain private
credential-identity anchors within the episode; the harness never persists or
interprets those anchors. On cold restore, an automatic ordinary retry uses
initial preparation to establish new private anchors. An explicit `:retry`
uses manual preparation even on cold restore. Profile epochs and
connection incarnations prevent old observations from governing a replacement
provider process.

## Cadence and limits

Ordinary inference remains pending until success, cancellation, shutdown, or a
terminal classification. Unknown remote failures retry without a fixed limit.

The structured `incomplete_thinking` identifier signals a model generation
failure, not overload. It refines the `unknown` category. The first occurrence
permits one immediate retry without advancing Fibonacci backoff or imposing
a shared cooldown. A second consecutive occurrence in the same episode is
terminal, including after restart. An intervening failure of another class
breaks the streak. Normal admission, trusted delay hints and standalone limits
still apply. Generic `server_error` remains overload.

Standalone compaction allows five-attempt transport bursts. Only typed
pre-semantic-output transport failures may continue beyond the fifth attempt.
Between exhausted bursts, delays are one, two, four, then at most five minutes;
the short cadence resets but cumulative attempt ordinals do not. Other retry
classes terminalize at or beyond the fifth total attempt, including after a
transport burst. There is no lifetime 64-attempt accounting limit. The last
representable attempt is terminal-only and cannot reserve a saturated successor.

Native and local-summary compaction retain the semantic-output safety boundary:
after semantic output has been accepted, a later retryable outcome discards the
uncommitted output and terminalizes rather than automatically sending another
summary request. The exhausted standalone terminal does not authorize automatic
recovery of a failed durable transaction.

Grok's exact `response.incomplete` reasons `max_prompt_tokens` and
`max_time_limit` remain finite terminal exceptions. They retain validated partial
assistant prose, usage and response identity, but not tool calls or opaque
output, and authorize neither retry, Length continuation nor overflow recovery.
Other provider-specific classifications remain adapter-owned.

Jittered Fibonacci cadence caps generated transport, overload and throttle waits
at about one minute and persistent usage, account, auth and unknown waits at
thirty minutes. Trusted `Retry-After` or structured reset hints are lower bounds,
even beyond generated ceilings. Usage-window reset estimates are informational:
access can recover early, so they do not extend the persistent-failure cadence.
Display rounding and bounded telemetry fields cannot shorten the actual wait.

## Shared cooldowns and manual retry

The harness scopes shared limit cooldowns to an exact provider connection,
provider name and profile epoch. It also retains each attempt's independent
deadline. New cooldown evidence can delay matching work, but cannot advance
independent backoff or affect another provider. Quota display telemetry never
creates, extends or releases retry authority, as required by
[GATE-provider-quota-pacing](GATE-provider-quota-pacing.md).

An explicit `:retry` atomically claims one existing retry obligation, bypassing
its delay and the matching shared cooldown once. It preserves the episode,
failure count and exact successor. Acceptance acknowledges the harness claim,
not completed credential preparation or remote dispatch. Concurrent manual and
timer claims cannot both dispatch.

A successful manual probe releases only the exact cooldown generation it
captured. Failure, cancellation or success from an older generation cannot
release newer evidence. Profile replacement releases only the old profile's
constraint. Released peers receive stable prompt-local anti-herd jitter and
retain their independent deadlines.

Harness-scheduled cache refresh remains subordinate to real inference and the
same cooldown authority. Installing a cooldown suppresses new refresh admission
and cancels matching active maintenance without prematurely reclaiming its
worker slot. The provider retains its own bounded maintenance lifecycle and
exact-key deduplication, not a second retry-policy mirror. See
[SPEC-provider-cache-refresh-lifecycle](SPEC-provider-cache-refresh-lifecycle.md).

## Cancellation and restart

Cancellation of an unclaimed retry commits the original attempt's terminal
cancellation and retires its successor obligation; it does not invent another
provider execution. Late provider observations remain subject to the existing
exact-owner completion and accounting rules.

Cold replay restores known ordinary failure debt, its reserved successor,
cadence and captured dispatch ownership. It reconstructs a conservative
remaining delay and rematerializes eligible context after fresh admission.
Cooldowns and provider-private credential anchors are process-local, not durable
authority. An interrupted attempt without a committed outcome still follows the
existing dispatch-uncertainty recovery path; replay neither invents usage nor
counts the interruption as an observed failure. Eligible explicit recovery
inherits the last committed episode cadence rather than resetting its budget.

Standalone restart recovery remains explicit. A durable failed-attempt fact
does not automatically resume an interrupted compaction transaction or
reinterpret a historical exhausted terminal as a transport failure.
