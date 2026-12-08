# Channel routing and connection handoff

Protocol 29.13 adds routing for fresh input. Protocol 29.14 adds opt-in
outbound native operations. Retained retry affinity, peer consent, and ACP
handoff remain separate rollout stages.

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
`operation: list` shows resources and policy. `assign` takes `source` and
`target`; `clear` takes the assignment's `generation`. Only the current main
can manage routes.

For a new native occurrence, the bridge revalidates its resource and
calls `SelectFresh`. The most specific matching native scope wins. `Ordinary`
and `Assigned` return an exact endpoint and bridge connection. Freeze them with
the report and publish it with `accept_pinned`. Assignment changes affect
future selections only. A missing or replaced endpoint, `Unknown`, `Inactive`,
or a timeout does not authorize fallback delivery. Unavailable notices carry
no message content. `Withdraw` removes the exact advertised binding.

Stable assignments are session facts. Replay restores policy without replaying
sends or resuming pending operations. Live resources expire with their
connection, and cold resume invalidates all old endpoint snapshots. A delivered
`source` is a printable hint; the sender and any native reply reference are
separate.

## Sending and invoking native operations

For a local agent or peer, pass `attachments: [{"blob": "KEY"}]` and
`attachment_mode: "reference"` to `message`. Before delivery or review,
`message` adds the ordered blob references to the immutable body without
granting the recipient access to the store. CLI final replies accept text only.

Call `channel_action` with `operation: "describe"` and a source locator as
`destination` to list the addresses and operations available to you. To send a
message, pass one of the opaque `!bridge:…` addresses as `recipient_id` to
`message`. A delivered native message can also supply `reply.address`. For a
named native read or control, use `channel_action`. Supply an options object
that satisfies the selected operation's closed schema. Use upload mode only to
send original bytes to a destination that advertises it.

A configured bridge offers an ephemeral destination with one action descriptor
per native operation. Each descriptor names the real registered backing tool.
Offer only provable scopes, current native capabilities, supported attachment
modes, and accepted options. Offer an independent user's existing destination
only under that ordinary user. Use the originally selected endpoint and
assignment generation for reply offers. Retire the offer when its native
binding expires. Raw filenames, URLs, and host paths cannot select
attachment bytes.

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
caller. Peer lanes require bilateral consent and independent review gates.
