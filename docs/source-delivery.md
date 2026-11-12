# Source-advised delivery

Sources submit input immediately. The harness's existing queue owns delivery
timing and coalescing; producers do not need a second delivery-delay queue.
Protocol **25.1**, with source SDKs `dpc-tau-proto` and `dpc-tau-client`
**0.36.0**, exposes the complete core boundary. These source versions do not mean
the packages have been published or any running harness has been upgraded.

## Advice and receipt

Set `delivery_delay: Option<std::time::Duration>` on the typed input:

| Value | Meaning |
| --- | --- |
| `None` | Use the source-class default |
| `Some(Duration::ZERO)` | Request immediate readiness |
| `Some(finite_duration)` | Replace the default with receipt plus this duration |
| `Some(Duration::MAX)` | Pull-only: no independent activation deadline |

Recognize MAX before arithmetic. Finite timestamp overflow is an error; it does
not make the input passive. CBOR uses serde's duration shape `{secs: u64, nanos: u32}`. Exact MAX is
`{secs: 18446744073709551615, nanos: 999999999}`; do not narrow it to milliseconds
or encode that integer through a JavaScript JSON `Number`.

Receipt is the receiver's complete-frame decode timestamp, before event-loop
delay, authentication, interception and admission. Local occurrences capture one
enqueue timestamp. Retries and retained review release preserve the original
live occurrence clock. No sender `Instant` crosses a network. Cold recovery makes
uncovered finite input immediately ready; MAX stays passive. It does not reset a
full delay or promise preservation of remaining wall-clock time.

Advice delays activation, not publication, ACKs or transcript admission. It is
neither a not-before constraint nor a completion guarantee. When authorized input
is due, the turn includes all eligible selected-branch queued context, including
future and pull-only input. Native tool/lifecycle continuations keep their own
authority. Other branches, held reviews, unresolved tool adjacency and frozen
paid-work cuts remain excluded. Advice never grants content or activation
authority.

## Scheduler accounting for bridges

Use `MessageAcceptanceClient` to submit an immutable message with a stable
publisher-local ID. Its existing `start_request` and `start_existing_request`
methods retain their unrelated version guards and canonical dedup semantics.
The new method is:

```rust,ignore
let query_id = client.start_pending_request(session_id, agent_id)?;
// Match HarnessOutputMessage::MessagePendingResult in the manual receive loop.
```

The request contains no publisher argument. Core derives that identity from the
configured MessageBridge connection and checks current session/generation scope.
Core sends the result only to the requester:

- `Snapshot { message_ids }`: unique sorted delivered-message IDs currently owned
  by this recipient's scheduler for this publisher.
- `Unknown { reason }`: authoritative loaded state is unavailable. Do not infer
  an empty queue or delivery.
- `Rejected { reason }`: invalid request or current authority. It says nothing
  about earlier accepted messages.

Snapshots include passive, future, deferred and dormant-branch obligations and
existing pending-start ownership. They do not load journals or recipients. Edits,
deletions and reactions referencing an ID are not new delivered-message IDs.
Selection or explicit retirement frees a scheduler ID even when missing models
or cancellation prevents provider send. This bounds scheduling backlog, not every
historical message a model has never seen. Retained acceptance remains separate:
a duplicate may return Accepted after its pending obligation has gone.

For count/byte limits:

1. Charge each unique message ID before enqueueing acceptance. Retain its frozen
   body and byte count locally; output errors, lost replies and Unknown remain
   unresolved, not refused.
2. Merge unresolved and accepted-pending IDs as a set. Duplicate attempts never
   double-charge. ExistingOnly can confirm retained retries while new admission is
   disabled.
3. Query after processing acceptance results. Record the exact session, connection
   epoch, recipient and the IDs already known accepted when sending the query.
   Apply absence only to that accepted baseline. Preserve unresolved IDs and
   acceptances arriving after query submission; query again for them. A query can
   overtake intercepted publication, so applying its empty set to later acceptance
   would undercount.
4. Serialize reconciliation requests or discard older replies. Existing checkpoint
   and lifecycle observations can trigger a new query; they are not a sequence
   high-water mark or model-consumption receipt.
5. Reconcile again on reconnect/restart. Recovered uncovered obligations can
   reappear after runtime-only retirement. Keep recovered IDs charged; if local
   byte metadata is unavailable, do not invent a zero-byte cost. Resolve unknown
   accounting through producer recovery policy before admitting more.

GCCP can preserve its five-message/1KiB **body-byte** limits using this union,
submitting immediately with about five seconds for the first backlog item and
60 seconds for subsequent items. Its migration must convert the configuration
and choose the exact policy. Keep native ACK/retry/admission state; remove
only its delivery-delay queue.

## Core ingress inventory

| Input | Current source boundary and intentional policy |
| --- | --- |
| Incoming external reports and facts | Delivered, edited, deleted, reaction-added and reaction-removed carry advice through canonicalization; sent facts remain passive assistant context |
| Directed bridge acceptance | Same delivered-message advice; retries cannot reset the original occurrence; pending query is separate from dedup |
| UI and CLI | Typed UI submissions and CLI message RPC carry advice from decode; existing executables continue using None, with no new CLI flag |
| Configured internal prompts | `ExtInternalPromptSubmitRequest` carries advice through deferral/interception; default internal notices are pull-only |
| Utils timers | Explicit zero after firing; timer scheduling still owns the pre-fire delay |
| Local/peer messages and message tool | Local exact/bare and authenticated remote routes carry advice; remote callback authenticates it; one-shot CLI replies reject advice because they are socket responses |
| Retained peer review | Original advice and live receipt survive decision/release retries; cold finite release is ready, MAX passive; no bypass of review authority |
| Watches/status | Preserve source defaults and activation classes; initial passive snapshots stay passive even with finite advice |
| Attached notices | Travel with their semantic carrier, render before its body and own no independent wake |
| Tool outputs, continuations, passive shell context and discovery | Existing activation/continuation authority remains; no artificial delay on required tool completion or new activation for passive content |

## Consumer rollout

Deploy the new core before adopting producers. Publication, source pushes,
installation and runtime activation are separate authorized operations. Publish
proto before client, then update adopting consumers to the new SDK. Unrelated
25.x extensions need no coordinated rebuild: fields are optional and the new
result is never broadcast. Adopters assume the new core; no old-core fallback or
feature negotiation is provided.

Migrate GCCP first, then Slack. Slack's native bridge-self mention plus selected
recipient route can choose the fast delay; do not use substring matching or invent
a per-agent native identity. Preserve its pre-ACK FIFO and canonical-echo
backpressure. Keep notices attached rather than creating independent turns.

Zulip, Rostra, Telegram, Discord, XMPP, PIM/swarm and any remaining configured
producer still need their separate owner/source inventory and policy decisions.
Packaging entries alone do not prove activating ingress. Preserve transport
retry, ACK, backpressure, mention permission, routing and review controls.
Zulip activity summaries must retain their no-standalone-wake behavior; Rostra
notification previews are a distinct source policy. None of these external
consumer migrations or activations is performed by the core source change.
