This is the static page served at <https://tau-agent.dev>.

## Refresh the terminal preview

Update the HTML terminal excerpt in [`index.html`](index.html) from a fresh
capture with the built-in `tau-dpc` theme. Keep the logo, tagline, session
announcement, profile, ready extensions, and project context above the first
exchange. Include both project skills and the project AGENTS.md entry. Use
the same fictional paths, IDs, and profile names throughout. In the public
excerpt, replace the fixture provider name with `provider-builtin`. Omit build
metadata, built-in skill counts, and fixture-specific rows. Keep the
text selectable and let long rows wrap on narrow screens.

### Capture a first turn without a model account

From the repository root, build Tau and its test provider:

```sh
cargo build -p dpc-tau -p dpc-tau-e2e-tests --bin tau --bin tau-e2e-fake-provider
```

Run the setup from the repository root in a POSIX shell, and use the same
shell for the capture commands below. The setup starts a private tmux server
with fresh Tau configuration and state. Use the hidden
[capture fixture](.terminal-preview/) for a canned response and fictional
repository context. You don't need a model account, and the site build excludes
the fixture.

```sh
repo=$PWD
fixture="$repo/site/.terminal-preview"
demo=$(mktemp -d)
work="$demo/home/work/parser"
mkdir -p "$demo/config/tau" "$demo/run" "$work"
chmod 700 "$demo/run"
cp "$fixture/harness.yaml" "$demo/config/tau/"
cp -R "$fixture/project/." "$work/"
socket="$demo/tmux.sock"
tmux -f /dev/null -S "$socket" new-session -d -x 140 -y 38 -c "$work" \
  "env -i PATH='$repo/target/debug:$PATH' HOME='$demo/home' TAU_THEME=tau-dpc \
    XDG_CONFIG_HOME='$demo/config' XDG_RUNTIME_DIR='$demo/run' \
    '$repo/target/debug/tau' --profile project-dev"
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
