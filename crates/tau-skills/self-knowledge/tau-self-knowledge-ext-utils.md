---
name: tau-self-knowledge-ext-utils
description: Use for Tau std-utils timer wakeups, wall-clock reminders, papercut reporting, and private report history.
advertise: false
---

# Standard utility tools

`std-utils` provides `timer` and the default-enabled best-effort `papercut`
reporter. It also supplies blob-backed `view_image` and `read_audio`; load
`tau-self-knowledge-ext-shell` for shell blob transfer and
`docs/blobs.md` for image/reference details.

`view_image` prepares encoded pixels locally. Persistent invocations with scoped
storage authority use durable Blob references; ephemeral/memory-only calls
stay inline. Upload failure does not trigger fallback. Back up the complete
Blob store alongside journals to preserve available pixels. If the source is
missing, supply it again.

Use `timer` for real-time external waits, not to poll for tool completion
(use `wait` for that). Timers belong to the session; they can wake a running
agent, but they do not keep a session open. Set a relative delay with an optional
repeat interval, or use a daily, weekly, or five-field `cron` schedule:

```json
{"action":"schedule","timer_id":"agenda","daily_time":"08:00","message":"prepare today's agenda"}
{"action":"schedule","timer_id":"queue-check","cron":"0 9,17 * * mon-fri","message":"check the queue"}
```

Wall-clock schedules use the host's local timezone unless you set `"utc": true`.
Use `{"action":"list"}` to inspect timers or
`{"action":"cancel","timer_id":"agenda"}` to cancel one. Tau reconstructs
accepted timers from session replay, but a stopped session cannot wake itself.
Timezone changes and downtime affect
firing. See `crates/tau-ext-utils/README.md` for precise DST/restart behavior.

Call `papercut` once for an incidental harness, tooling, environment, confusing,
or suspicious problem, then continue. Do not report non-events or retry failures.
Reports are plaintext in per-instance User state: omit secrets/personal data.
Memory-only mode and storage/shutdown failures can lose reports. Otherwise
active and archived reports stay indefinitely without automatic filing,
redaction, rotation, or deletion.

Use `tau-self-knowledge-papercut-triage` to investigate reports, record findings
durably, and archive reports with the opt-in harness history tools. The
`tau dev papercut` commands are for operators and scripts outside the harness,
not an alternative when tool access is denied. For history configuration and
limits, see `crates/tau-ext-utils/README.md`.
