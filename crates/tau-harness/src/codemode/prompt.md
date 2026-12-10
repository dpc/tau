Snippets on the same named VM run in order and share globals. Call `tools.name(keyword=value)` to start a tool immediately and get a handle. Use `f = tools.name` to bind a tool without calling it, or `import_tool("functions", name)` if the name is chosen at runtime, is a Python keyword like `import`, or starts with `_`. Use `signature(f)` to look up its catalog line without calling it.

`wait(h)` returns the aggregate value or a `ToolError` with `.message`, `.details`, and `.cancelled`. `wait([a, b])` and `wait(a, b)` return a list in input order, including individual failures. Waiting leaves sibling calls' terminal events available. Unread terminal events survive idle snippets within retention limits; save delivered values for reuse. An evicted terminal yields an error.

`select([h, ...])` returns `(handle, event)` or `None` when exhausted. An event has `update`, `result`, `error`, or `cancelled`. Updates may be omitted (`{"omitted": True}`); UI-only reports stay out of Python. Reading an update leaves the full terminal event available. Selecting a terminal event consumes it. Print or return only what the model needs.

For example, if `shell_command` is listed below:
```python
run = tools.shell_command
calls = [run(command=cmd) for cmd in ["printf ok", "exit 7"]]
for r in wait(calls):
    if isinstance(r, ToolError):
        print(r.message)
    elif r["shell_process_facts"]["exit_code"] != 0:
        print(r["shell_process_facts"], r["body"])
```
A nonzero exit comes back as a shell result. The aggregate includes captured output even after streaming.

In the shell result’s `body`, `out ` prefixes stdout and `err ` prefixes stderr; `(no_nl)` marks an output segment with no trailing newline.

Shell sends a live output batch 15 seconds after its latest pending byte or 30 seconds after its first pending byte, whichever comes first; a command may finish with only a terminal event.

### Available tools

Each line gives a callable signature. `->` shows the shape of the value returned by a successful `wait(h)`; `update:` shows the shape of `event["update"]` when present. `...` marks an omittable argument; `key?` marks an optional record field.
```
{{{capabilities.tools.exec_catalog}}}
```
