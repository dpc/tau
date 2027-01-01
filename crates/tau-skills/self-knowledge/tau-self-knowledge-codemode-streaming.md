---
name: tau-self-knowledge-codemode-streaming
description: Read Python code-mode tool updates, await final results, and send live monitor alerts with notify.
advertise: false
---

# Python code-mode streaming

For streaming progress, use `async for event in updates(f)`. Updates are best-effort; await `f` for the final result. In monitor mode, `notify(text)` can wake you before completion.

See the [streaming reference](#streaming-reference) for event framing, monitor limits and timing, VM behavior, and a shell example.

## Streaming reference

### Read progress without losing the result

When you call a catalog tool, it starts and returns a future. Save it as `f`. Read the payload from `event["update"]`: structured progress, streamed text, or `None`. Python does not receive UI-only status. `{"update": {"omitted": True}}` marks an omitted update. Tau can also drop updates silently while the VM is idle; listening to a saved future does not replay them. Use `await f` for the terminal result (or a `ToolError`), even if the stream is empty or you stop listening early.

#### Shell framing

Shell batches include `text`, `sequence`, and `omitted_bytes` under `update`. In `text`, each record starts with a newline rather than ending with one. Handle the last record as soon as you read the batch; don't wait for another delimiter. The trailing `[no_nl]` flag (which can be combined with other flags) marks a fragment, not EOF. Shell updates can omit the tail. For final capture, read `r["stdout"]` and `r["stderr"]` from a successful tool result and check its exit code and `truncated` flag.

### Wake the agent from a monitor

Pass `"monitor": true` alongside `code` on JSON function routes, or set it in the first-line `# tau:` pragma on raw Python routes.

#### Shell example

This example uses `exec_command`; if you have `shell` instead, use `tools.shell(command=..., stream=True)`. The pause lets the shell flush a progress batch before the command ends.

```python
# tau: {"vm_id":"watch","monitor":true,"wait_seconds":2}
f = tools.exec_command(cmd="printf 'checkpoint ready\n'; sleep 35; printf 'done\n'", stream=True)
async for event in updates(f):
    u = event.get("update")
    if isinstance(u, dict):
        text = u.get("text", "")
        if "checkpoint ready" in text:
            notify("Shell reached its checkpoint.")
r = await f
if isinstance(r, ToolError):
    print(r.message)
else:
    print(r["shell_process_facts"]["exit_code"], r["stdout"], r["stderr"])
```

#### Alert delivery and limits

`notify` returns `None` on admission, not delivery. Tau can batch alerts for about ten seconds or fold them into a quick foreground result. Shell adds its own buffering (15 seconds idle or 30 seconds since the batch started). An alert can wake an idle agent or interrupt a native `wait` without `complete_only`; it does not interrupt active inference. Tau captures `print` output at snippet completion. `wait_seconds` sets the foreground fallback, not a monitor timeout.

A monitor accepts up to 64 nonblank alerts, at most 8 KiB of UTF-8 per alert and 64 KiB total. A rejected notification raises. Final capture is text-only and limited to 8 KiB, even if no alerts were sent.

#### VM placement and recovery

Snippets on the same VM run in order. Use a different VM to react while the monitor runs. To watch an already-running tool, run the monitor on the VM where you saved its live future and skip the launch line. You cannot subscribe across VMs or by PID or outer call ID. Canceling the monitor can leave the nested call running; recover the saved future on its original VM to check or cancel it.
