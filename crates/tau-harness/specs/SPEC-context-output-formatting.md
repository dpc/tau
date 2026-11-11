# SPEC-context-output-formatting: Context output formatting

## Record justification

These conventions span tool outputs and harness-injected context across producers, prompt assembly, and provider delivery, so no single implementation artifact owns them.

## Purpose

This record describes conventions for tool outputs and data the harness injects into an agent's context.

## Information and concision

Our goal is to provide all useful information clearly and precisely while keeping output concise and minimal.

Common anti-patterns include:

- Redundancy.
- Needless prose.
- Repeating data the agent already supplied as tool-call arguments.
- Restating information already implied by the tool or context.
- Success confirmations or separate notices that add no information.

An empty result is appropriate when there is nothing useful to report.

Use the shortest practical unambiguous identifiers in model-visible tool inputs
and outputs. Size them for their actual scope and lifetime, not an assumed need
for long hashes.

## Envelopes

Nearly every piece of data injected into an agent's context as a user prompt is wrapped in an XML-lite envelope to distinguish elements clearly and avoid confusion.

Envelope tags should have meaningful names. Optional attributes should carry information that is not already present in tool-output headers.

Injected notices and messages are not tool outputs. Their metadata, such as sender, agent, or task, belongs in envelope attributes rather than header-formatted body text.

### Producer content and registered envelopes

Message and notice producers supply separate semantic content values rather than
preformatted wrappers. Shared serializers own attribute escaping, deterministic
ordering and exact closing-delimiter escaping. Authenticated source frames stay
outside producer content; descriptive participant metadata and notice roles do
not grant routing, reply, review or instruction authority.

Nonstandard fields use explicit `custom_attribute` construction and render with
ordinary unprefixed names. They cannot replace standard or provenance fields, even
when those fields are absent. `NoticeRole` is an open descriptive string, not a
UI severity or an authority selector. Unknown roles survive
transport and replay. Attachment scopes and first-nonempty-notice suppression
remain delivery-owned.

Plain message framing remains unchanged where no attachment requires a nested
message. Rich content uses a nested message inside the existing authenticated
outer family. Message content and attached notice metadata remain intact through
review, authorization, persistence and prompt reconstruction; delivery byte
budgets count their complete content rather than only body text.

## Tool outputs

Producers use `ToolOutput` to declare ordered headers, body text and independent
machine data. Header placement does not depend on a value containing newlines or
on a tool-specific map key. Typed standard setters and `custom_header` share the
canonical `ToolResponse` escaping and framing boundary. Replacing a header keeps
its position; replacing the body or data does not change the other fields.

Process and output-retention helpers replace their own semantic blocks. The
canonical projection emits standard headers once and preserves the facts
separately from tool-specific data. Conflicting custom headers fail validation.
Process observations do not classify the tool invocation or acquire terminal-source
authority: a nonzero command exit can be a successful tool invocation. Images
remain in the existing typed provider-content carrier.

Existing terminal events carry the explicit record as CBOR; the content does not
introduce another terminal event. The legacy presentation-map decoder exists only
for historical records and extensions awaiting migration. New in-tree presentation
producers must not depend on it. Arbitrary tool-specific data can still use generic
CBOR rendering when it is not an explicit presentation record.

Whenever possible, tool outputs are delivered inline as tool-result prompt elements. In other circumstances, such as deferred delivery after backgrounding or partial streamed updates, they are delivered inside envelopes.

Whether standalone or enveloped, tool outputs typically use `headers + single empty line + payload`. Both headers and payload may be empty or absent. The separating empty line is present only when both are present.

### Header formatting

Each header uses a `key: value` line. Header names should be clear and minimal.

Tool-output status belongs in the headers, not duplicated in envelope attributes. A `format` header can concisely describe the payload's layout.

Structured artifact tool-output fields and headers use bare artifact keys.
Markdown/context prose uses `<tau-artifact:…>` autolinks; plain-text UI locators
may use `tau-artifact:…` without brackets.

### Errors

The `error` header contains a short error identifier rather than a prose explanation. Useful details, such as a conflicting path, belong in separate headers without repeating information already supplied by the agent.

Explanations and recovery guidance belong in the payload. Concise prose that helps the agent understand and correct a mistake is useful, not needless.
