---
name: tau-papercut-triage
description: Use for Tau repository papercut triage and its Clank follow-up workflow.
---

# Triage papercuts in the Tau repository

Follow `tau-self-knowledge-papercut-triage` to investigate reports, record
findings, and archive the reports. Also follow these repository conventions:

- Use a senior researcher for investigation. Respect the concurrent project
  update owner. Load `dpc` and the applicable project instructions; consult the
  papercut and relevant trust-boundary sections of `SECURITY.md`. Load
  `dpc-rustgrep` for structural Rust lookups and `linked-specs` before
  investigating governed behavior through its specs.
- Preserve the sanitized findings and coverage ledger in the project's durable
  ticket or report workflow. Load `clank` and put discrete actionable
  follow-ups on the active work queue, initially blocked pending the user's
  review and approval. State the proposed scope, evidence and confidence,
  priority, and approval gate. If delegated, send entries to the coordinator
  who owns the queue writes instead of duplicating them. Confirm durable
  recording with that owner before archiving.
- Only under explicit user delegation may the coordinator approve an obvious
  Tau bug with an obvious narrow fix. Record the delegation, exact scope, and
  why it qualifies; retain normal engineering review and CI. Uncertain,
  environmental, or meaningful semantic work stays user-gated. Consult the
  relevant persistence and interface gates before proposing semantic changes.
