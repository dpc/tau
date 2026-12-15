# Codemode research: persistent Python VMs and explicit event selection

**Status: historical design proposal.** This proposal describes an earlier
Python event-selection API. See [Code mode](codemode.md) for the current
async interface and resource limits.

An optional outer `exec` tool lets an
agent run restricted Python in Monty. Python can start authorized Tau tools,
process their structured output, and decide what the model needs to see.

**Retention rule: events may wait for running code to declare interest; they
never wait for someone to start more code.** A running snippet is expected to
reach `select` or end. A queued successor can continue that decision window.
An idle VM keeps Python state, not a backlog.

## Running code

- `exec(code, vm_id="main")` creates a named VM on first use. Names are scoped
  to the agent session. Separate VMs can run concurrently; within one VM,
  snippets run in submission order and share REPL state.
- Submitting `exec` queues work; it does not interrupt the active snippet.
  Cancel targets the individual `exec` call. Canceling a queued snippet skips
  it. To replace a running snippet without an idle gap, queue the successor
  first, then cancel the active call.
- `exec` is unavailable inside every VM. Python has no ambient filesystem,
  network, subprocess, or OS access. `import_tool(namespace, name)` exposes
  authorized tools; calling one immediately returns a VM-local handle or
  fails admission. Approval and execution happen behind the handle.
- The tool SDK supplies two views of each update and final result: concise
  model-facing text and a documented structured value. A direct call delivers
  the former; Python receives the latter without also filling agent context
  with inner tool responses. A string is valid when the result is naturally
  text. Captured `print` output and the snippet outcome go to the outer caller.

## Selecting events

`select(handles)` is the only Python operation that waits for external
progress. It takes an explicit list on every call. It consumes one event and
returns `(source_handle, event)`, or `None` when every listed source is
exhausted and drained. `select([])` therefore returns immediately. There is
no cursor, replay, or acknowledgment.

For example, `select([build, slack])` accepts output from a particular build
and messages from a particular registration. What happens to an omitted source
depends on why the VM had a handle for it:

| Source | What omission does |
| --- | --- |
| VM-started tool | Discard pending output and output arriving during this wait. The tool keeps running. Selecting its handle later can receive future output. |
| External event registration | Deregister this VM, discard its unread copies, and leave the handle exhausted. Other VMs' registrations are unchanged. |

Arrivals during Python computation can wait for the next decision. In
particular, `h = tool()` followed by `select([h])` works even if the tool
finishes between the two calls. Once `select` installs an interest list,
omissions take effect **before** it blocks.

## External messages and context

Registration returns a tool-call-like handle for an eligible event source.
For each occurrence already addressed to this agent, route it **at arrival**:

- With no registered VM, follow ordinary agent delivery and activation rules.
- Otherwise, give each registered VM a copy. None goes to context by default,
  even if every VM later drops its copy.
- Any recipient may explicitly forward the original attributed event to
  context. Forwarding the same occurrence twice produces one context delivery;
  two arrivals with identical text are still distinct occurrences.

## Interruption, handoff, and idle

Canceling a running `exec` wakes a blocked `select` or interrupts its next
`select` on entry. In Monty the host resumes the suspended external call with
`KeyboardInterrupt`, so Python can catch it or unwind through `finally`.
Cancellation stays pending for that snippet. A canceled wait consumes no
selected event. Check for pending cancellation before installing a new list;
an interrupt after installation does not undo omissions already applied.
Code that never reaches `select` has a finite Monty execution budget as a
backstop, not a guarantee of immediate interruption or Python cleanup.

When the snippet ends, the host checks the same VM's queue:

- **Successor already queued:** preserve registrations and pending events.
  The successor confirms interest at its next `select`, or ends and hands off
  in turn. The Python stack does not carry over.
- **No successor:** deregister external sources, discard unread VM events,
  and stop buffering tool output while idle. Outstanding tools keep running.
  A later snippet can select a still-live tool for future output, but saving
  its handle does not save its output history.

Execution, memory, VM count, outstanding calls, and pending event bytes still
need bounds. The no-idle-retention rule answers *who is waiting for a
decision*; it does not answer what to do if a producer fills the buffer before
running Python reaches that decision. Limits and overflow behavior remain open.
