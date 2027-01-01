---
name: tau-self-knowledge
description: "Tau coding agent help: self-knowledge, configuration, debugging, source code, and community."
# The stock prompt points to this index when the skill loader is available,
# so a second discovery advertisement would repeat the pointer.
advertise: false
---

# Tau self-knowledge

Tau is a coding agent harness. Load the focused skills below for self-help.

## Build information

You are running inside Tau version `__TAU_SELF_KNOWLEDGE_VERSION__`, git revision `__TAU_SELF_KNOWLEDGE_HASH__`, built on `__TAU_SELF_KNOWLEDGE_BUILD_DATE__`.

Check `$TAU_SHARE_DATA_DIR` in the shell where you run commands to find the
local configuration examples. Remote or isolated shells may lack access.
See `tau-self-knowledge-config` for lookup rules and repository links.

## Built-in self-knowledge skills

- `tau-self-knowledge` — this index.
- `tau-self-knowledge-introduction` — conversational onboarding.
- `tau-self-knowledge-architecture` — components and event flow.
- `tau-self-knowledge-harness` — daemon, sockets, attach/resume, shutdown, upgrades.
- `tau-self-knowledge-config` — files, directories, provider setup.
- `tau-self-knowledge-secrets` — declarations, resolution, Secret RPC, rotation, redaction.
- `tau-self-knowledge-isolation` — state visibility, Linux mounts, trust limits.
- `tau-self-knowledge-cli-ui` — commands, keys, history, completion.
- `tau-self-knowledge-agent-coordination` — delegation, messaging, watches, status, background work.
- `tau-self-knowledge-roles` — role/group policy, permissions, runtime overrides, identity.
- `tau-self-knowledge-skills` — discovery, invocation, inspection, collisions.
- `tau-self-knowledge-context-management` — compaction policies, alerts, overflow recovery.
- `tau-self-knowledge-pre-compaction-record` — selective recall from a compacted history blob.
- `tau-self-knowledge-blobs` — references, export/import, messaging search JSON, `view_image`, `read_audio`, large pastes, retention.
- `tau-self-knowledge-trust-and-data` — file authority, egress, retention, support evidence.
- `tau-self-knowledge-extension-authoring` — SDK, declarations, interceptors, runtime inspection.
- `tau-self-knowledge-email` — secure `std-pim` email setup and approvals.
- `tau-self-knowledge-ext-provider-builtin` — ChatGPT/Codex, Grok, Chat Completions, OpenRouter, images.
- `tau-self-knowledge-ext-rhai` — trusted local scripts and event hooks.
- `tau-self-knowledge-ext-shell` — filesystem, shell, editing, locks, AGENTS.md.
- `tau-self-knowledge-ext-utils` — timers, papercut reporting/history.
- `tau-self-knowledge-papercut-triage` — investigate, record, and archive papercuts.
- `tau-self-knowledge-ext-std-notifications` — sounds, idle hooks, OSC 1337, bells, commands.
- `tau-self-knowledge-ext-test-dummy` — test-only restarts and interception.
- `tau-self-knowledge-ext-websearch` — provider pools, adapters, credentials, plans, failover.
- `tau-self-knowledge-prompt-templating` — fragments, variables, helpers, priorities.
- `tau-self-knowledge-source-code` — upstreams, checkout, exact-byte inspection.
- `tau-self-knowledge-community` — help and discussion.
- `tau-self-knowledge-debugging` — sessions, daemon, logs, state, provider captures.
- `tau-self-knowledge-debugging-extensions` — startup, crashes, reconnects, stderr privacy.
- `tau-self-knowledge-cache` — offline cache inspection and evidence limits.
- `tau-self-knowledge-tracing` — content-free audits, semantic traces, journal exports.
- `tau-self-knowledge-e2e-testing` — `tau dev tmux`, scratch state, `testing.yaml`.
- `tau-self-knowledge-exec` — run nested sessions with forwarded providers and collect per-run accounting.
- `tau-self-knowledge-codemode-streaming` — Python tool progress, shell framing, and live monitor alerts.
- `tau-self-knowledge-model-evals` — benchmark models, find failure thresholds, and minimize prompts with A/B tests.

## Extension-owned skills

Enabled extensions contribute their own installed guides. Search for the exact
name with the `skill` tool; most are searchable without being advertised:

- `tau-self-knowledge-ext-pim` — email/calendar configuration, OAuth, tools, approvals.
- `tau-self-knowledge-ext-rostra` — setup, authority, state, synchronization, notifications.
- `tau-self-knowledge-ext-xmpp` — optional XMPP bridge setup.
- `tau-self-knowledge-ext-telegram` — bot/gateway setup, routes, send authority.
- `tau-self-knowledge-ext-discord` — receivers, grants, routing, migration.
- `tau-self-knowledge-ext-github-standalone` — dedicated bot-account bridge; `tau-ext-github-watch` reuses the user's account.
- `tau-self-knowledge-ext-swarm` — endpoint pinning, credentials, tasks, reconnects, lifetime.
- `tau-self-knowledge-ext-slack` — Slack setup and operation.
- `tau-self-knowledge-ext-zulip` — Zulip setup, routing, and troubleshooting.

These guides are available after a supported package is installed and its
extension is enabled and configured successfully. If a guide is absent, use
`tau-self-knowledge-config` and `docs/extensions.md` for generic enablement,
then consult the extension project's installation documentation. Discovery does
not grant tools or prove live service access.

When working on Tau, prefer the repository's developer skills.
