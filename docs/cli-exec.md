# Run Tau from a script

Use `tau exec` to run one literal prompt from a script or test without a
terminal. Tau starts a new agent in a fresh session in your current directory
and exits when the agent's foreground turn finishes.

```sh
tau exec -r reviewer 'Review the current patch'
tau exec -r reviewer --timeout 120s --json - < task.txt > result.json
jq -e '.ok and (.answer | contains("expected"))' result.json
```

Pass the prompt as one argument, or pass `-` to read UTF-8 from stdin until
EOF. If the prompt argument starts with a hyphen, put `--` before it
(`tau exec -- '-example'`). Empty input is an error. Tau treats a leading `:`
as prompt text, not as a command. `tau --prompt-stdin` remains available as a
stdin shortcut with unchanged output.

We aim to keep `tau exec` and [`tau message --wait-response`](cli-message.md)
consistent for scripts. Both report progress on stderr, including requests to
correct invalid responses. `tau exec` reports `prompt accepted`, even with
`--json`, when the harness accepts the initial prompt at agent creation.
`tau message` reports delivery to an existing session.

By default, Tau writes only the final answer to stdout and sends diagnostics
to stderr. With `--json`, Tau writes one JSON object followed by a newline:

```json
{"ok":true,"invocation_elapsed_us":2300512,"ephemeral":false,"state_dir":"/tmp/trial","session_id":"project-abc123","agent_id":"main","answer":"The patch is ready."}
```

On execution failure, Tau exits with a nonzero status. In JSON output, an
`error` object (`{"kind": "...", "message": "..."}`) replaces `answer`.
Tau includes the session and agent IDs when it knows them. In scripts, check
`ok` or `error.kind` instead of parsing diagnostic text. Command-line syntax
errors still produce the usual usage diagnostics.

`invocation_elapsed_us` measures monotonic time from before Tau reads input
through harness shutdown and any requested accounting export. It excludes
argument parsing, result output, and final cleanup. `ephemeral` indicates whether
Tau skipped session persistence; agent storage is independent. Tau reports the
absolute retained root in `state_dir` when it knows the path and can represent
it in JSON. Tau omits the field for disposable state. On error, the path alone
doesn't tell you whether a journal exists.

The default deadline is 15 minutes. It covers reading stdin, starting the
harness, and running the turn, including any schema corrections. To change it,
pass a positive integer to `--timeout`, with an optional suffix: `ms`, `s`,
`m`, or `h`. Without a suffix, the value is in seconds.
[`tau message --wait-response`](cli-message.md#timeout) uses the same default
and duration syntax.

When the turn ends, the deadline expires, or you interrupt the command,
`tau exec` shuts down its private harness with a brief grace period.

Success means the root agent produced a successful terminal response and its
turn settled. Check the answer against your own test expectations; success
doesn't tell you whether detached child agents finished.

## Require a JSON answer

```sh
echo '{"type":"object","properties":{"ready":{"type":"boolean"}},"required":["ready"]}' > review.json
answer=$(tau exec --require-response-schema review.json 'Is this patch ready?') && printf '%s\n' "$answer" | jq .ready
```

Use the same flag when
[sending a message to a running agent](cli-message.md#require-a-json-reply).
Both commands use the same validation rules and correction limit, and we
aim to keep them aligned. `tau exec` validates the settled answer;
`tau message` validates the agent's explicit reply through the `message` tool.

Pass a trusted UTF-8 JSON Schema file. Tau compiles the schema before
startup and returns `invalid_input` if compilation fails. Tau appends the
schema to the task, retains it like prompt text, and validates the settled
answer locally. The model can see the schema.

Use a self-contained schema with local references. Tau does not fetch
network or file references. The default draft is 2020-12. Tau treats
`format` as an annotation in every supported draft. Use unique object
keys. In both the schema and the answer, each number must meet three
requirements:

- Its absolute value is less than `2^53`.
- It has at most 18 fractional decimal places after removing insignificant
  zeros and expanding exponents.
- It round-trips through the JSON parser to the same decimal value.

If the answer isn't exactly one JSON value that matches the schema, Tau
sends a short error and the schema back to the same agent. Tau allows up
to two correction turns within the original deadline. These turns keep
normal tool access and history, incur normal costs, and can have side
effects. After three invalid answers, Tau fails with
`response_schema_mismatch`. Validation checks shape, not correctness.

On success, plain stdout contains only the validated JSON value. With
`--json`, Tau keeps the usual envelope: `answer` is a string. Decode it
with `jq '.answer | fromjson'`. Tau excludes invalid answers from the
command result.

Tau validates the result locally even when you use an eligible direct Chat
Completions model to [constrain generation](renference.md#structured-answers).
Use a tool-free role to take advantage of constrained generation and reduce
the need for corrective turns.

## Nested runs

The default depends on whether `TAU_FORWARDED_CONFIG_DIR` is present.
With the variable present, as in a [shell with forwarded providers](providers.md),
`tau exec` defaults to `--nested=isolated`. Without it, `tau exec` defaults to
`--nested=inherit`. Both modes start a new session in your current directory.
To run a task in another directory, change into it first:

```sh
(cd trial && tau --harness-config=agents.model=dev/public exec --ephemeral 'Run the tests')
```

Replace `dev/public` with the name of an available forwarded model.
Forwarding is asynchronous: wait for the model's profile to appear in
`$TAU_FORWARDED_CONFIG_DIR/providers/provider-builtin/` before starting Tau.
For `dev/public`, the profile file is `dev.json`.

| Input | `isolated` | `inherit` |
| --- | --- | --- |
| Provider and harness configuration | Built-ins and the forwarded config directory (empty config root if unset or empty) | Ordinary resolution |
| Personal profile, skills and instructions | Ignore | Ordinary discovery |
| Project `AGENTS.md` and skills | Keep | Keep |
| Tau state, cache and runtime | Private temporary directories | Ordinary directories |
| Explicit CLI overrides | Respect | Respect |

In isolated mode, Tau ignores ambient Tau aliases, extension enables and
`TAU_SECRET_*`. It preserves `HOME`, project files and extension access
restrictions. This is a startup policy, not a sandbox. If a task needs your
usual settings, use `--nested=inherit`. To supply specific settings, pass
options such as `--agents-dir` or `--harness-config-file` before `exec`.

In isolated mode, Tau uses short paths under `/tmp` for Unix sockets and
removes the temporary directories it allocated after the harness shuts down,
even on timeout. To keep state, supply your own `--harness-state-dir`.
This preserves only the state in that directory; Tau still removes its
other temporary directories.
In either mode, you can opt in to `--ephemeral` to skip session persistence.
Tau still uses the selected agent and provider storage.

## Accounting for a run

```sh
tau exec --ephemeral --json --accounting-file trial.jsonl 'Run the tests' > result.json
```

Use `--accounting-file` to export a private
[performance trace](agent-trace.md#content-free-performance-json-lines). Choose
an unused path in an existing directory outside disposable state. Stdout keeps
its usual plain or JSON format.

Tau writes the trace after harness teardown and before isolated cleanup, even
if the run timed out or was interrupted. The trace covers the admitted agent and
its creator descendants. Without an agent ID, Tau writes no file. Export time
does not count toward `--timeout`. The trace shows the work Tau recorded; it
does not establish that all work finished. Keep it private: identifiers,
models, timing, and costs are sensitive even without content.

Tau refuses to overwrite an existing file. If export fails after an otherwise
successful run, the command fails (`accounting_failed` in JSON). If execution
also failed, the execution error takes precedence and Tau reports the export
failure on stderr.

For evaluation, measure process wall time separately. Sum each
`agent_summary` once and add standalone compaction attempts separately. Preserve
missing values and incomplete counts. Sent tokens include cached input. Keep
forwarded upstream usage separate from these candidate totals.

## Inspect a retained run offline

Use a private state root and omit `--ephemeral` to retain both journals.
After shutdown, read the identifiers from the JSON result:

```sh
trial=$(mktemp -d)
tau --harness-state-dir "$trial/state" exec --json 'Run the tests' > "$trial/result.json"
dir=$(jq -er .state_dir "$trial/result.json")
sid=$(jq -er .session_id "$trial/result.json")
aid=$(jq -er .agent_id "$trial/result.json")
tau session stats --session "$sid" --sessions-dir "$dir/sessions"
tau agent trace "$aid" --agents-dir "$dir/agents" --include-descendants \
  --format agent-performance-jsonl > "$trial/trace.jsonl"
jq -c --arg aid "$aid" 'select(.agent_id == $aid)' "$trial/trace.jsonl"
```

Session stats cover session members. With `--include-descendants`, the trace
covers the root agent and its creator descendants. Filter by `agent_id` to
inspect one agent. Keep results, journals, and traces
private and remove the trial directory when finished.
