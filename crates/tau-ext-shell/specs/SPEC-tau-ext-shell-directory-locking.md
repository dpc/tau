# SPEC-tau-ext-shell-directory-locking: Directory locking

## Record justification

Directory coordination spans per-agent cwd state, tool admission and path
selection, manual and automatic lock scheduling, memory and filesystem backends,
lifecycle cleanup, and UI recovery, so no single implementation area can own the
complete contract coherently.

`tau-ext-shell` owns advisory directory update coordination for its tools. The
harness does not schedule tools or agent creation under these locks, and each
sub-agent is an independent lock owner.

## Configuration and path authority

Directory locking is opt-in. Enabling `dir_lock` enables its handler and
automatic locking for mutating ext-shell tools. The default memory backend
coordinates one ext-shell process. The filesystem backend coordinates ext-shell
processes for one host user through a private registry and per-instance lease
locks; stale records are reaped only after their lease is no longer held.
Unsafe filesystem-backend initialization fails closed.

Backend reconfiguration initializes the replacement before swapping it in.
Swaps are rejected while automatic locks are active because those guards must
release through the backend that granted them. A swap that wins before a
queued grant cancels the old waiter. Disabling locking revokes pending manual
updates even if locking is re-enabled before they register.

The top-level `workdir(path)` setter succeeds only after the matching committed
per-agent cwd fact. Call-local shell cwd arguments never update that metadata.
Relative filesystem-tool paths are resolved against the admission-time
remembered cwd. The same cwd snapshot determines automatic locks and remains in
force through lock waiting and execution.

## Manual locks and scheduling

`dir_lock(update)` canonicalizes an existing directory and acquires a manual
lock for the calling agent. `dir_lock(unlock)` releases that lock; an explicit
owner may be supplied for recovery. Missing paths and non-directories are
errors.

Locks conflict when either canonical directory contains the other. An owner
cannot acquire a second overlapping manual lock. Same-owner automatic work may
reenter a covering manual lock so tools can mutate without deadlocking.

Granting is path-local FIFO: an active lock blocks overlapping requests, while
an earlier queued waiter blocks only later overlapping waiters. Unrelated work
may proceed. A waiter blocked directly by a manual lock periodically checks
liveness and reports it abandoned after 120 seconds without owner activity or
an active automatic tool.

## Direct calls in one provider response

When `dir_lock` advertises response ordering, each direct update or unlock acts
as a barrier within one provider response for the same agent and shell instance.
Calls between barriers can overlap. A barrier waits for earlier direct calls to
settle, including calls the harness moved to the background. Later calls wait
for the barrier to succeed. Progress and cancellation requests do not count as
settlement. A successfully cancelled Unix shell call retains its automatic
guard and barrier position through the foreground reap and bounded drain
described in [SPEC-tau-ext-shell-process-lifecycle](SPEC-tau-ext-shell-process-lifecycle.md).

If a barrier fails, is rejected, is missing, or is canceled, the shell skips
the remaining calls in the scope, including unlocks. Earlier work still drains.
Errors and cancellations in ordinary calls allow cleanup. Recover any lock
that remains held in another response. Before applying effects, the shell
checks that grants acquired in this response and not yet released are still
current. Unlock must never release a replacement grant. Force release cannot
roll back effects already underway.

The harness preserves declaration order for calls other than `wait` and tracks
declared barriers before rejection, as described in
[SPEC-extension-protocol-versioning](../../../specs/SPEC-extension-protocol-versioning.md).
The shell admits live starts incrementally. Other responses, agents, instances,
UI commands, peer calls, nested `exec` tools and detached processes are outside
the barrier scope. The harness still dispatches `wait` last.

## Automatic locking

When locking is enabled, mutating ext-shell tools acquire automatic locks before
execution:

- `edit` and `write` lock the target file's resolved parent. If creation
  needs missing parent directories, they lock the deepest existing ancestor.
- `replace` locks its existing file's resolved parent.
- `apply_patch` locks all source and destination directories as one request.
- shell calls are read-write only when their effective cwd is covered by the
  caller's manual lock; otherwise they run as inferred read-only calls without
  an update lock.

Automatic calls under one covering same-owner manual lock may run concurrently.
Other owners remain blocked until the manual lock is released and its active
automatic calls finish. Both backends revalidate manual coverage while a
shell call waits and before granting its automatic lock. Lost coverage triggers read-only
execution. If cleanup removed the waiter too, cancellation takes precedence
over read-only fallback. A queued filesystem mutation that now overlaps its
owner's manual locks without full coverage fails with a self-conflict and
releases its queue position.

Read-only filesystem tools and inferred read-only shell calls remain runnable
while update locks are held. Filesystem-backend waiters preserve FIFO and
cancellation across processes through bounded registry rechecks; process-local
release notifications wake local waiters promptly.

Automatic lock handoff preserves the admitted model call's cancellation
lifecycle after a waiter is removed and after its guard is acquired. A
cancellation that wins before the atomic effect-start transition releases any
acquired guard without running the mutation and reports cancellation once. A
call that crosses effect start first keeps the existing active cancellation
behavior, which does not roll back effects.

## Cleanup, recovery, and UI

The extension releases manual locks when a tracked delegate or side agent's
start operation finishes, whether it succeeds or fails. It also releases them
when the owner unloads or the session ends through shutdown, disconnect, or EOF.
Cleanup cancels queued waiters and revokes pending manual acquisitions,
including those outside response ordering. Both backends check for retirement
and cancellation before initial admission and again before a queued manual
grant. A removed waiter takes precedence over a same-owner duplicate.
An automatic waiter that registers
after cancellation or retirement removes itself without submitting wait
progress. This orders local submissions, not wire delivery across lanes.

Tracked-start cleanup leaves background routes live. Unlike unload or
shutdown, it reports one cancellation for each call it prevents, including
parked response phases, queued jobs and automatic lock waiters.

When tracked-start cleanup releases a loaded owner's manual lock, the shell
tries to append a passive `DirectoryLockLost` notice naming the canonical
directory. The owner sees the notice in its next prompt after the append commits.
The notice neither wakes the owner nor reacquires the lock.

On cold resume or owner reload, the configured shell uses outstanding receipts
from the session to advise the owner before ordinary continuation. Cleanup and
recovery use the same operation identity and payload for each grant, so replay
after an unconfirmed append does not duplicate a committed notice. UI reattach,
replay of a still-held grant, and restart after normal unlock do not trigger a
notice.

The shell records receipts as it grants locks. Delivery is best effort: an
interrupted receipt write can leave no notice, and a force release or interrupted
retirement can leave an extra notice. A retry is tied to the grant, not the
directory. The receipt does not establish when ownership ended. The notice
carries no timing guarantee for work already in flight or when the configured
shell is unavailable.

The `:shell-dir-force-unlock DIRECTORY` UI action releases all overlapping
manual locks regardless of owner. It neither cancels nor releases automatic
locks held by running tools. Blocked calls publish bounded progress identifying
the directories they await, plus a one-time, best-effort snapshot identifying
one blocking agent, the lock kind (or earlier queued request), and the overlapping
directory. Use this snapshot as a contact hint; it may become stale and does not
establish current lock ownership.

Explicit `dir_lock(update)` also publishes one immediate nonterminal source when
it first queues. The bounded admission snapshot names one actual blocking agent,
its overlapping canonical directory (which may be an ancestor or descendant),
and whether it is a manual lock, automatic lock, or earlier queued request.
Other blockers may exist, and the named blocker may have changed.
Uncontended updates and unlocks publish no nonterminal source; success still
requires actual acquisition or release. Automatic mutators retain UI-only
diagnostics.

Delivery, source ordering, cancellation closure, and wait suppression follow
[SPEC-streamed-tool-output](../../../specs/SPEC-streamed-tool-output.md).
The source uses ordinary header/payload tool text, not a producer-authored
prompt envelope; see
[SPEC-tau-proto-provider-data](../../tau-proto/specs/SPEC-tau-proto-provider-data.md).

## Security boundary

Directory locks coordinate cooperating Tau/ext-shell tools. They are not an
operating-system sandbox or access-control boundary, and tools outside
ext-shell do not participate.

A detached shell descendant may keep mutating after ext-shell exits and its
lease ends. A read-write command may also mutate outside its cwd. Inferred
read-only execution therefore defaults to a native read-only bind mount of the
command cwd and fails closed when that isolation is unavailable. An explicit
configuration opt-out degrades inferred read-only execution to advisory
classification only.

Creates beneath missing parents deliberately lock a broader existing ancestor.
Same-owner reentry can keep other agents waiting for as long as the owner
retains its manual lock.
