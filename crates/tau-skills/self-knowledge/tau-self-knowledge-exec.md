---
name: tau-self-knowledge-exec
description: Use tau exec to run nested Tau sessions, test candidate builds, benchmark models, or collect per-run accounting with forwarded providers.
advertise: false
---

# Nested Tau runs and evaluations

`tau exec` runs one literal prompt in a fresh session in the current directory.
Use it to compare candidate builds, models, prompts or role settings. When
testing runner logic alone, start with a deterministic provider.
Use `tau-self-knowledge-model-evals` to design comparisons, minimize prompts
with A/B tests, and report results.

## Prepare a trial

- Run the intended binary by absolute path and record its `--version` and
  source revision. Use a fresh project copy for each trial that can modify
  files. The candidate loads the project's `AGENTS.md` and skills.
- In the shell that will run Tau, check `TAU_FORWARDED_CONFIG_DIR`. If set,
  give forwarding time to publish `providers/provider-builtin/<profile>.json`
  inside it. If the variable is unset or the profile stays absent, check the
  shell and publisher setup in `docs/providers.md#using-a-forwarded-provider-from-the-shell`.
  Set `agents.model` to an actual `<profile>/<model>` from that export.
  Keep access to the export's Unix socket; copying its JSON alone won't make
  it usable on another machine or in an inaccessible mount namespace.
- Use `--nested=isolated` for repeatable trials. It is the default with
  `TAU_FORWARDED_CONFIG_DIR` present. It uses the forwarded config and private
  temporary Tau state, cache and runtime directories, and skips ambient user
  Tau settings and discovery. This isolates startup, not filesystem access.
  Use `--nested=inherit` to measure ordinary profile and startup behavior.

## Find a starter config or eval

Tau may expose version-matched examples through `TAU_SHARE_DATA_DIR`. Check
readability from the shell that will use the files:

```sh
sh -c 'test -n "$TAU_SHARE_DATA_DIR" && test -r "$TAU_SHARE_DATA_DIR/nested.yaml"'
```

Copy and adapt `nested.yaml` for a minimal forwarded-model config. For role
and extension examples, use the sanitized `harness.yaml`. Check `evals/` in
the same directory for optional fixtures, and verify that each file you need
is readable.

If shared examples aren't readable, reuse a source checkout or clone locally
on the execution host. The [Radicle project](https://radicle.dpc.pw/nodes/radicle.dpc.pw/rad:z3ToHcxKefTYxZEoCoDXmddUkK3a4)
is upstream; [GitHub](https://github.com/dpc/tau) is a mirror:

```sh
git clone https://radicle.dpc.pw/z3ToHcxKefTYxZEoCoDXmddUkK3a4.git tau-src
# Or:
git clone https://github.com/dpc/tau.git tau-src
```

Look under `share/` for configs and `share/evals/` for any
fixtures the selected revision contains. Pin the checkout to the revision
under test (`git -C tau-src checkout --detach <revision>`). If the public
remote lacks that revision, get it from the build's source checkout. Copy
and adapt the files you need. For a simple forwarded run, a local YAML file
containing `agents: {model: <profile>/<model>}` is enough.

## Run and score

Use two or three parallel lanes by default to finish independent eval trials
sooner. If local model trials share a GPU, start with one lane and add lanes
only if they improve throughput. To measure uncontended latency, run one
trial at a time.

In the trial's project directory, set `candidate` to the absolute binary
path and `trial` to a fresh private artifact directory containing `nested.yaml`
and `task.txt`. Run this in a POSIX shell:

```sh
time "$candidate" --harness-config-file "$trial/nested.yaml" \
  exec --nested=isolated --ephemeral --timeout 120s --json \
  --accounting-file "$trial/accounting.jsonl" - \
  < "$trial/task.txt" > "$trial/result.json" 2> "$trial/stderr.log"
```

Use the process exit status and `ok` or `error.kind` in `result.json` to
classify failures. Success tells you the foreground turn settled. Check
answer quality with a test, assertion or rubric, and check detached agent
completion separately if it matters to the trial.

For a machine-readable answer, pass `--require-response-schema FILE` with
a trusted, self-contained JSON Schema. Tau includes the schema in the
prompt and validates the final JSON locally. With `--json`, decode the
answer with `.answer | fromjson` in jq. Budget for up to two correction
turns with the same agent within the original timeout. These turns have
normal tool access and can have side effects. If the answer still fails
validation after both corrections, Tau returns `response_schema_mismatch`.
Keep this setting fixed across trials.

Repeat comparisons with a fresh artifact directory for each attempt. Keep
the prompt, fixtures and provider route fixed except for the variable under
test. Keep normal behavior such as status reporting enabled when measuring
it. Record deliberate config changes, cold or warm cache conditions, timeouts
and failed trials.

`--ephemeral` skips session persistence. Omit it and pass an explicit
`--harness-state-dir` if you need the session for diagnosis. Accounting still
works in ephemeral mode. Give the accounting file a new path outside
disposable state. Tau writes the performance trace after shutdown, even on
timeout if it has an agent ID.

Read `invocation_elapsed_us` for monotonic elapsed time from before input
through teardown and export, `ephemeral` for session mode, and `state_dir`
for the retained state root when known. For offline inspection, create a
private directory with `mktemp -d`, pass it to the global `--harness-state-dir`
flag, and omit `--ephemeral`. After shutdown, use `state_dir`, `session_id`,
and `agent_id` as `dir`, `sid`, and `aid`, respectively:

```sh
tau session stats --session "$sid" --sessions-dir "$dir/sessions"
tau agent trace "$aid" --agents-dir "$dir/agents" --include-descendants --format agent-performance-jsonl
```

Stats cover session members. The trace includes creator descendants; filter
by `agent_id` to inspect one agent. Check reported coverage when comparing
`provider_prompt_recorded_at_wall_elapsed_sum_us` with
`tool_dispatch.recorded_at_wall_elapsed_sum_us`. Waits and background time can
overlap calls. `dispatch_to_first_semantic_us` measures time to first accepted
semantic output per attempt, which can be reasoning or a tool call. Keep
journals private and remove the trial directory when done.

Measure process wall time separately. For candidate totals, sum each
`agent_summary` once, then add standalone compaction attempts separately.
Sent tokens include cached input. Preserve missing usage or cost and incomplete
counts rather than treating them as zero. Keep forwarded upstream metering
separate. Treat artifacts as private: result and diagnostic files can contain
content, and the content-free trace contains sensitive metadata.

See `docs/cli-exec.md` for flags and lifecycle, `docs/providers.md` for
forwarding and scoped metering, and `docs/agent-trace.md` for the JSONL schema.
Use `tau-self-knowledge-e2e-testing` for interactive terminal tests instead.
