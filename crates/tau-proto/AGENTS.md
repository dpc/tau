Before changing this crate, discover and read the applicable Linked Specs in `specs/` and every wider `specs/` scope, then follow relevant links. Use the `linked-specs` skill when updating them and `linked-specs-review` when reviewing.

# tau-proto instructions

- Tool/context formatting starts at [SPEC-context-output-formatting](../tau-harness/specs/SPEC-context-output-formatting.md);
  keep semantic types, serializers, bounded writers, and measurements consistent.

- Read `specs/ARCH-tau-proto.md` before changing protocol DTOs, event names, message facts, serde/CBOR codec helpers, or validated wire identifiers.
- Read the applicable Linked Specs under `specs/` before changing protocol verification strategy, event-name synchronization tests, compatibility fixtures, or fixture organization.
- Keep DTO wire-contract tests near their definitions. Event-name tests must keep
  serde tags, `EventName` constants, `Event::name()`, and applicable default
  durability aligned.
- Read the applicable trust-boundary records in the repository-root `specs/` directory before changing event routing, custom event validation, tool-result/error payloads, or any field that can carry extension-provided data.
- Keep `docs/events.md` aligned when changing event names or selected event semantics.
- For protocol changes affecting SDK users, include a brief compatibility or
  migration note in `docs/sdk-releases.md` before independent review.
- For event-persistence and harness-extension protocol changes, follow the
  significant-change approval threshold and correctness exemptions in
  `../../specs/GATE-persistence-and-extension-interface-change-approval.md`.

- Before introducing a new free-form payload kind, or reframing an existing one, in the shared generic user-role `ContentPart::Text` carrier, read [`GATE-new-generic-user-payload-envelopes`](../../specs/GATE-new-generic-user-payload-envelopes.md) and [`SPEC-context-output-formatting`](../tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes); use the shared registry rather than a component-local provenance wrapper. Typed tool results and the system/developer prompt channel are outside that rule.
