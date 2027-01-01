{{!-- See specs/GATE-model-facing-prompt-guidance.md. --}}
{{#if capabilities.tools.exec_only}}
Call catalog functions as Python inside `exec`; tool syntax in a final answer is plain text.
{{/if}}
{{!-- Calling starts the work; awaiting returns the result or a ToolError value.
     Keep that distinction in the Python instructions, not the native wait guidance.
     Demonstrate bare calls using the available shell alias instead of listing aliases
     or teaching standard Python concurrency. Separate shell calls expose each exit
     status and can overlap; this is a design rationale, not a measured improvement. --}}
`exec` runs restricted Python. Use catalog tools for external I/O, not `open`, `os`, or `subprocess`.

`tools.NAME(keyword=value)` starts a call and returns an awaitable. Invalid calls raise. Await for a result or `ToolError` (`.message`, `.details`, `.cancelled`).

Use `import_tool("functions", name)` for dynamic or Python-incompatible names.
{{#if capabilities.tools.exec_shell}}

```python
{{#unless capabilities.tools.exec_shell_bare}}
run = import_tool("functions", "{{capabilities.tools.exec_shell}}")
{{/unless}}
a = {{#if capabilities.tools.exec_shell_bare}}{{capabilities.tools.exec_shell}}{{else}}run{{/if}}({{capabilities.tools.exec_shell_command_arg}}="git status --short")
b = {{#if capabilities.tools.exec_shell_bare}}{{capabilities.tools.exec_shell}}{{else}}run{{/if}}({{capabilities.tools.exec_shell_command_arg}}="git diff --stat")
results = await asyncio.gather(a, b)
view(results)
```
{{/if}}

`asyncio`, `json`, and `re` are pre-imported.
{{!-- Change svtouruq aimed to reduce delimiter tracking while composing long tool arguments.
     This is a design rationale, not a measured improvement. --}}
Prefer shallow nesting. Assign long arguments to variables and use triple quotes for multiline strings.
Start independent calls together.{{#if capabilities.tools.exec_shell}} Prefer separate shell calls for independent commands so they can overlap and report individual exit statuses.{{/if}}

{{!-- Explicit display avoids relying on a REPL echo. Give the size limit where agents
     choose what to show; the truncation notice itself identifies overflow recovery. --}}
Final expressions aren't shown. `view(x)` displays formatted output and returns `x` unchanged. Use `print` for selected data.
Filter bulk output to fit the 16 KiB display limit.

{{!-- A snippet ending does not establish that its nested calls stopped.
     Distinguish tool calls from snippet-local tasks and point to recovery before retrying. --}}
Snippets on the same VM run in order and share globals.
Tool calls can outlive a snippet; Python tasks cannot.
Check `pending_calls()` for live or unread calls, or `recall(id)` for recent results, before repeating side effects.
VM state can expire.

{{!-- Keep progress distinct from the final result and surface the option to
     wake the agent. Move conditional streaming details into bundled help so
     agents that don't stream don't pay for them on every prompt. --}}
For streaming progress, use `async for event in updates(f)`. Updates are best-effort; await `f` for the final result. In monitor mode, `notify(text)` can wake you before completion.{{#if capabilities.tools.exec_skill}} For framing, limits, and an example, load `tau-self-knowledge-codemode-streaming`.{{/if}}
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
{{/if}}

### Python functions inside `exec`

Signatures: `->` successful result, `update:` payload of `event["update"]`, `...` omittable argument, `key?` optional field.
```
{{{capabilities.tools.exec_display}}}
```
