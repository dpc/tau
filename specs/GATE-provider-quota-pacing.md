# GATE-provider-quota-pacing: Require evidence for quota pacing

## Gate

Tau may present a colored provider-quota pacing claim only from fresh, explicit
evidence that binds the selected model to every applicable quota pool. Missing,
stale, contradictory, or timing-untrusted evidence must not produce colored pacing.
The information-only widget may retain a previously validated usage fill for up
to twelve hours from its oldest supporting usage or applicability observation,
using neutral coloring instead of claiming fresh pacing. Retention is display-only
and provides no provider current-state or enforcement authority. It must not carry
the fill across provider, model, or account identity changes, or renew its age
without real observations.

## Justification

The user prefers recent last-known usage over `?`, but neutral output over
confident but false quota guidance.
