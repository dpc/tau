# SPEC-provider-prompt-materialization-authority: Provider prompt materialization authority

## Record justification

Prompt materialization spans core journal folding, harness dispatch and
interception, provider routing, protocol projection, recovery, and diagnostics,
so no one local artifact can own its authority and crash-boundary contract.

Canonical transcript and compaction replacement facts, not a historical full
provider request, remain provider-content authority. An inference dispatch
checkpoint or standalone-compaction start is the sole durable recovery and
no-resend owner; its terminal outcome is completion authority.
An authenticated retry-safe failure may instead commit `ProviderAttemptFailed`,
closing that attempt without assistant output and retaining a durable obligation
for one reserved fresh successor under
[SPEC-provider-attempt-retries](SPEC-provider-attempt-retries.md).

Destination-specific projection follows
[REQ-best-effort-provider-switching](REQ-best-effort-provider-switching.md).
Canonical prompt starts and compaction boundaries establish the producing
provider; the core reconstructs that provenance on live fold and cold replay.
The harness removes incompatible replay material only from the transient request,
before delivery, and refuses incompatible opaque history replacements. No
conversion rewrites canonical history or backfills historical origin.

Tau-owned local compaction summaries retain a typed
`SyntheticCompactionSummary` origin in their canonical replacement message.
Prompt assembly uses only that origin, never the narrative spelling, to select
the optional synthetic-summary notice for custom templates. Tau frames the
narrative once as `compaction_recap` ToolData during materialization, using a
user wire carrier where no standalone data role exists. The stock prefix omits
permanent summary guidance. When Tau attempts standalone recall, it uses a
separate `pre_compaction_transcript` notice to give the archive locator or
report `Unavailable` if recall fails. Tau omits the entire notice when it
skips recall by design. The notice does not include the transcript. A complete
canonical reserved Tau provenance envelope is rejected before the replacement
fact commits; substrings and lexical near-matches do not trigger rejection.

Harness-authored `agent.prompt_started` is the content-free durable fact that one
full request was materialized and admitted for dispatch. It must match exactly
one unresolved owner by agent, prompt, model, and operation. The content-bearing
`agent.prompt_created` remains a transient full-prompt observation and never
enters semantic storage. Admission-capable providers receive execution authority
only through the directed Execute envelope; they do not also execute the observer
event. Providers without that capability retain direct finite prompt delivery.

For admission-capable providers, content-free preparation resolves credentials
and the current profile epoch before a Ready grant reserves one worker slot.
Only a valid grant permits materialization. Waiting retries and preparations
retain identity and policy metadata, not a full provider context. Every logical
successor has a fresh prompt ID. Ordinary inference rematerializes current
committed context while preserving its captured model, episode and outer turn;
standalone compaction retains its original transaction and fixed cut.

The owner must commit before materialization. The prompt-start fact must then
complete bounded persistence admission and its in-memory fold before provider
delivery, and its post-commit
continuation exclusively owns that delivery. Immediately before send, the
continuation revalidates the same session and loaded runtime incarnation, the
unresolved owner, the unique prompt-start fact, their matching identity fields,
and the current model route. Each owner and `(agent_id, agent_prompt_id)` admits
at most one prompt-start fact and one live continuation. Delivery consumes the
continuation once; replay never recreates it.

A canonical source-local workdir refresh may park an exact retained undelivered
phase outside the global publication queue until discovery installs. The retained
request keeps its canonical user context and original capability/provider surface;
refresh never rewrites earlier discovery messages. The harness appends discovery
to the next writable authorized inference as separate passive classified messages,
never as a synthetic or permanent instruction prefix. Scoped System discoveries
remain chronological messages. Prompt identity,
selected model, tools, accounting, compaction trigger/owner, opaque history, and historical skill loads
are unchanged. Pre-materialization waits retain only their exact live callback;
neither form reconstructs replayed work or reissues an already delivered request.
See [SPEC-per-agent-context-declarations-and-readiness](SPEC-per-agent-context-declarations-and-readiness.md).

Recovery never reconstructs or resends the old transient full request, including
after a crash between owner commit, prompt-start commit, and provider delivery.
A journal may end after the owner and before prompt-start. Duplicate prompt-start
facts are invalid. Persisted full `agent.prompt_created` records are unsupported;
Tau provides no migration, backfill, dual-read, or mixed-format precedence.
Committed ordinary failed-attempt debt can authorize fresh materialization after
restart, never retransmission of the earlier request. Process-local grants and
credential anchors do not survive restart. Standalone recovery retains its
separate explicit transaction boundary.

An authenticated non-internal HumanUI inference activation may supersede an
exact unresolved ordinary dispatch-uncertain owner, whether restored cold or
left by a live disconnect. Tau first accepts the new prompt into its runtime
FIFO, then owns one exact old-prompt `agent.prompt_terminated(stale)` through
interception and semantic-admission retry. Provider-terminal, retained
publication, tool, compaction, output-length, and outer-finish authority wins
until that Stale commits and folds. Only that commit releases the old owner and
permits dispatch under a new prompt id. Live disconnect uncertainty without
qualifying HumanUI input remains blocked. After cold restart, Tau instead closes
an eligible inference checkpoint with an output-free canonical
`provider.response_finished` Error and harness-only `interrupted_retry=true`.
Through this terminal, Tau records a durable obligation to run fresh inference
from committed context, including completed tools and queued inputs. It does not
authorize replay of the old request or tool effects. The successor uses a fresh
prompt identity and the captured model. The obligation survives a crash between
terminal and successor. Tau does not promote provisional streamed output to
canonical history, even if a subscriber already displayed it. Tau invents no
usage, provider response identity, backend observation, or price.

Cold recovery adds no finite retry budget: subsequent ordinary network failures
retain their established unbounded backoff policy. Tau repairs each unresolved
checkpoint once, without repeating the repair in the same process.
Tau applies the same recovery to an inference checkpoint owned by a successfully
committed standalone compaction. It preserves the replacement and closes only
the interrupted inference; it does not repeat the compaction. The fresh successor
retains the open outer turn, which finishes through its normal terminal path.
Tau also applies this recovery to journals that an older runtime restored and
left idle.
Running or failed standalone operations and output-length-owned inference,
including its post-compaction descendants, retain their separate explicit
recovery boundaries. HumanUI Stale supersession remains ordinary-inference-only.
Queued prompt text and recently admitted terminals remain subject to the existing
process-local and asynchronous crash-tail loss.

An output-length continuation follows the same owner and prompt-start authority.
Its embedded response plan may repair only the missing internal steer and missing
owner. Once the owner exists, the ordinary conservative boundary applies:
missing prompt-start or missing provider terminal is dispatch-uncertain and Tau
never reconstructs or resends the request.

Historical subscriber catch-up delivers prompt-start facts when selected, without
recreating their provider-delivery continuation. Best-effort debug output
contains only a bounded content-free summary. Optional exact request
capture is diagnostic output with explicit bounded retention and is never
semantic authority, replay input, or recovery state.

The live-acceptance versus worker-persistence crash boundary follows
[SPEC-semantic-journal-writeback-durability](SPEC-semantic-journal-writeback-durability.md).

New or reframed free-form payloads in the shared generic user-role text carrier follow [SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes).
