# Run Tau from a script

Use `tau exec` to run one literal prompt from a script or test without a
terminal. Tau starts a new agent in a fresh session in your current directory,
uses your normal configuration, and exits when the agent's foreground turn
finishes.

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

By default, Tau writes only the final answer to stdout and sends diagnostics
to stderr. With `--json`, Tau writes one JSON object followed by a newline:

```json
{"ok":true,"session_id":"project-abc123","agent_id":"main","answer":"The patch is ready."}
```

On execution failure, Tau exits with a nonzero status. In JSON output, an
`error` object (`{"kind": "...", "message": "..."}`) replaces `answer`.
Tau includes the session and agent IDs when it knows them. In scripts, check
`ok` or `error.kind` instead of parsing diagnostic text. Command-line syntax
errors still produce the usual usage diagnostics.

The five-minute default deadline covers reading stdin, startup, and the turn.
To change it, pass a positive duration to `--timeout`. Use seconds without a
suffix, or specify `ms`, `s`, `m`, or `h`. After the turn, a timeout, or an
interruption, Tau shuts down its private harness with a brief grace period.
Success means the root agent produced a successful terminal response and its
turn settled. Check the answer against your own test expectations; success
doesn't tell you whether detached child agents finished.

The command uses normal configuration, provider credentials, and state. For
isolated test runs, choose a scratch working directory and set
`--harness-config-file`, `--harness-state-dir`, and `--harness-runtime-dir` as
needed. `--ephemeral` omits session persistence but still uses normal agent
and provider storage. Use the deterministic fake-provider tests when you
need repeatable harness behavior rather than a real model's answer.
