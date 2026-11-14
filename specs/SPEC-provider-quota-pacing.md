# SPEC-provider-quota-pacing: Provider quota pacing

## Record justification

Quota behavior spans provider acquisition and reconciliation, protocol DTOs,
harness-owned current-state validation and replay, and CLI presentation, so no
one area can coherently own the complete contract.

Provider quota is ephemeral bounded current state, not per-response token usage,
retry policy, credits, spend control, or transcript state. Provider adapters
normalize upstream quota; the built-in provider reconciles full and sparse
updates; the harness validates source, bounds, epoch, and sequence before
exposing a full snapshot; the CLI computes generic pacing and presentation.
Protocol records contain no credential, account ID, provider display prose,
plan, balance, or raw response.

The governing choice is
[GATE-provider-quota-pacing](GATE-provider-quota-pacing.md).

## Acquisition and ownership

ChatGPT acquires a full account snapshot from authenticated `/wham/usage` and
reconciles sparse in-band WebSocket `codex.rate_limits` events. The provider
adapter owns upstream parsing and normalization. The built-in provider extension owns credentials, profile epochs,
full-fetch coalescing, and sparse/full merging. It submits explicitly transient
`provider.quota_replace_reported`, `provider.quota_patch_reported`, and
`provider.quota_clear_reported` events through ordinary generic `Emit`
interception, commit, and broadcast. A committed report is the provider's
observation, not accepted current state.

Only the post-commit harness consumer verifies that the captured configured
Provider generation is still current, the sending connection owns the named
provider and routes, the payload is bounded, and the epoch/sequence transition
is valid. Accepted reports update the ephemeral cache and produce a separate
protected harness-sourced `harness.provider_quota_changed` full snapshot.
Unowned, invalid, dropped, or stale-generation reports produce no state change
or canonical snapshot. Session lifecycle does not stale a still-current
process-global provider connection: a deferred report commits and may update
current state after exact connection/instance revalidation. Reports and canonical
snapshots stay out of semantic journals and cold replay; runtime debug records retain committed events. Late
subscribers receive only harness-sourced canonical current state, including an
empty capability snapshot after clear or route loss. This flow implements
[SPEC-peer-event-publication](SPEC-peer-event-publication.md).

Accepted, merged, nonempty observations may supply separate best-effort local
startup alias hints. These hints carry no route applicability, epoch, sequence,
or live authority. They never hydrate the ephemeral quota cache, reach UI pacing,
or enter semantic journals. The advisory selection policy is documented in
[provider configuration](../docs/providers.md); it does not relax the evidence
requirements below.

## Applicability

A colored claim requires a fresh explicit `ModelId` to quota-pool binding from
an in-band route observation. A full account snapshot, a display name, or the
presence of only one pool is never applicability evidence. In the official
WebSocket contract, a valid `codex.rate_limits` turn event with neither
`metered_limit_name` nor `limit_name` authoritatively denotes the default
`codex` pool; this exact-turn signal is distinct from inferring applicability
from account pool presence. JSON null is absence; every present non-null pool
field must be a valid normalized id even when a higher-precedence field is also
present. One explicit pool observation replaces that model's former binding;
an explicitly reported set means all listed pools apply.

Every bound pool must be present. Only windows within five percent of 604,800
seconds participate. When several applicable weekly constraints exist, the
worst state wins and far-under is possible only when all are far-under. Missing,
stale, or timing-untrusted members make pacing unknown. Once the selected
model's provider has published quota current state, an absent binding or bound
weekly window likewise prevents colored pacing.
Providers with no quota current-state capability do not gain a quota chip.
Once observed, provider quota capability lasts for the running harness.
Clearing an account snapshot removes its windows and bindings but retains and
replays an empty capability snapshot, so live and late-selected clients both
show neutral unknown rather than disagreeing about applicability.

## Pacing

For used fraction `u`, duration `D`, and trustworthy remaining seconds `q`,
elapsed fraction is `e = clamp(1 - q/D, 0, 1)` and deviation is `d = u-e`.

- danger: `u >= 90%` or `d >= +25` percentage points;
- over: `d >= +10` points;
- far under: `e >= 10%` and `d <= -15` points;
- otherwise aligned.

Worsening transitions occur immediately. Exit hysteresis is three percentage
points: far-under exits at `-12`, over exits at `+7`, and danger remains while
either `d > +22` or `u >= 87%`. A verified new reset cycle clears hysteresis.

Relative server remaining time is preferred. Absolute reset time requires a
fresh server-offset calibration; absolute/relative disagreement beyond five
minutes is untrusted. Usage, timing, and applicability are colored only through
15 minutes. After that, pacing is neutral, including after hard staleness.
At or past reset, Tau shows neutral pacing and requests reconciliation; it never
fabricates a local zero-use rollover.

## Presentation

The two-cell quota widget fills from left to right. Exact zero uses `▁▁`;
positive remaining quota rounds upward into sixteen equal 6.25-percentage-point
bins, from `▏ ` to `██`. The right cell remains blank through 50% (`█ `);
50.01% uses `█▏`. For multiple applicable weekly constraints, use the smallest
remaining quota to determine the fill. By default, color shows pacing: green for
far under, blue for aligned, yellow for over, and red for danger.
The `status.quota` theme style provides a contrasting background across the whole
widget, including unfilled cells. Existing `status.quota.under`, `.aligned`,
`.over`, `.danger`, and `.unknown` styles control the status foregrounds.
When fresh pacing is unavailable, the widget retains its last validated fill in
the neutral unknown style for up to twelve hours from the oldest supporting
usage or applicability observation. Missing replacements and failed refreshes
do not erase it or renew its age. A newer validated display replaces it; a
provider profile epoch change discards it. Retention is keyed by exact provider,
model, and provider profile epoch and is display-only: it never supplies
current-state, timing, pacing, or enforcement authority. Without such retained evidence, the widget shows `?`.
Without color, fill shows last-known remaining quota but does not convey schedule
position or freshness.
The status bar drops this optional glyph before essential identity on
narrow displays; its status priority is `50`, below identity, context, activity,
description, and watcher elements and above optional debug elements. No playful
or “tokenmaxxing” copy is part of this design.
