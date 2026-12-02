# tau-e2e-tests

Hermetic deterministic end-to-end tests and separate opt-in VCR tests.

## Provider-builtin production-adapter tests

The separate provider-builtin acceptance cases run the exact
`tau-ext-provider-builtin` binary with a keyless loopback Chat Completions
profile. Build and pin that binary before running it:

```sh
cargo build -p dpc-tau-ext-provider-builtin
TAU_E2E_PROVIDER_BUILTIN_BIN="$PWD/target/debug/tau-ext-provider-builtin" \
  cargo nextest run -p dpc-tau-e2e-tests --test provider_builtin_retry
```

It uses a bounded `127.0.0.1` HTTP/SSE server to prove a 429 retry parks,
ordinary manual retry releases it, P1 becomes one durable turn, and immediate
P2 is not held by a stale cooldown. It needs no credentials or external
network. The process-readiness and process-group oracle is Linux-only; other
targets omit this integration-test case.

The Qwen3.8 case uses the exact deterministic dummy-tool binary and three fixed
SSE responses. It covers literal effort and profile fields, reasoning and
visible output, single and parallel tool calls, byte-exact raw argument replay,
continuation, and terminal usage without downloading or serving a model.

The prepared-image case adds the exact Cargo-built production utility wrapper.
It compares the prepared bytes at the model endpoint, checks that storage is
unpinned, and verifies that inference succeeds after a cold restart with the
prepared object expired. It also checks ephemeral inline fallback and
generic-event privacy. It uses the same required
`TAU_E2E_PROVIDER_BUILTIN_BIN` pin and private loopback fixture; no user data,
credentials, real model endpoint or old released binary participates.

The llama.cpp compaction case drives the exact production adapter and harness
through an HTTP overflow, an SSE overflow on the full no-byte-cap compact
prefix, provider-order retreat, and immediate summary-only ordinary resume
after the first successful summary. Its server
uses only the reviewed `exceed_context_size_error` identifier; adjacent generic
400 responses remain covered as ordinary request rejection.
The companion summary-output case retains two distinct length-limited responses,
rejects their continuation for capacity, discards their draft and reasoning, and
assembles a fresh two-part summary before ordinary resume through the real adapter.

## Deterministic provider tests

`core_shell_endpoint_output_activates_exactly_once` exercises the production
shell endpoint over the generic bus. With two UIs attached, the test submits
duplicate intent and checks for one durable attributed append and one provider
response to the command's nonzero exit.

The default workspace test run executes a test-only fake provider as a real
supervised subprocess. No environment opt-in, provider credential, network
access, or VCR cassette is involved. Most cases use no shell; the listed
`core_shell_resume` binary contains the controlled production core-shell
exceptions described below:

```sh
cargo nextest run -p dpc-tau-e2e-tests --test deterministic_provider
cargo nextest run -p dpc-tau-e2e-tests --test cancellation_liveness
cargo build -p dpc-tau --bin tau
cargo nextest run -p dpc-tau-e2e-tests --test core_resume
TAU_E2E_TAU_BIN="$PWD/target/debug/tau" cargo nextest run -p dpc-tau-e2e-tests --test core_shell_resume
```

The acceptance cases cover streaming/final text, a successful tool round
through `tau-ext-test-dummy`, one typed-image tool round with exact durable
replay after clean restart, current-status reminders and final gating through
production status trailers paired with dummy tool calls in either order,
malformed trailers that remain prose, Done/Blocked completion, one live
supervised dummy disconnect after correlated observation with one harness-owned disconnected
terminal, provider repair, one replacement Ready, and a later explicit
replacement-tool success, explicit local-only standalone-compaction
replacement plus terminal provider-error/cancellation recovery and later
continuation, one post-tool inferred-Done lifecycle policy followed by opaque
standalone compaction, clean restart, and a replacement-only follow-up, one
canonical context-window rejection followed by a uniquely
correlated reactive opaque replacement and exactly one automatic continuation,
typed errors followed by an explicit later turn,
exact cancellation with same-agent post-cancel liveness, bounded holds, fatal
provider disconnect without restart,
clean resume, concurrent lane isolation, one production `message` call to a
test-driver-created idle worker with dual journals, payload-free wake, exact
inbound projection, and no outbound echo, one production-`agent_start`
main/worker cold resume with a preserved worker route and dropped automatic
watch, explicit post-resume watch recreation with exact new-subscription
notifications, loaded/unloaded/ephemeral membership composition, two-worker
restore with reverse-creation activation, live `active` publication/retention,
input-free cold recomputation of delegated `active_auto`, and ID-keyed
ordering/isolation, a synchronized held-worker crash followed by automatic
recovery on the first resume and no provider work on the next, an acknowledged
interrupted worker foreground tool repaired exactly once across two cold resumes,
and startup rejection of invalid scenario config.

The Unix core-shell test binary also checks that the fake model sees a real
child's sentinel through incremental source and cancels it before natural exit.
The test uses the actual 15-second idle batching deadline and checks the ordered
source, model-authored cancellation, and payload-free cancelled receipt. It
exposes only production `shell`, `wait`, and `cancel` with a fixed probe.

The Unix core-shell test binary also contains one closed sibling-concurrency
oracle. It preflights the exact Cargo-built `tau-e2e-shell-probe` executable
before fixture startup and has one parallel-capable fake-provider
terminal emit four fixed production `shell` calls. The same closed four-call
terminal also runs while the route advertises one-call guidance, proving a
violating provider response remains losslessly aggregated. A bounded filesystem start
barrier and monotonic interval records prove common overlap and a sub-six-second
makespan; one bounded plural exact `wait` collects the real background
completions in request order.

Output-length acceptance uses one closed Chat Completions-shaped pair. The live
case proves a reasoning-only `Length` response creates exactly one successor,
whose provider context retains the original user input, full reasoning, and
shared harness-internal instruction in order. It then proves one normal answer,
two separate terminal facts, and no third request. The cold-crash case stops at
the planned-response and continuation-steer write-complete boundaries, kills the
private process group, and proves resume appends only the missing lineage step
before the same single successor. See
[`SPEC-tau-e2e-deterministic-provider`](specs/SPEC-tau-e2e-deterministic-provider.md)
and the crate [security boundaries](SECURITY.md).

The Unix-only `core_resume` gate additionally spawns the exact universal `tau`
under a real PTY twice. It completes `restart_test_dummy`, reaps Boot A, resumes
with explicit `tau resume <session-id>`, checks the restored terminal row, then
arms sticky monitoring before the fresh turn to reject later pending repaints. A
replay-aware side UI observer and typed
CBOR `SessionStore`/`AgentStore` snapshots independently prove replay boundaries,
stable identity, unchanged durable prefix, and one fresh same-agent prompt.
The gate also owns real-process `--prompt-stdin` coverage. A piped invocation
proves raw semantic response bytes and framing remain unchanged, while a
one-shot PTY invocation proves destination detection sanitizes the same hostile
provider response and inspects capture only after child exit and reader drain.
Two live-attach variants compare the exact unique dummy-tool row in both PTYs
after completion and during a release-held invocation. The held case waits for
the durable tool request and live correlated readiness, sends one bounded authenticated
release frame, then compares both PTYs' successful `ok` and `restart succeeded`
snapshots while one typed terminal owns lifecycle truth.
A live-attach case starts one fixed PTY, completes one closed text turn, then
attaches a second exact public CLI by explicit session. Normalized semantic row
classes cover prompt, response, attach boundary, editable-prompt, and status
order while excluding routine replay initialization rows; a late replay-aware
observer separately fixes protocol delivery order, while an exact one-action provider trace,
bounded synchronization, process-group teardown, and clean runtime artifacts are
independent oracles. It does not claim byte-identical rendering, broader
multi-client ordering, tools, production providers, or multi-agent behavior.
A companion attach case holds one correlated provider prompt, attaches only
after hold readiness, proves both UIs show the same selected agent, and then
proves both settle on its editable status after one exact cancellation. Typed
observer prompt facts exclude duplicate submission, observer stats own the
running-to-idle transition, and the provider snapshot excludes duplicate
cancellation.
The two-agent attach case creates the complete main/worker roster before either
UI attaches. Each UI enters and independently clears a distinct unsubmitted
prompt draft and selects both stable IDs in a different order. One UI changes
runtime theme; the peer performs a local repaint and recheck that retains its
original theme. Both must
materialize the same ID-keyed semantic transcript rows without leaking local
presentation state or changing typed durable event streams, the provider trace,
or runtime stats.
It also resizes the worker terminal from 120x40 to 72x24 and compares its exact
ordered prompt-boundary, response, idle, and selected-ID classes. The unchanged
wide peer stays on main and retains its main rows, selected-ID style, and
wide-only status signature without requiring identical wrapping or spacing.
Its multi-agent case instead creates and completes the S1 production
main/worker pair in a headless Boot A, then runs the universal resumed Boot B
under the PTY. It selects both restored transcripts only by stable ID, submits
one targeted worker follow-up, and combines the narrow VT evidence with directed
rosters, replay metadata, exact fake-provider consumption, typed multi-agent
store prefixes/suffixes, and bounded process/socket cleanup.
An independent PTY case keeps a fresh target session agentless until one
authenticated bare inter-session message auto-starts the configured receiver role. It
requires the new recipient's live `active/running` snapshot and the correlated hold-ready
notice rendered later by the target PTY, uses the ordinary Ctrl-L binding once
to select the exact recipient, then explicitly cancels the provider hold.
The separate headless `core_shell_resume` gate runs that universal binary as the
bundled `component ext-shell`, exposes only `workdir` and `edit`, and proves a
canonical per-agent workdir plus a relative context-checked edit survive full
daemon and extension replacement. Its scratch canary and exact-byte assertions
are safety oracles, not a filesystem sandbox or directory-lock test.
The independent headless `cancellation_liveness` gate holds two exact provider
lanes, cancels each harness-minted prompt id once, and then completes a fresh
prompt on the second selected agent's existing lane. It does not exercise PTY
restore or core-shell.
The first three `session_restore` fixtures use the production harness-owned
`agent_start` built-in under exact two-role policy. The first cleanly replaces
the daemon, restores
the completed durable worker as an idle independently addressable
conversation, and proves the old automatic watch does not re-fan out fresh
worker activity. A separate fresh fixture recreates the watch through production
`agent_watch`, proves the initial snapshot is non-model, and correlates one
direct worker turn's initial work-status, prompt, and response facts to the new subscription.
A third fixture adds a promptless ephemeral worker through `UiCreateAgent`, then
seeds a valid durable worker load/unload history while the stores are unowned.
Cold resume restores only the two current durable routes, reports the seeded
worker only in history, rejects both absent routes, and leaves no ephemeral
journal or durable membership record.
A fourth fixture configures one main with only `agent_start` plus two distinct
tool-free worker roles. It cold-restores all three durable routes, compares
roster rows as an ID-keyed set, activates workers in reverse creation order, and
proves retained lane ownership and per-worker transcript isolation. Each accepted
worker prompt publishes live `active` stats and leaves the worker `active` after
completion; an input-free second cold resume consumes no provider action and
recomputes both delegated workers as `active_auto`.
A fifth fixture reuses the exact two-role `agent_start`/`agent_watch` surface. It
correlates one held worker prompt across the durable dispatch checkpoint, decoded
fake cursor, and live `hold_ready` trace before killing the private process
group. Boot B commits one interrupted Error and dispatches a fresh successful
inference under the captured model and original outer turn, without restoring
the old watch. It also tests fresh watch recreation and a separate explicit
worker round. Boot C consumes no completed work again. This does not establish
backend acknowledgement, exactly-once external work, or transactional storage.

A sixth fixture gives only the worker the closed no-side-effect dummy tool. Its
existing authenticated-release mode receives no release, so scheduler time
cannot terminalize the crash cut. It kills after one durable request/start pair
and canonical hold readiness, removes the dead hold socket, then
requires the eager restart repair pair, no live tool redispatch, and one explicit
repair-aware worker continuation with an exactly balanced error result. Boot C
receives no further input and must preserve the exact Boot B membership,
execution-restore, and agent streams without another repair pair. This is a
conservative foreground-tool repair oracle, not evidence of exactly-once effects
or a general recovery operation.
A seventh fixture combines a quiescent main and completed worker with one held
inference and one interrupted tool. The first resume retries only the inference
and repairs only the tool; the second adds no provider work or duplicate repair.
A final explicit repair-worker continuation consumes only its retained lane.
Durable streams and ID-keyed rosters prove ownership and repeated-resume safety.

The fixture retains its private artifact root on panic, `run_turn` failure, or
any daemon path that exits before exact consumption succeeds. Retained artifacts
include generated config/scenario, durable events, extension/daemon stderr, and
the bounded semantic provider trace. See
[`SPEC-tau-e2e-deterministic-provider`](specs/SPEC-tau-e2e-deterministic-provider.md)
for the coverage ceiling.

## VCR tests

Required for active E2E runs:

- `TAU_VCR=record-if-missing` to record missing cassettes, or
  `TAU_VCR=replay-only` to require existing cassettes.
- `TAU_VCR_DIR=/path/to/cassettes`.
- `TAU_E2E_MODEL=<provider-profile/model>` for the generated harness role.

Optional:

- `TAU_E2E_TAU_BIN=/path/to/tau` to choose the trusted local Tau binary used for
  provider and shell extensions. Defaults to `tau` on `PATH`.
- `TAU_E2E_SESSION_ID=<id>` to override the stable cassette/session id.

Unset, empty, or `off` `TAU_VCR` skips the tests. Active VCR modes fail loudly
when required VCR configuration is invalid or incomplete.

E2E tests should assert the relevant harness or tool progress from
`VcrFixture::run_turn` rather than only checking that the turn completed.
