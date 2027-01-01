# SPEC-tool-cancellation-scheduling: Harness-owned cancellation timing

## Record justification

The contract spans tool declarations, harness admission and publication, runtime
deadline processing, extension request handling, and actual terminal reporting;
none of those components alone owns its timing and completion guarantees.

Each tool declares `cancellable`. A true value means the tool supports cooperative
immediate cancellation, not rollback or completion within a bound. The harness
freezes the selected backing's capability for each invocation. Noncancellable tools reject explicit cancellation immediately.

The `cancel` tool accepts an optional whole-second `timeout`, default zero.
Each accepted update replaces the pending deadline. The delay runs from harness
acceptance, not the original tool start. Zero requests immediate cancellation;
it does not disarm. The effective delay is capped silently at 31,536,000
seconds. Negative and non-integer delays are rejected.
Once the effective request is submitted, later updates cannot retract it.

The protected transient `tool.cancellation_scheduled` event reports an already
accepted replacement. Admission in the committed cancel invocation's handler
captures the monotonic deadline and supersedes any older generation. The harness
waits for that generation's informational publication to commit before allowing
expiry, without resetting the acceptance clock. After that publication commits, the
cancel invocation reports success without a payload.

If natural completion or a newer accepted update wins while information is
pending, the old informational commit cannot resurrect or arm the old
generation. The original acceptance remains successful; it does not promise that
the target will still be running when the cancel invocation completes.

Extensions must not start timers or cancel work on the informative event. Its
revision distinguishes replacements; ordinary delivery timestamps are
observational, not deadline or replay authority.

At expiry, the harness sends the existing immediate `tool.cancel_request`.
This does not force-stop the worker, settle a wait, or invent a target terminal.
The extension reports the actual outcome through normal terminal validation.
Natural completion may still win after a request. Accepted producer completion,
including retained image or output admission, excludes further explicit
scheduling. Final terminal retirement clears the live timer.

Schedules exist only in the live runtime. History and replay cannot re-arm
them; restart and disconnect retain their existing repair behavior. Explicit
scheduling does not expand cancellation to undispatched harness-queued calls or
change turn cancellation, unload, disconnect, shutdown, or image-admission
lifecycle cancellation.

Model shell calls have no extension-owned execution timeout or implicit budget.
The caller may schedule cancellation once it has the call ID. Backgrounding and
waiting do not change a schedule. UI shell, transport, output-drain, and shutdown
bounds remain independent. Existing budgets on noncancellable tools are not
silently removed: the harness cannot replace them with a schedule.
