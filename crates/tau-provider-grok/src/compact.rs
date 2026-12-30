//! One finite xAI opaque compaction attempt, independent of streaming
//! inference.

use std::time::Duration;

use serde::Deserialize;
use serde_json::value::RawValue;
use tau_proto::{ContextItem, OpaqueProviderItem, ProviderTokenUsage, ValidatedCompactionWindow};
use tau_provider::retry_policy::{RetryClass, RetryDecision};
use tau_provider::unknown_diagnostics::UnknownDiagnostics;
use tau_provider_responses::ResponseAccounting;
use tokio::runtime::Builder;
use tokio::time::Instant;

const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const DEADLINE: Duration = Duration::from_secs(300);

/// Exact successful provider replacement and charged token counts.
pub struct Success {
    /// The sole validated, raw-preserving provider item.
    pub output: ContextItem,
    /// Provider-reported input, cached input, and output token counts.
    pub usage: Option<ProviderTokenUsage>,
    /// Provider's compaction response identifier.
    pub response_id: Option<String>,
}

/// One finite native compaction attempt; the caller owns bounded logical
/// retries.
pub enum Outcome {
    /// Validated output ready for the harness transaction.
    Completed(Box<Success>),
    /// The caller canceled before publication.
    Canceled {
        /// Whether this request may have reached the backend.
        dispatched: bool,
        /// Complete envelope evidence independent of discarded output.
        accounting: Box<ResponseAccounting>,
    },
    /// A redacted failure; `dispatched` records whether paid work may have
    /// begun.
    Failed {
        /// Whether this request may have reached the backend.
        dispatched: bool,
        /// Complete envelope evidence independent of rejected output.
        accounting: Box<ResponseAccounting>,
    },
    /// Proven transient failure before any complete semantic item was accepted.
    Retryable {
        /// Shared scheduler classification without remote error prose.
        decision: RetryDecision,
        /// Whether this request may have reached the backend.
        dispatched: bool,
    },
}

/// Private failure attribution for a single finite attempt.
enum Failure {
    /// Proven request/body transport or absolute deadline failure.
    Transient(RetryDecision),
    /// Complete response with no acceptable replacement.
    Rejected(Box<ResponseAccounting>),
    /// Configuration, known status rejection, or resource bound.
    Terminal,
}

/// Submit once with no implicit HTTP retry and a bounded, cancelable response.
///
/// Ambiguous failures never fall back to another paid summary request.
pub fn run(
    body: &RawValue,
    base_url: &str,
    bearer: &str,
    network: &tau_provider::OutboundNetworkPolicy,
    is_canceled: &mut impl FnMut() -> bool,
    diagnostics: &tau_provider_responses::CompactDiagnostics<'_>,
) -> Outcome {
    if is_canceled() {
        diagnostics.finish(false, true);
        return Outcome::Canceled {
            dispatched: false,
            accounting: Default::default(),
        };
    }
    let Ok(runtime) = Builder::new_current_thread().enable_all().build() else {
        diagnostics.failed("runtime_failure");
        diagnostics.finish(false, false);
        return Outcome::Failed {
            dispatched: false,
            accounting: Default::default(),
        };
    };
    let mut dispatched = false;
    let mut response_observed = false;
    let url = format!("{}/responses/compact", base_url.trim_end_matches('/'));
    let result = runtime.block_on(async {
        let client = network
            .client_for_without_retries(&url)
            .map_err(|_| Failure::Terminal)?;
        let request = client
            .post(&url)
            .header("content-type", "application/json")
            .bearer_auth(bearer)
            .body(body.get().to_owned());
        diagnostics.request(body);
        dispatched = true;
        diagnostics.dispatch(body);
        let deadline = Instant::now() + DEADLINE;
        let mut response = wait(request.send(), deadline, is_canceled)
            .await?
            .map_err(|error| request_failure(network, &url, &error))?;
        let status = response.status();
        if !status.is_success() {
            let mut bytes = Vec::new();
            while bytes.len() < MAX_ERROR_BODY_BYTES {
                let chunk = wait(response.chunk(), deadline, is_canceled)
                    .await
                    .map_err(|_| Failure::Terminal)?
                    .map_err(|_| Failure::Terminal)?;
                let Some(chunk) = chunk else { break };
                if chunk.len() > MAX_ERROR_BODY_BYTES.saturating_sub(bytes.len()) {
                    break;
                }
                bytes.extend_from_slice(&chunk);
            }
            diagnostics.rejected(status.as_u16(), &bytes);
            response_observed = true;
            return Err(Failure::Terminal);
        }
        let mut bytes = Vec::new();
        loop {
            let chunk = wait(response.chunk(), deadline, is_canceled)
                .await?
                .map_err(|error| request_failure(network, &url, &error))?;
            let Some(chunk) = chunk else { break };
            if chunk.len() > MAX_BODY_BYTES.saturating_sub(bytes.len()) {
                return Err(Failure::Terminal);
            }
            bytes.extend_from_slice(&chunk);
        }
        // Raw receive bytes are not accepted semantic output. Only this
        // complete, bounded response parse can accept the one opaque item.
        // No fallible protocol work follows accepted output; cancellation below
        // may discard it but can never turn it into another paid dispatch.
        let parsed = parse(&bytes).map_err(Failure::Rejected);
        diagnostics.response(status.as_u16(), &bytes, parsed.is_ok());
        response_observed = true;
        parsed
    });
    let outcome = classify(result, is_canceled(), dispatched);
    if matches!(outcome, Outcome::Failed { .. } | Outcome::Retryable { .. }) && !response_observed {
        diagnostics.failed("transport_or_timeout");
    }
    diagnostics.finish(
        matches!(outcome, Outcome::Completed(_)),
        matches!(outcome, Outcome::Canceled { .. }),
    );
    outcome
}

/// Give cancellation precedence over completed or ambiguous provider work.
fn classify(result: Result<Success, Failure>, canceled: bool, dispatched: bool) -> Outcome {
    if canceled {
        let accounting = match result {
            Ok(success) => Box::new(ResponseAccounting {
                usage: success.usage,
                provider_response_id: success.response_id,
            }),
            Err(Failure::Rejected(accounting)) => accounting,
            Err(Failure::Terminal | Failure::Transient(_)) => Default::default(),
        };
        return Outcome::Canceled {
            dispatched,
            accounting,
        };
    }
    match result {
        Ok(success) => Outcome::Completed(Box::new(success)),
        Err(Failure::Terminal) => Outcome::Failed {
            dispatched,
            accounting: Default::default(),
        },
        Err(Failure::Rejected(accounting)) => Outcome::Failed {
            dispatched,
            accounting,
        },
        Err(Failure::Transient(decision)) => Outcome::Retryable {
            decision,
            dispatched,
        },
    }
}

/// Preserve positive transport evidence, not request-builder or decoding
/// errors.
fn request_failure(
    network: &tau_provider::OutboundNetworkPolicy,
    target: &str,
    error: &reqwest::Error,
) -> Failure {
    if error.is_builder() || error.is_decode() {
        return Failure::Terminal;
    }
    let error = network.reqwest_error(target, tau_provider::OutboundPhase::Request, error);
    match error.kind() {
        tau_provider::OutboundErrorKind::Transport | tau_provider::OutboundErrorKind::Deadline => {
            Failure::Transient(RetryDecision::new(RetryClass::Transport))
        }
        _ => Failure::Terminal,
    }
}

/// Poll the caller's cancellation authority while bounding all HTTP phases.
async fn wait<T>(
    future: impl std::future::Future<Output = T>,
    deadline: Instant,
    is_canceled: &mut impl FnMut() -> bool,
) -> Result<T, Failure> {
    tokio::pin!(future);
    loop {
        tokio::select! {
            result = &mut future => return Ok(result),
            () = tokio::time::sleep_until(deadline) =>
                return Err(Failure::Transient(RetryDecision::new(RetryClass::Transport))),
            () = tokio::time::sleep(Duration::from_millis(250)) => {
                if is_canceled() { return Err(Failure::Terminal); }
            }
        }
    }
}

/// Trust accounting only on a complete, identified compact envelope. Its
/// output may still be unsuitable for installation.
fn parse(bytes: &[u8]) -> Result<Success, Box<ResponseAccounting>> {
    #[derive(Deserialize)]
    /// The documented xAI finite compact envelope.
    struct Response {
        /// Endpoint response family.
        object: String,
        /// Identity echoed by the sole output item.
        id: String,
        /// Raw provider items, preserving exact replay syntax.
        output: Option<Box<RawValue>>,
        /// Optional provider-reported charged tokens.
        usage: Option<serde_json::Value>,
        /// Additive envelope metadata, ignored without interpreting its values.
        #[serde(flatten)]
        extra: serde_json::Map<String, serde_json::Value>,
    }
    let response: Response =
        serde_json::from_slice(bytes).map_err(|_| Box::<ResponseAccounting>::default())?;
    if response.object != "response.compaction" || response.id.is_empty() {
        return Err(Default::default());
    }
    let mut unknown = UnknownDiagnostics::default();
    for key in response.extra.keys() {
        unknown.observe("grok.compact_field", Some(key));
    }
    let usage = response.usage.and_then(|usage| {
        let input = usage["input_tokens"].as_u64()?;
        let output = usage["output_tokens"].as_u64()?;
        Some(ProviderTokenUsage {
            model: None,
            prompt_sent_tokens: input,
            // Missing optional cache evidence defaults to zero. A malformed
            // reported count must not become a known zero.
            prompt_cached_tokens: match &usage["input_tokens_details"] {
                serde_json::Value::Null => 0,
                serde_json::Value::Object(details) => match details.get("cached_tokens") {
                    None | Some(serde_json::Value::Null) => 0,
                    Some(count) => count.as_u64()?,
                },
                _ => return None,
            },
            prompt_cache_read_ceiling_tokens: None,
            cache: None,
            response_received_tokens: output,
        })
    });
    match select_output(response.output.as_deref(), &response.id, &mut unknown) {
        Ok(output) => Ok(Success {
            output,
            usage,
            response_id: Some(response.id),
        }),
        Err(()) => Err(Box::new(ResponseAccounting {
            usage,
            provider_response_id: Some(response.id),
        })),
    }
}

/// Select one complete xAI compact item, ignoring unknown auxiliary elements.
fn select_output(
    output: Option<&RawValue>,
    id: &str,
    unknown: &mut UnknownDiagnostics,
) -> Result<ContextItem, ()> {
    let items: Vec<&RawValue> = serde_json::from_str(output.ok_or(())?.get()).map_err(|_| ())?;
    let mut selected = None;
    for raw in items {
        let item: serde_json::Value = serde_json::from_str(raw.get()).map_err(|_| ())?;
        unknown.fields(
            "grok.compact_item_field",
            &item,
            &["type", "id", "encrypted_content"],
        );
        match item["type"].as_str() {
            Some("compaction") if selected.is_none() => selected = Some(raw),
            Some(
                "compaction" | "message" | "reasoning" | "function_call" | "custom_tool_call"
                | "web_search_call",
            ) => return Err(()),
            kind => unknown.observe("grok.compact_item", kind),
        }
    }
    let raw = selected.ok_or(())?;
    let fields: serde_json::Value = serde_json::from_str(raw.get()).map_err(|_| ())?;
    if fields["type"] != "compaction"
        || fields["id"].as_str() != Some(id)
        || fields["encrypted_content"]
            .as_str()
            .is_none_or(str::is_empty)
    {
        return Err(());
    }
    let item =
        ContextItem::Compaction(OpaqueProviderItem::from_raw_json(raw.get()).map_err(|_| ())?);
    let mut output = ValidatedCompactionWindow::new(vec![item])
        .map_err(|_| ())?
        .into_items();
    output.pop().ok_or(())
}

#[cfg(test)]
pub(crate) mod tests;
