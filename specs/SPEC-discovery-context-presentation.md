# SPEC-discovery-context-presentation: Discovery context presentation

## Record justification

Discovery presentation spans extension scanning, harness delivery, context history, and shared envelope rendering, so no single implementation artifact owns the complete contract.

## Purpose

Discovery gives the agent applicable AGENTS.md instructions and available skill descriptions without repeating information already delivered to the same agent. Its presentation follows [SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md).

## Delivery

Startup and workdir changes use the same compact presentation. Agent loads and workdir changes scan eagerly; ordinary inference reconciles both scopes when due. Model-context delivery is lazy and passive: it accompanies an already-authorized inference rather than starting a turn. Initial discovery accompanies the first inference as separate classified context, not text inserted into the user's prompt or global instruction prefix.

The harness checks items the agent has already received at startup or during
any previous workdir discovery. It omits unchanged items, including when the
agent returns to a directory. For items other than directory-scoped user
instructions, the harness signals a change in content or authority with a
short update marker instead of repeating the content.

No new or changed items means no injection. Removal alone does not produce a notice.

Discovery readiness and delivery-history handling follow [SPEC-session-discovery-declarations-and-readiness](SPEC-session-discovery-declarations-and-readiness.md).

## AGENTS.md instructions

Each ordinary file has its own `<agents_md path="…">` envelope containing its full applicable instruction text. A changed, previously delivered file uses an empty envelope with `updated="true"`. The `skill` tool accepts `agents_md_path` to retrieve only the exact currently eligible instruction body.

The harness presents directory-scoped user instructions with `applies_to` in
place of `path`, including in replay and recall. It includes the full
replacement body in updates because the model has no advertised file selector.
Each instruction retains its target directory in the transcript after the agent
changes workdirs.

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
