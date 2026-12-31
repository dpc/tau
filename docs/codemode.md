# Code mode (`exec`)

The standard `tau` binary includes restricted Python and experimental Scheme.
When a snippet needs a new VM, Tau runs its own executable in a separate worker
process, so you don’t need a second binary. Code mode is off by default.

To build from source, use Rust 1.98 or newer and run
`cargo build --release -p dpc-tau --bin tau`. Add `--no-default-features`
to omit both interpreters. With that build, Tau rejects code mode `exec` calls without
looking for a worker on `PATH` or beside its executable.

To enable code mode in selected sessions, add this harness profile:

```yaml
profiles:
  code:
    codemode: true
```

Start Tau with `tau --profile code`. You can choose any profile name.
Set `codemode: true` to select exclusive Python code mode. Add `exec`
to `enable_tools` for each role that needs it.

Set `codemode` at the top level or in a profile. For routine use, choose
standard tools (`false`) or exclusive Python code mode (`true`). The scalar settings
work as follows:

- `false` (default): Use standard tools only. Extensions can register the name
  `exec`.
- `hybrid`: Use Python `exec` alongside standard tools for testing and
  experiments. Hybrid is not recommended for routine use: you spend prompt
  tokens on both sets of tool instructions, and agents tend to favor one
  interface. If you used `true` to get both, use
  `hybrid` to keep that behavior.
- `true`: Call `exec` and native controls (`wait`, `compact`, `agent_compact`,
  and `shutdown`) directly if your role grants them. Call provider-hosted
  `web_search` directly if the role's web policy selects it for the current
  model. For other eligible tools, use the Python catalog and await the results
  inside `exec`. Use native `wait` to join outer background calls or wait for
  activating input.

To choose a mode and interpreter by model, use an ordered list instead of a scalar:

```yaml
codemode:
  - {model: "local/qwen*", mode: exclusive, interpreter: scheme}
  - {model: "chatgpt/*", mode: exclusive}
  - {mode: disabled}
```

After expanding aliases, Tau checks the resolved `provider/model` against the
rules in order for each agent and prompt. The first match wins. A `*` in the
glob can match across slashes, including slashes within the model ID. Omit
`model` only on the final rule, to make it a fallback. If no rule matches, Tau
uses `disabled`. The rule modes `disabled`, `hybrid`, and `exclusive` correspond
to `false`, `hybrid`, and `true`, respectively.

Any `codemode` value in a profile replaces the entire policy. A profile that
omits `codemode` inherits the policy. Any enabled rule reserves the name `exec`
for the session, even on routes that hide the tool. Each role still needs a
grant to use it.

Switching models affects the next prompt. A live checkpointed continuation
after a tool call keeps its original model and code mode. After a restart, Tau
keeps the recovered model and selects its code mode using the new startup policy.

## Experimental Scheme

To use experimental Scheme in exclusive mode for every model in the example
profile, replace the `codemode` value with a single rule and omit the `model`
filter:

```yaml
profiles:
  code:
    codemode:
      - {mode: exclusive, interpreter: scheme}
```

Start Tau with the same `tau --profile code` command.

Each rule can specify `interpreter: python` (default) or `interpreter: scheme`.
Scalar policies use Python. A live continuation keeps its interpreter.
Tau does not substitute one interpreter for the other.
Named VMs are local to an agent and language. Switching languages leaves the
previous VM and its nested calls intact. Switch back to reuse live globals and
tool futures or handles. Both languages count toward the same limits.

The Scheme worker runs a small in-tree interpreter (`tau-scheme`). Bind a
tool with `(import-tool "functions" "name")`. Call it with alternating quoted
argument names and values, then pass the returned handle to `wait`.
The catalog shows type metadata rather than Scheme call syntax. For example,
when the role grants `exec_command`:

```scheme
(define run (import-tool "functions" "exec_command"))
(define h (run 'cmd "echo ready" 'stream #f))
(define r (wait h))
(if (tool-error? r) (get r "message") (get r "stdout"))
```

Add `implicit_wait: true` to a Scheme rule to enable implicit waits. The option
is off by default. When enabled, Tau waits if the first argument to `get` or
`tool-error?`, any argument to `print` or `display`, or the final expression
evaluates to a handle. Binding or passing a handle, or putting one in a list or
object, does not by itself trigger a wait. An implicit read consumes the
terminal event just like `wait` and caches the result or tool error on the
handle. Explicit `wait` and `select` never use that cache. Tau warns the model
once per loaded agent, across VMs.

On Function models, send the same `code`, `vm_id` and `wait_seconds` fields.
On Custom models, send raw Scheme with an optional first line such as
`; tau: {"vm_id":"build","wait_seconds":120}`. This is a source envelope,
not a constraint on Scheme syntax. See the
[Scheme prompt](../crates/tau-harness/src/codemode/scheme.md) for the
subset and delivery helpers. The following examples use Python.

## Python

In a fresh Python VM, you can use `asyncio`, `json`, and `re` without
importing them. Explicit imports still work.

Use `print_user(text)` to show intermediate output in the user's conversation.
This example shows the user the computed rows and gives the model only a
short signal:

```python
print_user("\n".join(rows))
print("k")
```

Pass one nonblank Markdown string up to 16 KiB. The call stages the text and
returns `None`. Call it once per snippet, without `finish`, `image` or `audio`.

Tau publishes the text only for a successful foreground result on a user
turn. A background call or an older attached UI causes a delivery error, even
if the code ran. The transcript keeps the text with the result and shows it
even when tool display is off.

The model sees `print` output. It receives neither the Markdown passed to
`print_user` nor a delivery receipt. Save values for follow-up questions.
The Markdown does not set status, end the turn, or supply `tau exec`'s final
stdout.

When the snippet can compute the entire answer, put `finish(text)` last.
For example, if the user asked only for the count of matching rows:

```python
matches = [row for row in rows if row["state"] == "open"]
answer = str(len(matches))
finish(answer)
```

Check nested tool results first, including shell exit status and truncation.
Use `print` instead if you still need to interpret the output. `finish` stages
one nonblank UTF-8 string up to 16 KiB and returns `None`. Tau keeps `print`
output separate from the answer. Use media helpers only in
snippets without `finish`. The answer cannot issue status or attention commands.

Tau can skip the next model call when a single foreground snippet succeeds
on a user turn and no other work requires attention. A background call,
new input, pending work in another VM, or a status challenge can require an
ordinary follow-up instead. Only an accepted answer enters assistant history;
future prompts still include it. `tau exec` validates it like any other answer.

Save the answer in a Python variable in case Tau needs a follow-up. A
successful tool receipt confirms execution, not delivery. If Tau loses the VM
or restarts before it accepts the answer, only the receipt and ordinary
diagnostics survive. Use ordinary output or a durable artifact for results you
cannot reproduce. Never repeat side effects to recover an answer. If you still
owe a status or attention signal, reply normally.

Tau uses the ordinary model path while an older UI is connected. With turn-end
compaction policies, Tau can skip the follow-up only if the request that called
exec reported a nonzero input token count for the selected model and that count
was below every active threshold. Skipping the follow-up can postpone compaction
if it would have crossed a threshold. Tau runs the usual preflight checks on
the next real request.

If your prompt offers `image`, call it like `print`: use the bare function
name and pass a PNG, JPEG, or WebP blob key. There's no tool handle to wait on.

```python
print("Overview")
image(key, mode="overview")
print("Detail crop")
image(key, region={"x": 10, "y": 20, "width": 512, "height": 256})
```

`image` and its alias `print_image` use the same preparation and crop rules
as `view_image`, with high detail by default. The helper waits for preparation,
then returns `None` to Python or raises an exception. Python receives no pixels. Each successful call adds a
numbered label to the printed text. A successful snippet's completion includes
up to four media items after the text, in call order. This also applies to background
completions. Print truncation leaves the images intact, and `_tau_last_print`
stores only text. Tau omits the images if the snippet fails or is canceled.

If the model supports native audio, pass an audio blob key to `audio(key)`,
just as you pass an image blob key to `image(key)`. Python receives no audio samples.
Images and audio share the four-item limit per snippet. See
[audio input](blobs.md#audio-input) for format and retention details.

In both code modes (`codemode: hybrid` and `codemode: true`), Tau exposes
granted `exec` as raw Python on models that support Custom tools, including
Codex. Send the Python snippet as-is, without JSON escaping. The Lark grammar
follows Codex’s pattern of an optional pragma followed by raw source. For
Tau, the pragma is a first-line Python comment that starts with `# tau:`.
The comment takes a JSON object with optional fields for the VM, foreground
wait, and monitor mode:

```python
# tau: {"vm_id":"build","wait_seconds":120}
print(42)
```

On models without Custom tool support, Tau exposes `exec` as the JSON function
`exec(code, vm_id="main", wait_seconds=15, monitor=false)`. Traditional mode does not expose
the built-in Python `exec` tool. The input format is separate from the Responses
mode: only exclusive code mode selects [Responses Lite](providers.md) for eligible private
ChatGPT models. Hybrid and traditional use Standard Responses, which supports
parallel direct calls and hosted search on eligible routes. Lite allows one
direct call at a time and has no hosted search. Eligible direct Lite accounts
offer standalone `web_search` inside `exec`. Call `web_search_external` to
choose external search when authorized. A single Python snippet can still
start multiple tools in parallel.

`exec` runs a snippet in a named Python VM scoped to one loaded agent in one
live session. Within a VM, snippets share Python globals and run in submission
order. Different VMs can run concurrently. Python has no filesystem, network
or process authority. The outer tool result includes captured `print` and `view` output
and any exception. Python evaluates the last expression without displaying
its value. Use `print` or `view` to see the value.

If the next decision depends on a slow snippet, use `exec(code=..., wait_seconds=120)`. In a quiet round, Tau waits up to two minutes before asking the model what to do next. The fallback defaults to 15 seconds and accepts integers from 1 to 1440; `1` is an alias for `2`. Tau measures the wait from dispatch, including time in the VM queue. Ready input can interrupt the wait after two seconds. A sibling call's earlier fallback deadline can move the round into the background once all calls are eligible. The snippet keeps running in the background. If it finishes early, Tau skips its fallback wait, though sibling calls can still delay delivery of the result. Inside the snippet, await the tool futures whose results you need.

Globals, futures, and queued snippets exist only in live runtime state.
Replay reconstructs neither VMs nor side effects. If a worker fails hard, Tau
retires its VM and fails its queued snippets. A later call can create a fresh VM.

Use `view(x)` to display formatted output and keep working with the same
value. The call returns `x` unchanged:

```python
one = tools.exec_command(cmd="echo one")
two = tools.exec_command(cmd="echo two")
results = await asyncio.gather(one, two)
view(results)
assert results[0].stdout == "one\n"
```

If you pass a list containing a tool result dictionary, Tau displays each
entry as it would on its own, in input order. A blank line separates entries.
Empty lists, other lists, and tuples use ordinary Python formatting.
With zero or multiple arguments, `view` returns `None`. `print` keeps its
normal Python behavior and always returns `None`.

For shell results, Tau shows the call ID, tool name, and command before the
status headers. An ordinary exit displays `exit: N`, including `exit: 0`.
Tau shortens commands over 32 characters with an ellipsis in the middle. It
escapes control characters and reports failures, omissions, and lossy decoding.
Ordinary lines have no prefix or suffix. Exceptions use trailing flags, as in
`text [invalid-utf8,no_nl]`. Literal text can look like a flag, so use structured
fields rather than parsing the display.

Tau uses `body` for observed line order. When `body` omits lines or Python
edits the captured text, Tau groups the current output by stream. The usual display
and overflow limits apply.

`__tau_tool_name` and `__tau_tool_fmt_kind` are attributes on top-level
result dictionaries. Tau uses them as display hints; they are not dictionary
keys. To display media, call `image` or `audio`.

Calling the tool starts it immediately and returns a tool future. Bare names such as
`read`, `edit`, `shell`, and `exec_command` work the same way when granted.
To bind without calling, use `lookup = tools.lookup`; for a dynamic name, a
Python keyword, or a name starting with `_`, use
`lookup = import_tool("functions", name)`. Pass tool arguments by keyword.

To collect concurrent results in input order, use
`results = await asyncio.gather(a, b)`. If an item has dependent steps,
put them in one `async def` and gather the coroutine for each item.
That lets each item start its next step as soon as the previous one ends.

To act on the first completion, schedule the coroutines with `asyncio.create_task`
and use `done, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)`.
If multiple coroutines need to await the same tool call concurrently, have
them await a shared task. Tasks belong to the snippet that scheduled them.
Save the underlying tool future in a global to await it in a later snippet on
the same VM.

In exclusive mode, the `exec` prompt lists core signatures and names additional tool families. To see a family’s signatures, use `print(await tools.tool(query="agent"))` in Python or `(wait ((import-tool "functions" "tool") 'query "agent"))` in Scheme. Search by keyword (`trace export`) or by tool name (`=agent_start` forces an exact lookup, even if a family has the same name). Query `media` for instructions on the available image and audio helpers. If you know the tool, you can call it without a lookup. Lookups start like other nested calls, so you can run independent calls while a lookup is in progress.

The harness lists shell tools, common operations such as `skill`, `message` and `papercut`, and granted nested tools tagged `tool:core` inline. The tag controls presentation; it does not grant access. The prompt lists the full catalog in hybrid mode and in exclusive mode if another tool already owns the name `tool`.

The catalog pairs each tool’s visible name with its signature. With protocol 29.43 on both sides, Tau derives a signature at registration for ordinary extension functions that lack a usable explicit signature. The derived signature lists keyword arguments from the input schema and uses `object` for the unknown result type. As an extension author, you can supply an explicit signature to describe the result of `await` (or Scheme `wait`) and any semantic updates. Older extensions need an explicit signature for `exec`. Tag a tool `tool:direct-only` to keep it out of `exec`; omit the explicit signature too if you support older harnesses.

The harness checks the current grant against the original prompt when you bind or call a tool. An existing binding stops working if the grant is revoked or the backing provider changes.

Examples of tools you can call, subject to your grants, include supported extension functions, `apply_patch`, and the built-in `cancel`, `skill`, `message`, `channel_action`, `route`, `session_connect`, `agent_list`, `agent_watch`, `agent_start`, `session_list`, `status`, `request_attention`, `self_info`, `agent_trace_summary`, and `agent_trace_export` tools.

To send an agent a text message, pass its `@agent` address as `recipient_id`:

```python
receipt = await tools.message(recipient_id="@engineer-abcd", message="The focused checks passed.")
print(receipt.message if isinstance(receipt, ToolError) else receipt)
```

In both hybrid and exclusive code mode, Tau exposes `status` and `request_attention` in Python and Scheme according to each tool's role grant. In Python, use `await tools.request_attention(reason="Approve the release?")` in place of the trailer. On success, both tools return `None` in Python or `null` in Scheme.

In traditional mode, you can call either tool with its grant even though Tau
does not advertise it in the tool list. A successful direct call has empty
output.

Besides shell, ordinary extension functions tagged `tool:output-stream` support ordered text updates in `exec` when both sides support protocol 29.44, even if the function has no explicit signature. Tools can also report structured progress. Other harness-internal tools, unsupported custom tools, provider-native tools, and provider-content images remain direct-only.

If you have the standard Codex `apply_patch` tool, assign the patch text to
`patch` and call `result = await apply_patch(patch)` in Python. If the tool
is renamed, pass the text as the `patch` keyword argument. For direct
calls, send the same text as raw input using the Codex single-environment
Lark grammar. Both forms follow the same authorization, file mutation, and
locking rules. On success, the tool returns the changed-file summary as text.
If a hunk fails after earlier changes, look for the partial changes in
`ToolError.details`.

Use `await tools.skill(query="project-guide")` to load a skill from the
calling agent’s setup. Read the loaded skill body from the dictionary’s
top-level `content` key. Check `truncated` to see whether Tau cut the body
short. With multiple matches, the dictionary includes up to 50 ranked entries
in `matches` and the full count in `total_matches`, even when Tau loads a skill.
If a tie prevents Tau from loading a skill, the dictionary includes `guidance`
instead of the loaded skill fields. With no matches, the tool returns
guidance as plain text.

To include skill bodies in a keyword search, set `search_content=True`. The
tool reads at most 64 KiB of source content per skill. For large results,
print slices to stay within the display limit.

To send a Tau blob reference without uploading its bytes, use `await tools.message(recipient_id="@worker", attachments=[{"blob": key}])`. For a native destination, use `await tools.channel_action(destination="!bridge/room", operation="describe")` to discover supported options and attachment modes. Set `attachment_mode` explicitly when sending native attachments. Use a supplied one-shot CLI address only for the final text reply.

### Results, progress, and cancellation

Awaiting a tool future yields its JSON result or a `ToolError` value with
`.message`, `.details`, and `.cancelled`. The await does not raise that error. Successful `None` values and
dictionaries with an `error` key are ordinary data. Invalid arguments and
other admission errors raise. At the live-call limit, the future yields a
`ToolError` without starting the tool. Await the same future again to
reuse its resolved value. If decoded data exceeds the worker's memory budget,
the await can raise a catchable `MemoryError`, even for a single result.

In successful Python tool results, you can read dictionary fields with
`r.stdout` or `r["stdout"]`, including nested fields such as
`r.shell_process_facts.exit_code`. Dictionary methods take precedence:
use `r["items"]` for a key named `items`.

Start the tool call and save its future as `f`. Use `async for` over
`updates(f)` to read progress, then await `f` for the final result:

```python
f = exec_command(cmd="make")
async for event in updates(f):
    print(event["update"])
r = await f
```

Update envelopes carry semantic tool output or progress, not UI-only status.
For shell source updates, look for `text`, `sequence`, and `omitted_bytes`
under `update`. Progress is best effort: the VM keeps updates for interested
readers, evicts old updates on overflow, and drops updates while idle. A
queued snippet can read retained updates.

To read one envelope, use `event = await next_update(f.handle)`. A bare
`None` marks the end of the stream; an envelope can also have `None` in its
`update` field. With either interface, you can still await the final result.

Shell updates can omit the final lines. Check `r["stdout"]` and `r["stderr"]`
in the final result. In a batch's `text`, output records
have a leading newline rather than a trailing one. Read the last record in
each batch immediately. The trailing `[no_nl]` marker indicates a fragment.

Use `asyncio.gather` to read progress updates while awaiting the tool result.
In this example, `f` is the tool future for an export you started, and `enrich`
and `seal` are async helpers:

```python
async def reader(f):
    async for event in updates(f):
        if is_sample(event["update"]):
            return await enrich(event["update"])

async def terminal_path(f):
    result = await f
    if isinstance(result, ToolError):
        return result
    return await seal(result)

sample, receipt = await asyncio.gather(reader(f), terminal_path(f))
```

With `await f` inside `terminal_path`, you can start `seal` when the export
succeeds, even if `enrich` is still running. If you call `seal` after
`await asyncio.gather(reader(f), f)`, you wait for both. Progress updates
can be omitted, so handle `sample` being `None`.

Set `monitor: true` on a Python `exec` call so that snippet can send updates
to the model through `notify(text)` before it finishes. You can launch a
streaming tool in the snippet or watch one already running if you have its
live future in the same VM. You don't need a dedicated VM or separate service.
On Function models, pass `"monitor": true` alongside `code`, `vm_id`, and
`wait_seconds`. On Custom models, use the pragma below. Use the shell tool
name you have enabled.

```python
# tau: {"vm_id":"watch","monitor":true,"wait_seconds":120}
f = tools.exec_command(cmd="make test", stream=True)
async for event in updates(f):
    u = event["update"]
    if u and "FAIL" in u.get("text", ""):
        notify(u["text"])
r = await f
print(r.message if isinstance(r, ToolError) else r["shell_process_facts"])
```

The snippet forwards only batches containing `FAIL`. Check the final capture
even if no update matches. If you saved the live future as `f`, omit the
launch line and use `updates(f)` in the same VM to consume subsequent
updates. You can't attach by PID or outer call ID, subscribe across VMs, or
replay missed output.

Use a different VM for concurrent reactions. If you cancel the monitor,
the nested call can keep running. Recover its future on the same VM to
check or cancel the call.

`notify(text)` returns `None` as soon as Tau accepts the text. Tau sends
notifications as [ordinary streamed tool output](../specs/SPEC-streamed-tool-output.md).
It can batch them for ten seconds or fold them into a quick foreground result.
Tau delivers `print` output when the snippet ends. Shell progress adds its
own delay (15 seconds idle or 30 seconds since the batch started). Updates
can interrupt a native `wait` unless it sets `complete_only`; they never
interrupt active inference. The foreground wait sets the fallback for the
tool call; it doesn't set a runtime limit for the monitor.

A monitor accepts up to 64 nonblank notifications: 8 KiB of UTF-8 per
notification and 64 KiB total. `notify` raises if Tau rejects an update.
Tau orders accepted updates before the terminal result, even on error
or cancellation. Monitors have an 8 KiB final capture limit and can't use
media, `print_user`, or `finish`, even if they send no updates.

With the `cancel` grant, `await tools.cancel(handle=f.handle)` returns
`None` once Tau commits acceptance of the cancellation schedule for a nested
call on this VM. On success, Scheme returns `null` and a traditional call has
empty output. To cancel an outer call you own, pass `tool_call_id` instead of
`handle`. `timeout` replaces the cancellation delay in seconds (default: 0).
To learn how the target call ended, await its future for a nested call or use
`wait` for an outer call.

In `exec`, use `shell(command=...)` or `exec_command(cmd=...)`, according to
your role. Both stream by default; set `stream=False` to suppress intermediate
source updates. Process the captured streams from `stdout` and `stderr`.
For formatted shell output in observed order without stream labels, read `body`.
Check `shell_process_facts` for the observed exit code or signal. A nonzero exit
is a command result. Direct shell calls use the same bare lines and trailing flags
for live updates and the final tail.

The harness applies the invocation policy to every tool call. For an explicit
tool output other than shell, the harness selects the producer's machine data
for the nested result, or the complete bounded text if the producer supplies
no machine data. The hosted web search and fetch tools return
text with the `adapter` and `operation` headers intact. The `adapter` names the
adapter that returned the result, including after failover. Ordinary JSON
values retain their shape. Awaiting a tool returns the full bounded result even
after you read updates.
Inner results do not become model tool responses or wait receipts. Print or
return only the data the model needs.

You can observe child reports live through the usual publication and
interception paths. A child can outlast the snippet that launched it, and a
later snippet in the same VM can read the retained terminal result. A restart
does not restore the VM, its futures, or its unread results, and does not rerun
the child.

`papercut_list` returns the full listing as a Python string, with `generation:` and `count:` headers even when the list is empty. Pass the generation value as `expected_generation` to read or archive that snapshot.

Canceling a queued snippet skips it. Canceling an active snippet interrupts
its await sites with `KeyboardInterrupt`. Once cancellation takes effect,
already admitted calls can still run. Local cleanup and inspection with
`pending_calls()` and `import_tool()` still work, but new tool
calls and media requests raise `KeyboardInterrupt`. Run tool-based cleanup,
including `cancel` or `unlock`, in a later snippet on the same VM.

Save individual futures before gathering if you need to recover results after
an interruption. A gather can consume results before it stops. You can await
the saved futures in a later snippet on the same VM. `pending_calls()` lists
live calls and unread completions in handle order. To recover a consumed
result, use a saved future, a saved value, or `recall(id)`.

Tau adds a compact footer for nested tool calls when a Python snippet
finishes, even if the snippet raises an exception or Tau truncates its
printed output. If there is printed output, a blank line separates it from
the footer. For example:

```text
call-trace:
1..3 exec_command ok
4 message accepted_for_review not_sent
5 web_search pending
```

Tau assigns each future a handle at dispatch. A `pending` entry means the call
has no terminal outcome yet. Once the call completes, Tau reports the outcome
at most once, in the footer of the next snippet that finishes on that VM.
The footer doesn't wake the agent. Tau caps the log at 2 KiB, gives errors
priority over ordinary successes, and counts omitted entries in the footer.
Read the result for full diagnostics, especially before retrying a side effect.

`recall(4)` returns a fresh snapshot of the result or `ToolError` without
waiting, consuming the stored result, or extending its retention window.
`recall` raises `RuntimeError` for live, unknown, or expired handles.
Use handles within one VM lifetime: a replacement VM can reuse the numbers.

If your Python catalog includes `dir_lock`, save the `update` future in a VM
global. Response barriers apply only to direct calls, so await acquisition
before starting protected work and await that work before calling `unlock`.
Canceling the snippet can leave acquisition pending. To check whether you
acquired the lock, await the saved future on the same VM. If you acquired it,
call `unlock`.

The harness allows up to 128 VMs per agent and 512 per session. A new VM can
replace another agent's least recently used eligible VM only when the session
pool is full. A VM is eligible only if its owner is done and idle, with no
pending work or unread results in any of its VMs. When the owner next wakes,
Tau tells it which VMs lost their state.

Each VM can queue up to 8 snippets, with a 32 KiB limit per snippet. The harness
admits at most 1,024 live nested calls per VM and per session. Each VM has
separate budgets for updates and terminal results: 1,024 entries each, with up
to 4 MiB for updates and 8 MiB for terminal results. Both byte limits count event
fields and escaping in compact JSON. In Python, unread results and consumed
snapshots share the terminal result budget. That budget leaves room for agents
to recall results they still need while capping resource use in extreme cases.
Consumed snapshots survive snippet handoffs and remain available through `recall`
until the VM evicts them or the harness reclaims the VM. When the VM needs
space, it evicts the oldest consumed snapshots first, then the oldest unread
results if needed. Snapshots don't prevent idle VM reclamation. If the VM evicts
a Python future's terminal result, awaiting that future returns a `ToolError`.
In Scheme, `wait` returns a tool error, and `select` raises an error for an
expired handle.

The harness checks the caps only when admitting a new VM and keeps idle
VMs and their state even at the caps. Reuse an existing `vm_id` to keep
its globals. If the session has reached its VM cap and you have no VM,
ask the operator to unload an idle agent that owns one. The supervisor
frees the slot when it reaps the worker. In `hybrid` mode, you can still
call standard tools directly at the session cap.

The harness caps each selected tool result or selected error detail at 1 MiB,
counting UTF-8 bytes for strings and compact JSON bytes for other values.
Tool-specific limits still apply. Error messages and semantic progress each
have a separate 64 KiB compact JSON cap.

Inside `exec`, `read`, `ls`, `find`, `grep`, and coordinate `edit` mismatch
recovery use a 1 MiB limit for rendered UTF-8 text in place of the direct-call
display limits. Count request-limit notices and the mismatch diagnostic toward
that limit. Input, range, match, entry, and context limits still apply.
`grep` keeps long headings and lines; `find` and `ls` keep path records whole.
Only overflow of the selected string triggers a request for a temporary file.
On overflow, the string contains a prefix and saved-output metadata with the
path or a notice that saved output is unavailable.

Shell `stdout` and `stderr` share the 1 MiB code-mode tool output limit,
measured in decoded UTF-8 bytes before JSON escaping. The first character
that would exceed the limit stops capture for both streams and sets `truncated`
to true. `valid_utf8` covers both streams through EOF, including any discarded
suffix. The shell substitutes replacement characters for invalid input. The
formatted output in `body` and the other metadata share a separate 256 KiB
compact JSON cap. The body can be shorter than the captured output even when
`truncated` is false. `output_retention` describes only that ordered output.
The shell requests a temporary file of the formatted output only when the
split streams overflow. For tools without split capture, the 1 MiB limit
applies to the aggregate `body` instead.

When `truncated` is true, check `body` for late diagnostics missing from
the captured streams, formatted output and `_tau_last_print`.

Automatic debug JSONL omits child tool output.

For `apply_patch` failures, the 1 MiB compact JSON cap covers the entire selected
receipt. If the diagnostic body would put the receipt over the cap, the harness
replaces the body with an omission notice and returns the receipt, including
`partial_changes`, if it fits. If a projected terminal result exceeds its
applicable limit, the harness returns an error rather than a partial value.

The worker accepts CBOR event replies up to 6,656 KiB. Control replies have a separate 200 KiB cap. These transport
limits are separate from the selected-value and queue budgets.

The worker has a 32 MiB interpreter memory target, a 36 MiB hard allocator
limit, 250 ms of interpreter execution time per feed, and a three-second
watchdog covering active feed work outside checkpoints. A host wait does not
consume this compute budget.

The `exec` worker limits each display to 16 KiB of UTF-8, including captured output from `print` and `view`, any exception, and any omission notices. When space runs out, the worker gives priority to the print omission notice, then the exception, then the printed text. It marks a shortened exception. The harness applies a separate 8 KiB capture limit to background completions. Clipping at that limit does not trigger a save in the VM.

When the worker shortens captured output, it reports the save status in a notice, even if the snippet raises an exception. On a successful save, the notice says whether the worker saved the full output or a prefix capped at 1 MiB and rounded down to a UTF-8 boundary. Inspect slices of the `_tau_last_print` Python global from later snippets in the same VM. The next successful save replaces the value, and retiring the VM clears the global.

Display overflow alone does not raise `MemoryError`. If VM memory is low, the worker may skip the save and leave the previous value intact. If an unexpected error occurs while setting the global, the notice says the worker could not confirm the save.

## Tests

Search for `codemode` to find the `exec` implementation and tests. For harness tests that exercise model calls through the real worker, see [`crates/tau-harness/src/harness/tests/dispatch/codemode.rs`](../crates/tau-harness/src/harness/tests/dispatch/codemode.rs). Build the debug Tau binary before running the harness and end-to-end tests:

```sh
cargo build -p dpc-tau --bin tau
cargo nextest run -p dpc-tau-harness --features codemode-integration-tests -E 'test(/::codemode::/)'
cargo nextest run -p dpc-tau-e2e-tests --features codemode-integration-tests --test deterministic_provider -E 'test(owned_project_skill) | test(nested_message_receipts)'
```

For worker protocol and interpreter tests, see [`scheme_session.rs`](../crates/tau/tests/codemode/scheme_session.rs), [`session.rs`](../crates/tau/tests/codemode/session.rs) and [`crates/tau-codemode-worker/src/tests.rs`](../crates/tau-codemode-worker/src/tests.rs). Run the worker tests with `cargo nextest run -p dpc-tau -p dpc-tau-codemode-worker -E 'binary(codemode_python) | binary(codemode_scheme) | package(dpc-tau-codemode-worker)'`.
