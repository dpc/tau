//! Materialize immutable history only while laying out its rows.

use std::borrow::Cow;
use std::sync::Arc;

use crate::StyledBlock;

/// Stored presentation of one terminal block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputBlock(Content);

#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::large_enum_variant,
    reason = "keep ordinary blocks inline as before instead of allocating for every live update"
)]
enum Content {
    Styled(StyledBlock),
    Deferred(Projection),
}

/// Immutable projection shared across snapshot clones.
#[derive(Clone)]
struct Projection(Arc<dyn Fn() -> StyledBlock + Send + Sync>);

impl PartialEq for Projection {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Projection {}

impl std::fmt::Debug for Projection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Projection")
    }
}

impl<T: Into<StyledBlock>> From<T> for OutputBlock {
    fn from(value: T) -> Self {
        Self(Content::Styled(value.into()))
    }
}

impl OutputBlock {
    /// Defer a non-empty block until layout. The projection runs synchronously
    /// under the terminal state lock and must be pure, including across resize.
    pub fn deferred(render: impl Fn() -> StyledBlock + Send + Sync + 'static) -> Self {
        Self(Content::Deferred(Projection(Arc::new(render))))
    }

    pub(super) fn materialize(&self) -> Cow<'_, StyledBlock> {
        match &self.0 {
            Content::Styled(block) => Cow::Borrowed(block),
            Content::Deferred(render) => Cow::Owned((render.0)()),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        matches!(&self.0, Content::Styled(block) if block.is_empty())
    }
}
