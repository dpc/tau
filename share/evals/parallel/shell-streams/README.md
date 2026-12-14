# Shell streams

Run `bash trial /absolute/path/to/tau profile/model ledger --codemode true`
from the parent directory with a forwarded provider. Substitute `export` to
run that case. Both cases accept `--codemode false` and `--codemode hybrid`.

- In `ledger`, compute totals from 480 stdout records with mixed LF and CRLF
  endings and a final unterminated posted row. Stderr contains a plausible
  posted transaction that would skew the totals.
- In `export`, report exact string measurements for stdout and stderr and the
  expected nonzero exit status. The output includes a CRLF, a blank line,
  leading spaces, an unterminated final line, and strings that look like
  stream labels.

In both cases, the agent writes `answer.json` in its working directory in a
separate step from the lookup. In every tool mode, the grader compares the
parsed JSON value from the retained trial's `work/answer.json` and ignores the
final chat response. It also checks for one completed invocation, unchanged fixture
files, and references to the absolute probe path. Inspect `calls.jsonl`
to distinguish direct result handling from shell-side redirection, wrapping,
or probe inspection. Inspect reported relative probe references in light of
the working directory, which determines where they point. When comparing
formats, keep tool mode fixed and check whether the agent exposed whole tool
results or reduced them before printing.

Run `bash shell-streams/check` from the parent directory to verify fixture
output and grading offline.
