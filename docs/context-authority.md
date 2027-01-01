# Context authority

Tau classifies injected content before provider lowering. `ContextRole` records
the canonical semantic role, independent of the provider wire role.
`ContextAuthority` records the System/User/ToolData distinction on mixed
internal spans and discovery items. Ordinary typed tool results are ToolData
and retain their real call linkage.

Envelopes remain useful source boundaries in every role. Their names, payload
text, custom attributes and descriptive `NoticeRole` values never establish
authority. The configured-local-extension trust boundary is unchanged: this is
classification, not a new permission system.

## Registered family inventory

| Family or typed content | Classification |
| --- | --- |
| `user`; CLI content in `cli_message` | User |
| Harness reply policy in `cli_message` | System, immediately before its associated user content |
| Initial delegated task | User |
| Harness bootstrap rules in `agent_context` | System |
| `agent_message`, `peer_message` bodies | ToolData |
| Configured peer notices and harness review annotations | System, separately framed in the same source context |
| `agent_update` | ToolData, including observed status, response, prompt, wait and lifecycle activity |
| Incoming `message`, `quoted_message` | ToolData; sent assistant message facts remain Assistant |
| `notice` | System when emitted as configured/harness notice content; quoted text cannot select this family or role |
| `skills`, `agents_md` | User for actual user scope, ToolData for other file scopes; actual embedded self-knowledge skills are System |
| Explicitly user-loaded skill body in `skills` | Same source classification; user arguments remain separate User content |
| Ordinary skill tool result | ToolData in its native result carrier, including built-in skill loads |
| `tool_completion`, `context_size_alert`, `loop_guard`, `status_reminder`, `session_notice`, `tool_availability`, `output_continuation`, `pre_compaction_transcript` | System operational instructions/notices |
| `summary_request`, `summary_continuation` | System; never a promotion of the generated summary |
| `compaction_result` | ToolData describing the result |
| `compaction_recap` | ToolData; Tau stores the exact narrative bytes with typed local-summary provenance and adds the frame for model input |
| `extension_output` | ToolData for passive extension output or explicit Data requests; System for explicit Notice requests |
| `user_command_output`, `directory_lock_lost` | ToolData for user-run command results and lost directory update locks |
| `timer_fired` | System for a typed timer Notice; ToolData for timer Data |
| `workdir` | ToolData reporting a visible shell's remembered cwd and availability |
| `tool_output`, `tau_background_result` | ToolData, regardless of activation or deferred delivery |
| Native foreground, placeholder and `wait` results | ToolData with valid native call linkage; no extra envelope |
| `tau_internal` | Explicit producer-selected span authority, independent of presentation |
| `discovery`, `tau_discovery`, `tau_extension_output`, `tau_web_content` | Retained historical registry families, not new intake selectors; typed stored authority is preserved and body syntax never reclassifies history |
| Opaque provider replay | Preserved as provider-native data without guessing new roles |

Mixed peer delivery keeps review annotation, sender notice, message, then
recipient notice in their existing order. Recipient notice selection still uses
the first nonempty notice in its delivery scope. Separating authority does not
duplicate suppressed notices or change message review/release permissions.

Discovery owners capture user versus other scope before merging candidates.
The harness alone identifies actual embedded skills. Names, paths and bodies
cannot substitute for typed origin. Versions include authority and rendered
content, so a scope-only change is delivered again.

## Provider mapping

| Backend | Chronological System | User | Standalone ToolData |
| --- | --- | --- | --- |
| Public Responses | `system` (`developer` retained for existing Developer content) | `user` | Enveloped `user` by default; named `agent.tool_data` output when the profile enables `standalone_tool_outputs` |
| ChatGPT Responses | `developer` | `user` | Enveloped `user` fallback |
| Codex Responses (Standard and Lite), including native compact input | `developer` | `user` | Named `function_call_output` with no `call_id` |
| Grok Responses | Shared Responses `system` | `user` | Enveloped `user` fallback |
| Chat Completions | `system`; existing Developer also lowers to `system` | `user` | Enveloped `user` fallback |
| Chat Completions with `single_initial_system_message` | Later scoped instructions use chronological enveloped `user` fallback | `user` | Enveloped `user` fallback |

In both Codex modes, standalone ToolData, including background updates and
finals, uses `agent.tool_data` rather than a user-role carrier. Codex preserves
its rendered content parts in order. The label identifies the carrier, not a
callable tool or a source inferred from the payload. This follows upstream Codex's
[`AdditionalContextToolOutput` conversion](https://github.com/openai/codex/blob/bb5b9c6240136de8ff4d30215e2341c44559aa04/codex-rs/context-fragments/src/additional_context.rs#L34-L44)
and [unpaired-output protocol test](https://github.com/openai/codex/blob/bb5b9c6240136de8ff4d30215e2341c44559aa04/codex-rs/protocol/src/models.rs#L3356-L3377).
Tau's fixtures check request construction, not live endpoint acceptance.

No adapter fabricates calls for unsolicited data. Native tool output continues
to use the provider's linked result shape. Fallback changes the request-local
wire representation, not stored classification. Ephemeral instructions stay at
their original transcript position instead of becoming permanent global
instructions. Opaque provider replay remains byte-preserving.

Compaction uses the same classified prefix as ordinary inference. Retained
source items keep their roles; generated narratives are not System.

## Producer API changes

Protocol 25.0 and the published `dpc-tau-proto` and `dpc-tau-client` 0.35.0
SDKs require these changes. Publishing the SDKs does not activate the source
changes in running harnesses or extensions.

- `ContextRole::ToolData` adds a canonical serialized message role.
- `TrustedInternalSpan` and `ContentPart::HarnessInternalText` carry required
  `authority`. Envelope selection remains separate. Only existing authorized
  paths can submit trusted spans.
- `DiscoverySkillCandidate` and `DiscoveryAgentsFile` carry required
  `DiscoveryScope`. Effective file-backed skill sources retain it. Discovery
  deliveries carry resolved authority and authority-aware versions.
- `ExtInternalPromptSubmitRequest.content` replaces `text` with
  `InternalPromptContent::Notice(ContextNotice)` or
  `InternalPromptContent::Data(ContextMessage)`. Choose from actual content:
  configured reminders and operational instructions are notices; external,
  quoted, observed and tool content is data. Do not blanket-convert old
  extension payloads to notices.
- `PromptSubmissionSource::DelegatedTask` identifies the authenticated, accepted
  initial task source. Mutable task text is unspanned User/AgentContext; bootstrap
  spans are System. An intercepted replacement can change task length without
  leaving stale task byte spans.
- UI input remains HumanUi/User even with an Internal lifecycle. Internal input
  neither adopts peer-created endpoint ownership nor acquires visible-user
  activation or timing behavior.
- Ordinary tool-result producer APIs do not acquire an authority override.
  Shared message/notice metadata and `NoticeRole` remain descriptive.

The protocol deliberately requires producers to supply these distinctions;
there is no text-based migration or compatibility inference.

## Verification boundaries

Focused tests cover loader scope and built-in identity, scope-only delivery
changes, mixed bootstrap and peer replay, native versus deferred tool data,
provider role lowering without invented calls, single-system fallback ordering,
and preservation of exact summary bytes in storage with framing for model input.
Existing standalone-compaction rejection, live/cold replay and restart oracles
remain required, as do exact Codex compact wire fixtures and the deterministic
end-to-end suite.
