# tau-template

`dpc-tau-template` provides the strict, unescaped Handlebars renderer used by Tau
agent identity templates and standalone extensions. Import it as `tau_template`.
It supports Rust 1.91 and does not depend on Tau's protocol, client, or RNG.

`renderer()` enables strict field lookup and disables HTML escaping. You can use
standard Handlebars fields, blocks, and subexpressions. Register an identity
helper before using it.

- `register_random_alphanumeric` preserves Tau's existing syntax: an omitted or
  malformed first length defaults to six, zero is valid, and extra arguments are
  ignored.
- `register_stable_alphanumeric` requires exactly one unsigned length from 1 to
  64 and rejects hash arguments.

Both functions take a callback `Fn(usize, &Context) -> Result<String, RenderError>`.
The context exposes the root render data, including inside nested blocks.
Callbacks return string values, so helpers work in subexpressions as well as
direct output.
`Context`, `Handlebars`, `RenderError`, and `RenderErrorReason` are re-exported.

The caller owns the alphabet, random or stable generation algorithm, identity
domain, collision policy, and final output validation. The stable helper does not
make a random callback deterministic. Tau retains its mixed-case random agent IDs
and collision-length adjustment; an extension can instead derive stable lowercase
addresses without sharing Tau's RNG policy.
