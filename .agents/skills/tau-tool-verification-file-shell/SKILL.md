---
name: tau-tool-verification-file-shell
description: >
  Use this skill when verifying Tau file and command tools: read, edit, replace, apply_patch, shell, or exec_command, including ranges, UTF-8, truncation, diffs, timeouts, mutation safety, and shell lock coverage.
advertise: false
---

# Tau Tool Verification File Shell

Load `tau-tool-verification` first for the shared output structure, escaping,
line handling, tool-description, availability, and reporting guidelines.
This skill supplies the focused verification guidance for this tool group.

### Tool-specific guidelines

When verifying generic `shell`, test an explicit call-level `cwd` followed by an
omitted-`cwd` call. For model-visible `exec_command`, use `workdir` and then
omit `workdir`; its schema must not advertise or accept legacy `cwd`. The first
call must execute in its override, while the second must use the unchanged
per-instance persistent workdir. No agent metadata mutation or persistent
workdir notice may be emitted. Do not confuse `exec_command.workdir` with the
separate top-level persistent `workdir(path)` tool, and do not assume sibling
calls in one batch are causally ordered.

When `extensions.<instance>.config.shell.allowlist` is present, verify paired
rule behavior rather than testing command patterns in isolation. One rule must
match both the canonical absolute effective cwd and raw submitted command. Each
rule requires exactly one matcher: `command` retains the globset glob grammar,
while `command_regex` uses a case-sensitive Rust regex with implicit absolute
whole-string anchors. Confirm that denial through `shell`, `exec_command`, `!`,
and `!!` shows the typed configured matcher (`command_glob` or `command_regex`)
with its paired workdir and does not execute the command. If a rule has an optional
`description`, verify the prompt and all four denial surfaces show its exact
JSON-escaped trusted prose; prompt braces must additionally render as `\u007b` and
`\u007d`. Use a unique denied-command sentinel and verify generated `ToolError.message`
and `!`/`!!` denial output never contain it. Descriptions are limited to 1,024
authored UTF-8 bytes, do not affect matching, and must not contain secrets because
prompts and denials disclose them. An absent allowlist
remains unrestricted; an empty list denies all. Treat this as a best-effort
guardrail, not a sandbox test.

`view_image` accepts exactly one PNG, JPEG, or WebP blob key, an optional
`mode: high | overview`, and an optional `{x,y,width,height}` region; it has no
multi-image or original-detail form. Bare calls and explicit high calls must
retain the 2048-side/2,500-patch profile. Experimental overview must stay within
1024 pixels on either side and 600 rounded-up 32-by-32 patches. Regions use
half-open coordinates in the EXIF-oriented source, reject zero, overflow, and
out-of-bounds extents, crop before mode resizing, and report the exact
source/oriented/region/output geometry, profile, patches, and canonical byte
count. Verify that the tool sniffs and fully decodes bytes rather than trusting
the extension, rejects animated or oversized inputs, and returns one typed image
part paired with the original tool call. Both local profiles remain provider
high detail. Provider-visible base64 must exist only inside a native Responses
`input_image` data URL, never ordinary tool text or a synthetic user message.
Generic UI/debug output must expose metadata only. If the active route lacks
explicit image input and image tool-result modalities, the tool should be
absent.

The output of `read` and `shell` is intentionally similar, and should support
the same line-ending markers. Only line-style `read` adds line numbers. Shell output has
no stream labels.

The default `read(path, offset?, limit?)` returns unnumbered text starting
at the 1-based offset. Direct and nested calls use the same caps: the
requested line count, 2,000 lines, and 15 KiB. The reader uses the same
line flags as shell output. The `next_offset` header gives the first unseen
line. If the first line is too large to fit, use the shell to read a slice
of the original file. The reader does not save output to a separate file.

Line-style `read` supports either one top-level inclusive `start_line`/`end_line` range or a `ranges` array of up to 100 inclusive `{ start_line, end_line }` objects. Multi-range output uses the same line-number prefixes as normal read output, with exactly one empty line between requested chunks; overlapping ranges are allowed and return redundant chunks. Verify that mixed `ranges` plus top-level range arguments are rejected. `read` renders only actual file lines: `start_line` past the last actual line is an error, except `start_line: 1` is allowed for an empty file and returns empty content with zero totals. An `end_line` past EOF returns the available suffix rather than an error.
`shell` tool will add `duration_seconds: {number}` header for commands that took longer
than 5s to execute. Whole-second precision is acceptable; finer precision is
not needed. Reported durations are approximate, and can include overheads and
latencies of internal components.

Mutating ext-shell tools that wait more than 5s to acquire an automatic directory update lock should add `lock_wait_duration_seconds: {number}` to the final result or error details. Use the same approximate whole-second semantics as `duration_seconds`. Omit this header for waits of 5s or less, for tools that did not wait, and for canceled or abandoned waiters that never acquired the lock.

Verify that `shell` and `exec_command` report nonzero exits as structured
command results with output details. Neither tool has an implicit execution
timeout or accepts a `timeout` argument. Test execution timeouts on user `!`
and `!!` with `user_command_timeout_secs`. A timeout does not guarantee
termination of every descendant process.

On Linux, Android and macOS, agent shell tools and user `!` and `!!` commands
use a terminal sized at 120 columns by 40 rows for direct stdout. On other
platforms, direct stdout uses a pipe. On PTY platforms, run
`[ -t 1 ] && stty size <&1` and expect `40 120` (rows, then columns).
Compare `rg pattern` with `rg pattern | cat` on a fixture with multiple matches.
Check file grouping and line numbers without rewriting either command. Verify `[ ! -t 0 ] && [ ! -t 2 ]`
and that Unix commands have no controlling terminal. Check that stdout/stderr
labels remain distinct, stdin is ready at EOF, and `TERM=dumb` is the default
even if Tau inherits a different value. Re-check timeouts, cancellation,
signals, detached descendants, invalid UTF-8, original line endings and output
bounds.

If Tau cannot allocate a stdout terminal, it falls back to a pipe.

Run `cargo nextest run -p dpc-tau-ext-shell shell_agent_hint_follows_command_origin_and_environment`
to check the shared spawn helper's `AI_AGENT` default, inheritance, and
`shell.extra_env` override and removal.
For a live probe, start Tau with `AI_AGENT` unset and no `AI_AGENT` override,
then run `printf '%s\n' "${AI_AGENT-unset}"` through `shell`, `exec_command`,
`!`, and `!!`. Expect `tau` in both agent tool calls and `unset` in both
user commands.

For both model shell calls and user `!` and `!!` commands, check that the
protected pager overlay takes precedence over inherited values and
`shell.extra_env`. Expect `PAGER=cat`, `GIT_PAGER=cat`, `GH_PAGER=cat`,
`JJ_PAGER=cat`, `SYSTEMD_PAGER=cat` and `NEXTEST_PAGER=cat`.

Launch Tau with exported `LESS`, `COLUMNS`, `LINES`, `COLORTERM`,
`CLICOLOR_FORCE`, `FORCE_COLOR` and `CARGO_TERM_COLOR`. Verify that they are
absent in child commands with default settings and no shell startup overrides.
Check `MANPAGER=cat` and `BAT_PAGER=cat` even if Tau inherited other values.
Then set values for the variables above and `TERM` in `shell.extra_env` and
check that the child commands receive those values. With
`non_interactive_pager: false` and no configured overrides, verify that child
commands retain inherited `LESS`, `MANPAGER` and `BAT_PAGER` and that Tau
still applies the terminal defaults and clears the size and color overrides.

Run every focused internal regression:

```console
cargo nextest run -p dpc-tau-ext-shell -E 'test(non_interactive_pager) or test(shell_isolation_normalizes_inherited_terminal_preferences) or test(model_and_user_shells_share) or test(protected_pager)'
```

Use this probe through an exposed model `shell` / `exec_command`, and through
both `!instance` and `!!instance` with an agent selected. Use the configured
shell instance name; no default executor is inferred.

```sh
printf '%s\n' "PAGER=$PAGER" "GIT_PAGER=$GIT_PAGER" "GH_PAGER=$GH_PAGER" \
  "JJ_PAGER=$JJ_PAGER" "SYSTEMD_PAGER=$SYSTEMD_PAGER" "NEXTEST_PAGER=$NEXTEST_PAGER" \
  "MANPAGER=$MANPAGER" "BAT_PAGER=$BAT_PAGER" "TERM=$TERM" \
  "LESS=${LESS-unset}" "COLUMNS=${COLUMNS-unset}" "LINES=${LINES-unset}" \
  "COLORTERM=${COLORTERM-unset}" "CLICOLOR_FORCE=${CLICOLOR_FORCE-unset}" \
  "FORCE_COLOR=${FORCE_COLOR-unset}" "CARGO_TERM_COLOR=${CARGO_TERM_COLOR-unset}"
```

With defaults and the exported variables above, expect eight `cat` values,
`TERM=dumb`, and `unset` for the remaining variables. Then configure distinct
values for each checked variable in `shell.extra_env` and re-run the probe.
Only the six protected pager values should still be `cat`.

With an agent selected, compare `!instance command` with `!!instance command`.
Both show the invocation above plain output in observed read order, with status
on its own line below the output. Check that `!` leaves the agent idle and that
`!!` shows `[agent_visible]` and wakes the selected agent with one attributed
result containing process headers but no stream labels. Verify the
15 KiB native body limit and the 8 KiB limit on the final attributed frame.
Read the full formatted spill through the same shell instance.

With idle shutdown enabled, a quiet accepted user command must keep the session
alive after the UI detaches. Acquisition acknowledgement must precede effects;
release follows the `!` terminal or `!!` context settlement. Explicit
shutdown still stops the session. Never retry execution to resolve an unknown
acquisition or context result.

To verify the explicit opt-out, copy
`crates/tau-ext-shell/tests/fixtures/hostile-pager.sh` to an executable temporary
path, set `non_interactive_pager: false`, set `PAGER` to that path, and set
`user_command_timeout_secs: 2`. After restart, run `printf payload | "$PAGER"`
through user `!` and verify that it reaches the fixture and times out. With
protection enabled, it must instead complete through `cat`. The
fixture consumes EOF and then stalls, so this procedure does not rely on host
pager configuration.

The protected `cat` must resolve on the child's effective `PATH`; otherwise an
ordinary command-not-found failure is expected.

#### Shell mutation and directory-lock mode

Older Tau versions exposed explicit `shell` `mode: ro` / `mode: rw` arguments.
Current ext-shell derives shell read/write behavior from manual `dir_lock`
coverage, not from command-content mutation detection. A shell command is treated
as read-only unless the caller already holds a matching manual directory update
lock; under that same-owner manual lock it is covered as a read/write command.
Do not expect a `mode` argument unless it is present in the live tool schema.

When verifying ext-shell `shell`, check both sides of that rule: shell commands
without same-owner manual-lock coverage bypass conflicting update locks (and use
read-only bind enforcement when available), while shell commands run by the
owner under a matching manual `dir_lock` are covered by that lock and keep it
active. When only provider/native `exec_command` is available, report that
ext-shell directory-lock and historical `mode: ro` checks are not applicable to
that tool schema.

Check the advertised schema before testing `edit`: both non-Codex
implementations use that provider-visible name. Ordinary models use the
exact-text implementation, internally named `replace`. The
`shell:tool-style:edit` tag or `tool_policy.default_shell_tool_style: edit`
selects the legacy line-coordinate implementation, internally named `edit`.

The line-coordinate schema selected by either mechanism requires each edit entry to include `start_line`, `end_line_exclusive`, `newText`, and `context_line`; it replaces the original half-open line range `start_line..end_line_exclusive` with `newText` as whole replacement lines. Empty insertion ranges use `start_line == end_line_exclusive`; non-empty replacements cover `start_line` through `end_line_exclusive - 1`. To replace read output lines A through B, use `start_line: A` and `end_line_exclusive: B + 1`. All edit ranges use the original file numbering as if applied simultaneously, so the tool must reject overlapping ranges before changing the file. Unlike `read`, `edit` must not clip ranges: both line slots must be at most `total_lines + 1`, and `end_line_exclusive` must be at least `start_line`. When non-empty `newText` lacks a trailing line ending, `edit` normalizes it into a full line using surrounding/replaced content as needed; explicit line endings in `newText` are preserved, so mixed line endings are allowed.
That line-coordinate editor supports file creation: missing files are treated as empty, and missing parent directories are created only after the request validates. To create a file, insert with `start_line: 1`, `end_line_exclusive: 1`, and an empty `context_line`. The model-visible result should stay minimal: `edits`, `changed`, `new_max_valid_start_line`, and `total_bytes`; `new_max_valid_start_line` is after-edit state and must not be confused with original range validation.

The line-coordinate editor requires a per-entry `context_line` string matching the original line immediately before `start_line`, excluding any line ending. Use an empty `context_line` when `start_line` is 1. EOF appends to a non-empty file must use the original last line as `context_line`; empty/missing-file creation uses an empty `context_line`. For ease of agent use, trailing literal `\r` and `\n` characters in the supplied context line are accepted and trimmed before matching; embedded `\r` or `\n` characters remain malformed. A malformed context line, missing context line, or context-line mismatch must leave the file unchanged. A mismatch returns read-like `line-numbered content` details around the expected context line plus up to 10 existing lines before and after it, with invalid UTF-8 and truncation handled like `read`; the BOF virtual context line is not rendered as a fake numbered line and is reported as `context_line_number: 0`.
The line-coordinate editor allows at most 100 edit entries per call. Requests with more entries must error out immediately before reading, writing, or creating parent directories. Invalid ranges, overlapping ranges, missing `newText`, missing or malformed `context_line`, malformed line fields, and context-line mismatches must leave the file unchanged. Error details should not echo raw edit requests; only purpose-built recovery details such as context-line mismatch context should be included.

For ordinary models, provider-visible `edit` is the internal exact-text
`replace` implementation and advertises `{path, edits:[{oldText,newText}]}`
for one existing UTF-8 file and at most 100 entries. Verify it rejects unknown fields, empty
`oldText`, invalid UTF-8, duplicate/nonmatching/overlapping targets, and files
over 10 MiB without writing. It must match all targets in one original snapshot,
after CRLF/CR-to-LF normalization and ignoring an initial UTF-8 BOM.
Verify literal matches win before trying NFKC, trailing whitespace,
dash and quote normalization. Reject unchanged edits and ambiguous fuzzy
matches without changing any bytes. Check the public tool accepts singleton
and JSON-encoded edits and appends a top-level old/new pair. Verify that
a BOM and untouched mixed-ending bytes survive, inserted
newlines use local source endings with LF fallback, success exposes only
`edits`, `changed`, and `total_bytes`, and changed UTF-8 files attach the normal
structured diff while no-ops attach none. With directory locking enabled it must
wait on the same automatic update lock class as the line-coordinate
implementation. Verify the provider definition/call/result names are `edit`
while ext-shell lifecycle started/result events retain `replace`. The explicit
`shell:tool-style:edit` selector uses the line-coordinate schema above.

Test `write` on paths with missing parent directories and on existing files,
with and without a final newline.

`apply_patch` should follow safe patch semantics rather than shell `patch` clobber semantics. Verify `Add File` rejects an already-existing destination and preserves its original content. Verify move hunks reject moves whose destination already exists, preserving both the source and the existing destination; a move is distinct from an explicit update/delete and must not silently clobber another file. Context, line, hunk, add, delete, and move validation failures should not silently mutate unrelated content, and all file changes that are applied before a later partial failure must be reported clearly.

In Python `exec`, use `await tools.apply_patch(patch=patch_text)` if you have
an `apply_patch` grant. Check that the call follows the same authorization,
locking, and file mutation rules as a direct Freeform call. Verify that
awaiting the call returns the summary as text on success and that
`ToolError.details` reports any partial changes on failure.

`apply_patch` output should stay compact and should not echo the full patch text back to the agent. Its status header should name the first changed path, append `,…` when multiple distinct paths changed, and show the `NF` file count before aggregate `+N/-M` diff totals; a failure before any filesystem effect should not fabricate path or count metadata. For UTF-8 files it mutates, the tool should attach structured UI-only diffs; multi-file patches should attach one structured diff per changed file. When a later hunk fails after earlier hunks have already been applied, the agent-visible error must include structured partial-mutation details for the files/paths that changed where applicable, while the UI still receives diffs and the same truthful compact path/count metadata for those applied UTF-8 changes. Invalid UTF-8 or binary-like files should not produce misleading text diffs; report any missing, duplicated, or agent-visible raw diff payloads as tool-output regressions.

Context mismatches must keep `ToolError.message` single-line so the normalized
`error` header remains readable and injection-safe. Put the bounded,
path-labelled expected-context excerpt in `details.output`, where real
newlines are valid. Preserve escaped metadata paths, no-mutation evidence, and
any partial-change fields/UI diffs from earlier successful hunks.

#### Streaming segments and saved output

Both `shell` and `exec_command` accept optional `stream: bool` (default true).
With false, check that no intermediate output arrives after the normal update
deadlines and that exit and cancellation retain available final
diagnostics. Oversized completed output must still expose its saved file.
Reject malformed values before command execution.
UI lifecycle progress remains enabled.

Check for unlabeled output and trailing `[no_nl]` on fragments. Saved captures and
delivered tails preserve the same observed order. That order does not establish
when the process wrote to each pipe.

Probe a command that writes partial stdout and stderr, pauses across an update,
then completes both lines and exits with new no-newline tails. Incremental
segments use the ordinary LF, `crlf`, `cr`, and `no_nl`
conventions. `no_nl` marks a segment without a source newline at its boundary; later output
from the same pipe can continue it across updates or an intervening pipe switch.
Check multiline and newline-terminated batches, CRLF split across updates,
final bare CR, and final unterminated text. A deferred CR may arrive as an empty
ending-bearing segment that completes an earlier `no_nl` segment.
Do not infer process EOF from `no_nl` or global process-write order across pipes.
Check each stream's content and call identity across ordered updates.

Split a valid multibyte UTF-8 character across writes and an update boundary.
Check that each stream keeps its incomplete bytes pending, without a premature
replacement character or an empty update just for those bytes.
Complete the character and check that decoding preserves it. Also test malformed
bytes and an incomplete character at termination: streamed decoding uses replacement
characters, not the line renderer's `invalid-utf8` flags.

Use a burst larger than the incremental allowance followed by a recent
diagnostic and a nonzero exit. Each update retains a bounded recent tail
(currently at most 8 KiB); `omitted_bytes` counts discarded normalized rendered
bytes, including line boundaries and flags, not raw process bytes or missing lines.
Lifetime update limits can stop publication without stopping pipe draining or
retention of a final diagnostic tail. Omission in this view is distinct from
native line/byte truncation and the saved-output cap.

After any published batches, check that the terminal shell body contains only
the unsent tail, without repeating earlier source. Check terminal tails on normal
exit, nonzero exit, and cancellation; cancellation does not promise a saved
file. For completed streamed commands, inspect the reported saved-output file
separately: within its cap it preserves the complete line-rendered output,
even when incremental updates omitted bytes. Apply the index's partial-file and
unavailable-file rules rather than assuming every saved file is complete.

For shell truncation, independently construct the expected rendered records.
`total_bytes` and saved artifacts count the complete UTF-8 rendering, including
flags such as `crlf`, `no_nl`, and `invalid-utf8`, plus
inserted separators. They deliberately do not report raw process payload bytes.

Other commands should adhere to pre-existing conventions and naming used in
standard tools.
