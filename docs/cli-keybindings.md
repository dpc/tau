# CLI keybindings

Keep this document in sync with
`crates/tau-config/config/built-in.cli-bindings.yaml`, prompt-local action
handling in `crates/tau-cli-term/src/lib.rs` and
`crates/tau-cli-term-raw/src/lib.rs`, application action handling in
`crates/tau-cli/src/chat.rs`, built-in completion triggers in
`crates/tau-cli-term/src/completion.rs` (`CompletionRules::built_in()`), and the
sample `config/cli.yaml`.


## Tool visibility

Use these settings to choose what you see in the verbose transcript:

- `:set show-tools <mode>` controls top-level harness calls, including `exec`
  and `wait`.
- `:set show-codemode-tools <mode>` controls calls made from inside Python.

Both settings accept `off`, `summarize-turn`, `summarize-prompt`, `compact`
(headers only), and `full` (headers and payloads). Each summary counts calls
from its own category only.

Calls from inside Python follow `show-tools` by default. Run
`:set show-codemode-tools inherit` to restore that behavior. To set a default
in `cli.yaml`, give `show_codemode_tools` a mode. Leave the key unset or set it
to `null` to inherit. Tau saves changes you make with `:set` in `cli.json`.

The compact transcript view overrides both settings. In that view, you see
only the headers of ordinary running calls. The view hides completed calls and
tool summaries. You see exclusive `exec` only in the verbose view with
`show-tools=full`.

Text from `print_user` and final answers from `finish` appear as conversation
output regardless of either tool visibility setting.


## Helix-style editing

Run `:set editing-mode helix-dpc` to switch to Helix-style editing without
restarting. Run `:set editing-mode default` to return to ordinary editing and
restore your configured `bar_cursor` shape. Tau saves your choice in `cli.json`
and uses it on the next launch in place of `editing_mode` in `cli.yaml`.
Without a saved choice, Tau uses your layered CLI configuration, which
defaults to ordinary editing.

In Helix-style editing, you start in Insert with a steady bar cursor
**between** characters. By default, the live prompt shows a bold `○` in
Insert, a cyan `◌` in Normal, and `◍` in Select. In Select, Tau uses the
theme's selection background color for the symbol (gold in `tau-dpc`). If
the theme has no selection background, Tau underlines the symbol. When space
allows, you also see the symbol above scrolled input.

In `cli.yaml`, set `prompt_symbol` for Insert, ordinary editing, and queued
prompts. Set `normal_prompt_symbol` for Normal and `select_prompt_symbol`
for Select. These two settings affect only the live prompt.

Press `Esc` to leave Insert. In Normal, horizontal and other selecting
motions start a new selection. From `|one two`, `wd` leaves `|two` and `ed`
leaves `| two`. `ll` selects only the second grapheme; `2l` selects both.
In Normal, `j`/`k`, `ge`, and `gg` with a line number move the bar without
selecting text. In Select, you extend the selection from a fixed anchor.

Selections can persist in Normal. Selected text is bold and underlined by
default. In `tau-dpc` it appears in black on gold. In any mode, selecting only
newlines draws a horizontal line through the prompt symbol. With nothing
selected, `d`, `c`, `y` and `r` act on the grapheme to the right of the bar. At the end of the
prompt, with nothing selected, these keys do nothing.

| Keys in Normal or Select | Action |
| --- | --- |
| `v` | Start Select at the bar, or return to Normal keeping the selection. |
| `;`, `Alt-;` | Collapse the selection to the bar, or swap its ends. |
| `h`, `l`, Left, Right | Move one grapheme, including across lines. |
| `j`, `k`, Down, Up | Move by wrapped rows within the prompt; clear selection in Normal. |
| `w`, `b`, `e` | Next word start, previous word start, next word end. `W`, `B`, `E` group punctuation with words. |
| `f`, `F`, `t`, `T` then a character | Find the character forward or backward. Include it with `f` or `F`, or exclude it with `t` or `T`. |
| `gh`, `gl`, `gs` | Line start, end, first nonblank. The cursor-start/end bindings (Home/End and `C-a`/`C-e`) use line boundaries too. |
| `gg`, `ge` | Select to prompt start, or jump to the last line (skip the trailing empty line). A numbered `gg` jumps to that line. |
| `x`, `%` | Extend by whole lines, or select all. |
| `i`, `a`, `I`, `A` | Insert at the bar (`i` and `a`), first nonblank (`I`), or line end (`A`). |
| `d`, `c`, `y` | Delete, change (delete and enter Insert), or copy. All three save text in one terminal-local register. |
| `r` then a character | Replace each selected grapheme with that character. |
| `p`, `P` | Paste the register at the bar and select the inserted text. Text ending in a line break goes at the start of the current line. |
| `u`, `U` | Undo, redo. |

Use a count up to 9999 before `h`/`l`, `j`/`k`, word motions, find or till
motions, `x`, or `p`/`P`. Before `gg`, the count gives the line number.
You can paste up to 16 MiB with a repeat count.

Tau clears and disables the register for drafts containing a recognized
sensitive command (`:email auth google finish` or `:gccp connect`), even if
you later edit away the command prefix.

Each press of `Esc` takes the first applicable action: dismiss completion or
cancel a pending key sequence, return to Normal, or invoke Tau’s usual Escape
action.

Configured bindings take precedence. You can still submit, queue, insert
explicit newlines, use history shortcuts and paste from your terminal. Type
Tau commands like `:help` in Insert, the only mode with completion. In
Normal and Select, unsupported printable keys do nothing.

## Built-in bindings

| Key | Action | Description |
| --- | --- | --- |
| `Enter` | `queue-prompt` | Queue the prompt without interrupting existing work, or accept a previewed completion. |
| `C-Enter` | `submit-prompt` | Submit the prompt with zero delay, or accept a previewed completion. |
| `C-c` | `clear-or-cancel-prompt` | Clear a non-empty prompt, or request prompt cancellation on a second press when empty. |
| `C-d` | `prompt-eof` | Signal EOF when the prompt is empty. |
| `C-a`, `Home` | `cursor-start` | Move to the beginning of the prompt. |
| `C-e`, `End` | `cursor-end` | Move to the end of the prompt. |
| `C-u` | `kill-to-start` | Kill from cursor to the beginning of the prompt. |
| `C-w` | `kill-word-left` | Kill the word before the cursor. |
| `Backspace` | `delete-backward` | Delete the character before the cursor. |
| `Delete` | `delete-forward` | Delete the character after the cursor. |
| `Left`, `Right` | `cursor-left`, `cursor-right` | Move by one character. |
| `Up`, `Down` | `cursor-up`, `cursor-down` | Cycle completion candidates, move/scroll within capped multiline input, then step prompt history at the input edges. |
| `Esc` | `escape` | Dismiss the completion menu if open, otherwise surface Escape. |
| `C-b` | `agent-pick` | Pick a currently active agent with optional `fzf`. |
| `C-f` | `shell-prompt-insert` | Pick a file with `fzf`, preview the highlighted file, and insert it at the cursor. |
| `C-h` | `agent-previous` | Cycle backward through active existing agents. |
| `C-l` | `agent-next` | Cycle forward through active existing agents. |
| `C-k` | `prompt-previous` | Move to the previous prompt/history entry. |
| `C-j` | `prompt-next` | Move to the next prompt/history entry. |
| `C-r` | `prompt-history-search` | Search past prompts with `fzf`, preview the highlighted prompt, and replace the current prompt with the selected prompt. |
| `C-t` | `shell-prompt-insert` | Search files with ripgrep through `fzf` and insert the selected path. |
| `C-v` | `verbose-mode-toggle` | Toggle between the compact conversation view and the verbose activity and performance transcript. |
| `Tab` | `cycle-role` | Cycle roles within the current role group. |
| `BackTab` / `Shift-Tab` | `cycle-role-group` | Restore the last selected role in the next group if it’s still available; otherwise select the group’s first role. |
| `C-p`, `C-Up` | `prompt-previous` | Move to the previous prompt/history entry. |
| `C-n`, `C-Down` | `prompt-next` | Move to the next prompt/history entry. |
| `C-z` | `prompt-undo` | Undo the last edit in the current prompt/history entry. |
| `C-y` | `shell-prompt-insert` | Pick a jj change or git commit with `fzf` and insert its id at the cursor. |
| `C-o`, `C-g` | `shell-prompt-edit` | Edit the current prompt with `$TAU_EDITOR`, falling back through `$EDITOR`, `$VISUAL`, `hx`, `vim`, `vi`, then `nano`. |
| `C-O` | `shell-prompt-edit-chat` | Edit the prompt with the complete durable Markdown conversation below the trailer marker. If your terminal reports bare `^O` without Shift, you keep ordinary `C-o` and can use `:prompt respond-history` to edit with the conversation. |

Terminals that send byte `0x08` for Backspace may report it as `C-h`, switching
agents instead of deleting text. Configure Backspace to send DEL (`0x7f`), or
override the `C-h` binding on such terminals.

## Built-in prompt completion triggers

Typing any of the following word-leading prefixes at the prompt triggers inline
completion:

| Prefix | Behavior |
| --- | --- |
| `@` | Active agent ID completion. |
| `&` | Running session ID completion, with each session's project root shown as context. A token containing `/` is left unchanged so completion cannot erase an existing `/@agent` suffix. |
| `./` | Directory prefix matching in the current directory. Configure `complete_path_fuzzy` to prefer fuzzy git-tracked/unignored file matches for this prefix. |
| `../` | Directory prefix matching in the parent directory. |
| `:` | Intrinsic command/action completion when it is the first non-whitespace character; `::text` submits literal `:text`. |
| `/` | Filesystem path completion for leading absolute paths and path tokens later in a prompt. |
| `~` | Directory prefix matching in the home directory; accepting it retains the tilde form. |
| `~/` | Directory prefix matching in the home directory. Previewing or cycling keeps `~/...`; explicit acceptance replaces only the completed token with the full `$HOME` path. |

`@...` and `&...` are ordinary prompt text. Completion inserts the exact ID and
does not add routing behavior or a trailing space.


## Built-in editing keys

The default binding file maps these keys to named actions. When no configurable binding matches, raw fallback behavior applies. The built-in `Enter` binding queues the prompt; bind `Enter` to `submit-prompt` for immediate readiness or `insert-newline` for the raw editing fallback. Existing custom mappings keep their configured actions.

Queued prompts can start an idle agent or wake its sole input-only `wait`, but
cannot independently interrupt inference, foreground tools, or running background
calls. Bare `wait()` waits for background work and is not input-only. An
independently authorized continuation may still ingest queued text while other
background calls run. `submit-prompt` requests zero delay at the next legal cut;
it does not cancel an active inference. Unlike omitted delivery advice, it does
not wait through the default five-second grace for an exact tool wait.

| Key | Behavior |
| --- | --- |
| `Enter` | Insert a newline when not bound; queues by default via the built-in binding. |
| `C-Enter` | Submit the prompt. |
| `Shift-Enter`, `Alt-Enter` | Insert a newline. |
| `C-d` on an empty prompt | Exit this UI when no agent/session work is in progress; otherwise print a notice to use `:quit-session` to terminate the session. |
| `C-c` on an empty prompt | Arm cancellation and print `Press Ctrl-C again to cancel the current response; use Ctrl-D to exit`; a second consecutive `C-c` cancels. |
| `C-c` on a non-empty prompt | Clear the prompt; undoable with `prompt-undo`. |
| `C-a` / `Home` | Move to the beginning of the prompt. |
| `C-e` / `End` | Move to the end of the prompt. |
| `C-u` | Kill from cursor to the beginning of the prompt. |
| `C-w` | Kill the word before the cursor. |
| `Backspace`, `Delete` | Delete text around the cursor. |
| Arrow keys | Cycle completion candidates, move/scroll within capped multiline input, then step prompt history at the input edges. |
| `Shift-Tab` | Cycle completion candidates backward when a completion menu is open; this takes precedence over configured `BackTab` bindings. Otherwise this is configurable as `BackTab`. |
| `Esc` | Dismiss the completion menu. |


## Configurable actions

Bindings live under `cli.bind` in config. The built-in bindings are merged below user bindings, so configuring one key does not remove the rest.
Control-letter bindings are case-sensitive: for example, `C-b` means Ctrl+B
without Shift, while `C-B` means Ctrl+Shift+B. Canonical
`M-<ascii-character>` denotes an exact Alt-only character event; the uppercase
`M-` prefix and exactly one ASCII suffix character are required. For example,
`M-a` means Alt+A and works with both Crossterm Alt events and the legacy
terminal `ESC a` encoding.

Tau does not reserve a Meta chord by default. Explicit user bindings may use
Meta chords or `C-B` on terminal paths that preserve Shift.

Type `:action` followed by a space to see the binding actions
available from command mode.

Ctrl-V previously had no raw editing action in Tau: it was neither literal-next
nor the bracketed-paste path. The built-in `C-v` binding now toggles verbose
mode. Terminal bracketed paste remains a distinct paste event and is unchanged;
users may override `C-v` like any other built-in binding.

- `queue-prompt` — queue the current prompt without independently interrupting existing work, or accept a previewed completion without queueing.
- `submit-prompt` — submit the current prompt with zero delay at the next legal scheduling cut, or accept a previewed completion without submitting.
- `insert-newline` — insert a newline at the cursor.
- `prompt-eof` — signal EOF when the prompt is empty.
- `clear-prompt` — clear a non-empty prompt.
- `clear-or-cancel-prompt` — clear a non-empty prompt, or arm/trigger cancellation on an empty prompt.
- `cursor-start` / `cursor-end` — move to the beginning or end of the prompt.
- `cursor-left` / `cursor-right` — move one character left or right.
- `cursor-up` / `cursor-down` — cycle completion candidates, move vertically/scroll locally in capped multiline input, or step prompt history after reaching the input edge.
- `move-up` / `move-down` — move vertically inside multiline input only.
- `delete-backward` / `delete-forward` — delete around the cursor.
- `kill-to-start` — kill from cursor to the beginning of the prompt.
- `kill-word-left` — kill the word before the cursor.
- `select-completion-next` / `select-completion-previous` — cycle completion candidates when the menu is open.
- `accept-completion` — accept the previewed completion candidate when available.
- `dismiss-completion` — dismiss the completion menu when open.
- `escape` / `backtab` — surface Escape or BackTab to the outer UI.
- `prompt-previous` — move backward in prompt history, bypassing prompt-local scrolling.
- `prompt-next` — move forward in prompt history, bypassing prompt-local scrolling.
- `prompt-undo` — undo an edit in the current prompt/history entry.
- `prompt-redo` — redo an undone edit in the current prompt/history entry.
- `fast-toggle` — toggle fast mode without editing the prompt draft.
- `verbose-mode-toggle` — switch between compact and verbose transcript views
  for the current process. Verbose mode follows the configured `show-*` settings.
  In compact mode, you see one payload-free line per ordinary running tool.
  Compact mode hides thinking, completed tools, and turn stats. You see exclusive
  codemode `exec` only in verbose mode with `show-tools=full`.
  Also available as `:action verbose-mode-toggle`.
- `cycle-role` — cycle roles within the current role group.
- `cycle-role-group` — restore the last selected role in the next group if it’s still available; otherwise select the group’s first role.
- `agent-previous` — cycle backward through active existing agents.
- `agent-next` — cycle forward through active existing agents.
- `agent-pick` / `agent-pick-all` — invoke `fzf` directly over a bounded
  current-session agent snapshot. The active picker admits unconditional
  `active` agents and running `active_auto` agents; the all picker also admits
   idle `active_auto` and explicitly suspended agents. Both project current
   work phase and running state as compact emoji, retain the task title, omit
   lifecycle and role, and revalidate the selected id. See the linked picker
   documentation for the exact legend.
  Cancel, failure, and stale selections preserve the current transcript and
  prompt draft. Selection alone preserves navigation mode; a later accepted
  visible prompt to that selected existing agent makes it `active`. See
   [Listing and picking agents](list-agents.md).
  By default, `C-b` runs `agent-pick`, and `agent-pick-all` has no binding.
  In command mode, use `:action agent-pick` or `:action agent-pick-all`.
- `prompt-history-search` — feed indexed prompt-history rows
  (`<index>\t<single-line summary>`) to `command`; bounded original-prompt
  previews are also written under `$TAU_PROMPT_HISTORY_DIR/<index>`. Replace the
  prompt with the selected row's original prompt. The current draft is recorded
  for `prompt-undo` before the picker opens. History search uses the newest 200
  non-empty prompts, truncates row summaries to 240 characters, and caps preview
  files to 64 KiB each / 1 MiB total before launching the picker.
- `shell-prompt-insert` — run `command` and insert stdout at the cursor.
- `shell-prompt-edit` — run `command` with the current prompt in
  `$TAU_PROMPT_PATH` and replace the prompt with the edited file content. When
  Tau adds its `TAU trailer` marker, text below the marker is ignored unless it
  changed during editing: changed trailer text is shown under `Previously edited
  text below TAU trailer` on the next editor open so you can manually move it
  above the marker. Leaving the trailer unchanged clears old recovery. Deleting
  the marker makes the whole file prompt-owned and also clears old recovery.
- `shell-prompt-edit-chat` — open the ordinary external editor with the selected
  durable agent's complete Markdown conversation below the trailer marker.

## Prompt-history persistence

Tau updates the current process's prompt navigation immediately. Persistence
uses a bounded best-effort FIFO worker: admission queues a copy, not a durable
write. If its item or byte limit is full, Tau drops the newest history entry
instead of delaying prompt submission. Tau neither flushes nor fsyncs these
writes, and it does not drain the worker on exit. See
[SECURITY.md](../SECURITY.md#prompt-history-persistence) for the complete
cooperative multi-process file contract.

`shell-prompt-insert` and `prompt-history-search` capture at most 1 MiB of
stdout and discard stderr. External editors inherit terminal stdio. Explicit
prompt shell actions, external editors, and the agent picker have no runtime
limit. Automatic `complete_with_command` commands capture at most 256 KiB of
stdout, discard stderr, and time out after 10 seconds. Failures are shown as
local prompt/completion notices rather than submitted to the agent.
