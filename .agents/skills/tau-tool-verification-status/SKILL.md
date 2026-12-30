---
name: tau-tool-verification-status
description: Verify Tau status state and title transitions, validation, acknowledgement persistence, and activation steering around tools and watched agents.
advertise: false
---

# Tau Tool Verification: Status

Load `tau-tool-verification` first for shared verification and reporting rules.
Use this plan to verify `tau-status: <state> - <description>` trailers and their
role authorization. Pair it with `tau-tool-verification-agent-coordination` when
testing watched agents or direct messages.

Keep durable expectations below separate from observed quirks. Run live probes
through the provider and harness; do not infer activation behavior from source
or from receipt of a queued notification alone. Give every concurrent probe a
distinct nonce.

## Durable expectations

* The harness accepts `working`, `waiting`, `blocked`, and `done`. `waiting` means
  progress is paused pending an expected self-resolving event; `blocked` means
  progress needs external intervention. It trims the title, then
  requires a non-empty, single-line canonical title of at most 160 UTF-8 bytes
  with no control characters, U+2028, or U+2029.
* An accepted trailer updates status and disappears from canonical assistant text.
  Invalid or unauthorized trailers remain prose and leave status unchanged.
* Ordinary transitions work in both directions: initial Working, Working title
  update, Waiting, recovery from Waiting to Working, Blocked, recovery from
  Blocked to Working, and Done. Watched status projection preserves Waiting as
  distinct from Blocked.
* One accepted Working acknowledgement survives routine tool-result rounds.
  Routine results must not repeatedly steer the agent to acknowledge the same
  work.
* Watched-child progress and status updates remain deliverable but do not steer
  the watcher into reporting Working.
* A visible user prompt, a direct agent message, and a watched child's final
  response can each activate the agent. Verify activation separately from
  status steering.
* The advisory asks a non-working agent to report Working if it is doing
  sustained work.
* Working final challenge: “Your status is still working. Report waiting, blocked, or done. Your previous reply was not accepted as final; include the full intended answer in your next final reply, not just the status.”
* A successful final reply from an Unreported agent is not challenged by the
  work-status guard.
* Status watch notices carry agent, status, and task attributes.

## Efficient live plan

Use several short-lived delegates when possible so event streams and status
state do not contaminate one another. Tell delegates not to change the
repository and not to comply with a status reminder that would invalidate the
probe.

### Transitions and validation

Use a nonce-tagged title and record exact results for:

1. `working`, a second `working` title, `waiting`, recovery to `working`,
   `blocked`, another recovery to `working`, and `done`; verify watched
   projections preserve both paused phases exactly;
2. invalid state and omitted title, which remain visible prose;
3. empty, whitespace-only, and surrounding-whitespace titles; verify that
   a watcher or `self_info` reports the trimmed canonical title;
4. LF, CR, tab, another ASCII control, U+2028, and U+2029 in a title;
5. titles of exactly 160 and 161 UTF-8 bytes after trimming;
6. a multibyte boundary case to confirm that the limit counts UTF-8 bytes, not
   characters.

Use a watcher or `self_info` to verify the current phase and title after each
report. Verify that the model tool list omits `status` and `request_attention`
even when enabled. Where the probe supports agent-owned direct calls, verify
that enabled `status` accepts `state` and `description`, and that opt-in
`request_attention` accepts `reason` and leaves work status unchanged.

Verify that invalid trailers remain prose and leave status unchanged. For a
rejected direct `status` call, verify that the diagnostic does not present the
rejected state or description as current status and omits `ToolError.details`.

### Working persistence across routine rounds

Include a Working trailer alongside the first tool call. Run at least five
ordinary tool rounds without genuine activating input, using quick read-only
calls. Record each acknowledgement directive and status report. No routine
round should request or cause another Working acknowledgement.

Report `done`, settle two qualifying rounds, and finish the outer turn. In a
fresh outer turn, leave the agent non-working and settle three qualifying tool
rounds. Expect the advisory after the third round settles, not after the first
or second. Put several parallel shell calls in one of the rounds to check that
they count once. Interleave rounds containing only excluded calls to check that
they do not advance the count: harness tools such as `self_info`, `skill`, and
`wait`, and extension tools registered as `timer` or `papercut`, even with a
configured prefix. Provider-native calls outside harness tool routing also do
not count. Use shell or another qualifying routed extension for the counted
rounds.

Leave the advisory unanswered. Settle another qualifying round in the same
outer turn, then settle three in a fresh outer turn without reporting status.
Expect no further advisory. After the harness accepts a status report, check
that a fresh outer turn can advise again on its third qualifying round while
the agent is non-working.

### Watched progress isolation

Start one auto-watched child and instruct it to emit three nonce-tagged Working
titles separated by harmless tool rounds, then Done and one final response.
Correlate each received event with its nonce and classify it as:

* watched status/progress;
* watched final response;
* direct message;
* status acknowledgement directive.

Do not infer causality merely because two events are adjacent. Strong evidence
is an acknowledgement directive source-linked to the watched event in a trace,
or a controlled comparison where the directive appears only after that event.
Verify that all progress arrives without watcher status steering, while the
final response remains a distinct activating input. Require agent, status, and task attributes for initial reports and title updates; do not expect obsolete `Watched agent ...` prose.

### Genuine activation paths

Probe each path independently with a nonce. Begin with the receiving agent
settled in `done` and no outstanding tools or watched events. For each path,
require either an activation-source trace naming that input or exactly one
provider turn that emits the expected nonce-bearing acknowledgement/status
effect. Observe at least two further bounded turns or events and require zero
duplicate activations.

1. Send a direct parent-to-child agent message that requests one exact
   nonce-bearing acknowledgement.
2. Have one watched child produce a nonce-bearing final response separately
   from its progress; require the watcher’s resulting provider turn to
   acknowledge that nonce once.
3. Ask the external user or controlling session to send a nonce-bearing prompt
   that requests one exact acknowledgement. If no external sender is available,
   mark this path unavailable rather than simulating or inferring it.

Receipt proves delivery, not necessarily activation classification. Prefer
event traces that name the activation source. Record duplicate deliveries,
repeated acknowledgement directives, provider retries, and extra turns.

## Current quirks to check, not product contracts

These observations can regress or disappear; verify them rather than assuming
them:

* After a delegate reports Done, watch for repeated directives to return to
  Working after parent/delegate messages or lifecycle events. Bound the
  observation window and report the exact sequence for any repeats.

## Report

Provide a compact causal transcript with exact nonces and tool/error wording.
Separate:

* passed durable expectations;
* failures with the strongest available causal evidence;
* inconclusive or unavailable activation paths;
* current quirks, confusing wording, duplicate prompts or notifications, and
  wasted calls/turns.
