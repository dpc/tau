---
name: tau-self-knowledge-ext-shell
description: Use when using or configuring Tau core-shell filesystem and shell tools, including command execution, file editing, directory locks, AGENTS.md discovery, shell configuration, or read-only tool isolation.
advertise: false
---

# Tau core-shell extension self-knowledge

`core-shell` runs `tau-ext-shell` and is enabled by default.

## Tools

On generic models, use `bash` for file and command work in any mode.
Use `dir_lock` when enabled. To make other file tools available, grant them
by name or set `tool_policy.default_shell_tool_style: replace` to restore
the broader set. On ChatGPT/Codex, use `exec_command` and `apply_patch`.

- `read(path, offset?, limit?)`: read up to 2,000 lines or 15 KiB of plain
  text starting at the 1-based offset in direct and nested calls. The
  optional `limit` counts lines. Continue at `next_offset`. If the first
  line is too large to fit, use the shell to read it. The reader uses
  shell-style line flags and does not save output.
- `write(path, content)`: create missing parent directories and atomically
  create or replace a file with the supplied UTF-8 bytes. The `replace`
  surface includes this tool. Existing files for all three tools must fit
  within 10 MiB.
- Legacy line-style `read`: read numbered lines with range support,
  invalid UTF-8 markers, truncation metadata, and missing-path suggestions.
  The input cap is 10 MiB. Overlapping ranges can exceed the cap on rendered
  output.
- `blob_export`: uploads one regular file or in-process tar+zstd directory bundle and
  returns only `kind` and a bare 24-digit lowercase hex key in the `blob` header.
  Optional `mime_type` overrides file extension inference. The bounded filename
  and effective MIME persist immutably and participate in the blob identity.
  `FULL_KEY` has exactly 24 lowercase hex digits (96-bit BLAKE3), without an
  algorithm label. Old full-digest reference syntax is rejected.
  MIME is declared or inferred, not verified. Export renews retention even for
  duplicate bytes and metadata; originals outlive ephemeral transcripts. Stored and expanded
  bytes each default to 32 MiB under `blob_limits` in `harness.yaml`, with
  a 512 MiB configuration ceiling. Directory MIME is fixed; directory roots and
  members cannot be symlinks or special files. Use a quiescent source tree.
- `blob_import`: verifies bytes and metadata, returns `kind`, `path`, `size` and recorded
  MIME when present. A safe filename is restored inside a fresh mode-0700 private
  parent with a mode-0600 child; legacy or unusable names get a generic private file.
  Pass the bare 24-digit lowercase hex key; plain `tau-blob:KEY` URIs and
  Markdown `<tau-blob:KEY>` references also work. No other arguments are needed.
  Immutable `application/vnd.tau.directory` metadata selects standard tar+zstd
  extraction into a private mode-0700 directory. Ordinary archive files remain
  files, even when their bytes match a directory export.
  Extraction permits only regular files and directories, without executable permissions.
  Results include `kind: file|directory`. Import does not renew retention or
  execute content. Pass image references directly to `view_image` for inspection.
- `edit`: uses exact-text `replace` by default. Each `oldText` target must
  match once in the original UTF-8 snapshot, and the matches must not overlap.
  Matching normalizes CRLF/CR and ignores an initial BOM. If no literal match exists,
  it tries NFKC, quote, dash and trailing whitespace normalization.
  No-op edits fail. Writes preserve untouched bytes,
  BOM, and local newline style. Results contain `edits`, `changed`, `total_bytes`.
- Legacy `edit`, selected with `shell:tool-style:edit`: replaces the 1-based
  half-open `start_line`..`end_line_exclusive` range with `newText`. Equal endpoints
  insert; EOF append uses `total_lines + 1` at both endpoints. `context_line`
  must match the original preceding line, or be empty at file start. Nonempty
  replacement text without a final line ending becomes a full line.
- `apply_patch`: apply patches in a single environment. Use new paths for add
  and move destinations. Updates search forward, trying exact matches before
  relaxing whitespace and typographic punctuation matching. Updates preserve
  the original context bytes, use the file's first line ending for new lines
  (LF by default), and terminate the last line. Editing tools send separate
  UI-only diffs; they may omit oversized diffs without affecting the edit.
- `bash` (internal `shell`): command execution with call-local `cwd`; no implicit execution timeout.
- `gpt_shell`, visible as `exec_command`: runs a shell command. Pass `cmd` and,
  if needed, a call-local `workdir`.
- `workdir`: reads the instance-local persistent cwd, or validates, canonicalizes,
  and commits a new one. A getter returns `path` without a routine availability
  header; it still reports degraded availability. This is separate from either
  command's call-local override.
- `grep`: in-process ripgrep search; no external `rg` or `RIPGREP_CONFIG_PATH`.
  `limit` caps at 2000 matches; `context` at 20 lines. It searches regular files
  and directories, not special files.
- `find`: ignore-aware glob search, at most 2000 results.
- `ls`: sorted listing, at most 2001 entries. With `limit_reached`, entries are a
  sorted filesystem-order sample, not a complete alphabetical prefix.
- `dir_lock`: manual directory update reservation.

The neutral `shell:exec:shell_command` and `shell:edit:apply_patch` tags let the
built-in ChatGPT policy re-enable those tools after disabling `shell:*`.

## Workdirs and execution

Set the matching instance's `workdir` to the project root before project work.
Run dependent calls in a later tool turn after success: sibling calls have no
workdir-first ordering. Each instance has independent, inheritable/restored
per-agent state (`ext_core-shell_cwd` for the built-in instance).
The harness includes each visible instance's remembered cwd as early tool
data, then reports changes without repeating the path in system instructions.

Every call snapshots its cwd at admission, including queued/lock-waiting calls.
Call-local overrides never change persistent state. Stale paths fail closed;
repair with an absolute setter. Cwd can select directory-scoped wrappers such as
`direnv exec .`; wrappers do not virtualize file discovery or completion.

User commands require `!instance command` or `!!instance command`; there is no
default instance. Use `!` for UI feedback alone or `!!` to also append attributed
output and wake the selected agent. In new-agent mode (`:new <role>` or a
proven-empty session), use `!!instance command` to create the agent with the
staged options and give it the command output as its first input. The agent
view uses the same capture and spill limits as `exec_command`. Inspect the
reported spill file through the same shell instance. Headless `tau send` supports
only `!`. An acceptance timeout leaves
the outcome unconfirmed: do not blindly retry. Running user commands keep idle sessions alive after UI detach,
but not through explicit shutdown/crash.

On Linux, Android and macOS, agent shell tools and user `!` and `!!` commands
use a terminal sized at 120 columns by 40 rows for direct stdout. On other
platforms, direct stdout uses a pipe. With terminal output, ripgrep can group
matches under file headings and show line numbers. Stderr uses a separate
pipe, and reads from stdin return EOF.
For machine output, redirect stdout or use `| cat`; a pipeline can mask the
upstream exit status.

Before applying `shell.extra_env`, Tau sets `TERM=dumb`, `NO_COLOR=1` and
`CLICOLOR=0` and clears inherited terminal size and color overrides.

With the pager policy enabled (the default), Tau also clears inherited `LESS`
and sets `MANPAGER` and `BAT_PAGER` to `cat` before applying `shell.extra_env`.
After applying `shell.extra_env`, Tau sets `PAGER`, `GIT_PAGER`, `GH_PAGER`,
`JJ_PAGER`, `SYSTEMD_PAGER` and `NEXTEST_PAGER` to `cat`. Set
`shell.non_interactive_pager: false` to skip the pager changes and keep the
terminal defaults. Shell startup files can override these settings. Tools can
still invoke a pager; older nextest may need `--no-pager`.

If Tau cannot allocate a stdout terminal, it falls back to a pipe.

Commands may queue; exhausted queue budgets return backpressure errors.

## Output limits

Both model shell tools accept `stream` (boolean, default true). Set it to false
to suppress intermediate command-output updates while retaining bounded final
capture, available cancellation diagnostics, and saved-output files for
completed commands. UI lifecycle progress remains enabled.

In Python `exec`, start the shell call and save its future as `f`. To read
progress before awaiting the result, use `async for event in updates(f):`
and read `event["update"]`. Then await `f` for the bounded capture. Check
`stdout` and `stderr` in the final result, since updates can omit the tail.
For stdout and stderr in observed order without stream labels, read `body`.
It can be shorter than the captured streams even when `truncated` is false.
For termination facts, read `shell_process_facts`. A nonzero exit is a command result.

Model shell output is an ordered source stream, separate from completion
receipts. Pending output flushes after 15 seconds of inactivity or 30 seconds
from its first pending bytes, whichever comes first; silence sends no update and size
limits never cause an early flush. Actual completion flushes the final tail.
Use the background placeholder's `tool_call_id` to wait for or cancel that call
before source arrives. Its status is `running-in-background` unless an `exec`
snippet was still queued at handoff. Then the placeholder reports
`status: queued-in-background`, `vm_id` and the `active_tool_call_id` of the
snippet running on that VM at handoff. A
successful cancellation request returns empty text; completion remains separate.
Use `cancel` with the returned call ID and optional `timeout` seconds to set or
replace a harness-owned cancellation delay, measured from harness acceptance.
The default is zero, which requests immediate cancellation. Once effective, the
request cannot be retracted; the shell still reports its actual terminal.
Backgrounding and `wait` do not extend or reset that schedule.
An ordinary exit displays `exit: N`, including `exit: 0`. The structured
result keeps `shell_process_facts.exit_code`. Both shell tools display records
in observed order without stream labels. Python groups stderr before stdout if the ordered body is incomplete or edited.
Ordinary lines are bare. Exceptions use
trailing flags such as `[crlf]`, `[cr]`, and `[invalid-utf8,no_nl]`. Literal text
can look like a flag; use structured fields for programmatic checks.
`no_nl` indicates that the segment ends without a source newline, not
process EOF. Later output from the same pipe can continue the segment across
updates or intervening output from the other pipe. A CR held across a batch
boundary may complete a previous segment with an empty `crlf` or `cr` segment.
The agent can react while the process is alive, but output never interrupts
active inference. `wait(complete_only: true)` masks nonterminal tool wakeups for
that agent while preserving capture and unrelated activating input.

Accepted updates are limited to 8 KiB each and 64 KiB/64 updates per call, with a
separate bounded final diagnostic capture. Tau drains excess output, retains
recent text, and reports omissions; overflow does not cancel the command.
`wait` returns a successful receipt with `cause` (the source call ID) and
`outcome` (`completed`, `error`, or `canceled`), without a copy of the output.
The `tool_output` tool can page retained accepted text, but cannot recover
omitted raw output.
Inspect oversized shell output using
ordinary shell commands and the terminal's temporary-file path header. Existing
best-effort compaction transcript archives support historical inspection of
accepted text; neither route recovers omitted raw bytes or expired files.

Inside `exec`, numbered `read`, `ls`, `find`, `grep`, and coordinate `edit` mismatch
recovery use a 1 MiB limit for rendered UTF-8 text in place of the direct-call
preview limits. Count request-limit notices and the mismatch diagnostic toward
that limit. Input, range, match, entry, and context limits still apply.
`grep` keeps long headings and lines; `find` and `ls` keep path records whole.
Only overflow of the selected string triggers a request for a temporary file.
On overflow, the string contains a prefix and saved-output metadata with the
path or a notice that saved output is unavailable.

Other direct inspection/edit-recovery/user-command surfaces cap visible output at 10 KiB;
model `bash`/`exec_command` additionally cap their producer-side aggregate at
15 KiB and, where applicable, 2,000 lines. The harness's bounded final source
capture is separate from that aggregate.

In `exec`, `stdout` and `stderr` preserve decoded text and line endings
without labels. Together, the two fields retain up to the first 1 MiB of text
in decoder emission order. `truncated` reports whether output exceeded that limit, and
`valid_utf8` covers both streams, including omitted bytes. `body` remains the
bounded ordered rendering. The shell requests a temporary file for the ordered
rendering only when the split streams exceed the shared limit.

Native truncation includes totals. Completed direct commands also expose saved
output when the smaller final harness capture omits bytes or earlier live batches
leave only a terminal tail. Saved and delivered records preserve the observed
pipe-segment order, which does not establish cross-pipe write chronology.
The saved rendering is capped at 16 MiB:
`full_output_path` means complete; `saved_output_path` with
`saved_output_truncated: true` and `saved_output_bytes` means incomplete.
`saved_output_unavailable: true` means no private saved file could be created.
Files expire after both 32 later relevant calls and about 15 minutes, with cleanup
on the next relevant call; graceful shutdown removes them.
Compact tool rows mark truncation or limits. Full tool displays add selected
recovery paths and completeness facts without repeating captured output.

## Directory locks

`dir_lock.enable` defaults false. When enabled, file edits acquire automatic
locks. Shell calls become read-write only while the agent holds a manual lock
covering the effective cwd; otherwise they are read-only and do not wait on update
locks. With locking disabled, shell calls run read-write.

When the tool description advertises response ordering, issue direct calls to
the same shell instance in one response: update, parallel work, unlock. Each
`dir_lock` waits for earlier calls to finish, including background calls.
Later calls wait for `dir_lock` to succeed. Ordinary work failures still allow
cleanup. If a barrier fails or is canceled, the shell skips the remaining
calls, including unlocks. Recover any lock that remains held in a new response.
Other responses, nested `exec` calls, other agents, and detached processes are
outside this ordering scope. The harness dispatches `wait` last.

`dir_lock.enforce_ro_bind` defaults true: while locking is enabled, read-only
shell calls require a read-only bind mount of cwd and fail if isolation cannot
be installed. Disabling it makes read-only mode advisory. Backend `"memory"`
coordinates one process; `"filesystem"` with optional private `state_dir`
coordinates same-user processes on one host.

Manual reservations and running tools' automatic guards have separate lifetimes.
`dir_lock(unlock)`, owner unlock, and `:shell-dir-force-unlock DIRECTORY` release
only manual reservations. They neither cancel tools nor release running guards;
backgrounding or changing cwd does not move those guards.

Tau releases a delegate/side agent's manual reservation when its tracked start
operation finishes, even if the agent remains loaded. Reacquire before resumed
mutations; a recovery summary does not prove ownership.

On cold resume or agent reload, the shell may warn you about a previous manual
grant and name its directory. The shell aims to notify you once per grant and
does not reacquire the lock. Reacquire it before continuing work that needs it;
silence does not establish ownership.

For immutable long-running work that needs no checkout, launch the built
executable from a dedicated task directory outside the source tree, with outputs
and any required manual write lock there. Do not use another cwd to hide checkout
writes. Ancestor/descendant paths overlap: editing directly under `/tmp/public`
can conflict with a writer in a child directory.

`apply_patch` locks source and destination paths, including absolute targets.
Create dedicated scratch parents first; a missing parent may cause a lock on its
deepest existing ancestor. Split unrelated source/scratch edits.

Lock-wait progress names requested directories and, when known, the blocking
owner/directory/kind. Contact that owner and check running work before unlocking.
Blocked explicit `dir_lock(update)` also emits one nonterminal header-only source
with `status: waiting` and a bounded admission snapshot: `blocker_agent`,
`blocker_directory`, and `blocker_kind` (`manual_lock`, `automatic_lock`, or
`earlier_queued_request`). It names one actual overlapping ancestor or descendant,
which may not be the only blocker. The snapshot may be stale; it does not prove
current ownership.
Success still waits for acquisition, and automatic mutators keep UI-only
diagnostics. Ordinary tool header/payload text and harness-injected provenance
envelopes are separate layers; producers do not author context envelopes.
If something interrupts your wait or await, collect the terminal outcome
separately.

## Instructions and skills

Discovery stacks user `AGENTS.md`/`AGENTS.*.md` from
`$HOME/.config/agents/`, `$HOME/.config/agents.local/`, `$HOME/.agents/`, and
`$HOME/.agents.local/`, plus cwd ancestors and their `.agents.local/` files.
Skills come from project `.agents/skills`/`.agents.local/skills` and those four
user roots' `skills` directories. XDG user-skill names beat alternate-root
duplicates before modified-time collision resolution. `.local` roots suit
machine-specific files.

Agent initialization uses remembered/inherited/restored cwd. A persistent setter,
even to the same path, refreshes that instance's project discovery; getters and
call-local overrides do not. Dependent inference and `:skill` expansion wait for
installation. After tool results, the harness delivers each new or updated
instruction file in a separate `agents_md` envelope and groups catalog entries
in one `skills` envelope, without a separate turn. It compares each item with its
latest delivered content: changed or reverted items carry full content and
updated markers; unchanged returns and removals are silent. Scan failure removes
stale project input but preserves
user/other-source input; use an absolute or same-path setter to repair it.

Skill metadata supports `user-invocable`, `disable-model-invocation`, and
`argument-hint`. `disable-model-invocation` hides the skill from model discovery
and implies user invocation. `:skill <name> [args]` or `:skill:<name> [args]`
uses the selected agent's frozen discovery snapshot.

Skills and AGENTS files accept YAML lists `only-roles`, `only-role-groups`,
`except-roles`, `except-role-groups`. Allow dimensions form a union; exclusions
win. Missing allow lists admit everyone; explicit empty lists match nobody.
Names match actual roles/groups exactly. Winners are chosen before filtering;
hiding one never exposes a duplicate. Eligibility freezes at initialization or
project refresh, while later loads read current bodies. Malformed filters warn
and fail open. These filters are not ACLs. Discovery follows symlinks: trust the
project's instruction and skill files before running Tau there.

## Share a live socket

On Unix, opt into machine sharing first (see docs/sharing.md). Grant
`core-shell` in `sharing.socket_publish` and/or `sharing.socket_connect`.
For publishing, set `extensions.core-shell.config.socket_publish: true` and
remove the old `socket_targets` key. You can publish any reachable absolute
Unix stream socket path or TCP destination. TCP targets require a nonzero
port and accept hostnames and non-loopback IP addresses. Bracket IPv6
addresses and use a numeric scope ID if needed. The extension process
resolves names and dials on each open. Sandbox the extension itself to limit
its reach; sandboxing its commands leaves the socket tools with the
extension's access.

For connecting, set `extensions.core-shell.config.socket_forward: true`. Use
`enable_tools` to grant the role the tools for each direction it needs, plus
`socket_close`. These tools are off by default.

`socket_expose(target)` returns a secret `socket` reference. Send it only to
the intended recipient. The holder can use it repeatedly to connect through
the publishing extension. Transcripts and providers may retain it.
`socket_forward(socket)` returns a local Unix `path` that anyone with
filesystem access to it can use. Both tools return an owner-only `handle`.
Call `socket_close(handle)` after use.
Agent unload or shell exit revokes handles. Replay doesn't restore them.

## Forwarded providers

On Unix, `extensions.core-shell.config.forwarded_providers: [provider-builtin/development]`
exposes that publisher's `development` export on the shell host. Select up to
eight exact publisher/export pairs with unique export names. The shell sets
`TAU_FORWARDED_CONFIG_DIR` for model and user commands, overriding `extra_env`.
If forwarding is disabled, the shell clears inherited values. Read
`endpoints.json` in that directory for active Unix sockets. Attachments can
appear after startup. Reload when an export is replaced: the old paths stop
working. Processes with socket access share the grant and limits.

To list providers for Chat Completions v1 or ChatGPT v1, run
`tau --harness-config-dir "$TAU_FORWARDED_CONFIG_DIR" provider list`.
For ChatGPT, check `lite_models` in
`providers/provider-builtin/<export>.json` under that directory. The receiving
Tau can use Lite only in exclusive code mode and only if the exact model ID
appears in `lite_models` at every hop. Otherwise it uses Standard.
See `tau-self-knowledge-ext-provider-builtin` for HTTP and usage examples, and
`docs/providers.md` for evaluation with independent configurations and scopes.

## Configuration

```json5
extensions: {
  "core-shell": {
    config: {
      working_directory: "/srv/project",
      shell: {
        command: "bash",
        prefix: ["nix", "develop", "-c"],
        allowlist: [
          { workdir: "/srv/project/**", command: "cargo *" },
          { workdir: "/srv/project", command: "jj status" },
          { workdir: "/srv/project/**", command_regex: "jj (?:log|show [a-z]{6,32})" },
        ],
        user_command_timeout_secs: 3600,
        non_interactive_pager: true,
        extra_env: { PATH: "/custom/bin:/usr/bin" },
      },
      dir_lock: { enable: false, backend: "memory", enforce_ro_bind: true },
    },
  },
}
```

`working_directory` sets startup cwd, never restored agent state; late changes
are rejected. Execution uses `<command> -c <user command>` after `shell.prefix`.
The default command is `bash` on PATH for the `bash` tool and `sh` for
`exec_command` and user commands. An explicit `shell.command` overrides both.
`extra_env` overrides inherited values and the terminal and pager defaults;
empty values remove variables. With the pager policy enabled, only the six
protected pager variables (`PAGER`, `GIT_PAGER`, `GH_PAGER`, `JJ_PAGER`,
`SYSTEMD_PAGER` and `NEXTEST_PAGER`) are set afterward.
`user_command_timeout_secs` affects user commands only; model tool calls use
harness-owned cancellation scheduling.

`allowlist` is a guardrail, not a sandbox. Omission permits all commands; `[]`
denies all model/user shell commands. Each rule requires canonical absolute
`workdir` plus exactly one whole-string, case-sensitive `command` glob or Rust
`command_regex`. Both must match. Workdir `*` stays within one component; `**`
crosses components. Command globs treat separators/newlines as ordinary
characters. Regexes have implicit absolute anchors; omit `^...$`.
Case-insensitive flags are invalid.

Limits: 32 rules, 2,048 authored UTF-8 bytes per pattern, 262,144 compiled bytes
per matcher, optional `description` up to 1,024 bytes. Descriptions appear in
model guidance/denials: do not include secrets. Rules do not inspect shell syntax,
wrapper argv, environment, `PATH`, or resolved executables, and do not cover
in-process `grep` or unrelated subprocess systems.
