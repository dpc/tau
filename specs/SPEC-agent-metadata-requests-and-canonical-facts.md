# SPEC-agent-metadata-requests-and-canonical-facts: Metadata mutation flow

## Status

This specification implements the request-to-canonical-fact portion of the
agent metadata row in
[SPEC-peer-event-publication](SPEC-peer-event-publication.md).
A rejected request has no canonical successor.

## Record justification

This contract spans protocol names and defaults, configured-extension and UI
authority, generic interception, harness validation and semantic persistence,
replay synthesis, and the core-shell request/commit-echo lifecycle. No
component-local record can define the complete boundary.

## Authority and ordering

Every authenticated configured extension entry kind, including configured
Core, may author `agent.metadata_set_request` and
`agent.metadata_unset_request` without a capability. An attached socket UI has
the same authority. Unconfigured, disconnected, dedicated external-message,
non-UI socket, and other peers have no authority. Peers cannot author canonical
`agent.metadata_set` or `agent.metadata_unset` facts.

Generic Emit captures the configured extension's exact run-local connection,
stable configured name, instance id, and kind before ordinary same-name
interception. UI requests retain their run-local socket connection id. After
request commit and broadcast, the consumer revalidates the complete configured
extension generation or the still-attached UI connection. A stale request may
remain observable but cannot mutate metadata.

The downstream consumer applies the existing agent target, reserved-key, key
size, mutation-id size, CBOR encoding, and value-size validation. A valid
request causes a distinct harness-sourced canonical fact to traverse ordinary
interception, durable folding, and broadcast. A store failure prevents the
canonical echo. Request and canonical publication are intentionally separate
commits.

## Interception and correlation

Interception may drop or replace an uncorrelated request under the same event
name. A set request carrying `mutation_id` is must-pass. Replacement preserves
its agent id, key, mutation id, and inheritance flag while allowing the value
to change. Request replacements commit before downstream validation and may
therefore have no canonical successor. Interception alone cannot drop or
retarget a correlated request. The canonical set preserves the same identity.

If the harness definitively refuses a correlated extension set before
acceptance, it sends `AgentMetadataSetRejected` with the original agent, key,
and mutation id, plus the error. This covers a full admission queue as well as
definite validation or storage refusals. The harness sends the message only to
the original extension connection if it is still live. The harness neither
retries nor journals the refusal. This message does not apply to UI or
uncorrelated requests, uncertain outcomes, or failures after acceptance.

Canonical metadata facts retain their existing interception behavior. This
slice does not make them generally immutable or must-pass.

A known agent remains a valid metadata target after operator unload retires its
writer. If a valid uncorrelated canonical replacement redirects the fact from
A to B and the harness cannot acquire B's journal lock, publication fails with a
storage error and leaves both A and B unchanged. For a malformed replacement,
the harness still falls back to the original fact. See
[SPEC-tau-harness-session-state](../crates/tau-harness/specs/SPEC-tau-harness-session-state.md).

## Persistence, replay, and producers

Requests default to `persist=false` and never enter semantic agent, session, or restore
journals for either caller-supplied `persist` value. They are operational
observations and never rerun after restart. Canonical facts remain durable,
extension-visible state; replay synthesizes the latest folded values before
`session.agent_loaded` without mutation ids. Historical selection also delivers
recorded metadata mutations, including their recorded correlation ids, after
the snapshot. Consumers distinguish history from live commit echoes using the
delivery's replay marker, not the presence of a mutation id.

`tau-ext-shell` sends explicit transient set requests. A setter succeeds only
after the correlated canonical commit and any required discovery installation.
On a matching refusal, the pending setter returns an error or honors a pending
cancellation. Shell subscriptions, the runtime cache, restored fixtures, and
inherited metadata continue to consume canonical facts. Internal harness
metadata publication remains canonical.

This contract does not change extension kind assignment, Tool-versus-Action/Core
semantics, the general publisher delivery envelope, or any other authority row.
