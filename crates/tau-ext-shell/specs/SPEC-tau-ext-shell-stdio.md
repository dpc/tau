# SPEC-tau-ext-shell-stdio: Terminal formatting for captured shell output

## Record justification

The contract spans the platform-specific endpoints, shared agent and user shell
environment, and instructions for native and code-mode tools; no one spawn or
prompt implementation owns it.

## Contract

Agent shell tools and user \`!\`/\`!!\` commands use the same standard streams.
On Linux, Android and macOS, direct stdout is a 120-column, 40-row PTY with
output translation disabled when available. If PTY setup fails or the platform
does not support it, use a stdout pipe. Stderr is
always a separate pipe and stdin reads EOF from the null device. The PTY
does not provide input or become a controlling terminal on Unix.

Use \`TERM=dumb\` by default to suppress terminal capabilities without hiding
the stdout TTY; \`shell.extra_env\` can override it. Apply the common pager
defaults after ordinary environment overrides unless
\`shell.non_interactive_pager\` is false. These are defaults for cooperating
programs, not a guarantee that nothing pages. Use an application's no-pager
flag when needed; older nextest versions can ignore pager environment
variables.

## Why stdout alone is a terminal

Direct output usually goes into a transcript or model context, not another
program. Give tools a limited display width and let them choose readable
defaults: for example, ripgrep groups numbered matches under a file heading
instead of repeating the path on every line. Comparisons of real commands
found that the wider terminal reduced diff-summary clipping and that common
Jujutsu commands still behaved normally. Diagnostic tables can still clip,
some commands can still emit escapes, and some tools refuse binary output to
a terminal even with \`TERM=dumb\`.

For machine-oriented use, redirect stdout or put the command upstream of a
pipe. Piping to \`cat\` is enough to change what the upstream command sees;
preserve its exit status separately if it matters. Tau does not rewrite
commands or change pipeline semantics.

## Alternatives

- Two output pipes make more commands choose machine-oriented defaults and
  avoid many TTY-triggered pagers, but also lose compact direct output. Forcing
  flags globally or recognizing particular commands would also change scripts
  and pipelines that expect normal behavior.
- Two output PTYs preserve terminal behavior on stderr too. In tests, a pager
  could reopen terminal-backed stderr for input and hang despite null stdin.
  A stderr pipe avoids that path, but some pagers still fail, discard output,
  or stall; explicitly merging stderr into the stdout PTY can reintroduce the
  hang.
- A more capable TERM made some screen tools display more, but it did not fix
  paging reliably. In comparisons it also added substantial color escapes to
  source-control output and led a file viewer to probe for terminal input.
  Keep `dumb` as the default for text intended for capture.
