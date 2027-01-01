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

If completion tells the caller everything they need to know, omit the success
payload. A traditional call still produces a terminal result with empty
output. In code mode, return `None` in Python or `null` in Scheme and omit the
return annotation from the catalog.

Keep meaningful results, errors, and operator-facing feedback unchanged.
`papercut` has a separate best-effort contract: it returns no payload even if
recording fails. The caller does not check delivery or retry. Operator
diagnostics remain separate.

Use the shortest practical unambiguous identifiers in model-visible tool inputs
and outputs. Size them for their actual scope and lifetime, not an assumed need
for long hashes.

## Envelopes

Injected context retains its registered XML-lite envelope independently of its
semantic authority or provider wire role. Ordinary typed tool results remain
self-identifying and do not need an additional envelope.

Envelope tags should have meaningful names. Optional attributes should carry information that is not already present in tool-output headers.

Registered injected envelopes carry `time="YYYY-MM-DDTHH:MM:SSZ"` when their
admission clock is known and representable. The shared serializer uses RFC 3339
in UTC and truncates fractional seconds. This is Tau's event or receipt time:
it marks admission of the represented context occurrence, not the payload's
claimed origin, provider dispatch, deferred placement or replay. Separately
rendered typed message, notice and quote frames share their owning delivery's
clock. Already serialized nested payload content remains unchanged. Producers
cannot override `time` through custom attributes.

Transcript projections use the original journal clock for queued input,
discovery receipts, passive extension output and non-native tool-output envelopes.
Passive operation identity uses the original content bytes. Recall uses its
accepted replacement boundary's clock. Summary requests retain the original
standalone transaction clock across continuations; each continuation uses its own
transaction clock. The local-summary continuation steer retains its legacy
clock-only format on the extension wire; the provider renders RFC 3339 for the
model after validating the wire steer. Unknown historical clocks, including
zero, omit the attribute.
Immutable provider-native replay bytes, stored legacy previews, payload-local
markup and ordinary typed tool results are not retimestamped or given new wrappers.

Injected notices and messages are not tool outputs. Their metadata, such as sender, agent, or task, belongs in envelope attributes rather than header-formatted body text.

### Producer content and registered envelopes

Message and notice producers supply separate semantic content values rather than
preformatted wrappers. Shared serializers own attribute escaping, deterministic
ordering and exact closing-delimiter escaping. Authenticated source frames stay
outside producer content; descriptive participant metadata and notice roles do
not grant routing, reply, review or instruction authority.

Registered envelope serializers put the opening and closing tags on their own
lines. They write one LF after the opening tag and preserve the escaped payload
without trimming or indenting it. They add an LF before the closing tag only if
the payload does not end in LF. Metadata-only frames remain self-closing.
Output byte budgets include the framing bytes. The rendered form is neither a
reversible encoding of the payload nor a basis for payload identity. Historical
stored frames and provider-native replay bytes retain their original layout.
Exact-close escaping and authenticated provenance remain necessary for security.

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

### Semantic authority and provider lowering

Typed producers classify content as System, User, or ToolData before framing.
`ContextRole` retains that classification in canonical messages; native
`ToolResultItem` content is ToolData with a real call linkage. Presentation
families, descriptive `NoticeRole`, names, paths, body text, and custom attributes
never select authority.

Interactive UI and CLI messages and initial delegated tasks are User.
Harness bootstrap rules, operational notices, configured reminders, and
compaction/continuation instructions are System. Ordinary peer messages,
observed activity, external messages, extension data and deferred tool output
are ToolData. User-scoped discovery is User, other file scopes are ToolData,
and actual embedded self-knowledge is System. Generated summaries remain
ToolData; preserved source items retain their original roles.

Mixed projections split at authority boundaries while keeping attachment
ordering and first-nonempty notice suppression. Roles and typed span authority
survive durable delivery, review, replay and compaction. Discovery versions
include authority, so an authority change cannot reuse an old content-only receipt.

Providers lower chronological System content to their supported instruction
role without moving it into the permanent prompt prefix. Unsupported standalone
ToolData uses an enveloped user carrier, never a fabricated tool call. A
single-initial-system-only backend also uses a chronological user fallback for
later instructions. Wire fallback does not rewrite canonical authority.

The complete family inventory and extension migration surface are documented in
[`docs/context-authority.md`](../../../docs/context-authority.md).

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

Structured blob tool-output fields and headers use bare blob keys.
Markdown/context prose uses `<tau-blob:…>` autolinks; plain-text UI locators
may use `tau-blob:…` without brackets.

### Shell commands

For an ordinary process exit, display `exit: N`, including
`exit: 0`. Keep the structured process facts separate. Direct and nested
shell output share a line format: render lines in observed order without stream
labels, leave ordinary lines bare, and append square-bracket flags for
exceptions. Literal text can look like a flag; use structured fields rather
than parsing the display.

Python results retain separate stdout and stderr. If the ordered body omits
output or Python edits the captured text, show the current streams and mark
the grouping when both streams contain data.

In Python, `print` formats a tagged shell result written to the host output
streams with its VM-local call ID, public tool name and command before the
status headers. Shorten commands over 32 characters in the middle. A nonempty
list of tagged result dictionaries uses the same format for each entry, in
list order, with a blank line between entries. Mixed and ordinary lists keep
their Python representation. `print` returns `None`. The `call-trace:` footer
follows printed output after a blank line and uses the same IDs as `recall(id)`.

### Errors

The `error` header contains a short error identifier rather than a prose explanation. Useful details, such as a conflicting path, belong in separate headers without repeating information already supplied by the agent.

Explanations and recovery guidance belong in the payload. Concise prose that helps the agent understand and correct a mistake is useful, not needless.
