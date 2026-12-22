# SPEC-tau-cli-command-mode: Command mode

## Record justification

Command-mode behavior spans input parsing and completion, local CLI state,
protocol request construction, harness-owned execution, and renderer feedback,
so no single owning module can state command ownership and cross-boundary
behavior coherently.

The terminal input loop has multiple command owners. CLI-owned commands
such as `:quit`, `:quit-session`, `:session`, `:agent`, `:name`, `:role`,
`:model`, `:set`, and `:theme` are handled locally. `:quit` (alias `:q`) releases
the invoking UI through a harness-authoritative quit handshake. A daemon launched
with an immediate UI automatically shuts down when its last participating UI
leaves, including unexpected disconnection. `:detach` first disables that policy
for the entire daemon incarnation and only then disconnects the UI. Reattachment
never rearms it; headless launches start with it disabled. This is a last-UI rule,
not special lifetime authority attached to the creating UI.
The `:quit` and `:q` completion descriptions show the latest directed harness
projection: either that quitting the UI shuts down the session or that it leaves
the session running. They never query or infer participant state while completing,
and the command still receives a freshly serialized decision.
`:quit-session` sends the unconditional dedicated shutdown request, regardless of
policy or other UIs, causing canonical session shutdown.

Normal interactive quit, Ctrl-D, session quit, and detach first require the raw
terminal's safe input boundary described in
[ARCH-tau-cli-term](../../tau-cli-term/specs/ARCH-tau-cli-term.md). Failure cancels
the operation before any lifecycle request and offers explicit retry.
`:quit-force` bypasses only that boundary with a warning that clean shell input
cannot be guaranteed; it still uses ordinary harness quit policy. Preserved old
input cannot trigger a delayed force exit. Fatal attachment failures and lost
transport retain best-effort cleanup rather than the normal interactive guarantee.

Quit decisions serialize at the harness: an acknowledged quitter no longer
participates in the last-UI count even while its transport drains. Explicit
detach cannot undo already-selected shutdown. After terminal cleanup, normal exit
prints exactly one stderr line: `Session detached: <session-id>` after an
authoritative survival decision, or `Session terminated: <session-id>` after
confirming the original daemon has exited. A request write, shutdown fact, or
socket EOF alone does not confirm termination. Failed or unconfirmed termination
instead produces an explicit diagnostic including the session ID, never a
successful termination line. Process exit does not certify successful
persistence cleanup.
If explicit detach receives no acknowledgment while its connection remains live,
the input loop stays connected and reports that detach was not confirmed. It
must not turn an unconfirmed policy clear into automatic shutdown by closing
the transport. Process-killed UIs cannot print a final status; their EOF still
follows harness policy.
Replies echo a request correlation, so a late acknowledgment of a timed-out
detach cannot decide a subsequent quit.

Dynamic extension actions are parsed against the
current published action schema and dispatched as `ActionInvoke` events.
Harness-owned prompt commands, currently `:skill <name> ...` and
`:skill:<name> ...`, are completed and echoed by the CLI but must still be
submitted as prompts so the harness can resolve skills and inject their content.

The CLI sorts built-in and extension command names together for completion.
Argument completers keep their own ranking.

The CLI owns `:action <binding-id>` for direct terminal shortcuts. The active
picker (`:action agent-pick`), all-live picker (`:action agent-pick-all`), and
process-local transcript toggle (`:action verbose-mode-toggle`) share a
dispatcher with their corresponding bindings. Headless send accepts these
exact forms as no-ops because it has no terminal state to act on.

`:retry` is a static CLI-owned command whose work is harness-routed. The CLI
captures the current session and selected agent; it never resubmits prompt text.
The harness atomically claims the selected retry obligation and its reserved
successor, then sends the typed result only to the invoking UI.
Acceptance means the claim succeeded, not that credential preparation or remote
dispatch has completed. The claim bypasses the delay once without resetting the
episode's attempt count. See
[SPEC-provider-attempt-retries](../../../specs/SPEC-provider-attempt-retries.md).

Type `:debug ` to list the available reports in sorted order.
`:debug ui-event-stats` prints this UI's cumulative protocol byte and frame
counts without sending a request. It is a no-op in headless send.

In chat or headless send, use `:debug extension-event-stats <name>` or
`:extension stats <name>` to request the same per-event breakdown for a live
extension. The harness replies only to the requester. Use `:extension stats`
without a name for a bounded overview of extension connection states and
cumulative protocol byte and frame counts in each direction. The overview
requires protocol 29.4 or newer. You can request the named report on older
harnesses.

Use `:extension restart <name>` to restart a running supervised non-provider
or retry one that exhausted its automatic restart budget. Restarting a running
extension requires protocol 30.2 and can interrupt calls and lose process-local
state. Omit the name to retry only exhausted extensions.
Both forms use the same directed harness control. The CLI sends the
request only if UI admission advertises protocol 4.1 or newer. A protocol 4.0
acknowledgement omits that signal, so the CLI shows a local upgrade diagnostic.
Interactive and headless send clients use the same grammar and display the
harness's transient result to the requester.

The CLI recognizes `:email auth google finish` and `:gccp connect` before
schema lookup or validation. During composition, it replaces the arguments in
content-enabled drafts with `<redacted>`. If edits make the command unrecognizable,
events for that protected draft omit text. For large text pastes, the UI checks
the normalized text on its own, the active buffer, and the buffer as it would
look after insertion. If any matches a sensitive command, the UI rejects the
paste locally, leaves the draft unchanged, and skips the upload. The CLI uses
the same redacted form in command echo, navigation and search history,
persistent history, external editor context, and parse diagnostics. If editing
makes a protected submission unrecognizable, retained history entries and the
external editor's previous prompt use only \`<redacted>\`, even if routing
refuses the submission. Only the active editor, immediate routing stack, and
selected action owner receive the raw arguments of a sensitive command.
A missing provider or schema, a malformed schema, or a parse failure does not
bypass redaction or turn either command into a model prompt.

Each `:gccp connect` private reply corresponds to one invocation and goes only
to the UI that requested it. Public reports contain no secrets.

`:model <provider>/<model>` has two CLI-owned paths: with a selected agent it
emits a targeted `ui.agent_model_select`; with no selected agent, whether in
overview or the explicit composer, it stages a one-shot
`ui.create_agent.model_override` for the next prompt-created agent instead of
sending an untargeted agent update. Bare `:new` enters the composer, clears only
a stale staged role, and preserves staged model and ephemeral options.

Agent switch commands distinguish known transcript selection from effective
prompt routing. `:agent switch` completions list effectively active agents and
`none`; mentions, cycling, and suspend completion use the same effective set.
Resume completion lists loaded ineffective agents, including idle
`active-auto` agents. Explicitly typing a known hidden id still selects it.
Every `:agent` argument that refers to an agent accepts either canonical
`agent-id` text or the user-facing `@agent-id` spelling. Parsing removes exactly
one optional `@` before lookup and emits only the canonical id in protocol
events. A bare `@`, repeated prefix, or otherwise malformed id is rejected.
The strict durable/reference parsing boundary is recorded in
[ARCH-tau-proto](../../tau-proto/specs/ARCH-tau-proto.md).
Completion matches both input spellings but inserts the existing canonical bare
id and does not duplicate candidates; after an `@`, the special switch target
`none` is not offered as though it were an agent reference.
Accepted switch/picker/selection input preserves the mode. An accepted visible
human prompt to the selected existing target makes that target `active`.
`:agent resume` or `:resume` requests unconditional `active`, `:agent suspend`
requests `suspended`, and `:agent auto` requests `active-auto`.

`:name <display name>` is the selected-agent shortcut for `:agent name
<agent_id> <display name>`. It emits the same display-name update as `:agent
name` after resolving the currently selected agent, matching current-agent
shortcuts such as `:suspend` and `:resume`.

For interactive input, the first non-whitespace `:` intrinsically selects command
mode and cannot be shadowed by configured prompt completion rules. Only after all
command owners decline a line may the CLI report its leading colon token as an
unknown command. A first-non-whitespace `/` is ordinary prompt text and
participates in configured filesystem completion, including absolute paths and path
tokens later in a line.

`::text` escapes command mode and is canonically submitted as literal prompt
text `:text`. Tau removes exactly one colon before in-process and persistent
history, external-editor context, routing, durable prompt events, skill
processing, or provider projection; the escape prefix is never stored or sent.
Both sensitive command exceptions apply after this canonicalization:
an escaped sensitive action becomes the fixed redacted literal rather than
exposing its credential as a model prompt.
The CLI carries typed literal provenance beside that canonical text in its UI
request so downstream command processors bypass it rather than interpreting the
canonical leading colon again. The harness preserves the canonical text and
does not copy the provenance marker into the provider prompt body.

`--prompt-stdin` does not use the interactive colon grammar. It preserves its
complete stdin body as the initial prompt and carries the same literal provenance,
so neither CLI command/action dispatch nor harness skill expansion interprets
colon-prefixed stdin. For example, stdin `:skill` reaches the initial agent prompt
as `:skill`.

`tau dev send` submits headless UI input; `tau message` sends ordinary
messages. The headless client shares chat's colon grammar, literal escape,
shell shortcuts, and control-event mappings. It treats interactive-only
commands as explicit no-ops, forwards `:skill` to the harness, and rejects
unknown or malformed colon commands locally. Both clients submit
slash-prefixed text as an ordinary prompt.

For prompts, `tau dev send` uses one ten-second deadline for connection,
target resolution, submission, and admission. Like chat, it requests
[canonical main](../../../specs/SPEC-session-main-agent.md) by default. If
main is absent or unavailable, the command fails. Otherwise, the client waits
for the directed `ui.prompt_accepted` response with the matching prompt
correlation ID. The harness sends this response after committing the
interaction. It confirms admission for processing; later prompt preprocessing
or publication can still fail. With `-r ROLE` or `--role ROLE`, the client
creates a new agent and requires a matching session and create request with a
`Queued` initial prompt under
[SPEC-ui-create-agent-admission](../../../specs/SPEC-ui-create-agent-admission.md).
The client detaches at admission without waiting for inference. If it loses
confirmation after submitting the prompt, it treats admission as unconfirmed
and does not resend automatically.

`:tree` argument parsing is CLI-owned, while anchor resolution is harness-owned.
Bare `:tree` sends the dedicated `ui_tree_request` message and renders the
harness's exactly one requester-directed multiline notice. `tau dev send`
waits for and prints that same notice before exiting, without switching formats
based on whether stdout is a terminal. The harness applies the exact preview
presentation contract in
[SPEC-tau-harness-session-state](../../tau-harness/specs/SPEC-tau-harness-session-state.md)
before either client receives the notice. Tree navigation forms remain
`ui.navigate_tree` events because they mutate the selected agent head.
The CLI maps `:tree <positive-integer>` to a one-based prompt anchor target,
`:tree 0` and `:tree root` to the explicit root/before-first target, and
`:tree node <non-negative-integer>` to the raw-node expert target. It must not
send bare numeric arguments as raw transcript node ids; the harness resolves
prompt anchors against the selected agent's durable prompt provenance.
Anchor behavior is specified by
[SPEC-tau-harness-session-state](../../tau-harness/specs/SPEC-tau-harness-session-state.md).

## Shared navigation mutations

`:agent suspend`, `:agent resume`, and `:agent auto` request the absolute
harness-owned modes `suspended`, `active`, and `active-auto`. The UI never
optimistically mutates its cache; complete stats snapshots update it. Selection,
transcript view, drafts, and presentation remain local.
