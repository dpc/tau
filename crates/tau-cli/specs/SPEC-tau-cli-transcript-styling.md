# SPEC-tau-cli-transcript-styling: Transcript styling

## Record justification

This contract spans CLI configuration, Markdown parsing, theme resolution, and terminal layout/emission, so no single local artifact can own it coherently.

Tau applies Markdown-lite formatting in the terminal UI only. The harness,
protocol events, durable agent logs, prompt previews, model context, and other
clients continue to see the original plain text.

The formatter recognizes headings, unordered and ordered list markers,
`**strong**`, `*emphasis*` / `_emphasis_`, combined
`***strong emphasis***`, `~~strikethrough~~`, basic backslash escapes, and
leading-pipe tables. Triple-asterisk runs compose strong and emphasis styles,
while strikethrough uses its own semantic style; this does not introduce a
general CommonMark parser. Most constructs are style-only and preserve exact
source characters rather than stripping delimiters or rewriting list/header
prefixes. Tables are the exception:
the UI may add bounded display-only padding and wrap individual cells, including
headers, to fit the containing pane's content width. Visible wrapped rows need
not remain pasteable Markdown; raw-source copy/export paths retain the original
source. Inline backticks, fenced code
blocks, and indented code-like lines get code styling and suppress nested
Markdown-lite styling; escaped marker sequences get escape styling. This keeps
live terminal wrapping, scrollback, and copy/paste behavior stable outside
intentional table layout.

Table bounds and alignment use terminal display columns, counting the visible
link label with OSC 8 enabled and the label plus target otherwise. Tau keeps
intrinsic column widths when the table fits. When space is tight, it tries to
give more room to columns whose cells wrap into more lines or split more words.
The delimiter row sets alignment for header and body cells: left (`---`/`:---`),
right (`---:`), or center (`:---:`). For centered cells with an odd amount of spare
space, Tau puts less padding on the left. Tau keeps delimiter colons and wraps
at word or grapheme boundaries without cutting non-whitespace cell content or
losing styles or structured links. It replaces whitespace used as a wrap
separator with a line break and leaves other interior whitespace visible.
Source and generated output bounds do not depend on pane width. Tau falls back
to unpadded source if the minimum grid cannot fit or the projection exceeds
those bounds. On resize, Tau lays out tables from semantic cells or regenerates
the tables from source rather than wrapping old padded rows.

Inline links (`[label](target)`), HTTP(S) autolinks (`<url>`), and recognized
bare HTTP(S) URLs are the other intentional text transformation. With
`osc8_links: true`, inline links display only their clickable label to conserve
terminal space; autolinks and bare URLs display the clickable URL. Their visible
text uses the `markdown.link` theme style, which built-in themes make bold and
red, and carries structured OSC 8 metadata through layout and wrapping.
`cli.yaml` enables this behavior by default. Setting `osc8_links: false` removes
OSC 8 metadata and renders inline links as `label (target)`, allowing terminal
URL detection to remain useful; autolinks and bare URLs continue to display the
URL once. Link targets and labels remain subject to the terminal renderer
control-character sanitization boundary.

Bare URLs, autolinks, and explicit links nested inside supported strong,
emphasis, combined strong-emphasis, or strikethrough delimiters, or appearing
in headings, retain both
their hyperlink metadata and the surrounding semantic style. Delimiters remain
visible under the same copy/paste-preserving rule. Inline code and escaped text
inside those styles continue to suppress link recognition and retain their
independent code and escape styling. Headings recognize the same inline syntax
as prose; explicit inline styles take precedence over the heading style.

Headings and list markers are structural emphasis: built-in themes make them
bold without assigning a foreground, so they retain the surrounding user,
assistant, or thinking foreground (and background). Strong and emphasis likewise
compose attributes onto that surrounding style. Code, escapes, and
strikethrough remain independent semantic styles and may intentionally use
distinct colors.

Live response and thinking styling updates incrementally as complete lines
arrive and preserves parser context across chunks. An incomplete streamed line
remains base-styled until a newline or final rendering supplies a complete parse.
Tau parses the complete string for final and static blocks. When publishing a
finalized assistant block, Tau retains its source, theme, and OSC 8 settings
and waits to parse the source until terminal layout needs the block’s rows.

Formatting is scoped to submitted and queued user prompts, assistant response
text, reasoning/thinking text, and agent-to-agent prose message bodies (including
watched prompts and responses). Message headers retain literal metadata and
identity styling; only their bodies enter the Markdown renderer. Tool calls,
tool payloads/results, shell output, structured watch records, status/progress
lines, external message facts and source-aware prompts, and internal
notices/diagnostics stay on their existing renderers.

Submitted human prompts use `submitted_prompt_symbol` (default `⬤`).
Queued prompts and the live prompt in ordinary editing or Helix Insert use
`prompt_symbol` (default `○`). The live prompt in Helix Normal uses
`normal_prompt_symbol` (default `◌`), and the live prompt in Helix Select uses
`select_prompt_symbol` (default `◍`). Both settings apply only to the live
prompt.
Rendering and cursor layout use the same mode-specific marker and its display
width. Agent responses use `streaming_response_symbol` (default `◇`) while
streaming and `response_symbol` (default `◆`) when complete. Prefix each
visible thinking block once with `thinking_symbol` (default `◈`) in both
live streaming and history.

Built-in themes use normal weight for submitted user prompt text so Markdown
strong text remains distinguishable. The submitted prompt marker retains its own
style.
The default dark theme's named `white` foreground renders submitted user prompt
text with ANSI palette index 15 (bright white), not ordinary-white index 7 or
bold promotion. Custom themes retain control of the `user.prompt` style,
including any explicit foreground override.

Category markers prefix transcript rows without changing their content.
Agent-to-agent and external messages use `message_symbol` (default `■`),
harness-authored structured status updates use `status_update_symbol`
(default `▤`), and harness or local UI notices use `notice_symbol` (default
`□`). The same configured markers apply to live delivery, restored history,
and retained hidden transcripts. The notice marker means textual Tau/UI
output; it does not encode visibility, severity, or whether the text also
enters model context.

Session/UI directory announcements and agent-context initialization are
structured status updates. Extension lifecycle rows, disconnects, and
command/completion feedback are notices. Tool rendering and provider content
retain their own semantic renderers and do not acquire these markers.

The source-aware projection uses the message marker for extension and
delegated-task prompts and the notice marker for visible harness-internal
prompts.
A queued human prompt uses the submitted-prompt marker when accepted. An
inference start alone leaves queued rows pending. A human steer promotes
the earliest visible row with matching text or an authenticated skill
expansion, even when a different prompt is ahead of it. Extension steers
cannot claim a queued human row.

Queued prompt presentation occupies at most two display rows when its ordinary
layout would exceed that bound. The first row keeps the beginning of the first
source line and ends with an omission marker; the second row starts with an
omission marker, keeps the end of the last source line, and ends with the queued
label. Narrow layouts compact those adornments rather than exceeding the current
terminal width. This abbreviation is presentation-only: dispatch, steering, and
recall retain the complete authoritative prompt text.

For bounded render work, prompts larger than the renderer's fixed source-window
limit use the abbreviated presentation without first laying out the complete
prompt.

Provider response stats are a standalone live-indicator status line. The CLI may
remember the latest `provider.response_updated.response_stats` sample for an
in-flight prompt only to repaint the transient ellipsis block, and derives
bytes/rate from the event's `current` and `previous` samples. The CLI renders a
generic `(elapsed, total bytes, Δinterval rate, average rate)` suffix only on
that transient indicator, not on visible assistant text, and must not copy stats
text into editor current-response state, prompt-stdin capture, durable
transcripts, or final response rendering. The live throughput suffix is a pure
render of the latest provider stats sample; the CLI must not interpolate elapsed
time or recompute `Δ` on redraw/timer ticks.

When stats carry first-semantic-output timing, the indicator inserts `first
output <duration>` after elapsed time. It renders milliseconds below five
seconds, whole seconds below five minutes, and whole minutes thereafter.
Absence renders no placeholder. The value has the same in-flight lifetime and
prompt/agent isolation as the surrounding indicator.
