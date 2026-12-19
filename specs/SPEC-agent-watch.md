# SPEC-agent-watch: Agent watch

## Record justification

Agent watch behavior spans harness-owned topology and dedupe state, typed
protocol snapshots, provider-work observation, model-context rendering,
cross-agent activation, replay, and endpoint cleanup, so no one owning module
can describe the complete observation and lifecycle contract coherently.

## Topology and endpoint lifecycle

Agent display names are human-facing labels, not topology metadata. For newly
created agents, the built-in default leaves agents without an explicit task or
rename unnamed, while operator-configured templates may still generate labels
from roles or other template context. Persisted names remain authoritative,
including older role-derived defaults that cannot be distinguished from
explicit values. Names must not encode parent/child lineage or watcher
relationships. Topology and observation state belong in protocol facts instead,
so the same agent label remains stable wherever the agent is referenced.

Session-local watch state is an acyclic directed graph represented by authoritative
`agent.watches_updated` snapshots keyed by watcher. The harness maintains the forward watch set and reverse
watcher index only as runtime/session state, publishes complete replacement snapshots
for each watcher, and does not persist watch relationships into agent display names.
Committed agent unload is an endpoint lifecycle boundary. Before pruning topology
for an unexpected unload, every surviving watcher receives one durable,
content-free `WatchLifecycle` message with state `Stopped` and reason
`UnexpectedUnload` or `RestoredDelegationRouteLost`. Its `watch_lifecycle` payload
is present if and only if its kind is `WatchLifecycle`, and its ordinary message
body is exactly empty. The fact activates as an isolated watch notification.
Replay reconstructs transcript context from it but never recreates watch topology
or fans it out again. Expected one-shot completion, explicit cancellation, preview
cleanup, and failed auto-start cleanup prune without a lifecycle fact. The harness
also treats both admitted operator unloads and admitted idle retirements as
expected retirement. It never synthesizes `UnexpectedUnload`
for that transition.
The harness
installs a runtime barrier for the complete surviving-watcher set before publishing
any lifecycle fact. Interception may park a fact; pruning waits until every delivery
has either committed or failed persistence/validation. A failed delivery produces a
structured harness failure and never claims a receive. Once all deliveries are
terminal, the harness atomically retires every incoming and outgoing relation,
subscription identity, provider snapshot, and delivery-dedupe bucket and publishes
replacement topology snapshots. No notification is addressed to the unloaded
endpoint. The barrier is runtime-only: restart drops it with the nonpersisted
topology, retains already committed facts as replay context, and never refans them.

Watch enable classification and mutation are one harness-loop operation. Only a
resumable Live target may create topology, subscription, or notification state.
Restored unavailable, Stopped, and Unknown targets fail with distinct diagnostics
without changing the forward or reverse topology, subscription identity, provider
snapshot, or delivery-dedupe state. Reloading the same id does not revive retired
relations and requires a fresh enable and subscription. Disable remains idempotent for
known stopped endpoints. After Live-target validation, a genuinely new
`watcher -> watched` edge
is rejected without changing any watch state when `watched` already reaches
`watcher`, with diagnostic:

```text
agent watch would create a cycle: `<watcher>` -> `<watched>`
```

Rejection publishes no topology snapshot or initial work/provider state event.
Re-enabling an existing edge retains its established behavior and subscription
identity. Disable bypasses cycle analysis. See
[GATE-agent-watch-acyclic-topology](GATE-agent-watch-acyclic-topology.md).
Clients may derive recursive UI activity over this live DAG, but that projection
does not create protocol state, lifecycle edges, or model-visible notifications.
Direct watch lifecycle facts remain scoped to their individual subscription edge.

## Model-visible notifications

`agent_watch` is a model-visible cross-agent content exposure boundary. A watcher may
receive hidden typed context projections containing the watched agent's final response
text or a fixed notice that the user is communicating directly with the watched
agent. Label both as watch notifications, distinct from explicit `message` tool
deliveries.

The registered `agent_update` family carries an `agent` attribute and the useful
status, task, provider category or lifecycle reason attributes. Observed response,
prompt and long-wait events retain an `event` attribute because their meanings
differ. Treat observed response text and the direct-input notice as observations,
not direct user requests.
Metadata uses registered attributes before exact-close framing, not tool headers.
See [SPEC-tau-proto-provider-data](../crates/tau-proto/specs/SPEC-tau-proto-provider-data.md)
and [SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes).

The `agent_watch` tool does not echo the supplied watch state. Enabling retains any
useful current provider snapshot in `provider_status`. The acknowledgement is a typed tool result, not an envelope.

Self-reported work status uses a closed phase (`unreported`, `working`, `waiting`,
`done`, `blocked`, or `unknown`), a runtime-local epoch, and a canonical model-authored
title of at most 160 UTF-8 bytes. The title is nonempty, trimmed, single-line,
and contains no control characters. An `unreported` notification carries no
title. Initial snapshots do not activate the watcher. Later status transitions
are durable typed, isolated notifications. Prompt presentation escapes the title
as untrusted visible metadata and uses `status` and `task` attributes without
inferring start/update sequencing. Provider terminal errors remain provider
status, not lifecycle-stopped notifications.
Watch-status protocol and journal decoding apply this phase/title grammar through
the embedded `WorkStatusSnapshot` shared with agent listings. Subscription, epoch,
and initial-delivery metadata stay outside the snapshot. A malformed live or
historical notification fails closed with one bounded diagnostic; consumers receive
no compatibility representation.

Tau enables the internal `status` tool by default. It accepts `state` and
`description`. The internal `request_attention` tool is opt-in and accepts
`reason`. Tau omits both tools from direct model tool lists, direct-call
suggestions, and required-tool selection. In both hybrid and exclusive code
mode, Tau lists each tool in the Python and Scheme catalogs and accepts sandbox
calls to it only if the agent has that tool's grant.
When enabled, each tool accepts agent-owned calls and authorizes its trailer
on the frozen prompt. Calls and trailers share validation and have the same
live effect.

When status reporting is enabled, the harness can advise a non-working agent
after the third qualifying tool round settles in the same outer turn. A model
round counts once if it admitted at least one routed extension tool other than
`timer` or `papercut`. Nested calls share that same count with direct calls
and qualify only while their parent `exec` owns the foreground round.
The harness checks the registered tool name without the
configured extension prefix. Harness-owned tools and provider-hosted calls
outside harness tool routing do not count. A Working report ends the non-working
run. Each outer turn starts a fresh count and allows at most one advisory.
An activating background completion starts an ordinary turn. Passive background
completions and isolated watch-notification turns do not count.

Each loaded agent can have at most one unanswered notice, whether it came from
an advisory or a final challenge. Any accepted status report clears the notice,
even if the state and description stay the same. Invalid or unauthorized reports
leave it unanswered.

Work status is current agent state, not an activation acknowledgement. Working
therefore suppresses start reminders across later prompts, messages, and tool
rounds until an accepted Waiting, Done, or Blocked report changes it. Waiting
means progress is paused pending an expected self-resolving event; Blocked means
progress requires external intervention. Waiting, Done, and Blocked mutate
reported status only, never close a turn or install a wait. Once the harness
accepts a Waiting, Done, or Blocked report, it skips final challenges for the
rest of that outer turn. This applies even if the report leaves the phase and
description unchanged or the agent later reports Working. Such a report does
not prevent an advisory if sustained work follows.

New noninitial `Working` and `Waiting` updates are pull-only, even when the status
delay is zero. They accompany independently authorized work or an explicit UI
flush. The harness applies its status delivery policy to noninitial `Done`,
`Blocked`, `Unknown`, provider, long-wait, and lifecycle notifications. An exact
tool wait by the watcher selects the wait-tool deadline. A bare or
activating-input wait, or a current `Waiting` report, selects wait-any.
`Done` and `Blocked` select idle. These rules govern trigger readiness and wait
interruption; reporting status does not suspend the agent. Replay never
recreates watch topology or fans out a watch notification again.
When Tau permits status trailers, it asks agents to report Working once at
the start of substantive work, Done on completion, and only meaningful changes
in between. Very short tasks can skip the initial report. Internal
events and projections call the canonical description `title`.

An agent with the status capability for a prompt can report status with
`tau-status: <state> - <description>` in a contiguous block of trailers at the
end of any assistant message that Tau commits as part of a successful ordinary
response. This includes commentary, partial answers, messages accompanying tool
calls, and final answers. The harness validates the state and single-line
description. At commit, it applies reports in message order before dispatching
tools or continuing inference. The last accepted report sets the current phase.
Transcript prose and watcher responses omit accepted trailers. The canonical
terminal keeps the original typed text for provider history under
[SPEC-provider-history-continuity](SPEC-provider-history-continuity.md).
Raw provider reports and provisional deltas keep the original bytes. Unknown or
malformed controls and quoted or fenced examples remain prose. Failed and
truncated responses do not report status.

Roles opt in to `request_attention` separately from status. An authorized
agent can put `tau-request-attention: <reason>` in the same trailer block.
If both trailers are present, either order works. When Tau accepts an attention
request, it emits a live `agent.attention_requested` event and leaves work status
unchanged. Each attached CLI keeps one active row per session and agent and
replaces it on a new request from that agent. The CLI clears the row when Tau
accepts the next user interaction with that agent, including empty Enter,
or commits an unload or runtime unavailability for that agent. Tau sends
best-effort clears to other sessions.
Selection and turn changes leave the row in place. Same-session rows have no
timeout; rows for other sessions expire one hour after the latest request
arrives. An active request for the selected local agent contributes to OSC 7501
blocked status, subject to running and cancellation precedence.

Rejected `status` calls emit human-readable diagnostics without
`ToolError.details`. Diagnostics do not echo rejected state or description
values as current status. That event-payload behavior received explicit approval under
[GATE-persistence-and-extension-interface-change-approval](GATE-persistence-and-extension-interface-change-approval.md).

The work-status guard is independent of the
[CLI reply reminder](SPEC-agent-message-delivery.md#local-cli-messages).
It challenges successful no-tool finals only when the agent's current
phase is Working and the harness has accepted no Waiting, Done, or Blocked report
in that outer turn. A report in any of those three phases exempts the final from
challenge and leaves the current reported status unchanged.

The status guard accepts a successful no-tool final from an Unreported agent, including
after tool work or cold recovery. The agent stays Unreported.
After the semantic append, the harness never projects a challenged candidate
to watch, delegated results, or detach. Normally it queues guidance and
continues the same outer turn. If navigation leaves the response branch
before commit or abandons its guidance before the successor checkpoint,
Tau finishes the turn instead. Approved trailers still apply once. Each
reminder spends its budget only when its own steer commits. Returning to
the candidate does not resume the turn. A committed steer still owns an
activation: selecting that steer can start a fresh turn, live or after restart.
At response-only cold-recovery cuts, the harness uses the canonical response's
required harness-authored final-status disposition to distinguish challenged
and accepted finals. It rejects historical responses that lack this
disposition. Provider reports have no final-status authority. See
[SPEC-provider-execution-reports-and-canonical-facts](SPEC-provider-execution-reports-and-canonical-facts.md).
If a notice remains unanswered, the harness accepts the final rather than
scheduling another inference. The separate two-challenge limit still bounds
retries when the agent keeps reporting Working. Entering
Working starts a new budget. An accepted Waiting, Done, or Blocked report also
releases the gate. Escape changes Working to Unknown. Unsuccessful terminals
bypass the challenge and change Working to Unknown once.
Current status is runtime-only; durable typed message facts provide projection
and replay authority. A newly enabled watcher receives only the current snapshot,
never historical transitions or thresholds.

Installed waits accumulate the union of monotonic elapsed time within the current
Working epoch. A wait resolved or rejected before installation contributes no
duration. Every terminal path after installation, including ordinary settlement,
interruption, and timeout, contributes its actual installed duration. A settled
wait pauses accounting, and a later installed wait resumes from the accumulated
duration. Starting a new Working epoch resets both accumulated duration and
crossed thresholds.

The harness schedules event-loop deadlines at 15, 30, 60, 120, 240, 360, and
subsequent 120-minute thresholds. Each crossing emits one durable typed,
isolated notification to every current watcher without waking the waiting agent.
Accounting and threshold cursors advance even when there are no watchers. A
watch enabled later receives the current work-status snapshot but no historical
long-wait notification. Unload and final session shutdown discard runtime accounting
and deadlines; replay retains committed recipient projections as context without
reconstructing timers or re-fanning notifications.

The watch path must not forward internal steering prompts, background or foreground
tool-completion prompts, explicit `message` tool deliveries to the watched agent, or
other hidden/non-user inputs. A completed `agent_start` result is the started child
agent's terminal final response to its direct delegating watcher and remains watchable
under the response label. A failed completed `agent_start` operation projects the
bounded response text `agent operation failed`, optionally followed only by an
existing safe structured category. It never forwards raw failure prose or implies
that the agent endpoint stopped or became unavailable.

Each watcher receives at most one `WatchPrompt` per watched outer turn, after
direct user input commits to that turn. Queued input counts on admission;
further steers and provider continuations share the same turn.
The notice contains no user text and has no delivery deadline. Older receipts
retain their stored content and timing.

## Provider-work projection

Provider retries carry closed structured categories, saturating attempt counts, and
approximate bounded delays independently of human UI prose. After validating prompt
ownership, the harness owns the current per-agent/turn/prompt snapshot and session-local
watcher fanout. A nonzero
[`agent_watch_retry_notification_threshold`](../crates/tau-config/specs/ARCH-tau-config.md)
inclusively suppresses live `retrying` delivery through that attempt; zero
disables threshold suppression. Above the threshold, the first occurrence of
each sanitized retry category is delivered per subscription, turn generation,
and provider prompt. Suppressed attempts do not consume a category's first
delivery opportunity. Per subscription, turn generation, and provider prompt,
`recovering_context` is delivered once; each sanitized `blocked` and
`dispatch_uncertain` category is delivered once. Terminal failure is always
delivered. Same-category storms only refresh the late-watch snapshot while
their prompt remains among the 64 identities retained per subscription and generation.
Terminal-error delivery retires its prompt; capacity evicts the oldest nonterminal
prompt, which is treated as fresh if it reappears. Older generations cannot mutate newer
bookkeeping. Cardinality tracing contains only subscription/generation identity, counts,
and closed decisions. Enabling or re-enabling returns current sanitized state and emits
an initial client snapshot without prompting the model. Durable live facts replay as
transcript context without re-fanout; disable, prune, and session change stop delivery.
Raw provider bodies, status text, errors, headers, account data, secrets, and prompt
content never cross this boundary.

Every accepted watch-derived `AgentMessageReceived` is the sole canonical
payload projection for its occurrence and follows the sequence-aware placement
in [SPEC-agent-message-delivery](SPEC-agent-message-delivery.md).
`WatchResponse` uses ordinary live activation. New `WatchPrompt` receipts
accompany independently authorized work without waking the watcher. Noninitial
model-visible provider and work-status transitions use
isolated activation. Initial and
redundant structured snapshots have no wake and no provider block. Replay
retains canonical facts without waking or refanout.
Output-token-limit terminals use provider category `output_length`. An eligible
first reasoning-only terminal in the current consecutive reasoning-only run
remains nonterminal while its one continuation is owed. A committed
selected-branch ordinary tool-call response starts a new run. Every exhausted
or ineligible limit publishes
`terminal_incomplete { category: output_length, attempt }`; this state is sticky
for that provider prompt and remains the late-subscriber snapshot. It never
publishes assistant-final content, completes a delegated worker, or causes a
successful detach. Cold restore reconstructs the same terminal snapshot from the
durable canonical response rather than promoting it to a final.
The attempt is the canonical response's durable `provider_attempt`, not a
continuation ordinal or a replay-time count. Cold restore reconstructs the
snapshot without refanning a historical live occurrence.

New or reframed free-form payloads in the shared generic user-role text carrier follow [SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes).
