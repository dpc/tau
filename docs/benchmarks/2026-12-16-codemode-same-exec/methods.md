# Same-exec handoff screen, 2026-12-16

Screen a Codex-inspired batching instruction and the added effect of explicitly forwarding fields or success checks. Compare C with both B and S on pages. Repair compares C with S only, so it cannot isolate the effect of the forwarding and approval wording from the batching rewrite. Look for more handoffs while preserving correctness and overlap and avoiding duplicate lookups or more tool errors. Retain stock if there is no clear gain. The stock prompt already explains chaining awaits inside per-item coroutines. The live comparison varies prompt wording within code mode.

## Prompt

Replace only `Start independent calls together.` in `crates/tau-harness/src/codemode/prompt.md`. S leaves the text alone.

- B: “Batch independent reads in one `exec`; check every result.”
- C: “Batch independent reads in one `exec`; check every result. If the next call only needs a field or a success check, pass it on in this snippet. Stop for judgment or approval.”

Rendered initial harness developer text (UTF-8 bytes, all lanes): S 8,212; B 8,237; C 8,352. We checked the initial WebSocket request against offline captures for the same model and arm, including medium effort, tool declarations and harness text. The model-visible names predate the `exec_command` rename.

## Reproduction

- Source cb364728a7ab72008437633d48f75b8e6c967ab2. `CARGO_PROFILE_DEV_DEBUG=0 cargo build --offline --locked -j10 --config 'profile.dev.package.similar.opt-level=3' --features monty-worker --bin tau --bin tau-codemode-worker`. `frozen.sha` lists binary, worker and prompt template SHA-256s.
- Unchanged `share/evals/parallel/pages` and `share/evals/coding/repair` tasks, work directories and graders. Private orchestration, not stock trial scripts. Fresh sandboxed working copy for each attempt, no network, keyless bounded Unix-socket relay to the forwarded ChatGPT provider. Separate sandboxed grading without provider. One `worker` role with `wait`, `shell_command`, `apply_patch`, `exec`; strict `codemode: true`, effort 0.5. CLI: `tau --harness-config-file CONFIG --harness-state-dir STATE exec --nested=isolated --timeout 120s --json --accounting-file ACCOUNTING -r worker - <task.txt`.
- We ran a keyless scripted smoke test on pages with Terra in traditional mode, then with each model and arm in strict mode. The initial stub’s `head` pipeline closed early, leaving out the probe end markers. We corrected it offline to use `sed -n 1p`. We checked the repair grader with negative and reference-positive cases before use. The live numbers exclude scripted probes.
- Three parallel lanes: T `gpt-6.1-terra`, S `gpt-6.2-sol`, A `gpt-6.3-astra`, serial within model. No guaranteed cold cache, no seed pairing. Three repeats per model and tested arm on each task (S, B and C on pages; S and C on repair). Slots 01–09: pages, SBC / CSB / BCS. Slots 10–15: held-out repair, CS / SC / CS. Keep all attempts. Pause new starts for detected errors and failed grades; inspect traces and initial requests against instructions. Small samples are directional only.

## Metrics

`trials.csv` names combine lane and slot. Wall seconds = CLI invocation time (`invocation_elapsed_us`), excluding external preparation and grading. USD = nominal Tau cost estimate using observed caching. `turns` = outer turns, `requests` = provider prompts. `sent` includes `cached`; `first` and `first_cached` refer to the first prompt only; `out` = received tokens. `requests.csv` retains numeric request-level accounting. `execs`, `outer_errors` count outer calls and non-completed outer calls respectively. `shell`, `patch` count nested starts. We checked visible call outputs, the workspace, grades and logs. Dispatch alone does not establish nested success, and a swallowed failure can escape those checks.

`pages`: built-in grade requires correct JSON, 6 valid ordered lookups and unchanged probe/CLI. Inspect call source and nested `tool.started` parent IDs for genuine result-to-next-command wiring within one exec (4 eligible links). Distinguish cursors consumed inside a single shell command, and across exec boundaries, from same-exec nested handoffs. `overlap` counts east/west probe intervals intersecting at matching depths (three matching depths per trial), not merely dispatched together. The probes are short; lack of measured overlap alone does not prove serial scheduling.

`repair`: built-in oracle and regression check; verify from the model’s tool calls that it ran tests independently of the grader. Classify how the model went from the final source-fixing patch to its validating test: same-exec with result check (guarded), same-exec ordered without checking (ordered), separate, or other. This is a control dependency, not a value passed as an argument.

For pages `trials.csv` records same-exec nested handoffs, `shell_links` within shell, `across` between execs, summing to four. `strategy` labels how the two depots were scheduled: gather in the exec, pool in external Python or serial in external Python. Every pages attempt consumed all cursors in one exec (some with only one nested command). `finish` in a later snippet can increase `execs` without increasing the number of requests.

For repair `git_probe` flags visible “not a git repository” diagnostics, `red` marks a visible failing assertion run before the fix, `compound` is a lexical indicator of shell separators (`; ` or ` && `) in nested shell arguments (long commands can be truncated). Classifications are independent of grading. Unittest failure on the new interior-removal regression before the fix is expected. Git status probes are model assumptions about the fixture (ordinary directory, no repository), not failed tool dispatches. The tool returned command diagnostics as specified. A status probe inside a compound command can fail even when the shell reports exit 0 for the final command.
