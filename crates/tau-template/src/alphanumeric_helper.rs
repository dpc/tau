use handlebars::{
    Context, Handlebars, Helper, HelperDef, RenderContext, RenderError, RenderErrorReason,
    ScopedJson,
};

/// Adapts caller-owned generation to a string-valued Handlebars helper.
pub(crate) struct AlphanumericHelper<F> {
    /// Generates a value using the requested length and root render context.
    pub(crate) generator: F,
    /// Selects bounded stable syntax instead of legacy permissive random
    /// syntax.
    pub(crate) strict_length: bool,
}

impl<F> HelperDef for AlphanumericHelper<F>
where
    F: Fn(usize, &Context) -> Result<String, RenderError> + Send + Sync,
{
    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        helper: &Helper<'rc>,
        _: &'reg Handlebars<'reg>,
        context: &'rc Context,
        _: &mut RenderContext<'reg, 'rc>,
    ) -> Result<ScopedJson<'rc>, RenderError> {
        let length = helper
            .param(0)
            .and_then(|param| param.value().as_u64())
            .and_then(|value| usize::try_from(value).ok());
        let length = if self.strict_length {
            length
                .filter(|length| (1..=64).contains(length))
                .filter(|_| helper.params().len() == 1 && helper.hash().is_empty())
                .ok_or_else(|| {
                    RenderErrorReason::Other(
                        "stable_alphanumeric requires exactly one unsigned length from 1 to 64"
                            .to_owned(),
                    )
                })?
        } else {
            length.unwrap_or(6)
        };
        Ok(ScopedJson::Derived(serde_json::Value::String((self
            .generator)(
            length, context,
        )?)))
    }
}
