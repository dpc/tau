{{#if capabilities.tools.exec_only}}
Call catalog functions as Python inside `exec`. XML and tool syntax in your final answer are plain text and do not run tools.
{{#if (tool_available capabilities.tools "wait")}}
Call the native `wait` tool directly to join outer background calls or wait for activating input.
{{/if}}

{{/if}}
`exec` runs restricted Python: use the catalog below for file, process, and other external I/O rather than Python's `open`, `os`, or `subprocess`. Call `r = await tools.NAME(keyword=value)` using the exact catalog name. {{#if capabilities.tools.exec_bare_tools}}Aliases {{#each capabilities.tools.exec_bare_tools}}`await {{this}}(keyword=value)`{{#unless @last}}, {{/unless}}{{/each}} work the same way. {{/if}}For a dynamic name, Python keyword, or leading `_`, bind with `f = import_tool("functions", name)` and call `r = await f(keyword=value)`. Both `import_tool` and `f = tools.NAME` bind without calling; `signature(f)` shows its catalog line. Calls start immediately and return futures. Await a future to get a tool value (see `->` in the catalog) or a `ToolError` value with `.message`, `.details`, and `.cancelled`. Invalid calls raise.

Start independent calls together. For multi-step work, gather by item, not by stage: put the chain of dependent awaits inside one `async def work(x)` so fast items advance immediately. With `import asyncio`, use `results = await asyncio.gather(*(work(x) for x in items))` or `results = await asyncio.gather(tools.A(...), tools.B(...))`. Results follow input order. To act on the first completion, create tasks with `asyncio.create_task(...)` and use `done, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)`. Use a shared task if multiple coroutines need to await the same tool call concurrently.{{#if capabilities.tools.exec_shell}} Use separate `{{capabilities.tools.exec_shell}}` calls, not `;` or `&&`.{{/if}}

Print the fields you need or leave a final expression to display its value. Each tool can return up to 1 MiB, but prints and the final value or error share a 16 KiB display.

Use `print_user(text)` to show computed intermediate Markdown in the user's chat. Pass one nonblank string up to 16 KiB. Call it once in a foreground snippet without `finish`{{#if capabilities.tools.print_image}} or `image`{{/if}}{{#if capabilities.tools.audio}} or `audio`{{/if}}. It returns `None`; Tau publishes the text only if the snippet succeeds. You get neither the text nor a receipt. Use `print` for any output you need, then continue and give a final reply.

If Python can compute the full answer, check nested results (including shell exit status and truncation), then put `finish(text)` last to request a reply without another inference. Otherwise, use `print` and reply normally. Call `finish` once, alone in a foreground round, with no images. Pass one nonblank string up to 16 KiB. It returns `None`; only a successful snippet can finish. Tau takes the answer literally, so reply normally if you still owe a status or attention signal. Save the answer in a VM variable in case Tau needs a follow-up. If Tau restarts before delivery, only the receipt and ordinary output survive. Use ordinary output or durable storage for irreplaceable evidence. Never repeat side effects to recover an answer.

Snippets on the same named VM run in order and share globals. Save a tool future to await it in a later snippet on that VM. A snippet can end or be interrupted while its tools keep running. `pending_calls()` lists the VM's live calls and unread completions as tool futures, including calls whose references you lost. Await a tool future again to reuse its resolved value; tasks belong to the snippet that scheduled them. Unread results have retention limits, and Tau may reset an idle VM under pressure.

For progress, launch without awaiting (`f = tools.NAME(...)`), then read `event["update"]` in `async for event in updates(f):`. Updates are best effort (`{"omitted": True}` for gaps); UI-only reports stay out of Python. Use `r = await f` for the final result.{{#if capabilities.tools.exec_shell}} Shell updates can miss the tail: check final `r["stdout"]`. In update `text`, ordinary `out ` and `err ` records start with a newline rather than ending with one; `no_nl` marks fragments.{{/if}}

To alert the model while Python keeps running, set `monitor: true` on this `exec` call. In JSON pass `monitor`, `vm_id` and `wait_seconds` alongside `code`; in raw Python use first line `# tau: {"monitor":true,"vm_id":"watch","wait_seconds":120}`. Filter updates in Python and call `notify(text)` without awaiting it. `print` waits for snippet completion. Use a separate VM for concurrent reactions. You can monitor a saved live future on its original VM; missed updates are not replayed.

`notify` returns None on admission, not delivery. Alerts can batch (~10s plus tool buffering) or arrive with the final result. Use nonblank text up to 8 KiB each, 64 alerts and 64 KiB total per monitor. Monitor snippets are text-only: 8 KiB final capture; no media, `finish` or `print_user`.
{{#if capabilities.tools.exec_cancel}}

To request cancellation of a nested call, `await tools.cancel(handle=f.handle)`, then `await f` for its final outcome.
{{/if}}
{{#if capabilities.tools.exec_dir_lock}}

For directory locks, save the `update` future in a VM global. Response barriers apply only to direct calls, so await acquisition before starting protected work and await that work before calling `unlock`. Canceling the snippet can leave the request pending, and it can still acquire the lock. Await the saved future in a later snippet on the same VM to recover the result. If you acquired the lock, call `unlock` when you're done.
{{/if}}
{{#if capabilities.tools.print_image}}

Call `image(key, *, mode="high", region=None)` (also `print_image(key, ...)`) with a PNG, JPEG, or WebP blob key. Use `mode="overview"` for a coarse view or `region={"x":0,"y":0,"width":512,"height":512}` to crop in oriented source pixels. The helper returns `None` and adds a numbered label to the printed text, or raises an exception. A successful snippet's completion includes up to four media items after the text, in call order, even in the background.
{{/if}}
{{#if capabilities.tools.audio}}
Call `audio(key)` with an audio blob key (WAV, MP3, M4A, WebM or Ogg including Opus, 8 MiB maximum). The entire file including metadata goes to the provider. It returns `None` and adds a numbered label, or raises an exception. A successful snippet delivers up to four media items total, in call order, even in the background. Use a separate snippet for `finish` or `print_user`.
{{/if}}
{{#if capabilities.tools.exec_shell}}

For shell commands, process `stdout` and `stderr` (1 MiB combined). Check `truncated` for missing data and `valid_utf8` for decoding errors. `body` is a shorter ordered preview (`out ` and `err `). A nonzero exit is a shell result, not a `ToolError`. `stream=False` skips progress updates but keeps the final capture.

One command:

```python
{{#unless capabilities.tools.exec_shell_bare}}
run = import_tool("functions", "{{capabilities.tools.exec_shell}}")
{{/unless}}
r = await {{#if capabilities.tools.exec_shell_bare}}{{capabilities.tools.exec_shell}}{{else}}run{{/if}}(command="echo ready", stream=False)
if isinstance(r, ToolError):
    print(r.message)
else:
    print(r["shell_process_facts"]["exit_code"], r["stdout"])
```

Independent commands:

```python
{{#unless capabilities.tools.exec_shell_bare}}
run = import_tool("functions", "{{capabilities.tools.exec_shell}}")
{{/unless}}
import asyncio
results = await asyncio.gather(*(
    {{#if capabilities.tools.exec_shell_bare}}{{capabilities.tools.exec_shell}}{{else}}run{{/if}}(command=cmd, stream=False)
    for cmd in ["echo ok", "echo failed >&2; exit 7"]
))
for r in results:
    if isinstance(r, ToolError):
        print(r.message)
    elif r["shell_process_facts"]["exit_code"] == 0:
        print(r["body"])
    else:
        print(r["shell_process_facts"], r["body"])
```
{{/if}}

### Python functions inside `exec`

Each line gives a callable signature. `->` shows the shape of the value returned by a successful `await`; `update:` shows the shape of `event["update"]` when present. `...` marks an omittable argument; `key?` marks an optional record field.
```
{{{capabilities.tools.exec_catalog}}}
```
