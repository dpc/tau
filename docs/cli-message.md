# Send a message from the shell

```sh
tau message '&my-session' 'Please check the build'
printf '%s' 'What failed?' | tau message --wait-response --timeout 5m 'my-session/@engineer'
```

`tau message [--wait-response [--timeout DURATION] [--require-response-schema FILE]] <recipient> [message]`
sends one literal UTF-8 message. Omit the message argument to read stdin
through EOF. Messages and final responses have a 64 KiB limit.

Recipient forms match the `message` tool:

- `agent-id`: local to `TAU_SESSION_ID` when set; otherwise the unique live agent
  found across running sessions. Ambiguity fails rather than choosing a session.
- `&session-id`: the session's configured inter-session receiver.
- `[&]session-id/[@]agent-id`: an exact agent in an exact session; both sigils are
  independently optional.

Quote addresses containing `&` to protect them from the shell. A bare session
uses the existing receiver policy, including its configured receiver auto-start.
The CLI itself creates no sender agent, model request, or temporary session.
There is no `tau query` alias.

Without `--wait-response`, success means the recipient's receive fact committed;
stdout is empty. Its envelope tells the recipient not to reply. With the flag,
the recipient gets an opaque address for **one final response only**, delivered
using its `message` tool. Progress and acknowledgements must not be sent there.
The address works only inside the receiving harness, not through delegated
cross-harness replies.

We aim to keep `tau message --wait-response` and [`tau exec`](cli-exec.md)
consistent for scripts. Both report progress on stderr. For `tau message`,
correction notices require protocol 29.62 or newer on both the client and
the harness. Protocol 29.61 supports validation without correction notices.
`message delivered` confirms that the harness committed the message. It says
nothing about whether the agent read or answered it. Only an explicit reply
can trigger a correction.

Stdout contains exactly the final response, with no added newline. Delivery
acknowledgement and errors go to stderr. Delivery rejection, unsupported old
harnesses, connection loss, and output failures exit unsuccessfully. One-way
and wait-response delivery require a receiving harness with protocol 10.4 or
newer.

## Timeout

With `--wait-response`, the default deadline is 15 minutes. It covers reading
input, finding the recipient, delivering the message, and receiving the final
reply, including any schema corrections. To change it, pass a positive integer
to `--timeout`, with an optional suffix: `ms`, `s`, `m`, or `h`. Without
a suffix, the value is in seconds. [`tau exec`](cli-exec.md) uses the same
default and duration syntax. `--timeout` requires `--wait-response`.

If the CLI exits, including on timeout or Ctrl-C, it closes the response
address without cancelling work on a message it already delivered. A late or
duplicate reply fails. If the CLI sends the request but loses the connection
before it receives the delivery acknowledgement, delivery is uncertain. Tau
does not retry or resend the message.

## Require a JSON reply

```sh
printf '%s\n' '{"type":"integer","minimum":0}' > count.json
tau message --wait-response --require-response-schema count.json \
  '&my-session' 'How many tests failed?'
```

Use the same trusted, self-contained JSON Schema files as with
[tau exec](cli-exec.md#require-a-json-answer). Both commands use the same
validation rules and three-attempt limit, and we aim to keep them aligned.
The receiving harness (protocol 29.61 or newer) compiles the schema before
delivery. It puts the compact schema and reply instructions in the message,
where the agent can see them. Both stay in history and count toward the
64 KiB limit.

`tau message` validates only explicit replies to the CLI address, so assistant
text and provider output don't count as replies. On an invalid reply, Tau
returns a tool error asking the agent to correct the JSON at the same address.
Tau doesn't resend the task. A third invalid reply closes the address and
fails the command with empty stdout. On success, Tau writes the validated
reply byte for byte. The agent must submit the reply or corrections for the
command to finish normally.
