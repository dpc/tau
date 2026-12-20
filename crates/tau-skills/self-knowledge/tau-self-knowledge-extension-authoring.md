---
name: tau-self-knowledge-extension-authoring
description: Use when building or registering a Tau extension process, declaring tools or models, subscribing to events, or writing an interceptor.
advertise: false
---

# Build a Tau extension

Start with `docs/extensions.md` for configuration, instance enable/require
policy, secret delivery, state access, and supervised logs. Extensions are
cooperative same-user processes, not adversarial sandbox tenants. Use the
versioned `tau-proto` types and `tau-client` transport; consult
`docs/sdk-releases.md` and `specs/SPEC-extension-protocol-versioning.md`
when matching a separately built extension to the harness. Do not use an old
published protocol number from a historical feature page as the current
checkout's compatibility guarantee.

Register tools, prompt fragments, or model routes through the corresponding
protocol declarations. Event subscriptions and interceptors are separate
capabilities: read `docs/messages.md` for external message publication and
`docs/interceptors.md` for matching, failure, backpressure, and persistence
semantics. `tau-self-knowledge-ext-rhai` provides a user-facing scripting
alternative, not a replacement for the extension protocol.

Extensions can own Markdown skills without a new protocol. Package immutable
files readable by the harness, register as a session context provider, subscribe
to `session.started`, and emit a complete
`extension.session_discovery_snapshot_declared` followed by the matching
`extension.session_context_ready` for both live and restored sessions. Use
canonical absolute paths and `DiscoveryScope::Other`; do not claim core built-in
authority. Parse metadata from the packaged Markdown and publish an explicit
empty snapshot when assets are unavailable. Failure to publish the transaction
must fail the connection rather than silently omit readiness.

Tau advertises only metadata and descriptions; `skill` search/loading and `:skill`
invocation read the files. Names share the existing global namespace,
and normal collision and role-visibility rules apply. Discovery grants no tools.
Keep versioned assets available for frozen agents. Reconnect does not hot-reload
their inventory, and a frozen path does not snapshot mutable file contents.
See `docs/skills.md` and
`specs/SPEC-session-discovery-declarations-and-readiness.md`.

`tau dev preview-declarations` previews config-derived declarations and gaps
without credentials. It may launch trusted extension executables for bounded
inspection; it does not establish effective tools/prompts, policy, or readiness.
A partial/failed report is not an empty inventory. To inspect the effective tools and prompt, use
`tau --role ROLE dev print-tools` and `tau --role ROLE dev print-prompt`.
For a Python exec-only role, `print-prompt` shows the rendered tool catalog.
Check it for the intended signatures and descriptions. Both commands start a
temporary harness and run normal extension startup. Use a scratch
configuration and state directory with test credentials if startup would
touch live services or state.
See `docs/declaration-inspection.md` for scope and outcomes.
