# ARCH-tau-cli-term: tau-cli-term architecture

`tau-cli-term` owns high-level prompt behavior: completion rule selection,
prompt shell actions, prompt-history search, and editor integration. The lower
`tau-cli-term-raw` crate owns raw terminal input state, rendering, redraw
suppression, and pause/resume of terminal mode. `tau-cli-picker` is the small
standalone picker UI used by configured commands.

Native clipboard export reserves attachment authority before asynchronous
download. Ordinary window focus changes leave PTY ownership, admitted clipboard
capability, authorized paste, and an explicit export's reservation and acknowledgment
ownership intact. After an unsupported or expired probe, the raw TUI probes
again on focus gain if native mode is disabled and there is no live probe,
clipboard acquisition, or blocked handoff.
The sole raw redraw owner admits one bounded packet after the
ordinary frame/control flush, outside
captured redraw passes. Cancellation and packet admission share the state lock,
never held during I/O; an admitted packet must
finish intact. A commit already admitted when cancellation wins has an unknown
outcome until a matching native acknowledgment. Handoff retains the existing
output drain and input fence; its decision budget does not interrupt a blocked
output syscall. Clipboard ingress and export cannot own transfers concurrently.
One optional nonblocking retirement observer registers under the reservation
lock; every removal wakes the download owner, including cancellation before
output and acknowledgment before the admitted commit flush returns.

## Command-mode boundary

`tau-cli-term` recognizes `:` at the first non-whitespace position as Tau's
intrinsic command-mode prefix. This rule is not configurable and takes
precedence over configured completion rules. A doubled prefix (`::`) is a
literal-prompt escape: the high-level terminal canonicalizes it to one leading
colon in prompt history and replaces the raw terminal's last submitted entry
with that canonical spelling. `tau-cli-term-raw` remains syntax-agnostic:
the application supplies the redaction policy for its navigation history.
The high-level terminal also exposes a syntax-agnostic operation that replaces
its most recent search-history entry and the raw terminal's matching navigation
entry together. This lets `tau-cli` substitute an approved safe presentation
without teaching either terminal crate action-specific syntax.
Each attachment retains independent newest suffixes of raw navigation and
high-level search history (1,000 nonempty entries and 16 MiB of primary UTF-8
text each); this in-process retention neither writes disk nor bounds active input.
Routing and typed literal provenance belong to `tau-cli`, as specified by
[`SPEC-tau-cli-command-mode`](../../tau-cli/specs/SPEC-tau-cli-command-mode.md).

## Subprocess ownership

Subprocess ownership lives in `src/bounded_command.rs`.

- The raw terminal owns one retained cooperative poll/read helper. Before any
  foreground callback or interactive exit, it proves that helper terminated;
  after native clipboard admission it additionally requires a complete fresh-ID
  dot-metadata response ordered after mode-off. A two-second decision budget
  fails closed without an unbounded helper join. Failed handoffs retain Tau's
  draft and ordinary input, disable native clipboard admission, and require
  explicit retry; preserved old requests cannot launch later automatically.
  Unsupported terminals need no clipboard fence. This bounds the decision, not
  terminal-output syscalls or crossterm's internal parser work; a late helper
  retains input ownership until normal input consumption retires it.
  Normal quit shares this boundary but does not clear the editor canvas:
  terminal features are released, input stays parked, and shutdown still renders
  the final retained content and places the cursor below it. External callbacks
  remain fully redraw-muted through teardown.
- Built-in path and fuzzy-path completion never spawn local helpers or inspect
  the terminal host's filesystem. Rule selection calls the application's
  nonblocking completion cache; `tau-cli` owns asynchronous endpoint requests.
  See [SPEC-extension-owned-shell-interaction](../../../specs/SPEC-extension-owned-shell-interaction.md).
- The built-in agent picker starts `fzf` directly with fixed arguments and
  bounded stdin/stdout. It appends one terminal-width-aware, Unicode-width
  presentation field to each stable TSV row, including two-display-column work
  status/current-turn emoji prefix in `<work-emoji><turn-emoji>` order plus the nine-character-wide `$self/$subtree`
  cost pair. It omits the picker-constant live lifecycle and redundant role,
  asks `fzf` to show only the presentation field,
  and removes it from the accepted row. It uses foreground process-group
  ownership and the same raw-mode pause/resume guard as other
  terminal-releasing actions; agent/session interpretation remains in `tau-cli`.
- User-configured `complete_with_command` and prompt shell actions use
  `ProcessOwnership::ForegroundProcessGroup`: Tau first releases raw terminal
  mode, starts the command in an owned process group, hands that group the
  controlling terminal foreground pgrp, then restores Tau's pgrp before
  raw-mode/redraw resume. The handoff first requires the terminal foreground
  group to equal Tau's actual `getpgrp()`; an initial mismatch is attachment-fatal
  rather than becoming the restoration target. `tcsetpgrp` is guarded against
  `SIGTTOU`. Both captured and inherited-stdio runners check restoration after settling the child and
  preserve the child outcome or failure alongside any restoration failure.
  Restoration retries only `EINTR`; after another `tcsetpgrp` failure, Tau also
  accepts only the terminal already naming Tau's actual process group as confirmed ownership.
  If Tau still cannot confirm that it regained foreground ownership, the affected
  interactive attachment remains paused and exits without raw input or redraw;
  the process-group handle's Drop restoration is only a best-effort fallback.
- Bounded command monitoring is event-driven, not poll/sleep based. Captured
  output commands use one monitor channel fed by the direct-child waiter thread,
  stdout reader thread, and optional stdin writer thread. The monitor blocks on
  that channel with a deadline for automatic command completion. Explicit
  prompt actions and the agent picker wait with no wall-clock deadline.
  Timeout, stdout overflow, stdin failure, and inherited-pipe failure remain
  process-group cleanup paths.
  After the direct child exits, short bounded post-exit waits for stdout/stdin
  pipe closure remain intentional so Tau can detect descendants that inherited
  prompt-owned pipes without waiting indefinitely.
- Foreground editors inherit the terminal's stdio and wait for the editor command
  to exit without a wall-clock deadline. This applies to prompt edits and to
  editors opened on files.

## External-editor prompt trailer

Prompt edit actions write the current prompt to `$TAU_PROMPT_PATH` and, when
context exists, append an exact `TAU trailer` marker line followed by read-only
conversation context. Only when Tau appended a trailer does an exact marker
line end the prompt on editor exit. Without a generated trailer, or if the
marker line is deleted, the whole file is treated as prompt text.

The shared `EditorContext` mutex is consumed by `tau-cli-term` when constructing
the editor file, but `tau-cli` owns choosing which currently viewed/no-agent
conversation context is published into it. When the edited below-marker trailer
differs from the exact trailer Tau generated for that editor session, Tau stores
the edited trailer in memory and renders it below the marker on the next editor
open. Unchanged trailers and deleted marker lines clear that recovery. Recovery
text remains below the marker and is never submitted unless the user manually
moves it above the marker.

## Remote completion cache

`CompletionData` exposes a transport-neutral callback for instance and path
suggestions. The callback returns already-cached candidates; it must not wait on
remote replies. The application refreshes completion when a bounded asynchronous
reply arrives. Local intrinsic action, agent, and session completion retains its
existing precedence, as do explicit terminal-owning custom commands.
