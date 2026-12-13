# Channel routing and connection handoff

Protocol 29.13 adds routing for fresh input. Protocol 29.14 adds opt-in
outbound native operations. With protocol 29.15, bridges can opt in to
reconcile native creates. Protocol 29.16 adds directed native mutations and
`Sent` facts for confirmed text-only sends. Protocol 29.18 requires a connection
for ordinary peer messages. Protocol 29.19 lets you hand off an existing idle
conversation that the configured tool provider advertises.

Call `route` with `{}` or `{"operation":"list"}` to see rules and resources.
Forwarding stats count committed peer and reconciled bridge messages since
restart or rule change. The last-minute estimate covers the current second
and the preceding 59 seconds. A missing `stats` field means unmeasured, not idle.

## Live conversation handoff

A tool provider can opt into `live_handoff` to transfer an idle conversation
to a local worker. The transfer must preserve the conversation's context and
leave in-flight results with the original caller.

## Messaging an ACP worker

Use native `message` addresses to talk to external ACP workers. Use peer routing
to assign messages from another Tau session to a local worker. Give the agent
handling ACP work access to `message`, `acp_connect`, `acp_list`, `acp_options`,
`acp_start_agent` and `acp_close`. Keep `acp_connect` enabled: it also authorizes
native sends.

Call `acp_list` to find worker aliases. Use `acp_connect` to find a worker's
existing conversations, or use `acp_options` and `acp_start_agent` to choose
settings and start a conversation. Send prompts to the returned address with
`message`. The send receipt confirms submission, not completion. Wait for a
message from the conversation before sending another prompt. Once all replies
arrive, use `acp_close` to release the alias.

## Connecting two known peers

From A's main, send `hello` to `&B` to deliver it to B's main. This works on
protocol 29.20 when both mains are loaded, both configured peer policies allow
the send, and no connection policy exists between the sessions. B can reply
to `&A` under the same conditions. Neither send saves connection consent.

With protocol 29.35 on both sides, B's main can hand this conversation to a local
worker without asking A to connect. If A's main is `alice`, B's main can call
`route`:

```json
{"operation":"assign","source":"&A/@alice","target":"bob","purpose":"Investigate a build failure"}
```

After the assignment, Alice can reach Bob at `&B`, B's exact main address, or
`&B/@bob`. Bob can reply to `&A/@alice` or `&A`, and Alice sees Bob as the
sender. No other worker gains permission. To stop forwarding, use `clear` with
the assignment generation. A pending connection offer on either side blocks
direct contact until the mains complete the connection or remove the unmatched
decisions.

With protocol 29.40, B's main can set a default for authenticated senders in A:

```json
{"operation":"forward","source":"&A","target":"bob","purpose":"Handle reports from A"}
```

An exact `&A/@alice` rule wins over `&A` regardless of insertion order.
`{"operation":"deny","source":"&A"}` refuses incoming messages except where
an exact rule applies. `{"operation":"delete","source":"&A"}` removes only
the default. Include `generation` to protect against replacement. Delete
without a generation affects only inbound rules.

Bob can contact A's pinned main while the default is the selected rule for
that main. To send to one of A's workers, Bob needs an exact grant, even if
he has received a message from that worker through the default.

Use an explicit connection for older peers:

Both sessions need an eligible loaded main. On session A's canonical main,
call `session_connect` with
`{"operation":"offer","peer":"&B"}`. On B's canonical main, call it with
`{"operation":"accept","peer":"&A"}` to read A's current offer over A's
exact-session socket and accept it. B has no invitation inbox and receives
no model wake for the offer. You can retry an operation on the same offer
without creating another grant.

Use `inspect` with `peer` to read both decisions and check whether they
currently match. `list` and `revoke` need only the local session; the peer
can be offline. `list` reads local decisions. To revoke, pass
`{"operation":"revoke","peer":"&B","generation":"..."}` with the generation
under `local` in the list entry for `&B`. A durable session restores its own
decision, not a live socket, remote consent, or a previous send.

Connected peer messages require protocol 29.18 on both sides. After the mains
connect, A's main can send to `&B`. B uses the authenticated sending session
and agent to look up a receive assignment. Without one, B selects its canonical
main.

If Alice tries to message `&B/@bob` without a local grant, Tau sends the
attempted text only to A's main as an ordinary note marked not authorized and
not sent. Alice's call fails. A's main can grant the route by calling `route`:

```json
{"operation":"forward","source":"&B/@bob","target":"alice","purpose":"Discuss the build failure with Bob"}
```

For peer routes, `forward` without `current` works like `assign`. Use `deny` with
the same arguments to stop Alice from contacting Bob instead. Denial stands
until cleared, without sending repeated attempts to main. Use `route list` to
find the generation for `clear` before switching between these two rules.
Tau wakes Alice with a normal note each time main adds, removes, or changes a
route directed to her. The note reports the route change without referring to a
send attempt. After a grant, Alice makes a fresh `message` call.

With 29.36 on both peers, if B has no matching rule for `&A/@alice`, B commits
one copy to its main, identifying Alice as the sender and Bob as the intended
recipient.
After B's main acknowledges receipt, Alice's tool reports both the committed
delivery to main and the failed delivery to Bob. **Do not resend automatically.**
B's main can reply under its own identity or take no action. To reject future
messages, use `deny` with source `&A/@alice`, a purpose and no target. To send
future messages to Bob, forward that source to `bob`.
Stale or conflicting assignments fail without fallback.

To route future messages to Bob and hand off the peer message that reached
main in the same call, pass `current` from the inbound peer envelope:

```json
{"operation":"forward","source":"&A/@alice","target":"bob","purpose":"Handle build reports","current":"42"}
```

Omit `source` to route messages from the exact sender. Set `source` to `&A`
to hand off this message and install the session default instead. For a native
bridge message, pass `route.current` as `current`. To route a broader native scope,
set `source` to an advertised resource that covers the sender, without the
`!route:` prefix. If the encoded local copy alone exceeds 256 KiB, Tau rejects
the operation before changing policy. You can still assign a route for future
messages in a separate call. Otherwise, Tau commits the route
before delivering the ordinary route notice and a separate copy of the message
to the worker. Under the current grant, the worker replies to the peer sender or
the original native `!route:` address. The sender need not retry.

If the tool reports “assigned, not forwarded”, retry just the copy:

```json
{"operation":"forward","generation":"<generation>","current":"42"}
```

Use `notify` to retry a missing change notice. Neither retry reapplies policy.
Tau accepts a copy retry only for a matching active generation. A retained
worker receipt prevents duplicate delivery. Tau does not initiate a copy on
restart.

With both routes live, Alice and Bob can message each other directly on 29.22
or later, without `session_connect`. Each sending worker and its main need the
`message` tool.

Upgrade both peers before connecting. Raw ordinary sends, including alternate address spellings, cannot bypass consent. Connection control, route selection, and replay do not send a body or start an agent. Local messages, watches, and final-response CLI addresses retain their own authority.

## Agreed locator conventions

Every message-like extension should deliver a source locator. Start with the
configured extension instance, then use short, usually hierarchical segments.
For Zulip, use `zulip-work/infra/builds` for the `builds` topic in `infra`,
`zulip-work/infra` for the whole channel, and `zulip-work/dm:dpc` for a DM.
Keep Zulip channel names bare; another adapter can use `#channel` where that
spelling is idiomatic. Match whole segments and choose the most specific
matching scope. A channel scope includes its topics, but `infra` does not
match `infrastructure`.

## Route control and fresh input

A Ready message bridge calls `ChannelRouteClient::start` with the current
Configure version. It uses `Advertise` to report a verified native scope, its
printable locator, and its ordinary recipient. The canonical main must be the
ordinary recipient for a resource to qualify for assignment. `route` with
`operation: list` shows resources and policy. Only the current main can manage
routes. For every `assign`, supply a `source`, a `target`, and a nonblank
`purpose` of at most 4096 UTF-8 bytes. Use the assignment's `generation` to
`clear` it.

To refuse new input at an advertised native source, use `deny` with an optional
`purpose` and no `target`:

```json
{"operation":"deny","source":"zulip-work/infra"}
```

The denial replaces any assignment at that exact scope. A more specific
forward takes precedence. At the denied scope, workers cannot use a broader
delegation, but main keeps its own grants. Check `route list` for the count of
denied attempts, including repeats. Use `delete` with the same `source` to
remove the denial even if the bridge is offline. Include `generation` to
guard against replacement or distinguish resources with the same display
locator. Deleting the denial exposes the next broader rule, not the replaced
assignment.

With protocol 29.38, bridges can use `Admit` instead of `Reconcile` after
an incoming message passes native admission. `Denied` ends the attempt; the
bridge decides whether to respond upstream. On `Reconciled`, submit the
pinned report as usual. For fresh input that matches a denial, legacy
`SelectFresh` and `Reconcile` return `Inactive` without incrementing the
denial counter. `Reconcile` still returns the original ownership for live
or retained pins.
Ordinary reports and bridges that bypass routing are exempt from these denials.

After a route change commits, the main sends each affected worker a normal local
message that wakes it if idle. The message names the source, assignment
generation, and purpose. Reassigning the route to the same worker sends one
update. If the target changes, the old worker gets a removal with the old purpose
and the new worker gets a grant. Clearing a route or revoking its peer connection
also notifies the old worker.

If delivery fails, the tool reports the outcome for each worker. For each missing
message, run `notify` with the `generation` from the error. For a removal, that ID
differs from the original assignment generation. `notify` retries delivery
without reapplying policy. Retry state for stable and peer routes survives
restart. Live routes retain up to 256 pending notices in memory only. You can
retry a grant only while its assignment is current.

For a new native occurrence, the bridge revalidates its resource and
calls `SelectFresh`. The most specific matching native scope wins. `Ordinary`
and `Assigned` return an exact endpoint and bridge connection. Freeze them with
the report and publish it with `accept_pinned`. Assignment changes affect
future selections only. A missing or replaced endpoint, `Unknown`, `Inactive`,
or a timeout does not authorize fallback delivery. Unavailable notices carry
no message content. `Withdraw` removes the exact advertised binding.

Stable assignments are session facts. Replay restores policy without replaying
sends or resuming pending operations. Live resources expire with their
connection, and cold resume invalidates all old endpoint snapshots. In a
delivered message, `source` gives the sender resource's address. The participant
identity and any native thread or quote metadata are separate.

## Native create retries

If your bridge can receive the same native input twice, use `Reconcile` instead
of `SelectFresh`. Freeze the publisher-local base ID and the fingerprints for
the verified native namespace and immutable content. Compare content using the
native destination, excluding reconnect handles, route assignment, the printable
locator, and attempt IDs. Tau supplies the configured instance and session.

`PositivesOnly` finds a surviving, uniquely bound canonical or the same live
selection. `ProvenFirst` also allows recipient selection if the bridge has
independent proof that it could not have submitted this native occurrence
before. A recently opened socket, a cache miss, a cursor that hasn't advanced,
or a missing journal entry cannot supply that proof. If the bridge loses a
selection and restarts, it may need to return `Unknown` for that input
indefinitely.

Only `Reconciled` supplies an endpoint and connection. Recheck native consent,
charge that endpoint, then submit the frozen report with `accept_pinned` and
`owner.pin()`. An `Unknown` or lost result never authorizes fallback; a reconnect
cannot revive a live pin. Verify the host version before opting in.

For a retained observation, use `ExistingOnly`. Only the directed acceptance
result confirms equivalent canonical content; a lookup does not count as
acceptance. A legacy base lacking namespace,
original destination, or session evidence cannot authorize a new selection or a
duplicate receipt.

Keep existing publisher-wide canonical IDs. For new formats that reuse native
IDs across realms, `NativeOccurrence::scoped` derives a stable public reference
from a verified namespace and local ID. Keep existing mappings unchanged on
retry.

Tau indexes canonical creates for enrolled publishers. When a bridge first
calls `Reconcile` after ordinary deliveries from its configured publisher,
Tau starts one bounded read of the omitted history off the main loop.
Requests return `Unknown` until Tau verifies the history against the accepted
journal cut. Tau merges verified collision IDs with deliveries it observed
during the read. A legacy unmarked ID blocks selection across the publisher’s
namespaces without confirming acceptance. A miss still requires independent
`ProvenFirst` evidence. Unavailable, incomplete, memory-only, or over-budget
history can leave the publisher indeterminate for the session generation.
Retries do not start another scan.

Committed evidence grows with accepted journal facts and has no cap. Each
publisher can hold up to 1,024 live pins across up to 1,024
installation/namespace groups with outstanding or lost selections. A successful
commit releases its reservation. After a group accumulates more than 1,024 lost
keys, new selections in that group return `Unknown`, but the bridge can still
verify retained inputs. Ordinary message reporting is unchanged.

## Sending and invoking native operations

To attach a blob reference when messaging a local agent or peer, pass
`attachments: [{"blob": "KEY"}]`. Before delivery, `message` adds the
blob references in order to the immutable message body without granting the
recipient access to the blob store. CLI final replies accept text only.

To send a new one-way message to the sender resource, pass the incoming
message's `source` as `message.recipient_id`. To inspect or invoke the
resource's named native operations, pass the same address to `channel_action`.
`describe` lists the actions available to you. Each action has a closed options
schema. Use upload mode only for destinations that advertise it.

A bridge supplies the exact channel, thread or conversation locator it admitted.
The harness renders it with `!route:` so it cannot be mistaken for a peer
address. A bare unambiguous locator like `slack/#infra/builds` also works.
A send needs an exact live offer and the caller's current grant. A private
child offer can use a covering assignment without advertising that child.
Only an advertised resource explicitly offered with `requestable: true` allows
a worker to request assignment. An unoffered child never falls back to a parent.

Offer one destination per resource, not per delivery. Each action names its
registered backing tool. Offer only provable scopes, capabilities, attachment
modes and options under the ordinary owner. Retire the exact offer handle
when its native binding expires. A shared send resource does not authorize
access to every message or file in it: verify the exact source reference,
recipient, assignment and lease for each source-scoped operation. Raw filenames,
URLs and host paths cannot select attachment bytes.

Receive private `OutboundInvoke` frames on the bridge connection. Resolve the
offer key and verify the actor, authority, native destination, parameters, and
native limits. Before each blob read or external effect, send `Admit` and wait
for `Updated`. For a more specific native subject, use `AdmitSubject` with the
verified scope, including when an operation addresses a root's child. Reject
operations whose subjects cannot be confined to the granted lane. Recheck
native policy and incarnation at the point of use. Clearing or reassigning the
assignment fences new work; effects already admitted can complete. Finish once
with the actual native outcome. Distinguish refusal, partial progress, and
uncertainty. Issue ordinary sent facts only when you have native evidence, and
attribute them to the worker.

## Adapter rollout boundaries

### Native mutations

Keep the optional `MessageAcceptanceResult.witness` with the native registration
and frozen conversation that admitted the create. Install the witness only
while that owner is live. A duplicate result can return the same outstanding
receipt; a canonical echo or retained lookup cannot create one. When you retire
native ownership, drop the local receipt and send `RetireBase`. Each connection
has limited receipt capacity, so a successful base publication can omit the
witness.

To report an edit, deletion, move, or reaction, first verify the actor, native
queue generation, source visibility, and conversation. Send `PublishMutation`
with the original witness. Clearing or reassigning the route leaves the
recipient unchanged. After interception, the host rechecks the original
endpoints and base at commit. `Published` identifies the fact the host appended.
With `Unknown` or a lost reply, you cannot tell whether the host appended the
fact. Do not reroute the mutation, fall back to an ordinary report, or retry
blindly.

Once you confirm an admitted text-only native send, you can publish its `Sent`
fact before `Finish`. Call `PublishSent` with the admitted attempt and the
native message's stable ID. Interception can delay publication, so wait until
`PublishSent` returns a result or times out before calling `Finish`. `Finish(Confirmed)` settles the tool call separately.
If you receive a `Sent` witness, use it only for reactions. A grouped upload
without a native message ID produces no base. Recovery, reconnection, or
replacement of either endpoint never reissues live ownership.

### Enabling routes

When the committed canonical main is loaded and eligible, an assignment
delegates its whole current capability on that resource. The worker needs
`message` or `channel_action` in its tool surface
and can use it without a duplicate grant for the backing tool. Explicit
`canonical_main_only` restrictions still block worker use. Upgrade core and SDK
before upgrading bridges.
Keep native entrypoints until all supported grants, destination forms, result
semantics, and role allowlists have a verified replacement. An offer does not
opt into delivery retry routing or create an upstream registration.

Retries, edits, deletions, and reactions must follow the original delivery.
Adapters must establish retained-owner lookup before enabling routes on paths
that cannot distinguish a retry from a new occurrence. Live resources require
incarnation-specific identities. For worker-to-worker messages, the sender needs
an exact grant and the receiving rule must select the addressed worker.

### When a worker lacks a native route

For a requestable proactive message offer, the bridge must also advertise the
exact resource for assignment under the worker's main. If the worker names
that resource without an assignment, Tau sends the worker's main an approval
request with the attempted message text. Tau returns an error telling the
worker that it did not deliver the message, that it notified the main, and
that the worker must retry after approval. Tau issues no send to the bridge.
Private destinations, invalid arguments, and conflicting assignments
do not prompt the main.

The main can call `route` with `operation: "assign"`, the `request` ID and a
`purpose`, or with `operation: "reject"` and the `request` ID. Assigning the
same exact source to the requester also grants the pending request. Tau
notifies the worker of the decision. After approval, the worker must call
`message` again with the content it wants to send; Tau does not replay the
first attempt. If the bridge retires or
replaces the offer, the main cannot use the old request to grant a route to a
replacement. The main can still reject the original request to close it.
