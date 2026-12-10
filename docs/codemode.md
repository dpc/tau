# Restricted Python tool (`exec`)

The `tau-with-codemode` Nix package bundles the Python worker beside Tau. If you build
from source, use Rust 1.98 or newer and run
`cargo build --release -p dpc-tau-codemode-worker --features monty-worker`.
Install `tau-codemode-worker` next to the harness executable. Tau starts the
worker only from that location; it does not search the agent workdir or `PATH`.

To try codemode for selected sessions, add a harness profile with `codemode: true`:

```yaml
profiles:
  python:
    codemode: true
```

Start Tau with `tau --profile python`. Include `exec` in `enable_tools` for
each role that needs it. Without `codemode: true` in the effective harness
settings, Tau leaves the `exec` name available to extensions even if the
worker is installed.

`exec(code, vm_id="main")` runs a snippet in a named Monty REPL scoped to one loaded agent in one live session. Within a VM, snippets share Python globals and run in submission order. Different VMs can run concurrently. Python has no filesystem, network or process authority. The outer tool result contains captured print output and the final expression or exception.

Globals, handles and queued snippets exist only in live runtime state. Replay reconstructs neither VMs nor side effects. If a worker fails hard, the harness retires its VM and fails the snippets queued for it. A later call can create a fresh VM.

```python
h = tools.lookup(query='item')
while True:
    pair = select([h])
    if pair is None:
        break
    _, event = pair
    if 'result' in event:
        print(event['result'])
```

Call an enabled extension tool with `tools.lookup(query='item')`, or bind an alias with `lookup = tools.lookup` and call it later with `lookup(query='item')`. Binding alone doesn't invoke the tool. Use dotted syntax for tool names that are Python identifiers, aren't keywords, and don't start with `_`. A bare `tools()` call is invalid. To bind any authorized tool by its string name, use `import_tool('functions', name)`. Pass tool arguments by keyword.

For a direct call, the harness checks the snippet's permissions once, at the call. If you bind a tool, the harness checks permissions at binding and at each call. This initial version supports ordinary extension function tools with structured progress and a final JSON-compatible value. It does not support harness-internal tools (including `exec`), custom tools, provider-native tools, image results or ordered text streams. External-message registration and forwarding are not yet available.

You can call `shell` or `shell_command` from Codemode if the tool is authorized. Codemode uses buffered output: `stream` defaults to `False`, and Codemode rejects `True`. Native shell calls keep their own streaming default. Keep calling `select` through any progress updates until you get the final result. For a shell call, `result` contains the complete shell record: `body` holds labeled stdout and stderr, `shell_process_facts` gives the termination reason and exit code or signal, and `output_retention` describes truncation or saved output. A nonzero exit code describes how the process ended, not a failure to invoke the tool.

The harness applies its usual invocation policy to each extension function call, and the function reports against its own exact route. For explicit tool output other than the shell record, `result` contains the producer's machine data if present, or its body text otherwise. The 64 KiB limit applies to the entire producer envelope in compact JSON, before projection. It applies even if `result` takes only a small machine-data field from the envelope. Ordinary results retain their JSON shape. Other events carry `update`, `error` (with optional `details`), or `cancelled`. The harness and authorized observers can see inner reports. Those reports produce no model tool responses or wait receipts.

Calling a tool returns a VM-local handle. Only `select` waits for progress: it consumes the oldest pending event among the listed handles, waits if there is no pending event and any selected source is still live, or returns `None` when all are drained. If you leave a handle out of `select`, the VM drops that source's unread events and any that arrive during the wait. The tool keeps running, and events can buffer again while Python computes.

When a snippet finishes, the VM keeps pending events if another snippet is already queued on that VM, so the next snippet can select them. With no queued successor, the VM drops all unread events and keeps only globals and live handles. Future snippets can still receive future output.

Cancel skips a queued snippet or raises `KeyboardInterrupt` at every `select` in the active snippet. Pure computation runs within its limits rather than stopping as soon as you cancel. A canceled snippet can run cleanup in `finally`.

Limits are 4 VMs per agent, 16 per session, 8 queued snippets per VM, and 32 KiB per snippet. Each VM retains up to 16 sources, 128 event entries and 64 KiB of compact JSON event payloads including reserved overflow markers. The session permits at most 256 outstanding nested calls. Exceeding a source or VM admission limit fails that call. Event overflow drops only the offending source's pending output, provides one selectable `{"error":"event buffer overflow"}`, then exhausts the handle; the tool keeps running. The worker has a 32 MiB interpreter memory target, a 36 MiB hard allocator limit, 250 ms of interpreter execution time per feed, and a three-second watchdog covering active feed work outside checkpoints. A host wait does not consume this compute budget. Captured output and the rendered outcome are each limited to 16 KiB.
