{{!-- See specs/GATE-model-facing-prompt-guidance.md. --}}
{{#if capabilities.tools.exec_only}}
Call catalog functions as Python inside `exec`; tool syntax in a final answer is plain text.
{{/if}}
{{!-- Calling starts the work; awaiting gets the result or raises ToolError.
     Keep that distinction in the Python instructions, not the native wait guidance. --}}
`exec` runs restricted Python. Use catalog tools for external I/O, not `open`, `os`, or `subprocess`. {{#if capabilities.tools.exec_bare_tools}}Bare aliases: {{#each capabilities.tools.exec_bare_tools}}`{{this}}`{{#unless @last}}, {{/unless}}{{/each}}. {{/if}}Bind `f = tools.NAME` or use `f = import_tool("functions", name)` for dynamic names, Python keywords or leading `_`. Binding does not call the tool. Call `f(keyword=value)` to start work; invalid calls raise. Inside Python, await catalog calls for their result or `ToolError` (`.message`, `.details`, `.cancelled`).

Fresh Python VMs already import `asyncio`, `json`, and `re`; use them directly.
{{!-- Change svtouruq aimed to reduce delimiter tracking while composing long tool arguments.
     This is a design rationale, not a measured improvement. --}}
Prefer shallow nesting. Assign long arguments to variables and use triple quotes for multiline strings.
Start independent calls together. For dependent chains, put each item’s chain in `async def work(x)`, then `await asyncio.gather(*(work(x) for x in items))`. Results follow input order. To react to the first completion, create tasks and use `asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)`. Share a task when multiple coroutines await one call.{{#if capabilities.tools.exec_shell}} Use separate `{{capabilities.tools.exec_shell}}` calls, not `;` or `&&`.{{/if}}

Final expressions aren’t shown. `view(x)` displays formatted output and returns `x` unchanged. Pass a tool result or list of results; shell output is sanitized.
Filter bulk output to relevant fields (16 KiB display including errors; 1 MiB per tool).
If `view` or `print` output truncates, inspect reported overflow in `_tau_last_print` on the same VM. It can be a prefix (up to 1 MiB); the next overflow save replaces it.
`print_user(text)` sends intermediate Markdown without receipt or echo; `print` is for your own output.
For a complete computed reply, verify nested results (including shell exit and truncation), then put `finish(text)` last in its own foreground round. It replies literally. Reply normally if status or attention is due.
Use one delivery helper once per foreground snippet, no media, nonblank text ≤16 KiB. Both return None and publish only on success. Save answers in globals for follow-up; restart before delivery preserves only receipt and ordinary output. Persist irreplaceable evidence; never repeat side effects for recovery.

Snippets on one named VM run in order and share globals. Save futures to await or re-await there; tools can outlive interrupted or finished snippets, but tasks belong to their snippet. `pending_calls()` recovers futures for live calls and unread completions. Results have retention limits; idle VMs can reset under pressure.

IDs in `call-trace:` identify calls. `recall(id)` returns a recent result or ToolError in this VM without awaiting. Check before repeating side effects.

For progress, launch without awaiting (`f = tools.NAME(...)`), then read `event["update"]` in `async for event in updates(f):`. Updates are best effort (`{"omitted": True}` for gaps); UI-only reports stay out of Python. Use `r = await f` for the final result.{{#if capabilities.tools.exec_shell}} Shell updates can miss the tail: check final `r["stdout"]`. In update `text`, records start with a newline rather than ending with one; trailing `[no_nl]` marks fragments.{{/if}}

For live alerts, set `monitor: true`, with `vm_id` and `wait_seconds` alongside `code` in JSON, or first line `# tau: {"monitor":true,"vm_id":"watch","wait_seconds":120}` in raw Python. Filter updates and call `notify(text)` without awaiting; `print` waits for completion. Use another VM to react concurrently. Monitoring a saved future on its VM does not replay missed updates.

`notify` returns None on admission, not delivery. Alerts may batch (~10s plus buffering) or arrive with completion. Nonblank text: 8 KiB each, 64 alerts and 64 KiB per monitor. Monitors capture 8 KiB final text; no media, `finish` or `print_user`.
{{#if capabilities.tools.exec_cancel}}

To request cancellation of a nested call, `await tools.cancel(handle=f.handle)`, then `await f` for its final outcome.
{{/if}}
{{#if capabilities.tools.exec_dir_lock}}

For directory locks, save the `update` future in a VM global. Response barriers apply only to direct calls, so await acquisition before starting protected work and await that work before calling `unlock`. Canceling the snippet can leave the request pending, and it can still acquire the lock. Await the saved future in a later snippet on the same VM to recover the result. If you acquired the lock, call `unlock` when you're done.
{{/if}}
{{#if capabilities.tools.exec_media}}
{{{capabilities.tools.exec_media}}}
{{/if}}
{{#if capabilities.tools.exec_shell}}

Shell: use `view` directly on whole results for formatted output with status and omission warnings. For programmatic use check `r["shell_process_facts"]["exit_code"]` (nonzero isn't ToolError), `truncated`, `valid_utf8`. `stdout` + `stderr` ≤1 MiB; `body` preserves order but can be shorter. `stream=False` skips updates only. Stdout may use a terminal; stdin is at EOF. Redirect stdout for machine output. Pipelines can mask upstream exit status.

```python
run = {{#if capabilities.tools.exec_shell_bare}}{{capabilities.tools.exec_shell}}{{else}}import_tool("functions", "{{capabilities.tools.exec_shell}}"){{/if}}
one = run({{capabilities.tools.exec_shell_command_arg}}="echo one")
two = run({{capabilities.tools.exec_shell_command_arg}}="echo two")
results = await asyncio.gather(one, two)
view(results)
```
{{/if}}

### Python functions inside `exec`

Signatures: `->` successful result, `update:` payload of `event["update"]`, `...` omittable argument, `key?` optional field.
```
{{{capabilities.tools.exec_display}}}
```
