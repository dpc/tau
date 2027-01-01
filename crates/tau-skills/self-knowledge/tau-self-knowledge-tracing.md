---
name: tau-self-knowledge-tracing
description: Use when auditing Tau agent execution, performance, cost, session stats, chat export, orchestration, or durable semantic traces.
---

# Durable agent tracing

Roles in the `coordinator` group get the `agent_tracing` tool group by default.
Other roles need a tool grant. The offline CLI does not need a role grant.

Call `agent_trace_summary {}` for your outer-turn starts and ends and those of your local descendants. Set `agent_id` to an agent name or `session/agent`. Set `include_descendants: false` to select one agent. The summary applies both tools' role policies and the caller's `agent_trace_export` project grants.

`ctx` shows the provider's input-token count from the first or last ordinary prompt. `status` shows the last accepted status trailer in the turn. `tools` counts visible provider-declared tool calls; `turns` counts visible ordinary prompt starts, including tool continuations.

For detailed evidence, call `agent_trace_export` with a bare agent ID such as
`finished-worker`, then pass the returned `blob` key to `blob_import`. Start with
the default content-free performance JSONL. Set `format` to
`agent-tools-jsonl` to inspect what the agent did within the export limits. The
tool selects attributable work from your session and from project roots the
calling harness has granted access to. Check `truncated` and the selected
sequence range. Treat the key as sensitive.

For offline inspection, pass a bare agent ID to `tau agent trace`. Use
`--agents-dir` to override the default journal directory (`<state-dir>/agents`).
Use `session/agent` only with `agent_trace_summary`. Choose the least sensitive
projection:

```console
tau agent trace <agent-id> --include-descendants --format agent-performance-jsonl
tau agent trace <agent-id> --include-descendants --format agent-tools-toon
tau agent trace <agent-id> --include-descendants --format tau-jsonl
```

- `agent-performance-jsonl`: content-free usage/cost, tools/background calls,
  typed waits/effective timeouts, outer turns, and standalone compaction attempts.
  It still reveals identities, models, timing, membership, and work patterns.
- `agent-tools-toon` (CLI default, lite) or `agent-tools-jsonl`: semantic
  explanation, including unredacted prose/reasoning, messages, tool arguments
  and output. Lite caps each text/output item at 4 KiB but retains complete
  `text_bytes`/`text_lines` and `output_bytes`/`output_lines`; full keeps content.
- `tau-jsonl`: every selected canonical journal occurrence, for replay or
  journal-integrity investigation.

Compact formats use `tau.agent_trace_compact`, schema `0`, with `call`,
`activation`, and `relationship` items plus prose/messages. Items include relative
append time, optional Unix append time, and owning journal sequence. Only explicit
observation/call/message references establish correlation; cross-agent adjacency
and wall-clock order do not establish causality. Missing facts remain
`source_not_selected`, `unresolved`, or `incomplete`.

Qualified `*_us` intervals require selected, explicitly linked, nondecreasing
endpoints; there is no generic `duration_us`. Completion waits reference terminal
owners through `output_ref` rather than copying output.

Tracing takes a finite read-only snapshot: locked EOF for inactive journals,
validated checkpoint prefix for running ones. It does not contact the harness,
pause writers, or follow writes; checkpoints may omit recent activity.
Historical identities/timestamps do not change when journals move sessions.

## Summaries and exports

- `tau session stats --session SESSION_ID`: durable membership/journal summary;
  marks unavailable facts.
- `tau agent export chat AGENT_ID`: private durable-branch conversation with
  metadata, prompts, and responses. In Tau-issued shell commands, `AI_AGENT=tau`
  makes strict TOON the default; pass `--markdown` for a human-readable export.
- Live UI `$self/$subtree`: approximate equivalent-USD for an agent and its
  authenticated same-session creator descendants, including completed children,
  not messaged peers. Ordinary estimates reset on restart. On Resume and
  sequence-continuing Initial/New, the harness rebuilds costs from authorized,
  committed standalone accounting facts and authenticated creator edges for the
  same session, including those of unloaded durable members. Live and offline
  totals may cover different windows.

None is a provider invoice; coverage and fallback prices limit estimates.
Keep trace blobs in owner-only files. Content-free metadata is still
sensitive; other formats may include images and secrets as well as text.

Use session `events.jsonl` for transient observations, private provider captures
for exact wire shape, and component logs for operational failures; load
`tau-self-knowledge-debugging` before escalating. `docs/agent-trace.md` owns
schemas and field definitions.
