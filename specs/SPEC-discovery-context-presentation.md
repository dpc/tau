# SPEC-discovery-context-presentation: Discovery context presentation

## Record justification

Discovery presentation spans extension scanning, harness delivery, context history, and shared envelope rendering, so no single implementation artifact owns the complete contract.

## Purpose

Discovery gives the agent applicable AGENTS.md instructions and available skill descriptions without repeating information already delivered to the same agent. Its presentation follows [SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md).

## Delivery

Startup and workdir changes use the same compact presentation. Agent loads and workdir changes scan eagerly; ordinary inference reconciles both scopes when due. Model-context delivery is lazy and passive: it accompanies an already-authorized inference rather than starting a turn. Initial discovery accompanies the first inference as separate classified context, not text inserted into the user's prompt or global instruction prefix.

The harness omits unchanged items, including when the agent returns to a
directory with the same guidance still available. Skill advertisements are
deduplicated across previous deliveries; instructions must remain available in
the current context.

No new or changed items means no injection. Removal alone does not produce a notice.

Discovery readiness and delivery-history handling follow [SPEC-session-discovery-declarations-and-readiness](SPEC-session-discovery-declarations-and-readiness.md).

## AGENTS.md instructions

Each instruction file has its own `<agents_md>` envelope. Ordinary files use
`path`; directory-scoped user instructions use `applies_to`, including in
replay and recall. Each occurrence retains its path or target directory after
workdir changes.

Initial delivery includes the full instruction body. A changed file carries
`updated="true"` and either the complete replacement or a complete unified diff
marked `format="diff"` when the diff envelope is strictly shorter. A diff
requires the exact previous body to be reconstructible from surviving original
deliveries with the same authority and target directory. A directory-only
envelope can carry a diff only when its target identifies one document.

When the current body no longer survives, such as after compaction, the next
ordinary inference at a writable checkpoint receives the full applicable text.
A compaction narrative does not stand in for an original instruction delivery.

## Skills

Skill advertisements share one `<skills>` envelope per authority group in a
delivery. Each entry uses the form ``* `skill-name` - description``. Changed entries use a separate `<skills updated="true">` envelope containing names only. Changes to the selected bounded skill body count even when the advertised description is unchanged.

Loaders retain actual user versus other scope before resolving candidates.
User-scoped files and skills are User; other scopes are ToolData. Actual
embedded self-knowledge is System, regardless of name collisions. Explicit
user skill loading applies the same source classification to the body and
keeps the user's arguments separate as User. Ordinary skill tool results remain
tool results.

Discovery advertises skills; it does not load their full bodies.

## Information and concision

The envelopes carry the instructions or skill entries directly. There is no extra discovery wrapper, repeated catalog, scope summary, visible version or hash, or bookkeeping prose.
