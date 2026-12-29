This is the static page served at <https://tau-agent.dev>.

## Refresh the terminal preview

Update the HTML terminal excerpt in [`index.html`](index.html) from a fresh
capture with the built-in `tau-dpc` theme. Keep the logo, tagline, and session
announcement above the first exchange. Match the prompt and status rows to the
capture. Leave out local paths, build metadata, extension and skill inventories,
and notices specific to the test fixture. Use the same replacement wherever a
generated session ID repeats. Keep the text selectable and let long rows wrap
on narrow screens.

### Capture a first turn without a model account

From the repository root, build Tau and its test provider:

```sh
cargo build -p dpc-tau -p dpc-tau-e2e-tests --bin tau --bin tau-e2e-fake-provider
```

From the repository root, run this setup in a POSIX shell. Use the same shell
for the capture commands below. You'll start a private tmux server with fresh
Tau configuration and state, and use a canned provider response without an
account or credentials.

```sh
repo=$PWD
demo=$(mktemp -d)
mkdir -p "$demo"/config/tau "$demo"/home "$demo"/run "$demo"/parser
chmod 700 "$demo/run"
cat >"$demo/config/tau/harness.yaml" <<EOF_CONFIG
agents:
  enable: false
  role_groups:
    site-demo:
      enable: true
      roles:
        site-demo:
          model: fake/test
extensions:
  provider-builtin: { enable: false }
  core-shell: { enable: false }
  site-provider:
    role: provider
    require: true
    command: ["$repo/target/debug/tau-e2e-fake-provider"]
    cwd: "$demo"
    config:
      scenario:
        version: 0
        name: implicit-fresh-create
        lanes:
          - ctx_id: implicit-fresh-create
            actions:
              - kind: text_with_usage
                user_text: |-
                  <user source="ui">
                  Fix empty input in the parser and get an independent review.
                  </user>
                response: |-
                  I added a regression test and fixed the empty-input path. All 24 parser tests pass. The reviewer found no issues.

                  tau-status: done - Fix parser empty input
EOF_CONFIG
socket="$demo/tmux.sock"
tmux -f /dev/null -S "$socket" new-session -d -x 140 -y 32 -c "$demo/parser" \
  "env -i PATH='$PATH' HOME='$demo/home' TAU_THEME=tau-dpc \
    XDG_CONFIG_HOME='$demo/config' XDG_STATE_HOME='$demo/state' \
    XDG_CACHE_HOME='$demo/cache' XDG_RUNTIME_DIR='$demo/run' \
    '$repo/target/debug/tau' --role site-demo"
```

Capture the pane once the startup prompt appears, then send the test message.
Use `-e` to retain ANSI color codes and consult the
[theme definition](../crates/tau-themes/themes/tau-dpc.json5)
to see which UI elements use each color.

```sh
tmux -S "$socket" capture-pane -p
tmux -S "$socket" send-keys -l 'Fix empty input in the parser and get an independent review.'
tmux -S "$socket" send-keys Enter
```

Wait until the reply appears and the status row shows the task is done. Capture
the pane again and check that the startup lines are still visible.

```sh
tmux -S "$socket" capture-pane -ep
tmux -S "$socket" kill-server
rm -rf "$demo"
```

Check the updated HTML at desktop and phone widths using the
[preview-site skill](../.agents/skills/preview-site/SKILL.md). The runtime test
`fresh_session_first_prompt_creates_agent` in
[core_resume.rs](../crates/tau-e2e-tests/tests/core_resume.rs) checks that
first-agent setup preserves the startup lines.
