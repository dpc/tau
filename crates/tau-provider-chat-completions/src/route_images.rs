//! Select images against a complete Chat body without changing replay order.

use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tau_proto::ImageContent;

use super::{ChatRequest, ImageRequestBudget, LlmError, data_url_len, image_part, image_url_part};

/// Operator-declared bounds for one Chat Completions model route.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImageLimits {
    /// Maximum image occurrences in the entire conversation.
    pub max_images: NonZeroU32,
    /// Maximum serialized JSON body size, including text and tools.
    pub max_request_bytes: NonZeroU32,
    /// Maximum ratio of longer to shorter prepared raster dimension.
    pub max_aspect_ratio: NonZeroU32,
}

/// One typed image position. Never identify a slot by matching transcript text.
struct Slot {
    /// Index into the final wire messages.
    message: usize,
    /// Index into the message's multimodal content.
    part: usize,
    /// Prepared pixels with shared encoded storage.
    image: ImageContent,
}

/// Image slots awaiting the complete request's byte budget.
pub(super) struct RouteImages {
    /// Bounds for the selected route.
    limits: ImageLimits,
    /// Eligible slots in wire order.
    slots: Vec<Slot>,
}

impl RouteImages {
    /// Start collecting image slots for the current route.
    pub(super) fn new(limits: ImageLimits) -> Self {
        Self {
            limits,
            slots: Vec::new(),
        }
    }

    /// Reserve a visible marker in place before sizing the complete request.
    pub(super) fn placeholder(
        &mut self,
        message: usize,
        part: usize,
        image: &ImageContent,
    ) -> Value {
        let short = image.width.min(image.height);
        let long = image.width.max(image.height);
        if long > short.saturating_mul(self.limits.max_aspect_ratio.get()) {
            return json!({"type":"text","text":"[image omitted: aspect ratio exceeds provider limit]"});
        }
        self.slots.push(Slot {
            message,
            part,
            image: image.clone(),
        });
        omission()
    }

    /// Replace markers newest first, skipping images that cannot fit.
    pub(super) fn fill(
        self,
        request: &mut ChatRequest,
        budget: &mut ImageRequestBudget,
    ) -> Result<(), LlmError> {
        // Text-only turns need just the final wire check.
        if self.slots.is_empty() {
            return Ok(());
        }
        let mut remaining =
            (self.limits.max_request_bytes.get() as usize).saturating_sub(json_size(request)?);
        let mut count = self.limits.max_images.get();
        let marker_bytes = json_size(&omission())?;
        let wrapper_bytes = json_size(&image_url_part(String::new()))?;
        for slot in self.slots.into_iter().rev() {
            // The MIME prefix and standard base64 alphabet need no JSON
            // escapes.
            let cost = (wrapper_bytes + data_url_len(&slot.image)).saturating_sub(marker_bytes);
            if remaining < cost || !budget.reserve(&slot.image) {
                continue;
            }
            request.messages[slot.message]["content"][slot.part] = image_part(&slot.image);
            remaining -= cost;
            count -= 1;
            if count == 0 {
                break;
            }
        }
        Ok(())
    }
}

fn omission() -> Value {
    json!({"type":"text","text":"[image omitted: provider request limit]"})
}

/// Count with the transport serializer without allocating a second body.
fn json_size(value: &impl Serialize) -> Result<usize, LlmError> {
    #[derive(Default)]
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Counter::default();
    serde_json::to_writer(&mut count, value).map_err(LlmError::Json)?;
    Ok(count.0)
}
