# Message reference

Messages are point-to-point protocol traffic between one peer (extension,
provider, or UI client) and the harness. They are **not** bus facts: messages
are never broadcast as events, never written to the durable semantic event logs,
and not matched directly by event subscriptions.

Wire form: `{"message": "<flat_name>", "payload": {...}}` — flat snake_case
names, distinct from events' dotted `category.call` form. The protocol is
directional:

- [`HarnessInputMessage`](../crates/tau-proto/src/messages.rs): messages the
  harness accepts from peers.
- [`HarnessOutputMessage`](../crates/tau-proto/src/messages.rs): messages the
  harness sends to peers.

Bare top-level `Event` values are not valid protocol items. Peers ask the
harness to publish events with `emit`; the harness delivers events to peers with
`deliver`.

## Message-fact publication

The ordinary report path has no transport-send RPC family. Bridges publish
transient `message.*_reported` events through ordinary `emit`. After a report
commits and broadcasts, the harness stamps the authenticated extension's
required configured instance name and publishes the corresponding canonical
durable `message.delivered`, `message.edited`, `message.deleted`,
`message.reaction_added`, `message.reaction_removed`, or `message.sent` fact.

This keeps point-to-point protocol messages distinct from durable bus facts:
`emit` is a request to publish the transient report; the later canonical
`message.*` event is the persisted semantic record. Ordinary reports have no
message-specific result or synchronous commit acknowledgement. Transport
admission, duplicate suppression, native routing, replies, proactive destinations, remote-send
policy, and retries remain inside the bridge extension.

External parties may carry independent optional `sender_auth` evidence and an
explicit `sender_trust: untrusted` model qualification. Omitting sender trust
preserves the normal/default treatment; neither field grants authority.

For a successful remote send, an extension normally emits
`message.sent_reported` before its transient `tool.result_reported`; the harness
later derives both canonical facts. Remote acceptance, canonical fact
persistence, and tool completion are not one transaction and the fact is not a
generic delivery/read receipt.

Configured `MessageBridge` peers can instead submit one incoming message through
`message_acceptance_request`, receiving a requester-directed
`message_acceptance_result`. This opt-in path stamps the configured publisher,
publishes one canonical delivered fact, and deduplicates marked IDs against
retained acceptance. It neither loads nor starts a recipient. Accepted means
semantic input ownership, not filesystem durability, provider send or model
consumption. ExistingOnly confirms retained retries without admitting new input.

Protocol 25.1 adds `message_pending_request` and directed
`message_pending_result`. The query names the current session and one recipient,
not a publisher. Core derives publisher identity from the configured connection
and returns its current scheduler-owned delivered-message IDs, unique and sorted,
or an explicit Unknown/Rejected result. It does not publish an event or load
journals.
Snapshots cover passive/future/deferred/dormant obligations; selection or
retirement can remove IDs without a provider send. A query cannot settle
unresolved acceptance and must not clear acceptances received after query
submission. See [source delivery](source-delivery.md) for the SDK, accounting
and core-first rollout.

Type definitions live in
[`crates/tau-proto/src/messages.rs`](../crates/tau-proto/src/messages.rs). For
bus events themselves, see [events.md](events.md).

## Handshake

Exchanged when a peer first connects to the harness. The usual extension order
is: peer sends `hello`, then optional `subscribe` and `intercept`; the harness
sends `configure` for supervised extensions; the peer sends `ready` once setup
is done.

- **`hello`** *(peer → harness)* — A participant announces itself just after
  connecting: protocol version, client name, client kind (`provider` / `tool` /
  `action` / `ui` / `core` / `external`), and optional `capabilities`.
  `message_bridge` lets an authenticated configured extension submit
  `message.*_reported`; a socket/UI peer cannot acquire that authority merely by
  claiming the capability. See
  [SPEC-external-message-reports-and-facts](../specs/SPEC-external-message-reports-and-facts.md).
  This is the first message on every connection.
- **`subscribe`** *(peer → harness)* — A peer declares which historical events
  it wants replayed via `historical_selectors` and which future committed
  events it wants via `live_selectors` (exact name or prefix). Without a
  subscription, only directed traffic reaches the peer. Prefer exact selectors
  listing the concrete events the peer handles; prefix selectors should be used
  only for intentionally generic observers that really need the whole category.
- **`intercept`** *(peer → harness)* — A peer asks to receive matching event
  emissions before they hit the event log, with a priority. Lower priority runs
  first; each interceptor replies with `intercept_reply` to pass, rewrite, or
  drop the offered emission.
- **`ready`** *(peer → harness)* — Sent by an extension after its own startup
  work is done and it is ready to participate in tool dispatch. The harness
  supervisor reacts by emitting the `extension.ready` *event* on the bus so
  subscribers can observe online state without watching every per-component
  pipe.
- **`disconnect`** *(either direction)* — A peer or the harness signals an
  intentional disconnect, with an optional human-readable reason. Distinct from
  a socket dying unannounced. The writer thread also sends this as a best-effort
  sentinel when shutting an extension's stdin.

## Configuration (harness → extension)

- **`configure`** — Sent point-to-point by the harness to one extension
  immediately after that extension's `hello`. Carries the supervised
  extension instance name, whatever the `config: { … }` value was for that
  extension in `harness.yaml`, the extension state directory when available,
  and authorized secrets. In-process extensions don't carry a supervised
  config and receive the empty default. Extension authors should use the
  instance name, not the binary name, when deriving instance-scoped metadata
  keys such as the per-shell-instance workdir key `ext_<instance>_cwd`.
- **`config_error`** *(extension → harness)* — An extension reports back that the
  `configure` payload it received was malformed or unusable; the harness
  surfaces the message just like a `harness.yaml` parse error so the user can
   see why their per-extension config was rejected.
- **`extension_notice_request`** *(configured extension → harness)* — Requests a
  user-visible diagnostic using only `message` and `level`. Every configured
  extension kind may send it; unconfigured or disconnected origins are silently
  denied. The harness caps `critical` to `warning`, creates a live-only
  `harness.notice` of kind `extension.notice` with `purpose: diagnostic`, and sends
  that event through ordinary interception and broadcast. The request is metered
  as `message.extension_notice_request` and appears separately from the published
  event in debug JSONL. It is operational traffic before `ready`, so normal
  activation ordering and quotas apply. Extensions cannot use generic `emit` to
  author `harness.notice`; `config_error` remains the separate mandatory,
  replayable alert path. Extensions cannot choose response or alert purpose.

## UI point-to-point requests (UI → harness)

- **`ui_debug_event_stats_request`** — An attached local UI requests cumulative
  protocol frame I/O counters for one configured extension. The harness replies
  only to that UI with a directed `harness.notice` delivery. The request and
  result are not published, intercepted, subscribed, or replayed, and the request
  is omitted from debug JSONL. Other socket peers and embedded/non-socket UIs
  receive a content-free authorization error. Configured extensions are silently
  denied without a response, warning, or disconnection.
- **`ui_shutdown_request`** — An attached local UI requests unconditional
  canonical harness shutdown. The empty request is direct lifecycle input, not
  an event; it is neither published, intercepted, subscribed, nor replayed.
  Startup retains it for the runtime loop, which then publishes the
  harness-authored `session.shutdown` terminal, retires all transports, settles
  persistence, and cleans owned runtime discovery artifacts. Other client
  origins are silently denied. Configured-extension requests are metered and
  phase-validated, then legal-phase requests are denied before activation
  staging while illegal-phase requests retain normal protocol-failure behavior.
  The input remains visible in local debug JSONL and is metered as
  `message.ui_shutdown_request`.
- **`ui_tree_request`** — An attached local UI asks the harness to render one
  agent's prompt rewind anchors. The harness returns exactly one multiline
  `harness.notice` only to the requester, preserving anchor order, selection
  markers, previews, and diagnostics. The request and result are not published,
  intercepted, subscribed, or replayed. Other client origins are silently
  denied. Configured-extension requests are first metered, then phase-validated.
  Legal-phase requests are silently denied before activation staging;
  illegal-phase requests retain normal protocol-failure behavior. The input
  remains visible in local debug JSONL and is metered as
  `message.ui_tree_request`. `tau dev send <session> :tree` waits for and prints
  the directed notice.

## Emission and interception (peer ↔ harness)

These messages wrap a real bus `Event` while it is entering the harness. They
are messages — not events — because the wrapper is point-to-point protocol
metadata, not the fact subscribers ultimately observe.

- **`emit`** *(peer → harness)* — A peer's request to publish an event. Carries
  the inner event and a `persist` flag controlling whether eligible semantic
  facts should enter durable history. The harness owns source attribution,
  interception, sequencing, persistence, and eventual delivery.
- **`intercept_request`** *(harness → interceptor)* — Directed delivery of an
  emission that has not reached the event log yet. Carries the offered event and
  the same persistence metadata.
- **`intercept_reply`** *(interceptor → harness)* — Exactly one response to an
  `intercept_request`: `pass` unchanged, `pass` with a replacement event, or
  `drop`. If harness lifecycle cleanup destructively cancels an already-delivered
  request, the connection is bypassed until its next reply is consumed without
  action; disconnect clears that suspension.

## Transport (event delivery)

The harness wraps every event it sends to a peer in `deliver`. Deliveries carry
`EventDelivery { event, replay, recorded_at }`. `replay: false` announces a live
occurrence or a synthetic replay boundary; `replay: true` marks catch-up input
selected by `historical_selectors`, including durable historical facts,
session-scoped restore facts, and current-state snapshots reconstructed for a
late subscriber.

`subscribe` separates `historical_selectors` from `live_selectors`. The harness
replays matching historical facts and current-state snapshots first, sends non-replay
`agent.replay_complete` / `session.replay_complete` boundaries, then releases
live delivery for that connection. Live events selected while catch-up is in
progress enter one shared process-local stream with frozen consumer-generation
targets. The connection's cursor pauses at its live-tail barrier until the
replay boundary, then follows the retained live suffix in order.

The protocol no longer has an `ack` input message. The harness does not retain
runtime positions as durable or wire authority. It does retain the shared
in-memory live suffix while an eligible connection cursor may still require a
payload, and releases each payload after its own frozen targets advance or
retire. Historical catch-up for any subscribed peer remains rebuilt from
durable session/agent stores, session restore facts, and current harness
snapshots. Peers that perform side effects must register live handlers
and ignore `deliver` frames with `replay: true`; restore handlers may opt in to
historical execution facts such as `tool.request` and `tool.started` and to
catch-up snapshots such as `session.agent_loaded` or `harness.session_dir`.
Historical `tool.request` is correlation evidence only: replay consumers must
never route, execute, or recover the requested call. See
[SPEC-tool-requests-and-routing](../specs/SPEC-tool-requests-and-routing.md).
Timer-like extensions should rebuild active state from replayed execution facts
and wait for `agent.replay_complete` before submitting restored overdue internal
prompts.

- **`deliver`** *(harness → peer)* — Harness-owned event delivery envelope.
  `recorded_at` is present for committed runtime deliveries and replay entries
  when a timestamp is meaningful. Synthetic catch-up snapshots receive a
  harness-generated catch-up timestamp; replay boundaries are non-replay
  deliveries.

## Current-session agent roster RPC

Accepted local socket clients use `get_current_session` to request the
harness-owned in-memory current session id and immutable canonical startup
project root. The directed `current_session_result` is correlation-matched and
bypasses event publication and subscriptions. The locked claim record is
diagnostic only; exact admission and the responder supply authority.

UI-classified local clients use `get_session_agent_list` to request a shallow,
read-only roster from the harness currently bound to an exact `session_id`.
`current` scope returns current members; `history` also returns previously loaded
members whose latest membership fact is unload. The directed
`session_agent_list_result` echoes the request and session ids and returns either
all rows or one typed error without partial output.

The result carries harness-authoritative lifecycle, runtime, shared navigation
mode, and persistence plus bounded creation and display-name projections. Live
rows also carry the current canonical self-reported work-status phase and title.
It does not publish events, scan unrelated agent directories, load agents, or
expose transcript content. Extension and non-UI client connections cannot request
or observe the result. See [Listing and picking session agents](list-agents.md)
for the command, filtering, and stable TSV contract.

## Extension data RPC

Extensions use `extension_data_request` to ask the harness to read or mutate
extension-owned persistent data inside harness-managed state roots. The matching
`extension_data_result` echoes the request id and returns either an operation
value or an error kind/message. Type definitions live in
[`crates/tau-proto/src/messages.rs`](../crates/tau-proto/src/messages.rs); quota
constants currently live in
[`crates/tau-harness/src/harness/extension_data.rs`](../crates/tau-harness/src/harness/extension_data.rs).

Requests choose a storage scope and an operation:

- `session` scope stores data under the targeted current-session root. Requests
  may carry `expected_session_id`; when absent, the harness uses the session
  captured when the frame arrived. A target other than the execution-time current
  session fails with `session_mismatch` before root selection or filesystem work.
  This identity check has no generation/epoch guard. In `tau --ephemeral`
  sessions this scope is unavailable; matching requests are rejected with a
  `permission` error before any session directory is created.
- `user` scope stores persistent data under the harness state directory for that
  extension.
- `cache` scope stores cache data under the user cache directory for that
  extension.
- File paths are sanitized relative paths. Absolute paths, `.`/`..`, symlink
  leaves, and symlink ancestors are rejected by the harness.
- Supported operations are whole-file read/write/create/append/delete/rename and
  direct-child directory listing.

Semantic events may still be live/memory-only even when their message wrapper has
`persist=true`: session `--ephemeral` and per-agent ephemerality both
fold state for the running daemon without necessarily writing the corresponding
session or agent event stream to disk.

The harness enforces per-file and per-directory-list quotas. A request that
exceeds those limits fails with `quota_exceeded`. Current limits are 16 MiB per
file for read/write/create/append operations and 4096 scanned directory entries
for one list operation. These quotas bound individual harness operations; they do
not bound aggregate disk use across many files. See
[SPEC-tau-harness-session-state](../crates/tau-harness/specs/SPEC-tau-harness-session-state.md) for the extension-data trust boundary and hardening assumptions.

Session and User `append_file` requests from cooperating harnesses hold the
per-extension-root advisory lock across path validation, quota observation, append
writes, file sync, and new-file parent sync. The lock covers append only: it does
not make other mutations or direct filesystem writers linearizable. An I/O or sync
failure can leave none, some, or all requested bytes, and retry after an ambiguous
result can append the bytes again. The RPC has no receipt, WAL, deduplication, or
exactly-once guarantee.

## External agent-message RPC

Cross-harness `message` tool delivery uses a dedicated
`external_agent_message` / `external_agent_message_result` RPC instead of
generic `emit`. The sending harness resolves the target's session-keyed claim,
connects to the reserved socket, and completes an exact-session `hello` before
sending `external_agent_message` with `request_id`, `message_id`, a
sender-minted per-message capability, sender session/agent
identity, recipient session/agent identity, kind, and message body.

The receiving harness accepts this RPC only from peers that completed that
external-message hello. It validates that the requested recipient session is its
immutable bound session, the message is non-empty, and the selected endpoint is eligible
before starting sender authentication. Authentication runs off the
central harness loop: the receiver connects back to the claimed sender harness
and sends `external_agent_message_auth` with the capability plus the exact bound
message fields, including message body and message/watch-response kind. Only
after an `external_agent_message_auth_result` authorizes those fields does the
receiver publish the harness-owned `agent.message_received` projection. The
result echoes `request_id`, names the actual recipient on success, and carries
an error string on rejection. If an authorized, connected send names a worker
and no receive assignment exists, canonical main receives the message once. Its
authenticated `intended_recipient` header shows the named worker. See
[agent messaging](agent-messaging.md) for the routing rules. Tau forbids raw
`emit` of `agent.message_sent` or `agent.message_received`.
