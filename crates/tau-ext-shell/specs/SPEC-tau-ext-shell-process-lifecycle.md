# SPEC-tau-ext-shell-process-lifecycle: Shell process lifecycle

## Record justification

The contract spans shared spawning, model and user shell coordinators, platform
wait implementations, cancellation, and bounded output capture, so no listed
implementation area coherently owns it whole.

For the barriers in [SPEC-tau-ext-shell-directory-locking](SPEC-tau-ext-shell-directory-locking.md),
settlement waits for the foreground process and its output coordinator.
Detached descendants do not extend the barrier.

The result coordinator owns and reaps the foreground child. On Unix, a
separate observer reports exit without reaping. On cancellation or user-shell
timeout, the coordinator checks for an already waitable exit without reaping
and preserves that status without signalling. Otherwise it targets the group
while the child still pins its ID. Group success may cover only a descendant,
so the coordinator also signals the foreground child directly and checks for
exit if signalling fails. The coordinator joins the observer before
reaping, then starts the bounded output drain. A failed observation or signal
reports wait failure rather than blocking on a possibly live child.

Model shell execution has no
local execution timer; the harness sends an immediate cooperative request when
its live cancellation schedule expires. The extension does not cancel work in response to informational schedule events. See
[SPEC-tool-cancellation-scheduling](../../../specs/SPEC-tool-cancellation-scheduling.md).

On Linux, Android, and macOS, commands attach stdout and stderr to independent PTYs.
This retains stream identity while making both output descriptors TTY-like;
stdin remains closed and persistently ready at EOF. PTY readers are nonblocking
and shell completion does not depend on stdout/stderr EOF because escaped
descendants can keep user endpoints open after the foreground shell exits.
Other Unix targets, including unvalidated BSD targets, retain pipe capture. The
supported allocators create Tau's PTY endpoints atomically close-on-exec; this
guarantee does not cover independent descriptors allocated inside the
platform's process-spawn implementation. On all Unix targets,
commands run in a separate session/process group and cancellation or timeout
targets that process group while the foreground child is running. On
non-Unix/Windows, cancellation and timeout use direct-child termination and a
bounded post-terminal pipe drain; descendants outside the direct child may still
survive, but they must not make the shell result wait indefinitely for pipe EOF.
Model shell calls carry cancellation state across scheduling and automatic-lock
handoffs, including [late waiter registration](SPEC-tau-ext-shell-directory-locking.md#cleanup-recovery-and-ui).
Cancellation before the shared effect-start transition prevents spawn
and reports one cancelled terminal; once effect start wins, cancellation retains
the platform behavior above and does not promise rollback.
Model shells may briefly retry Unix spawn failures from resource contention
(`EAGAIN`) or an executable open for writing (`ETXTBSY`). This wait remains
cancellable and runs within the original call. Once spawned, the command is
never retried.
Before spawning either a model or user shell command, the shared boundary
normally applies the protected non-interactive pager environment. Agent-issued
commands default \`AI_AGENT\` to \`tau\` when the inherited value is absent or
empty. User-issued \`!\` and \`!!\` commands do not get this default, even when
their output enters the agent context. On both paths, \`shell.extra_env\` can
override or remove the hint. It carries no authority. After applying
ordinary environment overrides, the shared boundary sets
`TAU_FORWARDED_CONFIG_DIR` only for the live shell's own provider projection and
clears it otherwise. Independently, the shared boundary sets
`TAU_FORWARDED_BLOB_SOCKET` only for the live shell's own
[blob projection](../../../specs/SPEC-shared-blobs.md) and clears it otherwise.
After the bounded drain, a terminal flag prevents non-Unix pipe readers from
mutating final captures or publishing user-shell progress; a reader already
blocked in the OS may remain dormant until the descendant-held pipe wakes or
closes.

User-facing `!instance command` / `!!instance command` shell commands stream
bounded opaque endpoint progress replies separately from
their bounded final captured output. After the shared progress cap is hit, ext-shell
keeps draining child output for process liveness and final truncation metadata but stops
forwarding arbitrary output volume into the event stream.
The extension owns acceptance, duplicate rejection, and cancellation, including
sticky cancellation while queued. A request targets its configured name and
process nonce; restart never retries execution. After `!!` finishes, the
extension requests a generic context append and opts it into activation. With
`!`, the extension sends UI feedback only.
See [SPEC-extension-owned-shell-interaction](../../../specs/SPEC-extension-owned-shell-interaction.md).

Model shell capture retains complete byte and line totals while bounding memory.
Its native `output` body is capped separately from the larger ephemeral saved
rendering. Small result metadata and fully rendered provider text are outside
that body budget, and hitting the saved-rendering cap must be reported as an
incomplete artifact rather than as full output.
Completed direct model commands also expose spool metadata when the harness's
smaller final-rendering budget omits bytes or earlier live batches leave only
a terminal tail. For completed `exec` children, the shell spools output only
when the decoded streams exceed their shared 1 MiB limit. The temporary file
remains ordinary shell-instance storage, not a shared blob. Cancellation keeps
its existing available-tail contract without starting a new saved-output spool.

Shell lifecycle waits should use event/readiness channels or platform wait
primitives where available. Fixed sleep polling of child exit, cancellation, or
deadlines is not intended for supported lifecycle paths. On Unix, a continuously
readable stream must yield to the other stream and to lifecycle and drain-deadline
checks.
