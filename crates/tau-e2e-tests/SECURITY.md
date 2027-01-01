# tau-e2e-tests security boundaries

The live-output cancellation fixture is a closed core-shell exception exposing
only `shell`, `wait`, and `cancel`. Its preflight-resolved Cargo-built probe accepts
one fixed `stream-until-cancel` mode, writes fixed private cwd markers, flushes a
fixed sentinel, and sleeps before natural exit. Five enumerated fake-provider
steps cannot choose arbitrary shell text, environment, file paths, or commands.
The fake provider issues cancellation only after validating the sentinel in canonical
nonterminal model context; the driver checks that natural exit did not occur.

The shell-endpoint acceptance test reuses the private production core-shell
fixture for one fixed `printf endpoint-completed` command from an attached test
UI. It checks duplicate intent and two passive observers without activating the
provider. A second fixed `sleep 30` command (preflight-resolved to an exact
executable path) with an inert privacy-marker comment
targets a promptless ephemeral agent; a fresh UI recovers its running row, then
the owning UI cancels it. The ordinary debug trace must retain the public output
but none of the private marker. No arbitrary test argument becomes shell code or filesystem input.

The deterministic and live image fixture families have different trust boundaries.

The connected-peer fixture runs two private same-UID daemons and allows only
the control, route, message, and review actions it selects. It seeds historical
review facts offline, uses exact session sockets, and checks its private journals
to distinguish acceptance from delivery. The route tests configure wake delays
on the receiving side so they can drive turns on demand. The first-contact wake
test is the exception. Seeded pull-only peer input remains passive on receipt
and cold replay. The PTY navigation cases use one-way local CLI receipts.

The CLI-message fixture uses closed fake-provider actions. They accept only
one exact live, harness-authored CLI receipt for an already seeded lane and reply
through the production `message` tool to its typed final-response address.
A reminder can reuse only the preceding unanswered receipt. Prompt text does not mint reply authority. The CLI subprocesses receive only
fixture-owned paths and locale, plus the test runner's optional
`LLVM_PROFILE_FILE` profiling sink; no sender agent, credential, real session, or
production messaging endpoint participates.

`ProviderBuiltinFixture` is a separate hermetic production-provider
acceptance family. It launches only the configured same-UID
`provider-builtin` extension from an exact Cargo-built path and accepts only a
keyless local Chat Completions profile below its private configuration root.
The Qwen compatibility script additionally launches only the exact Cargo-built
`tau-ext-test-dummy`, exposes its empty-argument restart tool, and fixes it to
deterministic success mode.
Its sole network peer is a fixture-owned bounded `127.0.0.1` listener; the
daemon clears inherited proxy settings, sets only loopback `NO_PROXY`, and the
server bounds request headers, bodies, connection I/O, request count, and
teardown. The fixture does not read credentials, use provider debug captures
as an oracle, expose a clock or retry control beyond the normal UI retry
command, or make its loopback endpoint available to other tests. Captured
request JSON, generated state, extension stderr, and the durable session's
ordinary private diagnostics remain below a private temporary root and are
retained only on failure or explicit opt-in.
The case is Linux-only because its readiness and process-group cleanup oracles
depend on Linux notification and lifecycle behavior.

The prepared-image case additionally permits only an exact Cargo-built wrapper
of the production utility entrypoint. It uploads one compiled original through
normal UI Blob RPC, then exercises real preparation, durable admission,
provider resolution and cold replay. To simulate expiry offline, the test unlinks only
the known canonical object subtree below the private fixture after clean daemon
teardown; it is not an old-binary run or a live-state operation. The companion
ephemeral-agent case checks inline output without prepared CAS objects or roots.
Generic event observations exclude directed Blob replies when checking
prepared-key/byte privacy.

`DeterministicFixture` starts same-UID local subprocesses, which are trusted
configured extensions rather than a sandbox boundary. It ignores ambient Tau
startup override variables, checks the exact resolved extension allowlist
before spawn, uses exact canonical test binaries, and places generated config,
synthetic scenario data, session state, stderr logs, and provider trace below a
fresh private temporary root. The fake provider opens the fixed
`fake-provider.trace` filename in its fixture-owned working directory and the
fixed clean-resume cursor filename in its harness-assigned extension state
directory. The fake provider itself has no
network, authentication, shell evaluation, dynamic plugin, child-process,
prompt-control, or arbitrary input-file behavior. V2 actions are selected only
by fixture-authored correlation ids and typed cancellation, never prompt
commands. Scenario counts, bytes, hold deadlines, barriers, and diagnostics are
bounded; Nix additionally runs the exact lane in a network-denied build sandbox.
Children still inherit the ordinary process environment, but the closed fake
does not read provider credentials or use environment values as control.
The closed fixture grammar reserves exact canonical
`<user source="ui">...</user>` syntax for HumanUi provider projections because
provider text does not itself carry durable provenance. Under its closed fixture convention,
the fake projects fixture-authored expected HumanUi text and compares provider
bytes without decoding. Raw `</user>` and raw `&lt;/user&gt;` intentionally
collide in the one-way provider form; the fixture never invents one semantic
value from that form. This is test matching, not prompt-control authority, and a future non-Human
fixture needing literal canonical wrapper syntax requires a typed scenario
distinction.

The closed task-text matcher skips registered discovery messages (`skills` and
`agents_md`, including legacy discovery families) and whole `tool_output`
envelopes when selecting task text. The matcher neither infers runtime receipt
authority nor removes those envelopes from the provider request. Canonical delivery
and context-order tests cover that content.

The S1 session-restore fixture enables the production harness-owned `agent_start`
built-in only for its closed main role; S2 adds only `agent_watch`. The worker
role has no tools. The isolated production-message fixture instead exposes only
`message` to its main and no tools to its test-driver-created idle worker. S3
reuses the S1 tool surface. Its promptless ephemeral worker
is created only through the normal `UiCreateAgent` protocol. The seeded unloaded
worker uses fixed synthetic identity and metadata and is appended only after
Boot A releases both typed stores; reopening `AgentStore` and `SessionStore`
validates the sequence-zero creation and adjacent durable load/unload before
Boot B starts. This seeding is fixture-owned persistence setup, not a fake-provider
file-write or a public unload operation. S4 enables the same sole `agent_start`
tool for its main and configures two distinct tool-free worker roles. S5 reuses
the S2 main/worker surface for one synchronized interrupted-worker restore. S6
adds only the exact `restart_test_dummy` tool to its worker and fixes that
extension to the existing authenticated `hold_until_success_release` mode; the
main retains only `agent_start`.
S7 keeps that dummy mode and one main exposing only `agent_start`. Its
production starts are limited to the existing quiescent and uncertain child
pairs. The test driver adds the repair-role durable child through one exact
`UiCreateAgent` request with fixed parent, role, prompt, and `ctx_id`; only that
role exposes `restart_test_dummy`. This does not add a fake action or raise the
existing lane, per-lane action, production-start, or scenario-byte limits.

Each S1/S2/S3 production-worker start sequence uses one adjacent
`AgentStartCall`/`AgentStartResult` pair. It requires the exact production schema
and fixture-authored arguments, then records only the distinct self/child
identities minted by the harness. S4 permits exactly two such sequential pairs
and checkpoints both child identities with contiguous start ordinals; later
automatic-watch matching targets only the latest successful start. Explicit
`agent_watch` remains restricted to the one-child S2 fixture. Because a
production-started worker has no
initial `ctx_id`, its first prompt may bind only the unique unconsumed lane with
identical configured text; zero or multiple candidates fail closed. That
immutable binding and the parent/child associations are checkpointed with the
scenario cursors.
The closed S2 watch action derives its target only from that association, always
enables, and requires an exact successful sanitized result without exposing
subscription identity.

Automatic-watch actions admit only live, model-visible records for the current
closed action with the exact retained child sender, parent recipient, bounded
configured content or typed runtime state, and stable subscription/generation
correlation. Each accepted record enters the bounded ordered live queue. One
provider prompt consumes
the complete already-delivered prefix for the current closed action, so multiple
accepted records may coalesce into one prompt; there is no general scheduler or
arbitrary message-routing control. Unrelated or excess records fail admission, and
replay cannot release an action. This fixture proves a clean, quiescent S1 resume of
one completed worker and non-persistence of its daemon-lifetime watch. S4 proves the
bounded counterpart for two sequentially started workers, including retained lane
and journal ownership under
reverse-creation activation. S2 proves explicit recreation creates one new subscription
and admits only its exact bounded live notifications; the initial snapshot
cannot activate the provider. S5 proves cold ordinary-inference recovery with a
canonical interrupted Error and fresh request identity, followed by no duplicate
work on a second resume. It does not prove watch persistence, exactly-once external
effects, or crash-transactional provider/harness checkpoint coordination. S7 keeps ordinary
inference retry distinct from ambiguous-tool repair; no tool is redispatched.


The S6 dummy hold is closed no-side-effect fixture code. It accepts no tool
arguments, performs no network or child-process operation, and allows only one
active invocation. The worker binds one fixture-private Unix socket and accepts
only the fixture-generated nonce, but S6/S7 never send that release. One bounded
startup gate owns the exact correlated `tool.progress` readiness fact; only an
authenticated release could produce a result, so elapsed scheduler load cannot
terminalize the intended crash cut. Exact cancellation wakes and joins the
worker, while protocol disconnect and extension teardown join it without
fabricating a tool terminal. S6 kills only after the worker's durable
request/start pair and canonical readiness, removes the dead generation's
fixture-owned socket after proving the process group exited, and probes the
session lock before resume. Its repair-aware provider grammar accepts only the
fixed call ID, error status, and full restart/possible-side-effect diagnostic.
S7 combines that cut with S5's independently synchronized provider hold. Its
decoded checkpoint must contain exactly four immutable lane bindings and two
contiguous main-owned production child associations. Boot B retries only the
interrupted inference with fresh identity; only the repair worker receives the
ambiguous-tool repair. The no-input portion of Boot C repeats neither provider
work nor repair, before a final explicit repair continuation.


Mismatch, startup, or exact-consumption errors retain the private root and print
its path. Successful roots are deleted unless `TAU_E2E_KEEP_ARTIFACTS=1`.
Artifacts contain only synthetic fixture data but remain private by default.
The harness owns supervised extension termination; a killable test-only child
wrapper owns daemon process cleanup on early test failure. Successful daemon
finish requires the entire process group to disappear without a signal; forced
TERM/KILL containment is reported as test failure. Daemon tests cover
typed failure, cancellation/timeout, same-agent post-cancel liveness,
concurrency, fatal disconnect, clean restore, and explicit S5/S6/S7 `SIGKILL`
cuts. The direct ungraceful-kill path requires the complete private process
group to disappear under a hard deadline but deliberately does not require
graceful socket cleanup or a successful parent exit. The cancellation gate accepts
only harness-minted prompt ids already held by its two bounded lanes; it cannot
cancel arbitrary sessions or agents. Its same-agent continuation proves
warm-process ordinary-inference liveness and late-terminal rejection, not
crash-exact cancellation persistence or abandonment of standalone-compaction
ownership. Provider cursor and harness journal writes are not transactional, so
crash-exact replay is explicitly outside this boundary. The fixture does not
claim broad terminal rendering or universal packaging.

The current-status scenario enables production status trailers in the dummy-only
fixture. Its closed grammar permits only fixed Working, invalid, Done, and
Blocked reports plus fixed no-side-effect dummy calls. It adds no network,
shell, arbitrary tool, or provider authority.

The typed-image replay scenario fixes the dummy to one compiled 1×1 PNG and
permits exactly one provider-authored empty-argument call, one image-bearing
result, and one post-resume prompt. The fake and durable snapshot compare only
type, dimensions, detail, and BLAKE3 digest in diagnostics; no image bytes enter
the bounded provider trace, terminal metadata, or generic fixture observation.
It adds no image file, decoder, network, shell, or runtime-control input.

The provider-context placement scenario enables the test dummy's
`provider_context_raw_message` tool only for one fixture. Its closed grammar
supplies exact `agent_id` and `text` arguments and emits the existing
message-bridge report shape. It adds no external ingress or production
extension interface.

The live dummy-respawn acceptance enables only `exit_once_then_success`. Its
fixture creates a private `0700` marker root and configures one absent absolute
leaf. The first observed live dummy call atomically claims that leaf and exits;
the replacement can only observe its regular-file presence and return the fixed
success. The scenario grammar permits exactly `call → repair → call → success`
with distinct fixed IDs. It has no marker polling, arbitrary filesystem path,
timing, PID, general scripting, queued-work survival, provider-respawn, or
runtime-semantics claim.

The standalone-compaction acceptance actions are the fake's sole
standalone-compaction opt-in: all other scenarios continue publishing that
capability as false. They accept a nonempty harness-owned compact transcript,
bounded terminal error or cancellation hold, one dedicated private typed local
narrative output, or one fixed canonical opaque item. The local action requires
a single `ToolData` checkpoint containing the exact final model text and a
framed recap on model delivery. It also requires removal of the source context,
byte-identical replay after a clean restart, and resumed continuation.
One closed reactive sequence additionally
accepts a canonical no-output context-window failure, one correlated compact
request for the complete eligible context, and one replacement continuation
that excludes both the old round and summarized overflowing prompt. The
shared `tau-provider` policy owns the exact trailing summary instruction. The
Chat Completions adapter owns its cache-aligned ordinary-prefix wire lowering, while
provider-builtin owns public Responses fallback dispatch and validation.

The output-length acceptance is one separate closed two-action, sole-lane
scenario. It emits one full-reasoning `Length` response with fixed synthetic
Chat Completions metadata, then accepts only the exact retained user input,
reasoning, and shared harness-internal continuation instruction before one
normal answer. It adds no generic backend, retry, continuation, or prompt
matching control.
The daemon-only restart oracle enables a feature-gated, process-local one-shot
barrier at either the planned-response or continuation-steer write-complete
boundary. It may create only one absent marker directly below the fixture's
private harness-state root, blocks before scheduling the next continuation, and
is released only by killing the private test process group. Production builds
have no hook module, daemon option, or ordering branch.

S5 observes the existing bounded hold's prompt-correlated `hold_ready` trace
only after its wait worker starts. The test correlates that live record with the
same durable harness dispatch prompt and a separately decoded fake lane cursor,
then kills the process group before the hold deadline. This three-way
synchronization narrows the interruption cut; the readiness trace is not a
provider acknowledgement, and the independently persisted cursor and harness
journal remain non-transactional.

The Unix-only core-resume gate is narrower and stronger at the public UI
boundary. It launches the exact built universal Tau executable with `env_clear`,
private owner-only HOME/XDG roots, a fixed working directory and PTY, and only
the fake provider plus the built-in no-side-effect test dummy. After clearing
the environment, the fixture preserves only the runner's optional
`LLVM_PROFILE_FILE` profiling sink alongside its own settings. The fixture owns
the child process session/process group, verifies it disappears after bounded
TERM-to-KILL escalation, bounds its reader shutdown, and verifies runtime socket
metadata and the durable session lock are released before Boot B. Captured PTY bytes and frames are bounded; generated configuration is
synthetic and retained only on failure or explicit opt-in. This establishes one
quiescent completed-tool cold-resume projection, not arbitrary terminal fidelity,
crash consistency, filesystem sandboxing, or safe execution of other tools.
Its live-attach case concurrently owns a second exact public CLI and fixed PTY
against the first CLI's daemon. The second process receives only the same private
HOME/XDG inputs, explicit session identity, and the runner's optional
`LLVM_PROFILE_FILE` profiling sink; it cannot reconfigure the daemon.
Both process groups and bounded PTY readers are independently reaped before the
fixture checks that runtime discovery artifacts and the session lock disappeared.
The closed surface permits one fake-provider text action for text-only attach or
two fake-provider actions around one `restart_test_dummy` invocation for tool
attach. Completed-tool attach uses deterministic success. Pending-tool attach
uses the fixture-private authenticated release socket only after both PTYs show
the same pending row. Attachment itself consumes no provider action and invokes
no tool. The separate interruption case retains its bounded
hold-until-cancel action. These cases prove parity snapshots plus typed terminal
facts for selected-agent, pending, and settled states; they do not prove absence
of intermediate redraw flicker, arbitrary multi-client ordering, production
provider behavior, or concurrent prompt/tool safety.
The main/worker presentation case attaches only after both typed agents are idle,
then limits both public UIs to draft editing/clearing, stable-ID selection, and
one runtime theme command. Exact visible-canary round trips across completed
PTY-read boundaries and stable-row styles guard local draft, selection, theme,
and redraw state. Exact provider traces,
observer provider/stats facts, and typed durable snapshots independently prove
that these actions submit no model work, mutate no agent runtime stats, and
append no authoritative semantic event. The observer does require the expected
live-only prompt-draft liveness rows, which are not durable semantic state.
One PTY alone is resized from 120x40 to 72x24; ordered transcript classes, one
selected stable ID and its cell style, and the separate idle class remain
authoritative while wrapping, adaptive field elision, spacing, and truncation
positions may differ.
An external uncatchable kill of the test process itself prevents Rust `Drop`
cleanup; the mandatory Nix/nextest runner remains the outer process/sandbox owner
for that residual case.

S8's companion core-resume case adds a test-only headless Boot A process before
the universal PTY resume. It enables only the synthetic fake provider, exposes
only harness-owned `agent_start` to the fixed main role, and exposes no tools to
the fixed worker role. Prompts, roles, provider output, and lane bindings are
closed scenario data; private `env_clear` HOME/XDG roots provide the only config,
state, runtime, and checkpoint inputs. The only ambient environment exception
is the runner's optional `LLVM_PROFILE_FILE` profiling sink. The fixture owns
the daemon/provider
process group and generation socket through bounded TERM/KILL cleanup, retains
only bounded stderr/observer/PTY diagnostics, and verifies the socket, lock, and
process group disappear before reuse. This adds no network, credential, shell,
arbitrary prompt, production-provider, or manual cold-resume authority.

Both navigation PTY cases send one-way local CLI input over exact-session UI
sockets and check the typed delivery result. The first starts with no agent.
The lazy UI main receives the input and runs a bounded fake-provider hold.
The test uses the real Ctrl-L binding to navigate to the main while inference
is active, then cancels the exact prompt. The second checks automatic dispatch
of `restart_test_dummy` without a human UI prompt. Separate real-daemon peer
fixtures cover crossed raw-request denial, connected authentication, restart,
routing, and review holds.

The headless core-shell resume gate is a controlled production-extension
exception. It enables only the fake provider and exact universal
`component ext-shell`, exposes only `workdir` and `edit`, keeps directory locking
disabled, and supplies a closed grammar with fixed relative paths and no command
interpreter. Core-shell still runs with same-UID filesystem permissions and is
not a sandbox. A private scratch tree, symlink rejection, exact target bytes,
wrong-path absence, and an outside canary bound the scenario and detect drift;
the Nix build sandbox remains the outer isolation boundary.

The separate headless core-shell concurrency oracle is another closed
production-extension exception. It exposes only `shell` and harness-owned
`wait`. The fixture preflights one exact Cargo-built helper executable, then the
fake provider emits four fixed commands that create only four dotfile barrier
markers below the private core-shell cwd, use monotonic clocks, sleep for three
seconds, and print bounded identity/timing records. The markers remain inside
the private temporary fixture until its teardown so the all-arrived state cannot
regress. One bounded plural exact wait collects the four real background
completions before shutdown. The
scripts accept no prompt-derived command, path, environment control, or network
input; same-UID execution and the Nix sandbox remain the outer boundary.

The mixed plural-wait oracle is a separate closed scenario. It enables the same
exact `shell`, `workdir`, and harness-owned `wait` tools, runs the fixed helper
version command, and requests one fresh relative missing directory. The provider
then joins those two terminals with one bounded plural wait. It adds no
prompt-derived path, command, environment, or network input.

The opt-in live image oracle runs a trusted candidate with user permissions and
a forwarded ChatGPT grant. The selected service receives prompts and fixture
images and can incur charges. Keep the socket and diagnostics private.

Re-review this boundary when adding scenario actions, subprocesses, environment
inputs, filesystem reads, network access, live control, concurrency, new tools,
or broader artifact retention.
