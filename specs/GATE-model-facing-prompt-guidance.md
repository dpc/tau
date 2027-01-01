# GATE-model-facing-prompt-guidance: Rationale and scope of prompt instructions

## Gate

When adding or changing model-facing prompt instructions, document their rationale in a non-rendered comment alongside the source. Explain the behavior, failure mode, or invariant being addressed. Cite evidence where available and distinguish hypotheses from established findings. One comment may cover a coherent group of instructions.

Keep initial prompts focused on behavior agents need before acting. Prefer tool descriptions, runtime feedback, or discoverable documentation for conditional details. Avoid teaching standard programming knowledge unless it addresses an observed failure.

## Justification

Maintainers revising an instruction need to know what behavior to preserve,
what problem they observed, and what still needs testing. A comment alongside
the source keeps that context with the instruction and out of the text the
model reads.

Agents need some guidance before their first action. Conditional details can
wait until the situation calls for them, so agents on unrelated tasks need
not read them. Guidance at the point of use lets agents do routine work
without extra lookups or having to infer which instructions apply.
