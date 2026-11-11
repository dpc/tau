//! Shared strict, unescaped templates with caller-owned identity generation.
//!
//! Helpers parse lengths and return string values, including in subexpressions.
//! Callers own alphabets, randomness, stable derivation, and output validation.

mod alphanumeric_helper;

use alphanumeric_helper::AlphanumericHelper;
pub use handlebars::{Context, Handlebars, RenderError, RenderErrorReason};

/// Creates a strict renderer with HTML escaping disabled and no identity
/// helpers.
pub fn renderer<'a>() -> Handlebars<'a> {
    let mut renderer = Handlebars::new();
    renderer.set_strict_mode(true);
    renderer.register_escape_fn(handlebars::no_escape);
    renderer
}

/// Registers `random_alphanumeric` with Tau's existing permissive length
/// syntax.
///
/// An absent or non-unsigned/platform-unrepresentable first argument means six.
/// Zero is accepted; extra positional and hash arguments are ignored. The
/// caller supplies random generation and any collision-attempt length
/// adjustment.
pub fn register_random_alphanumeric<'a>(
    renderer: &mut Handlebars<'a>,
    generator: impl Fn(usize, &Context) -> Result<String, RenderError> + Send + Sync + 'a,
) {
    renderer.register_helper(
        "random_alphanumeric",
        Box::new(AlphanumericHelper {
            generator,
            strict_length: false,
        }),
    );
}

/// Registers `stable_alphanumeric`, requiring one unsigned length from 1 to 64.
///
/// Extra positional or hash arguments are rejected. The caller must provide
/// stable derivation from its own identity domain; this crate adds no
/// randomness and does not prescribe an alphabet or validate the generated
/// string.
pub fn register_stable_alphanumeric<'a>(
    renderer: &mut Handlebars<'a>,
    generator: impl Fn(usize, &Context) -> Result<String, RenderError> + Send + Sync + 'a,
) {
    renderer.register_helper(
        "stable_alphanumeric",
        Box::new(AlphanumericHelper {
            generator,
            strict_length: true,
        }),
    );
}
