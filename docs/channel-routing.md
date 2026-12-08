# Channel routing and connection handoff

Design note for Clank `xcac`: agreed locator conventions and a routing proposal
for future work. Extension protocol changes still require approval.

## Agreed locator conventions

Every message-like extension should deliver a source locator. Start with the
configured extension instance, then use short, usually hierarchical segments.
For Zulip, use `zulip-work/infra/builds` for the `builds` topic in `infra`,
`zulip-work/infra` for the whole channel, and `zulip-work/dm:dpc` for a DM.
Keep Zulip channel names bare; another adapter can use `#channel` where that
spelling is idiomatic. Match whole segments and choose the most specific
matching scope. A channel scope includes its topics, but `infra` does not
match `infrastructure`.

## Proposed local routing

Main can assign a connection, channel, or topic whose ordinary receiver is
that main to one local worker, then reclaim it. The harness owns the
assignment. The extension still owns the native connection, authenticates
senders, and sends messages.
Resolve the recipient at native admission, before publishing the delivery.
Only that recipient gets the normal message and wakeup. With no assignment,
use the ordinary receiver. Start with opt-in adapters and exact scopes.

The **source** identifies the scope for routing future input. The **sender**
identifies who sent this message. The **reply reference** selects the native
destination for this delivery, such as its thread or topic. The worker passes
this reference to `message`, which checks its current send authority.
The adapter resolves selectors to authenticated, instance-scoped resource
identities. A copied locator or reply reference is not permission to send.

An assignment grants only the configured rights for its scope: receive,
reply, and, if explicitly authorized, initiate messages on that lane. A
bidirectional assignment can give a worker both directions without handing it
the extension identity, an unrestricted send tool, or permission to delegate
again. Existing adapter and operator send restrictions still apply. Clearing
the assignment revokes its delegated rights for future sends.

Pin the recipient at selection. Under the adapter's existing recipient-pin
rules, retries, edits, deletions, and reactions follow the original delivery.
If the assigned worker is unavailable, notify main or the operator without
including message content. Don't silently redirect to main or to a replacement
with the same name. Use the adapter's existing refusal or retry behavior rather
than adding a holding queue.

## Peer lanes and ACP handoff

Require explicit `session_connect` acceptance by both mains before agents can
address a peer session. Each side can narrow its inbound route by authenticated
remote sender and separately authorize replies or proactive sends on a lane.
Neither side can authorize the other side's sends or recipients. Preserve
independent review gates and pending reviews; retire raw peer addressing as a
bypass when connected-only addressing takes effect.

For ACP, transfer ownership of an idle logical conversation so the worker can
continue the same remote conversation without restarting its context. Leave
in-flight results with the original caller. Handle asynchronous message routing
separately from handoff.

## Rollout and open decisions

1. Pilot exact-scope assignments for live GCCP connections, including reply
   revocation, unavailable workers, retries across reassignment, and unchanged
   recipient pins.
2. Add Zulip or Slack to exercise ancestor scopes, native replies, and outbound
   grant checks before standardizing across adapters.
3. Add connected peer lanes and idle ACP handoff separately. Neither needs to
   ship with the local routing pilot.

Before implementation, confirm the source-selection cut, adapter-specific
failure and retry behavior, and the exact grant and revocation model. Decide
whether stable assignments survive a session restart; live connections should
expire with their incarnation. Replay must not resend or readdress accepted
messages. See [source delivery](source-delivery.md), [agent
messaging](agent-messaging.md), and the [interface-change approval
gate](../specs/GATE-persistence-and-extension-interface-change-approval.md)
for the current contracts and approval requirements.
