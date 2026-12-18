# SPEC-start-agent-requests: Start-agent request processing

## Record justification

Start-agent requests span peer authority and interception, extension activation,
duplicate route rebinding, role and parent resolution, child persistence and
session placement, acceptance/result routing, and a first-party extension
producer. No component-local artifact describes the complete contract.

This specification implements the `agent.start_request` part of the request row
in
[SPEC-peer-event-publication](SPEC-peer-event-publication.md).

## Authority and commit

Every authenticated configured extension entry kind, including configured Core,
may author `agent.start_request` without a capability. Unconfigured, disconnected,
and socket peers have no authority. Harness-owned `agent_start` uses direct
internal methods. A peer connection grants no authority to start an agent by
addressing it.

Generic Emit captures the stable configured publisher, exact run-local
`ConnectionId`, instance id, kind, and current harness session before ordinary
same-name interception.
Drop produces no downstream effect. A replacement's complete committed payload
drives processing. After commit, the consumer revalidates the complete live
connection generation and session. A stale generation or session's request
remains observable but cannot accept, reject, rebind, mint, or start work for a
successor.

## Existing request semantics

The delegate's initial task is User within its existing permissions.
Harness-authored bootstrap rules are separate System spans. Later ordinary
agent or peer messages are ToolData. Typed span authority survives the accepted
request and durable initial prompt; names, body markup and presentation kind
cannot grant it. These roles do not change activation, routing or permissions.

Post-commit processing preserves the existing request contract:

- role selection validates an explicit role, defaults tool-backed requests to
  `engineer`, and otherwise uses the selected interactive role;
- an explicit parent must be loaded, and when a tool-call owner also supplies a
  parent they must agree;
- children inherit their resolved parent's session, ephemeral persistence mode,
  and inheritable metadata, but never copy the parent transcript;
- accepted work reserves one bounded runtime operation and advances only from
  separately committed `agent.start_accepted`, `agent.started`,
  `session.agent_loaded`, `agent.prompt_submitted`, and
  `agent.inference_dispatch_started` occurrences;
- `agent.start_accepted` carries the run-unique `start_id` and becomes visible,
  including its requester-directed projection, only after its own canonical
  commit. It promises a later dispatch checkpoint or correlated transient
  `agent.start_failed`, not an already-created route;
- every post-accept startup failure commits at most one compact
  `agent.start_failed` before projecting the existing directed
  `agent.start_result` error; pre-accept rejection emits no failure terminal;
- validation failures send the existing requester-directed
  `agent.start_result` error without an accepted identity; and
- terminal results remain point-to-point to the bound requesting connection.

Duplicate identity is the stable configured extension name plus `query_id`.
`query_id` is limited to 128 UTF-8 bytes and rejects before acceptance or
AgentStore reservation when oversized.
Repeating an active or pending request reuses its existing start and agent ids
and rebinds the directed acceptance/result route to the latest live connection.
Before acceptance commits it exposes no directed acceptance; afterward it may
replay the cached directed acknowledgement without another shared event. Existing
role validation still precedes duplicate lookup; duplicate payload fields do not
replace already admitted work.

## Activation, persistence, and producer

The request is globally ordered operational traffic, not an activation
declaration. A pre-Ready peer's complete raw Emit remains in the bounded
`DeferredExtensionMessage` queue. It is released only after Ready and global
activation, then undergoes ordinary interception, commit, and processing in wire
order.

Raw requests default to `persist=false` and are unconditionally excluded from semantic
agent, session, and restore journals for either caller-supplied
`Emit.persist` value. They have no cold replay or current-state synthesis.
Canonical child lifecycle, membership, transcript, acceptance, and result
behavior retains its existing classification.

Cold recovery never restores the runtime start coordinator, requester routes,
buffered wakes, or startup continuations and never synthesizes acceptance,
failure, or result events. A durable delegated prefix without
`agent.inference_dispatch_started` is classified as interrupted and is not
replay-dispatched. If membership had committed, `agent_list` reports the child as
`restored_unavailable`, and message or watch admission rejects it before provider
work; a prompt prefix remains inspectable. A committed inference-dispatch
checkpoint completes startup and leaves later uncertain provider work to the
ordinary inference recovery contract. Message and watch behavior follow
[SPEC-agent-message-delivery](SPEC-agent-message-delivery.md) and
[SPEC-agent-watch](SPEC-agent-watch.md); the approved persistence/interface shape
is governed by
[GATE-persistence-and-extension-interface-change-approval](GATE-persistence-and-extension-interface-change-approval.md).

After a parented worker completes, its durable child lifecycle remains loaded
and addressable independently of the completed request. This includes both a
tool-backed start and an explicit-parent typed `agent.start_request` with no
`tool_call_id`. Completion emits exactly one terminal result, detaches the
run-local request owner and result route, and does not emit
`session.agent_unloaded`. Cold restore applies the same state when termination
occurred after durable terminal evidence but before warm detachment. A fresh
user turn is ordinary agent work: its terminal response neither emits another
`agent.start_result` nor unloads the worker. The immutable `agent.started`
parent supplies the restored delegated navigation default. Separate from request
completion, `agent_idle_unload` can retire a settled delegate later. See
[session state](../crates/tau-harness/specs/SPEC-tau-harness-session-state.md).

Only an eligible accepted canonical response proves response-based completion;
a status-challenged candidate cannot do so, even if its reminder or continuation
checkpoint also survived. This acceptance fact is required in the response frame
itself, so an accepted response alone still suffices before warm detachment.
Historical response records lacking it are rejected, not migrated or classified
using the previous ambiguous heuristic.

A parentless non-tool typed start remains a one-shot side query and unloads
after its terminal result. Replay still accepts historical peer auto-start
markers. Those agents retain the ordinary loaded-agent lifecycle and never
enter side-query completion. New peer queries do not create agents.

`tau-ext-std-notifications` explicitly emits transient requests for idle-summary
side agents and includes a random process-generation nonce in each monotonic
query-id sequence so respawned producers cannot rebind distinct work. The
configured-local-extension boundary is documented in
[`SECURITY.md`](../SECURITY.md). Unrelated authority rows remain outside this
specification.

New or reframed free-form payloads in the shared generic user-role text carrier follow [SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes).
