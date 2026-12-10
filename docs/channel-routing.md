# Channel routing and connection handoff

Protocol 29.13 adds routing for fresh input. Protocol 29.14 adds opt-in
outbound native operations. With protocol 29.15, bridges can opt in to
reconcile native creates. Protocol 29.16 adds directed native mutations and
`Sent` facts for confirmed text-only sends. Protocol 29.18 requires a connection
for ordinary peer messages. Protocol 29.19 lets you hand off an existing idle
conversation that the configured tool provider advertises.

## Handing off an ACP conversation

Start a conversation with the main's `acp_prompt` tool. Once the adapter
advertises the conversation, call `route` with `operation: "list"` to get its
`source`. Use `assign` with that source, a loaded local `target`, and a
`purpose` that tells the worker why you're assigning the route. On success, the
adapter transfers the existing idle transport. A busy response leaves the
current owner, prompt, result, and cancellation unchanged.

The worker gets `acp_conversation` with a `worker` selector for that assignment.
It can continue the conversation with the same remote history or close the
conversation, even if its role has no independent `acp_prompt` grant. Use the
usual ACP prompt and blob-reference arguments. The original tool caller receives
the native result, stop reason, and returned blob references.

The main can reclaim an idle conversation by passing the assignment `generation`
to `clear`. Closing the slot, unloading its owner or worker, or losing the
transport retires the capability. Reopening the same alias creates a new
conversation, and saved selectors do not carry over. If you lose the control
result, the outcome is uncertain. Inspect the live slot rather than replaying
the control.

## Connecting two known peers

From A's main, send `hello` to `&B` to deliver it to B's main. This works on
protocol 29.20 when both mains are loaded, both configured peer policies allow
the send, and no connection policy exists between the sessions. B can reply
to `&A` under the same conditions. Neither send saves connection consent.

Use an explicit connection for worker lanes or with older peers:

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

Ordinary peer messages require protocol 29.18 on both sides. Once connected,
A's main can send to `&B`. B uses A's authenticated sending session and agent
to look up a receive assignment. Without one, B selects its canonical main.

Two workers can communicate without connecting their sessions. Both peers must
support protocol 29.22. On A's main:

```json
{"operation":"assign","source":"&B/@bob","target":"alice","purpose":"Discuss the build failure with Bob"}
```

This `route` call delegates A's capability on the B/bob lane to its local worker
Alice. On B's main, assign `&A/@alice` to `bob`. The mains can assign the routes
in either order. Once both routes are live, Alice can send to `&B/@bob` and Bob
can send to `&A/@alice` without `session_connect`. Each
sending worker and its main need the `message` tool.

The routes authorize only this exact pair. A worker send requires live sender
delegation. On the receiving side, a matching assignment delivers to the named
worker; a stale or mismatching assignment fails without falling back to main.
If an authorized exact send has no receive assignment, it lands once on the
receiving session's loaded canonical main. The header records the named worker
in authenticated `intended_recipient` metadata, and the receipt names main as
the actual recipient. A later assignment does not replay that message to the
worker. Use `route list` to see assignments and find the exact generation to
clear one.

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

Once the assignment takes effect, the worker receives the source and the
main's purpose as pull-only local input. If notice delivery fails after
assignment, call `notify` with the same `generation` to retry only the notice.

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
that cannot distinguish a retry from a new occurrence. Live GCCP and ACP
resources require incarnation-specific identities. ACP handoff must keep an
idle conversation's context and leave in-flight results with the original
caller. Peer lanes require bilateral authorization for the exact worker pair.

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
