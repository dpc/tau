# SPEC-tau-cli-notice-filtering: Notice filtering

## Record justification

Notice purpose and filtering span protocol payloads, harness producers and
routing, typed CLI event projections, retained transcript state, and persisted UI
settings, so no one local artifact can own the complete contract.

Harness/UI notices carry a presentation purpose orthogonal to severity and
provenance. `response` is exact feedback for an explicit action by the receiving
UI, `alert` is an unsolicited condition the user must see or may need to act on,
and `diagnostic` is ambient lifecycle, developer detail, or a human projection of
model control. UI policy must use this purpose rather than parsing notice text or
inferring meaning from its carrier or `kind`.

Compact transcript mode shows responses and alerts and hides diagnostics, with
one startup exception: UI and session directory notices, configuration-profile
notices, extension starting and ready rows, full per-agent context initialization
summaries, and extension-context readiness remain visible in both modes,
regardless of the notice level. They retain their original transcript positions
when switching agents. The initialization header identifies the initiating agent when the
authenticated `AgentStarted.creator` supplies one; it does not extract identity
from task or bootstrap text.
Extension exits and generic ongoing diagnostic notices keep ordinary filtering.
Verbose mode always shows responses and alerts, while `:set notice-level
<level>` and persisted `cli.json` `notice_level` filter diagnostics. Critical
notices remain defensively visible in either mode regardless of purpose.
Changing modes or diagnostic settings reprojects retained blocks at their
original transcript positions.

Accepted delegated tasks retain a starting-prompt message. Compact mode shows
its header; verbose mode shows the parent's custom task payload. The UI removes
typed authenticated bootstrap spans from that payload in both modes. This
presentation does not depend on `show-internal-prompts`.

Model-facing status reminders, context-size advisories, timer wakeups, and other
internal-prompt projections are diagnostics. Compact mode dominates
`show-internal-prompts`, so enabling that subfilter cannot reveal them until the
UI returns to verbose mode. These presentation projections do not affect prompt
facts, model context, harness emission, protocol delivery, or journals.

Requester-directed responses are live-only and delivered only to the initiating
UI. Configured extensions cannot assign notice purpose: routine extension notice
requests always become diagnostics, while the harness owns alert paths such as
extension configuration errors.

Manual-compaction acceptance renders a transient `(queued)` marker, not a
notice or correlation identifier. Start, pre-start failure, or satisfaction by
automatic compaction removes that marker in the owning target transcript,
including hidden-agent and attach reconstruction. Pre-start and transaction
failures retain error presentation.

The CLI renders a warning alert for actual capacity-driven compaction retreat,
even in compact mode. It uses durable successor identity to group repeated
retreats into one concise warning per chain. Cold attach reconstructs the same
warning without provider error prose.
