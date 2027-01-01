---
name: tau-tool-verification
description: >
  Verify Tau tools: read, edit, shell/exec_command, outputs, metadata, truncation, UTF-8, diffs, timeouts, and skill/tool conformance.
advertise: true
---

# Tau Tool Verification

Use when asked to verify Tau tool behavior or Tau tool-verification skills.

Tau exposes different tool sets depending on configuration, provider/model
capabilities, and extension setup. Common sets include:

* ext-shell's `read`, `blob_export`, `blob_import`, `write`, `edit`, and `bash` tools, plus related
  tools such as `dir_lock`, and std-utils' blob-backed `view_image`;
  `view_image` appears only on explicitly
  image-capable provider routes;
* provider/native tools such as `apply_patch` and `exec_command`.

* Optional `socket_expose`, `socket_forward`, and `socket_close`: use only
  explicitly authorized test fixtures. Verify rejection of a valid
  loopback target absent from the literal allowlist. Check one dial per local
  client, binary half-close, owner-only close, and path removal after unload.
  Keep live bearer values out of reports. The two-root loopback
  regression is `shared_socket_shell_two_roots`.

If not explicitly stated, start from the tools that are actually exposed in the
current session. On generic routes, expect only `bash` for file and command
work by default in both traditional and code modes, plus configured locking.
Test Bash array syntax and verify that denying internal `shell` removes
public `bash`. Selecting `replace` keeps the broader set of tools, including
`write`, subject to role grants. For ordinary models, `edit` uses the exact-text
internal `replace` implementation; its provider definition, model calls, and
canonical results remain `edit`, while ext-shell started/result lifecycle
events use `replace`. The `shell:tool-style:edit` selector instead exposes the
legacy line-coordinate implementation as `edit`; ChatGPT/Codex uses
`apply_patch`. For provider/native sessions, map the same checks to
`exec_command` and `apply_patch` where possible, and explicitly report any
tool-specific checks that cannot be run because the corresponding tool is not
available.
Check example names and arguments against the registered tool schema; a shared execution grant/tag doesn’t imply a shared argument name.
In the rendered Python catalog, verify that line-style `read` separates inclusive
`ranges` from the top-level slice. Check that exact-text `edit` asks for a
unique `oldText` from the original file without read decorations, and that
line-coordinate `edit` explains half-open ranges and undecorated `context_line`.

For standalone Codex search, check that the catalog advertises the 4096 UTF-8
byte limit and query-only domain restrictions. Use a mock transport to verify
that overlong and blank text get field-specific diagnostics before dispatch.
Run the offline rendered catalog regression with
`cargo nextest run -p dpc-tau --test dev_previews -E 'test(=print_prompt_renders_python_tool_contracts)'`.

When `blob_export` and `blob_import` are exposed, verify a small original round trip:
export a local regular file and confirm only `kind` and `blob` output headers,
using a bare 24-digit lowercase hex key rather than a URI or Markdown autolink,
with no trailing blank line. Import the returned blob using each accepted
spelling: bare 24-digit lowercase hex key (preferred), plain `tau-blob:KEY`,
and Markdown `<tau-blob:KEY>`. Confirm the `kind`, `path`, `size`, and
recorded `mime_type` headers,
compare bytes, and confirm a named mode-0600 file inside a fresh mode-0700
private parent.
Verify explicit MIME overrides inference and survives import. Changing a name or
MIME changes identity; repeating the same tuple does not. Legacy missing metadata
uses a generic private filename and omits MIME. Unsafe names never escape staging.
Require exactly 24 lowercase hex digits without an algorithm label in exported
references. Verify import and view_image reject old algorithm-labelled full-digest
references, full64hex, uppercase, whitespace, suffix paths/queries/fragments,
and arbitrary shorter prefixes. Check that schemas admit all three forms and
that `BlobReference` deserialization normalizes them to the same identity.
Check that it serializes a bare key. Strict `BlobKey` identity field serde
must reject URI/autolink spellings. Import accepts only the key argument.
Export a small nested directory with an empty directory and binary member, then
import using only its reference. Check `kind: directory`, the fixed directory
MIME, exact member bytes and private non-executable permissions. Check that
directory symlinks are rejected and malformed directory archives fail closed.
Cancel a directory `blob_export` while it is packing and check for exactly one
cancelled terminal, not `blob-transfer-failed` or a blob reference.
Verify that standard zstd/tar tools decode the stored bytes without a custom header.
Exporting the same tar.zst bytes as a regular file must import as a file, while
immutable `application/vnd.tau.directory` metadata selects validated directory
extraction. Clipboard directory files use `<basename>.tar.zst` without changing
stored bytes or metadata; explicit safe names win. Stored and expanded
limits each default to 32 MiB; inspect the effective configuration before testing bounds.
Use nondefault limits to verify size errors report the failing budget
(\`stored\`, \`expanded\`, or decoded tar \`stream\`) and \`limit_bytes\`.
Check \`observed_bytes\` for an exact size and \`observed_at_least_bytes\` when
the operation stopped before measuring the whole input.
Explicit export MIME is a declaration, not verified media. Check a PNG clipboard
blob inserts its reference with `mime_type: image/png`, never an invented filename.
For an image original, pass
the complete blob reference directly to
`view_image`; import is needed only for filesystem tools.
Do not inspect harness State paths or treat the digest as provenance or safety.

## Goal

Tool failures must use short, stable error identifiers. Verify that model-rendered explanations and recovery guidance appear in the
payload rather than the error header, and that malformed requests do not repeat
their original argument maps.
For shell failures, retain partial mutation evidence and UI-only diffs. Preserve
existing header-only classified errors and empty successes; do not manufacture a
payload or separator when no new information exists. Use actual producer events
through the shared renderer, not a second local text formatter.

For directory-lock contention, check that the one-time waiting message identifies
a blocking agent, the lock kind (or earlier queued request), and the overlapping
path. Use this best-effort snapshot as a contact hint; it may become stale and
does not establish current lock ownership. Check that a blocked patch shows
its byte size in the UI and requested paths in the diagnostic. Cancellation
must release its queue position even if it races waiter registration.
On both backends, check that a queued shell losing manual coverage falls
back to read-only, but removing the waiter too cancels it before dispatch.
Check that partial coverage of a queued patch fails without blocking later
locks and that a backend swap cancels old waiters. Verify that a pending
manual update revoked by owner cleanup or disable cannot report success
when its blocker releases, even after re-enable.
Return a delegate while its background edit waits on a lock. Expect one
cancellation report and one background error on the delegate's route.

Your goal is to verify if basic Tau harness tools still work as expected,
and conform to our standards and guidelines.

## Guidelines

### Persistent workdir and project discovery

On Unix, check that a UTF-8 alias to a non-UTF-8 directory fails without a
metadata request. A remembered directory must be searchable, not necessarily
listable, for the getter and passive context to report it as available.

When `workdir` is exposed, distinguish the top-level persistent setter from
`exec_command.workdir`, which applies only to one invocation. In disposable
project directories, verify that a successful persistent setter makes the new
project AGENTS/skill catalog available before a dependent turn; a getter and
call-local override must not change discovery. A same-path setter must rescan
edited or deleted project files. Do not run dependent calls as sibling tools.
Inspect the provider continuation: changed discovery belongs in a separate
`discovery` user message after the complete tool-results block, in the same
request. The typed workdir result stays unchanged, with no extra turn or provider
call. Verify that A→B→A and content reversion reference exact versions with surviving
context receipts rather than repeat their bodies. Compaction may remove those
receipts and require redelivery.

Verify unavailable-project failure reports the actual committed cwd and degraded
discovery rather than claiming rollback or retaining stale project instructions.
User and unrelated shell/agent contributions must remain intact. For automated
background/cancellation probes, discovery readiness must outlive the setter and
selected-agent `:skill` expansion must wait for the installed replacement.
Restore the original workdir with a separate setter when the probe finishes.

### Tool result output structure

Header-only tool results join records with LF and have no final LF, including
workdir receipts and empty timer lists. Separate headers from a nonempty payload
with two LF, and preserve the payload's whitespace. Check exact bytes rather
than whitespace around a Markdown fence.
Persistent `workdir` setters return an empty result when the committed path matches
the supplied spelling, or the canonical `path` when canonicalization adds information;
getters return canonical `path` without routine `status: available`; degraded availability remains reported. Missing directories use `error: directory-not-found` and an underlying diagnostic.
Check relative paths and symlinks without changing discovery ordering. Utility
receipts use the same shared projection: successful papercut recording returns empty text; best-effort failure reports `status: not recorded` and a reason; archive receipts retain
the generated archive path or explicit `none`. Papercut lists contain
generation/count/format headers and metadata records only; reads return only a
Markdown payload.

Check that the schedule signature requires a message and shows the minimum
delay of 10 seconds and minimum recurrence interval of 60 seconds. If you omit
the timer ID, expect the result to contain only the generated ID: the sanitized
call ID with no extra `call-` prefix. If you supply a timer ID, expect an empty
result.

Pass no other arguments to list and only a timer ID to cancel. Verify that
live list and cancel calls reject unused fields before changing timer state.
With a valid cancel call, expect `removed: true` for an active timer or
`removed: false` with a `not active` chip if the timer is absent.

Check that list results contain count and format headers, plus records when
present. Empty lists have no blank payload region. Verify that records preserve
one-shot, fixed-interval, daily, and awaiting-timezone states. Replay must
recognize compact timer successes, including historical successful cancels
with unused fields and empty receipts.

The normative entry point is
[SPEC-context-output-formatting](../../../crates/tau-harness/specs/SPEC-context-output-formatting.md).
`ToolResponse` owns optional headers/payload serialization. Injected user-role
source has a separate registered semantic envelope; native typed results do not.

In-tree producers specify presentation with `ToolOutput`, not guessed map fields.
Verify that multiline custom headers remain headers and `.data(...)` remains
hidden. Process and retention helpers replace their own semantic blocks, emit
standard headers once, preserve typed facts separately from data, and reject
conflicting custom headers. A nonzero process exit does not by itself make the
tool invocation fail. Slow commands use the standard `duration` header.

For model shell output, test both the native 15 KiB body budget and the separate
8 KiB harness final capture. If either drops rendered bytes, the final header
must expose a readable `full_output_path`, truthful partial `saved_output_path`
metadata, or `saved_output_unavailable`. Also check a small terminal tail after
earlier live batches: saved-file metadata must not depend on native truncation.
Inspect saved shell files with ordinary shell commands. The `tool_output` tool
pages retained accepted output; it does not read raw saved shell files.

All tools should return a normalized HTTP-protocol-like structure:

```
header-1: value-1
header-2: value-2
...
header-n: value-n

multi-line-payload
```

The canonical form is zero or more headers followed by an optional body. When
headers and a body are both present, one empty line separates them. A compact
body-only scalar response is valid and must not gain a leading empty line or
redundant status header.

Verify that header-bearing results with an empty body, including an empty
`output`, end at the final header without a trailing LF or separator. Preserve
whitespace-only bodies. Check success, error with empty details, and cancellation.
For streamed shell terminals, check for exactly one blank line between metadata
and the first output record. Remove one formatter LF, not source blank
lines; leave live batch framing unchanged.

The original streamed call's receipt contains only `outcome`, without a
redundant `cause` naming itself. Explicit single and plural waits retain the
target `cause` and outcome. Confirm completed, failed, and cancelled tools
deliver final source once, separately from their synchronization receipts.

`multi-line-payload` can be arbitrary, but line-oriented output typically uses
`<prefix>(optional-per-line-flags) <line-content>` structure. If that's the case
the tool description should mention it.

Tool outputs with non-trivial fields encoded into line-oriented
payloads should include a `format` header describing field order and names.
For example, an email listing can use:

```text
format: uid date from flags access attachments subject...

6212 2016-04-23T17:32:52Z builds@travis-ci.org seen,redacted preview 0 Hi there, from us
```

The `...` suffix on the last field in the format is used to indicate it is a multi-word field that extends to the end of the line.

Tool implementation must take care ensuring newlines and special characters are stripped from field values, and empty values use some placeholders (e.g. `-`) to avoid breaking the meaning of each line.

Many headers are optional, and skipped for their default most natural values
for token efficiency. Keep tool output compact: include only non-default,
non-redundant values that help the agent decide what to do next. Do not emit
aliases or duplicate fields that carry the same information.

Shell process facts always retain the termination reason and any observed
exit code. The display combines an ordinary exit into `exit: N`, even for
`exit: 0`. Python also shows the abbreviated command to identify results
from concurrent calls.

Otherwise, do not include headers that are straight copies of tool invocation arguments.
The calling agent already knows the arguments it sent, so echoing them wastes
context and makes the meaningful result harder to scan. Only report a requested
path, query, command, or similar argument when the tool has transformed it into
new information, such as a canonicalized path that differs from the input.

Harness-owned background-wait interruption is a successful control result, not
an ordinary completion. It uses `interrupted` with the typed activating input
(`completion`, `partial_tool_output`, `user`, and so on) and `cause` with the actual
source call or activation observation. It does not consume the target result.
Mode remains UI metadata only. Background placeholders use
`status: running-in-background` and `tool_call_id: <canonical-id>` for exact wait or cancel. Terminal source appears once, without a redundant
completion notice or envelope status attribute. Canceled source retains its
`status: canceled` header, available tail, and unavailable-capture diagnostics.
Model shell schemas have no `timeout` argument or implicit execution budget.
Verify `cancel` accepts nonnegative whole-second `timeout` (default zero),
measured from harness acceptance, silently caps oversized delays at 31,536,000
seconds, replaces pending delays in both directions, rejects
noncancellable or foreign calls, and cannot retract an effective request. Each accepted update emits informational
`tool.cancellation_scheduled` before the effective `tool.cancel_request`; the
information alone must not stop the extension. Expiry must not settle `wait`
until the producer reports its actual terminal. User-shell timeouts remain
independent and expose `termination_reason: timeout`, not a duplicate `timed_out`.
For the live model shell's best-effort check just before spawn, use the focused
`queued_model_shell_cancellation_skips_spawn` test: a queued request cancels,
while a disconnected channel still reaches the configured shell's start error.
Use the Unix `shell_spawn` regressions to check transient spawn recovery,
cancellation before the retry, and a single execution even on nonzero exit.
On Unix, verify cancellation while stdout is continuously writing, and verify
that foreground exit settles even when an escaped descendant keeps writing.
Check that cancellation waits for the foreground reap even with closed output.
If the child is already waitable, expect its real status and no group signal.
Give each test writer a finite watchdog.
Routine watch and directory-lock mutations return no echoed boolean flags.

No-match skill output is body-only guidance, without echoed query/defaults, empty match arrays, zero count, or a `guidance` header. Errors use meaningful identifiers such as `unknown-tool-call`, `tool-call-completed`, `tool-call-canceled`, `patch-target-exists`, `unknown-agent`, `unsupported-message-recipient`, `invalid-task-name`, and `image-region-out-of-bounds`, with useful diagnostics in the body.

### Layered escaping policy

Tools must semantically escape untrusted metadata fields before composing
model-visible text. This includes paths, filenames, identifiers, owner names,
queries, commands when shown as metadata, and any other field whose bytes come
from the workspace, filesystem, user config, or an extension peer. Escaping is
local to the tool because the tool knows which substrings are metadata and which
substrings are user/file payload that should remain literal.

Line-oriented outputs must never let metadata inject extra records, headers, or
status lines. Escape at least `\\`, newlines, carriage returns, tabs, and other
control characters in metadata fields; use explicit flags such as `escaped` or
`invalid-utf8` when that helps the caller understand that displayed text is not
byte-exact. Do not over-escape file contents or command output just because they
are untrusted; those payloads have separate line-prefix, truncation, and UTF-8
handling rules.

Central provider-visible rendering should still apply a last-resort safety
invariant when structured tool responses are rendered into model input, but that
is defense-in-depth. It is not a substitute for tool-local semantic escaping,
because a central renderer cannot reliably know whether an arbitrary string is a
path, a header value, a status label, or content.

Terminal/UI sanitization is a separate layer. UI code must protect terminal
state and layout from control sequences, but UI escaping does not make
provider/model-visible text safe, and provider-visible escaping does not replace
terminal sanitization.

### Common patterns

Check that direct and nested calls to the default `read` take the same
offset and limit arguments and cap each page at 2,000 lines and 15 KiB.
Check that `next_offset` identifies the first unseen line, the reader does
not save output, and an oversized first line produces a diagnostic.
Check that `write` preserves the supplied content byte for byte and
creates missing parent directories.

Line-style `read` range operations use inclusive `start_line` and `end_line` fields. `edit` range operations use half-open `start_line` and `end_line_exclusive` fields.
Newlines are assumed to be `\n`, but other styles are supported
and displayed as `crlf` (`\r\n`), `cr` (`\r`) or `no_nl` (missing trailing newline).
Only line-style `read` adds line numbers. Neither shell surface labels the streams.
Both shell tools leave ordinary lines bare and append bracketed flags for
exceptions, as in `text [invalid-utf8,no_nl]`. Literal suffixes are not escaped.
Check the `exit` header for both zero and nonzero exit codes. In Python, verify
that single and gathered results show the IDs from `call-trace:` and commands of
at most 32 characters, shortened in the middle if needed. `recall(id)` must
retain these details and the separate `stdout` and `stderr` values.

Incremental shell source uses the same line-ending conventions for
bounded source-line segments. `[no_nl]` means the segment has no source newline
at its boundary; later output from the same pipe can continue it, even across
updates or intervening output from the other pipe. It does not mean process EOF.
Use `tau-tool-verification-file-shell` for streaming UTF-8, retention, and
checks of `!` and `!!` output display and agent context,
and `tau-tool-verification-background-cancel` for source ordering and receipts.
For both shell surfaces, verify that `stream` defaults to true and `stream: false`
suppresses intermediate output while preserving terminal capture.

Lines containing invalid UTF-8 bytes should show Unicode replacement characters and an `invalid-utf8` flag,
so useful surrounding content remains visible while the agent knows the bytes were not exact.
For the following truncation checks, `read` means the legacy numbered reader.
Lines which are too long show a `truncated` flag and have content skipped.

Total outputs that are too long are truncated; `truncated: true`,
`total_lines: {lines}` and `total_bytes: {bytes}` headers are added.
These total headers are omitted when output is not truncated, except `read` may report `total_lines: 0` and `total_bytes: 0` for an empty file.
For shell output, `total_bytes` and saved artifacts count the complete rendered
UTF-8 shell form, including line-ending and UTF-8
markers, and inserted record separators. They are not raw stdout/stderr byte
counts.

For `exec` children, compare the output of `read`, `grep`, `find`, `ls`, and
coordinate `edit` mismatch recovery with the output of direct calls. Check that
`exec` retains long `grep` headings, matches, and context, as well as dense
`read` output that direct preview limits would cut. Verify that strings of
exactly 1 MiB produce no saved file and that hitting a request limit alone
produces none. On overflow, check that notices and mismatch diagnostics count
toward the string limit, that `ls` and `find` keep path records whole, and that
the selected string includes a usable recovery notice (complete, partial, or
unavailable). The preview rules below apply to direct calls.

When output is truncated due to line number limit, first and last 1000 lines
should be shown with `...` line separating them, instead of usual line prefix.
If a single line would exceed the native byte budget for ext-shell `read`,
search/list/edit recovery, or user shell output (10 KiB), or model `bash` /
`exec_command` native `output` body (15 KiB), show only the native prefix plus
`(truncated)` rather than partial content. Small model-shell result metadata and
provider rendering are outside the 15 KiB body budget.

Native-budget-truncated ext-shell output, including `read`, `grep`, `find`, `ls`, edit
recovery, model shell, and user shell surfaces, must preserve native rendering
and include complete
`total_lines` and `total_bytes`, a compact warning to prefer narrower commands
or filters, and normally an exact temporary artifact path. Artifacts up to the 16 MiB
saved cap use `full_output_path`. Output beyond the saved cap must instead use
`saved_output_path`, `saved_output_truncated: true`, and `saved_output_bytes`;
it must never call that partial artifact full output. Verify the exact file is
readable while its random parent directory is private and not listable. Verify
privacy/filesystem failures instead emit `saved_output_unavailable: true`, then
verify ordinary cleanup only after both 32 later relevant calls and roughly 15
minutes, plus independent graceful shutdown and safe crash cleanup.
Caller-requested result limits and grep'"'"'s per-line shortening retain their
native limit metadata and do not by themselves imply a saved artifact.
For `find`, verify the exact notice-only overflow boundary: 101 matches with a
limit of 100 and 101-byte rendered names select 10,199 native bytes. The final
body must stay within 10 KiB, preserve each visible pathname as a whole record
or an explicit truncation marker, include both result-limit and visible-limit
notices, report exact native totals, and save exactly the selected 100-record
native rendering (not the sentinel or notices). Also verify the neighboring
no-sentinel, already-over-budget, and multibyte-path cases. A pathname containing
a space must appear whole or as a standalone \`(truncated)\` marker.

Apply the same notice-only overflow check to direct \`grep\`: use 100 matches
that render just under 10 KiB before adding the limit notice, then add a 101st
match. Verify the visible-limit notice, whole records or a standalone marker,
and recovery metadata for the exact selected heading and match rendering.

Check that native `apply_patch` declares the single-environment Lark grammar
and accepts raw patch text without a JSON wrapper. Verify that an update can
omit the first `@@` marker, including after `*** Move to:`, and that each
later chunk requires one.

Check raw patches against the offline Codex fixtures in
`crates/tau-ext-shell/src/tools/apply_patch/tests/codex.rs`. Cover mixed line
endings, relaxed Unicode and whitespace matching, trailing blank lines, and
overlapping EOF chunks. Check the resulting file bytes. Verify that rejecting
a chunk leaves all edits in that Update File hunk unapplied and that writes
from earlier file operations can persist. Verify that Add File and Move to
reject occupied destinations, including dangling symlinks, without reading
the target.

For `apply_patch` success, verify that the explicit output has the header
`format: status path...` and escaped `A`/`M`/`D` path records grouped in that
order in the body.
The rendering has a blank line after the format header and no prose preamble or
redundant success header. Errors and partial-mutation recovery retain their
existing structured details and UI-only diffs. Check that partial summaries
and `partial_changes` follow execution order even for delete then add on the
same path. Only completed moves include `from` and render as `M <from> -> <dest>`;
a failed source removal leaves `A <dest>`.

For complete terminal-frame budgeting, verify an oversized `view_image` result
fails as typed content without base64/text fallback. For an oversized
`edit`/`apply_patch` structured diff, verify that success or partial failure,
changed-file evidence, and the rest of the display state remain intact. The
optional UI diff becomes a truncation marker if one fits, using the compact
marker if needed. Omit only the diff payload if even the compact marker cannot
fit. Verify `apply_patch` headers name the first changed
path instead of repeating the tool name, append `,…` when other distinct paths
changed, and show the `NF` file count before aggregate `+N/-M` diff totals.

`grep` searches in-process without requiring `rg`; cancellation during traversal,
buffered reads, and callbacks is cooperative and does not interrupt a blocked
filesystem operation or executing matcher. Normal status is 0 for matches (including
limit-reached results), 1 for no matches. `grep` renders matches heading-grouped: each file's path appears once as a
heading line, followed by `LINE:CONTENT` for match lines and `LINE-CONTENT`
for context lines. With `limit=1` and `context=1`, verify that the first match
keeps its trailing context and the next match triggers the limit notice without
its own leading context or file heading. Over-long path headings are truncated to the same
`GREP_MAX_LINE_LENGTH` (500 chars) as match body lines, with an ellipsis and
the "Some lines truncated to 500 chars" notice, so every rendered line stays
within the 500-char budget.


### Tool descriptions

Tool description should be short but informative. They should mention the line prefix meaning, if used in the tool. They should mention line and byte limits.


### Focused verification skills

Load the focused skill for every tool group in scope. The index contains shared
output rules; the focused skills contain the detailed tool-specific plans.

* `tau-tool-verification-file-shell` — `read`, `view_image`, both `edit` implementations
  (including the internal exact-text `replace` lifecycle name), `apply_patch`,
  `bash`, and `exec_command`, including ranges, UTF-8, truncation, diffs,
  timeouts, mutation safety, and shell lock coverage.
* `tau-tool-verification-background-cancel` — background tool completion,
  `wait`, `cancel`, and the required background/active-wait `agent_start`
  interruption probes, including consumption races, prompt suppression,
  delegate interruption, isolation, and event-log checks.
* `tau-tool-verification-directory-locks` — `dir_lock` conflict behavior,
  barrier ordering within one response,
  automatic lock scopes, lock wait metadata, cancellation, force unlock, and
  lifecycle cleanup. Check that only the owner of an outstanding manual grant
  receives the advisory before the first automatic cold continuation. Check that
  an acknowledged advisory does not repeat for that grant.
  When an automatic mutation mixes covered and uncovered
  targets for the same owner, its diagnostic must distinguish the uncovered
  requested canonical directory from the manual directory already held.
* `tau-tool-verification-agent-coordination` — `message`, `agent_start`, and
  `agent_watch`, including routing, validation, queued and active-wait
  interruption, notification formatting, and deduplication. Always pair it
  with `tau-tool-verification-background-cancel` when verifying `agent_start`.
* `tau-tool-verification-status` — trailer validation, status transitions, and
  Working acknowledgement behavior across routine tool rounds and watched-agent
  events.

If a request spans groups, load all applicable focused skills. Apply the shared
guidelines in this index to every group, and explicitly report unavailable or
version-specific tools rather than silently skipping their checks.

### Verification procedure

Create a scratch directory in `/tmp` for your experiments and always avoid dangerous or disruptive actions during testing.

#### Restricted Python (`exec`)

In temporary directories, check that a relative `workdir` setter returns its reported canonical path. Check `ToolError.details` for `blocking_directory` on duplicate locks, plus `requested_directory` outside manual coverage. For an existing patch target check `path`; after partial application and a context mismatch check `path`, `body`, and `partial_changes`.

Use the fake history fixtures only: `cargo nextest run -p dpc-tau-ext-utils -p dpc-tau-harness --features codemode-integration-tests -E 'test(papercut_history) | test(nested_papercut)'` after building the Tau binary as described in [Restricted Python tool: Tests](../../../docs/codemode.md#tests). `papercut_list` returns a string starting with `generation: <digest>` and `count: <number>` on separate lines, even for an empty list. A scratch workdir does not isolate live history.

Call `exec` directly with the snippet below. For `tools.bash`, replace `tools.exec_command(cmd=` with `tools.bash(command=`.

```python
import asyncio

a = tools.exec_command(cmd="echo first; echo second >&2; exit 7")
b = tools.exec_command(cmd="echo sibling", stream=False)
x, y = await asyncio.gather(a, b)
assert x["shell_process_facts"]["exit_code"] == 7
assert x["stdout"] == "first\n" and x["stderr"] == "second\n"
assert x["valid_utf8"] and not x["truncated"]
assert sorted(x["body"].split("\n")) == ["first", "second"]
assert y["body"] == "sibling"
assert y["stdout"] == "sibling\n" and not y["stderr"]
```

Run a command that emits exactly 1 MiB of ASCII on one stream, then run it
with one extra byte. Check that the stream field retains 1 MiB in both results
even though `body` is smaller. Check that only the second result sets
`truncated` and reports the request to save the ordered rendering in
`output_retention.saved`.

For the streaming probe, start a command that prints one line, pauses past the
shell's 15-second inactivity flush, then prints a final line. Save the tool
future `f`, use `event = await next_update(f.handle)`, and check that
`event["update"]["text"]` contains the first line. Then check that `await f`
returns an aggregate with both lines. Display-only updates must not resolve
`next_update`. See [Restricted Python tool: Tests](../../../docs/codemode.md#tests)
for worker and harness fixtures, including
`nested_stream_delivers_semantic_progress_without_ui_display`.

#### Model-visible parallel-call probe

Test parallel tool calling through the actual provider and harness, rather than
inferring support from a capability flag. In **one assistant message**, emit
four sibling calls to the available shell tool (`bash` or `exec_command`).
Do not use a batching/parallel-wrapper tool, and do not launch any of the four
calls from a later assistant turn: either would bypass the provider behavior
this probe is intended to test.

Use these four commands as the respective call arguments:

```sh
python3 -c 'import time; ident="parallel-1"; start=time.time_ns(); time.sleep(3); end=time.time_ns(); print(f"id={ident} start_ns={start} end_ns={end} elapsed_ms={(end-start)/1_000_000:.3f}")'
python3 -c 'import time; ident="parallel-2"; start=time.time_ns(); time.sleep(3); end=time.time_ns(); print(f"id={ident} start_ns={start} end_ns={end} elapsed_ms={(end-start)/1_000_000:.3f}")'
python3 -c 'import time; ident="parallel-3"; start=time.time_ns(); time.sleep(3); end=time.time_ns(); print(f"id={ident} start_ns={start} end_ns={end} elapsed_ms={(end-start)/1_000_000:.3f}")'
python3 -c 'import time; ident="parallel-4"; start=time.time_ns(); time.sleep(3); end=time.time_ns(); print(f"id={ident} start_ns={start} end_ns={end} elapsed_ms={(end-start)/1_000_000:.3f}")'
```

Before the probe, resolve the required interpreter in the effective execution
environment. Do this before changing persistent workdir, or use a verified
absolute executable path. If it is unavailable, report the probe unavailable
rather than treating command-not-found as a concurrency failure.

Confirm from the canonical `provider.response_finished` aggregate or an exact
provider capture that all four call IDs occurred in one provider terminal.
Visual adjacency in the UI or one apparent assistant message is insufficient:
calls emitted by separate provider responses do not test sibling scheduling.

Interpret the model-visible results by call identity, not by result-delivery
order. For each interval use `[start_ns, end_ns]`, and compute the overall
makespan as `max(end_ns) - min(start_ns)`. Normal process startup and scheduler
jitter mean starts and ends need not be exactly equal.

* **PASS:** all four results are present, each elapsed time is approximately
  three seconds, the intervals have a common overlap
  (`max(start_ns) < min(end_ns)`), and the makespan is normally about three to
  five seconds (use six seconds as a conservative upper bound).
* **FAIL — serialized execution:** all four calls were emitted together, but
  their approximately three-second intervals are sequential/non-overlapping
  and the makespan is approximately twelve seconds (ten seconds or more is a
  useful lower bound).
* **FAIL — provider emission:** the provider/model does not emit all four
  sibling calls in the one assistant message. Do not issue missing calls in
  later turns and misreport that as a parallel test.
* **INCONCLUSIVE:** report partial overlap, unexpected per-call duration,
  missing/malformed output, or a makespan between the pass and serialized
  bounds, then repeat the one-turn probe before assigning the failure to a
  layer.

When all four calls were visibly emitted in one assistant message but their
recorded execution intervals serialize, provider emission succeeded and the
evidence points to harness/extension scheduling. If the provider never emits
the four sibling calls, execution-layer concurrency was not tested. Report the
classification, four identity-tagged intervals and elapsed times, makespan,
overlap observation, and which layer the available evidence implicates.

For every tool thoroughly consider all corner cases, including ones which are not covered
in this document.

Negative probes intentionally produce tool failures, so do not run enough of
them consecutively to trip Tau's loop guard and then report the pivot as a tool
defect. Three identical failures or four consecutive distinct failures can
trigger the guard; one successful terminal resets the streak. Isolate negative
groups in short-lived delegates or insert a harmless successful tool call
between groups. A pivot below threshold, after a successful reset, or with
incorrect argument-sensitive grouping remains a discrepancy.

Report back:

* discrepancies between this document and actual usage,
* things that are wrong, confusing, inconsistent or unclear in both this document and actual tool output
* ideas for improvements both in the tool behavior and this document

## Forwarded shell providers

Run this test against a simulated broker with a stale value in the parent
environment:

```sh
TAU_FORWARDED_CONFIG_DIR=stale cargo nextest run -p dpc-tau-ext-shell forwarded_providers
```

The fixture also seeds `TAU_FORWARDED_CONFIG_DIR` in `shell.extra_env` with a
stale value. With forwarding disabled, neither model nor user commands should
see the variable. With forwarding configured, both should see the same fresh
directory. Check the Unix socket path, keyless profile, and `endpoints.json`
entry. Withdraw the export and verify that all three disappear, active streams
abort, and new connections to the old path fail even after replacement.
Check that other exports remain available.

Run `cargo nextest run -p dpc-tau --test provider_forwarding` for a disposable
publisher, a real Tau client, and a fake upstream. If you configure the shell
by hand, use `GET /v1/models` over its Unix socket to check availability without
spending inference quota.
