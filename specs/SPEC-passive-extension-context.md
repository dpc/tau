# SPEC-passive-extension-context: Passive attributed extension output

## Record justification

Admission, interception, journal folding, replay deduplication, and
extension-visible acknowledgement span protocol, harness, core, and SDK code;
no single component owns the complete append contract.

Configured extensions may submit `extension.passive_context_append_request` to
append output to a loaded agent. Appends are passive by default. An explicit
`inference_activation: true` on a new append wakes the recipient at its next
safe delivery point. The harness treats the body as transcript content without
interpreting commands, exit status, UI request IDs, or the operation that
produced it.

## Admission and provenance

The request names the bound session, loaded agent, nonempty operation ID (at most
256 UTF-8 bytes), and body (at most 64 KiB). All configured extension kinds may
request it; attached UIs cannot. The admitted request follows ordinary transient
publication and interception before semantic processing. The harness validates
the captured configured generation and current target, then publishes a separate
`agent.passive_context_appended` fact through ordinary interception and semantic
append. Peers cannot publish canonical facts or result events.

The canonical fact records the authenticated configured publisher, operation ID,
target, presentation kind, and generic `extension_output` text. Keeping the
generic frame allows older harnesses to replay new facts. The typed kind selects
`user_command_output`, `directory_lock_lost`, or the default `extension_output`
in model context. Each exposes `publisher` and escapes its exact closing tag.
The model projection keeps any closing tags escaped in the stored generic frame.
Historical `extension_output` and `tau_extension_output` frames remain unchanged.
The kind is descriptive: all three carry ToolData. Nested tags do not establish
another provenance boundary. Interception cannot change the request's kind or
replace the canonical fact; Drop rejects the append. Original target privacy
classification survives interception.

## Operation and outcome semantics

The operation key is `(agent, configured publisher, operation ID)`, independent
of connection lifetime and selected transcript branch. New facts track the
identity of the original body bytes separately from the rendered text. A retry
with the same body bytes and activation choice returns `Committed` without
adding another fact. A retry with a different activation choice returns `Failed`,
even if the body is unchanged. A presentation-kind change alone leaves the
original occurrence intact. This also applies when retrying against a
historical passive fact. A retry with different bytes returns `Failed`, even if
framing or escaping makes the two bodies look identical. Historical
`extension_output` facts retain only the
escaped body in their original frame, with or without an operation ID. Retry
checks compare against the evidence those records retain and leave them
unchanged. The replay-derived index survives history-cache eviction.
Concurrent duplicates serialize through the normal publication queue; no
pre-persistence reservation or execution ledger is introduced.

`extension.passive_context_append_result` is a transient, harness-authored
outcome. `Committed` means the semantic store accepted the canonical fact (or
already contained it), with the store's ordinary durability guarantees. It is
not a separate disk-flush or OS-operation guarantee. `Failed` means this attempt
did not append a new fact. Publication and persistence failure never rerun the
external operation. Missing delivery, including an intercepted request or
result, leaves an unconfirmed outcome; callers may retry **only the append**
with the same operation ID and body.

The canonical fact uses normal agent persistence, including memory-only
ephemeral agents, normal transcript ordering during inference/tool barriers,
and generic debug suppression for ephemeral targets. Only a fact that opts
into activation owes a turn. Replay recovers the wake on its original branch
unless a dispatch checkpoint already covers it. Historical facts remain
passive. External side effects, the extension's transient UI result, and the
transcript append are not atomic.

## Verification

Focused coverage must verify publisher attribution and envelope escaping,
non-activation, duplicate/conflicting operations, cold replay, interception
drop and replacement, target loss, persistence failure, and ephemeral privacy.
