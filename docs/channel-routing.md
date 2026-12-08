# Channel routing and connection handoff

Protocol 29.13 implements opt-in routing for fresh input from verified native
resources. Outbound dispatch, retry affinity, peer consent, and ACP handoff
remain separate rollout stages.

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

## Adapter rollout boundaries

An assignment delegates the main's full capability on the exact resource to the
sub-agent, within the main's policy ceilings. Future outbound dispatch must
attribute the action to the actual worker without requiring a separate grant
for that worker. The fresh-input protocol provides no outbound operation, and
selectors do not authorize egress.

Retries, edits, deletions, and reactions must follow the original delivery.
Adapters must establish retained-owner lookup before enabling routes on paths
that cannot distinguish a retry from a new occurrence. Live GCCP and ACP
resources require incarnation-specific identities. ACP handoff must keep an
idle conversation's context and leave in-flight results with the original
caller. Peer lanes require bilateral consent and independent review gates.
