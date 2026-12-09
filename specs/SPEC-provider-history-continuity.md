# SPEC-provider-history-continuity: Preserve provider cache continuity

## Record justification

The harness interprets output, the journal reconstructs typed history, and providers lower that history and validate connection-local anchors, so no single component owns the prefix in the next request.

## Ordinary continuations

Preserve the provider-visible prefix on every ordinary continuation: append the new input after the previous request and its output. Treat avoidable prefix changes as correctness regressions. A change can force a full resend instead of a suffix-only continuation and lose cached computation across the conversation. Prefix equality allows cache reuse but does not guarantee a hit.

Keep the original typed assistant text parts, including accepted controls and their exact whitespace, in live continuations and full replay after restart. Omit accepted trailers only from human-facing prose. One-shot harness actions must leave model-visible history intact, and replaying the original text must neither authorize nor repeat an action.

Retain the trust boundary and the exact anchor check. A genuine context change, incompatible provider projection, or compaction can change the represented prefix. Send the appropriate full or replacement context rather than claiming a chain the provider does not hold. See [SPEC-compaction-and-context-recovery](SPEC-compaction-and-context-recovery.md) and [SPEC-tau-provider-codex-streaming-replay](../crates/tau-provider-codex/specs/SPEC-tau-provider-codex-streaming-replay.md).
