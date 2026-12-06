# Session startup

Plain `tau` creates a new session and owns its new harness daemon. Targeted
startup uses three explicit commands:

```text
tau attach [SESSION]
tau resume [SESSION]
tau serve --session SESSION --create
tau serve --session SESSION --existing
tau serve --session SESSION --create-or-existing
```

`attach` connects to the live daemon that currently advertises `SESSION` and
does not take ownership of it. `resume` verifies a persisted session and starts
a new daemon for it. An unavailable attach target suggests `tau resume
SESSION`; a missing resume target reports that no persisted session exists.
Invalid session IDs fail before daemon startup.

## Tau directories and harness configuration

| CLI flag | Environment variable | Default on Linux | What goes there |
| --- | --- | --- | --- |
| `--harness-config-dir` | `TAU_HARNESS_CONFIG_DIR` | `$XDG_CONFIG_HOME/tau` or `~/.config/tau` | Layered CLI and harness YAML, prompts, themes, portable provider profiles |
| `--harness-state-dir` | `TAU_HARNESS_STATE_DIR` | `$XDG_STATE_HOME/tau` or `~/.local/state/tau` | Sessions, agents, diagnostic logs, UI state, mutable provider profiles, private secrets |
| `--harness-cache-dir` | `TAU_HARNESS_CACHE_DIR` | `$XDG_CACHE_HOME/tau` or `~/.cache/tau` | Extension Cache data and the OpenRouter model list |
| `--harness-runtime-dir` | `TAU_HARNESS_RUNTIME_DIR` | `$XDG_RUNTIME_DIR/tau` or `/tmp/tau-<uid>` | Live harness sockets and claims under `harnesses/` |

Each flag takes precedence over its environment variable. Specify the Tau root
itself, including any `tau/` component. Tau resolves relative paths
from the directory where you invoke it, even if it launches the harness child
in another directory. Use a dedicated, short, private runtime directory. Pass
the same runtime path to `tau attach`, `tau message`, `tau session list`, and
`tau session kill` when targeting that harness. Use the same state root for cold
resume and offline inspection. Provider credentials stay under `secrets/` in the
state root, separate from configuration and caches. Tau has no independent XDG data root;
project and user skill discovery and OS temporary files keep their existing
workdir, home, and temporary-directory conventions.

Use `tau --harness-config-file /etc/miko/harness.yaml serve --session miko
--create-or-existing` or set `TAU_HARNESS_CONFIG_FILE=/etc/miko/harness.yaml`
in a service or maintenance shell. `tau dev print-tools` also honors
`TAU_HARNESS_CONFIG_FILE`, so you can inspect tools for the same Miko configuration.

In single-file mode, Tau loads one required YAML document over the built-in
defaults. It skips discovery of `harness.yaml`, `harness.d/` drop-ins, and
profiles. `--harness-config-file` takes precedence over
`TAU_HARNESS_CONFIG_FILE`. Pass `--harness-config-dir` or `--profile` to use
discovery instead of the file named by `TAU_HARNESS_CONFIG_FILE`. You cannot
combine `--harness-config-file` with `--profile`. CLI settings, portable provider
configuration, and state still use their selected roots. The environment
variable applies only to commands that load harness settings.

## Saved agents and project workdirs

By default, Tau loads a saved agent only if every occurrence in its journal
records the receiving harness's canonical startup project workdir. This applies
across sessions and when resuming the same session from a different directory.
Changing the shell workdir does not change the startup project workdir. To allow
other writer projects, configure the receiving harness:

```yaml
agent_load:
  allow_project_roots: ["/srv/projects/team-*", "/home/me/research/**"]
```

Use absolute globs with the same separator-aware syntax as trace export.
Trace-export grants do not authorize agent loads. Each occurrence must belong
to the startup project or match a configured glob, including older occurrences
written before the agent moved to an allowed project. Tau denies journals with
unstamped occurrences even if a wildcard is configured. If legacy history
blocks resume, start a fresh session.

A denied load leaves the journal in place. If the denied agent is a current
member, Tau stops resume before subscriber replay. Past membership alone does
not require Tau to load an unloaded agent.

Tau stops resume if another writer holds a current member's journal lock:
it cannot verify the full history. Retry once the writer releases the lock;
changing the allowlist does not resolve lock contention. If the journal is
missing, the member remains unavailable.

## Generated session IDs

Plain `tau` and `tau serve --create` without `--session` render the
`session_id_template` setting from `harness.yaml`, including `harness.d` drop-ins
and `--harness-config` overrides. By default, the ID uses the current directory
basename followed by a hyphen and six random lowercase letters or digits:

```yaml
session_id_template: "{{cwd_basename}}-{{random_alphanumeric 6}}"
```

To shorten the random suffix by two characters:

```yaml
session_id_template: "{{cwd_basename}}-{{random_alphanumeric 4}}"
```

`cwd_basename` is the process working directory's basename. Sanitization keeps
ASCII letters, digits, `_`, and `-`, and replaces other bytes with `_`. An
unavailable or empty basename falls back to `session`. The sanitized prefix is
capped at 121 bytes, reserving seven bytes for the default suffix. Templates use
strict, unescaped Handlebars, like agent ID templates. `random_alphanumeric N`
produces lowercase base36 text; its length cannot exceed the session ID byte
limit.

The rendered ID must satisfy the existing session ID grammar and 128-byte limit.
Invalid templates, unknown variables, and invalid results produce a
`session_id_template` error rather than a fallback. Explicit `--session` IDs,
attach/resume targets, agent IDs, and UI log IDs do not use this template.
Templates without randomness can collide; session creation fails rather than
attaching to or replacing an occupied session.

## Session lifetime

Plain `tau` and interactive `tau resume` enable automatic shutdown when the last
UI disconnects. Thus `:quit` (or `:q`) normally terminates the session as a
foreground program would. `:detach` deliberately keeps it running: the harness
clears automatic shutdown before acknowledging the UI's departure. That choice
survives every later reconnection and ordinary quit for this daemon's lifetime.
An attached UI never rearms the policy. With multiple UIs, ordinary quit leaves
the daemon alive until the last UI leaves, unless detach already disabled the
policy. `:quit-session` always requests shutdown, including every attached UI.
After terminal cleanup, the UI prints `Session detached: <session-id>` or
`Session terminated: <session-id>` to stderr according to the actual outcome.
For failed or unconfirmed termination, it prints a diagnostic with the session ID
instead of a success line.

To shut down an otherwise idle daemon after a configurable period, opt in via
`harness.yaml`:

```yaml
session_idle_shutdown: 48h
```

The built-in value is `null` (disabled). Positive whole-number durations accept
`s`, `m`, `h`, `d`, or `w`. The idle window starts when the daemon starts or its
accepted work finishes; accepted prompts and in-flight inference, tools, and
input waits keep it open. Passive probes, attached UIs, and housekeeping do not
reset the window. Scheduled timers alone do not hold a session open and, like
other ordinary shutdowns, extension-owned process-local timers stop with the
daemon. Shutdown preserves durable transcripts and session state; resume starts
a fresh idle window.

`serve` is the foreground supervisor entrypoint for one fixed persisted session.
It starts no terminal UI, remains alive across attachment
disconnects, and publishes the ordinary runtime socket and metadata, so `tau
session list` and `tau attach SESSION` work unchanged. It pins the session and
rejects `:session new`. Exactly one lifecycle guard is mandatory. `--create`
requires the session directory to be completely absent and never resumes,
repairs, or deletes valid or partial state. `--existing` strictly resumes valid
state; missing, locked, or malformed state fails without creation.
`--create-or-existing` is the idempotent supervisor mode: it atomically claims a
completely absent exact-ID path or strictly resumes valid state. An occupied
partial, malformed, symlinked, or locked path fails unchanged, including torn
journal tails. Without the reset opt-in below, this mode never deletes, repairs,
truncates, replaces, or overwrites state. SIGINT and SIGTERM stop listener
admission, shut down the harness and extensions, remove runtime
socket/metadata, and exit normally. A second SIGINT or SIGTERM forces the
signal's default termination and can interrupt that cleanup.

Use `--create-or-existing` when one service command must handle both first
provisioning and normal restarts. Keep `--create` and `--existing` for
deployments that require one exact lifecycle assertion.

### Opt-in reset after protocol upgrades

Persistent bot services can discard potentially incompatible session state on
startup:

```sh
tau serve --session my-bot --create-or-existing --reset-incompatible-session
```

`--reset-incompatible-session` defaults off and requires `--create-or-existing`.
It does not apply to attachment, strict `--existing`, or ephemeral sessions. Add
it to each persistent bot service's `serve` argv, not to an attach command.

New session and agent journals record the creating writer's wire protocol
revision in a body-independent `journal-wire-protocol` sidecar. The marker is
canonical provenance, not the disposable agent checkpoint's schema version.
Successful replay or append never restamps an old journal as current.

With the flag, startup resets the selected session when its marker records an
older wire **major**, or when recognized legacy canonical state has no marker.
If the session itself is compatible, startup also checks the agents it would
restore before rehydrating any of them. An older-major or unmarked member can
trigger the same selected-session reset. There is no scan of unrelated agents.

Reset is conservative: it discards an older-major journal even if
its contents might still be readable. A same-major minor change does not trigger
reset. Wire protocol provenance cannot detect a persistence-only break that
leaves the wire major unchanged; this is not a migration system or a new journal
format version.

Startup refuses newer-major markers, malformed or unknown markers, missing
canonical artifacts, and busy ownership. Corruption with a compatible marker
remains an error, not permission to wipe. Without the flag, unmarked legacy
journals remain eligible at the protocol-marker check. That eligibility does
not exempt agent journals from the project workdir check. Tau rejects marked
incompatible journals before decoding their bodies. Explicit import of an
incompatible marked agent also fails without resetting a live session.

Reset holds runtime and durable ownership, renames only the selected session
directory into the existing detached-cleanup area, synchronizes that boundary,
and creates a fresh session with fresh agents. Other sessions, shared agent
history, blobs, configuration, credentials, provider state, and extension
data remain untouched. Cleanup of the detached tree can finish later. A failed
fresh initialization may leave partial state that a retry refuses rather than
guessing how to repair it.

The reset diagnostic goes to stderr without journal or prompt content.
`--ready-json` remains a single stdout record emitted only after successful
startup. Bootstrap IDs deduplicate within the new session generation: reset
allows the configured bootstrap to run again, while subsequent compatible
restarts retain its at-most-once admission.

Supervisors that need extension output in process logs can opt in with
`--mirror-extension-stderr`. The option exists only on `tau serve` and is off by
default:

```text
tau serve --session SESSION --create-or-existing --mirror-extension-stderr
```

Tau keeps each private extension log authoritative and unchanged, then sends
escaped, framed records with extension name, child generation, PID, and
line/chunk/EOF boundary to inherited stderr through a bounded best-effort
worker. Queue saturation can suppress mirror records, and a process-stderr
failure disables mirroring without stopping private-file draining or the
harness. Tau uses an independent duplicate of inherited stderr when setup
succeeds; any setup failure, including descriptor duplication or worker-thread
creation, disables only mirroring. Mirror traffic may still consume capacity in
the shared stderr sink, and ordinary harness tracing remains synchronous. Do not
join or pipe-follow extension log files to reproduce this
behavior. For a user systemd service, route `StandardError=journal`; journald
owns journal retention and may apply its own suppression.
The exact record grammar, UTF-8-aware 4096-byte framing, canonical escaping,
drop notices, and within-generation ordering contract are documented under
[Extension logs](extensions.md#extension-logs).

`serve` can admit one literal prompt after complete readiness:

```text
tau serve --session SESSION --create-or-existing \
  --bootstrap-prompt-file /run/credentials/tau-bootstrap \
  --bootstrap-id telegram-v1
```

Both bootstrap options are required together. The id contains 1–128 ASCII
letters, digits, underscores, or hyphens. `PATH=-` reads stdin through EOF once;
stdin EOF never stops the service. A missing, unreadable, empty, non-UTF-8 source
fails before durable bootstrap creation; whitespace is content.

The harness creates one parentless durable user agent with the selected/default
role and admits the bytes as a literal prompt through the normal local UI path.
It waits only for `Created` plus `Queued`, not model output, then stays alive.
The new agent's sequence-zero creation fact stores a reserved non-inheritable
marker. A restart with the same id skips without reading the source; a different
id starts a new generation. This is deliberately at-most-once: once the marker
commits, any ambiguous later failure remains skipped. Attach to inspect/recover,
or choose a new id only to request another attempt. Keep prompt files out of the
Nix store and use service-manager credentials for secrets.

Startup options remain root options and precede the target command, for example
`tau --prompt-stdin resume SESSION`. They are not repeated after `attach` or
`resume`.

When `SESSION` is omitted, attach opens a picker. Attach choices come from
responsive daemon identities and show both session ID and project root. Resume
choices come from persisted metadata, newest first. Tau auto-selects exactly one
unlocked persisted target; with several unlocked targets it opens a picker and
disables locked rows; if every target is locked, it suggests attaching instead. A
non-interactive invocation cannot use a picker and must pass an explicit session
ID.

Previously, `--attach` selected the first responsive daemon for the current
directory, while bare `--resume` selected the newest persisted session
automatically outside a terminal and could create a fresh session when nothing
was selected. The explicit commands now make the action visible, resolve
explicit IDs deterministically, and fail instead of changing the requested
action.
