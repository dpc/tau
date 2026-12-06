//! Recognized Responses hosted-search replay. The call contains its requested
//! action, not the pages the provider fetched or the cost of executing it.

use serde::{Deserialize, Serialize};
use tau_proto::OpaqueProviderItem;

/// A completed hosted call retained for Responses replay. Ignore its
/// transport identity and status when estimating model-visible arguments.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ReplayItem {
    WebSearchCall {
        #[serde(rename = "id")]
        _id: String,
        #[serde(rename = "status")]
        _status: String,
        action: Action,
    },
}

/// Count the structured action as arguments, just as for ordinary tool calls.
/// Reject extensions until their contribution to replay is understood.
#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Search {
        #[serde(skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        queries: Option<Vec<String>>,
    },
    OpenPage {
        url: String,
    },
    FindInPage {
        url: String,
        pattern: String,
    },
}

/// Estimate the name and structured arguments of a recognized hosted call.
pub(super) fn call_bytes(item: &OpaqueProviderItem) -> Option<u64> {
    let ReplayItem::WebSearchCall { action, .. } = item.value().deserialized().ok()?;
    super::json_bytes(&action)?.checked_add("web_search".len() as u64)
}
