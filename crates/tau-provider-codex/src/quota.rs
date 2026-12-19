//! ChatGPT account-quota acquisition and rolling transport normalization.
//!
//! Provider-controlled prose, credits, spend controls, and per-response token
//! usage are intentionally excluded from these records.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Deserialize;
use tau_proto::{
    ProviderQuotaLimitId, ProviderQuotaWindowId, QuotaWindowSeconds, SignedSeconds, UnixSeconds,
};
use tokio::runtime as path_tokio_runtime;

/// Maximum accepted `/wham/usage` response body.
pub const MAX_USAGE_BODY_BYTES: u64 = 256 * 1024;
/// Timeout for the best-effort account-usage request.
pub const USAGE_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// One provider-normalized quota-window observation from either a full
/// `/wham/usage` snapshot or an in-band WebSocket event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuotaWindowObservation {
    /// Stable normalized pool id.
    pub limit_id: ProviderQuotaLimitId,
    /// Stable `primary` or `secondary` window id.
    pub window_id: ProviderQuotaWindowId,
    /// Observed usage in basis points.
    pub used_basis_points: u16,
    /// Server-declared window duration, when present in this observation.
    pub window_seconds: Option<QuotaWindowSeconds>,
    /// Server-declared absolute reset, when present.
    pub reset_at_unix_seconds: Option<UnixSeconds>,
    /// Server-declared remaining seconds, available from full snapshots.
    pub remaining_seconds: Option<SignedSeconds>,
}

/// One supported rolling quota observation from an in-band WebSocket event.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RollingQuotaObservation {
    /// Complete list of pool/window fragments present in this observation.
    pub windows: Vec<QuotaWindowObservation>,
    /// Exact active pool proving applicability to the requested model.
    pub active_limit_id: Option<ProviderQuotaLimitId>,
    /// Evidence establishing the exact model binding, paired with the active
    /// id.
    pub binding_provenance: Option<tau_proto::ProviderQuotaBindingProvenance>,
}

/// Full account snapshot returned by `/wham/usage`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FullQuotaSnapshot {
    /// All valid normalized pool/window records in the bounded response.
    pub windows: Vec<QuotaWindowObservation>,
}

/// Sanitized error returned by account-quota acquisition.
#[derive(Debug)]
pub enum UsageFetchError {
    /// The keyless forwarded route has no account API.
    Unsupported,
    /// Request construction or transport failed.
    Transport(tau_provider::OutboundError),
    /// The local async runtime could not start.
    Runtime,
    /// Upstream returned a non-success status.
    Status(u16),
    /// Response exceeded the quota-specific body cap.
    BodyTooLarge,
    /// Top-level response JSON was malformed.
    InvalidJson,
}

impl std::fmt::Display for UsageFetchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => formatter.write_str("profile does not expose account quota"),
            Self::Transport(error) => error.fmt(formatter),
            Self::Runtime => formatter.write_str("ChatGPT quota runtime failed"),
            Self::Status(status) => {
                write!(formatter, "ChatGPT quota request returned HTTP {status}")
            }
            Self::BodyTooLarge => formatter.write_str("ChatGPT quota response exceeded size limit"),
            Self::InvalidJson => formatter.write_str("ChatGPT quota response was invalid JSON"),
        }
    }
}

impl std::error::Error for UsageFetchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            _ => None,
        }
    }
}

/// Fetches and normalizes the authenticated ChatGPT account-usage snapshot.
///
/// Redirects are disabled so bearer and account headers cannot cross origins.
///
/// # Errors
///
/// Returns a bounded redacted error when runtime setup, routing, request I/O,
/// response bounds, status validation, or payload normalization fails.
pub fn fetch_usage(
    base_url: &str,
    access_token: &str,
    account_id: Option<&str>,
    network: &tau_provider::OutboundNetworkPolicy,
) -> Result<FullQuotaSnapshot, UsageFetchError> {
    let url = format!("{}/wham/usage", base_url.trim_end_matches('/'));
    let runtime = path_tokio_runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| UsageFetchError::Runtime)?;
    let mut response = runtime.block_on(async {
        let client = network
            .client_for(&url)
            .map_err(UsageFetchError::Transport)?;
        let mut request = client
            .get(&url)
            .timeout(USAGE_REQUEST_TIMEOUT)
            .header("Accept", "application/json")
            .header("Authorization", format!("Bearer {access_token}"));
        if let Some(account_id) = account_id.filter(|value| !value.trim().is_empty()) {
            request = request.header("chatgpt-account-id", account_id);
        }
        request.send().await.map_err(|error| {
            UsageFetchError::Transport(network.reqwest_error(
                &url,
                tau_provider::OutboundPhase::Request,
                &error,
            ))
        })
    })?;
    if !response.status().is_success() {
        if let Some(error) = network.proxy_response_error(&url, response.status().as_u16()) {
            return Err(UsageFetchError::Transport(error));
        }
        return Err(UsageFetchError::Status(response.status().as_u16()));
    }
    let body = runtime.block_on(async {
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            UsageFetchError::Transport(network.reqwest_error(
                &url,
                tau_provider::OutboundPhase::Body,
                &error,
            ))
        })? {
            if bytes.len().saturating_add(chunk.len()) > MAX_USAGE_BODY_BYTES as usize {
                return Err(UsageFetchError::BodyTooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        String::from_utf8(bytes).map_err(|_| UsageFetchError::InvalidJson)
    })?;
    parse_full_usage_json(&body)
}

#[derive(Deserialize)]
struct RawAdditionalRateLimit {
    metered_feature: String,
    #[serde(default)]
    rate_limit: Option<RawRateLimit>,
}

#[derive(Deserialize)]
struct RawRateLimit {
    #[serde(default)]
    primary_window: Option<RawWindow>,
    #[serde(default)]
    secondary_window: Option<RawWindow>,
}

#[derive(Deserialize)]
struct RawWindow {
    used_percent: f64,
    #[serde(default)]
    limit_window_seconds: Option<i64>,
    #[serde(default)]
    reset_after_seconds: Option<i64>,
    #[serde(default)]
    reset_at: Option<i64>,
}

/// Parses a full account snapshot while rejecting malformed pools
/// independently.
pub fn parse_full_usage_json(body: &str) -> Result<FullQuotaSnapshot, UsageFetchError> {
    let payload: serde_json::Value =
        serde_json::from_str(body).map_err(|_| UsageFetchError::InvalidJson)?;
    let payload = payload.as_object().ok_or(UsageFetchError::InvalidJson)?;
    let mut pools = Vec::new();
    if let Some(rate_limit) = payload
        .get("rate_limit")
        .cloned()
        .and_then(|value| serde_json::from_value::<RawRateLimit>(value).ok())
    {
        pools.push(("codex".to_owned(), rate_limit));
    }
    pools.extend(
        payload
            .get("additional_rate_limits")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|additional| {
                serde_json::from_value::<RawAdditionalRateLimit>(additional.clone()).ok()
            })
            .filter_map(|additional| {
                additional
                    .rate_limit
                    .map(|rate_limit| (additional.metered_feature, rate_limit))
            }),
    );
    let mut normalized = BTreeMap::<ProviderQuotaLimitId, Vec<QuotaWindowObservation>>::new();
    let mut collisions = BTreeSet::new();
    for (raw_id, rate_limit) in pools {
        let Some(limit_id) = normalize_limit_id(&raw_id) else {
            continue;
        };
        if normalized.contains_key(&limit_id) {
            collisions.insert(limit_id);
            continue;
        }
        let mut windows = Vec::new();
        if let Some(window) = rate_limit
            .primary_window
            .and_then(|window| normalize_window(&limit_id, "primary", window, true))
        {
            windows.push(window);
        }
        if let Some(window) = rate_limit
            .secondary_window
            .and_then(|window| normalize_window(&limit_id, "secondary", window, true))
        {
            windows.push(window);
        }
        normalized.insert(limit_id, windows);
    }
    for collision in collisions {
        normalized.remove(&collision);
    }
    let windows = normalized.into_values().flatten().collect::<Vec<_>>();
    if windows.len() > tau_proto::MAX_PROVIDER_QUOTA_WINDOWS {
        return Err(UsageFetchError::InvalidJson);
    }
    Ok(FullQuotaSnapshot { windows })
}

#[derive(Deserialize)]
struct WsQuotaEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    rate_limits: Option<WsRateLimits>,
    #[serde(default)]
    metered_limit_name: Option<String>,
    #[serde(default)]
    limit_name: Option<String>,
}

#[derive(Deserialize)]
struct WsRateLimits {
    #[serde(default)]
    primary: Option<WsWindow>,
    #[serde(default)]
    secondary: Option<WsWindow>,
}

#[derive(Deserialize)]
struct WsWindow {
    used_percent: f64,
    #[serde(default)]
    window_minutes: Option<i64>,
    #[serde(default)]
    reset_at: Option<i64>,
}

/// Parses one `codex.rate_limits` WebSocket event.
///
/// JSON `null` is treated as field absence, matching the official optional
/// string contract. A non-null explicit string must normalize successfully:
/// empty, whitespace-only, or otherwise invalid values reject the observation
/// and cannot fall through to a lower-precedence or default pool.
#[cfg(any(test, feature = "test-support"))]
pub fn parse_ws_event(body: &str) -> Option<RollingQuotaObservation> {
    let event: serde_json::Value = serde_json::from_str(body).ok()?;
    parse_ws_event_value(&event)
}

/// Parses one already-decoded `codex.rate_limits` WebSocket event.
pub(crate) fn parse_ws_event_value(value: &serde_json::Value) -> Option<RollingQuotaObservation> {
    let event: WsQuotaEvent = serde_json::from_value(value.clone()).ok()?;
    if event.kind != "codex.rate_limits" {
        return None;
    }
    let metered_limit_id = match event.metered_limit_name.as_deref() {
        Some(raw) => Some(normalize_limit_id(raw)?),
        None => None,
    };
    let legacy_limit_id = match event.limit_name.as_deref() {
        Some(raw) => Some(normalize_limit_id(raw)?),
        None => None,
    };
    // The official Codex contract assigns otherwise-valid nameless
    // `codex.rate_limits` events to the canonical default pool. This is an
    // in-band turn observation, not an inference from account pool presence.
    // Any malformed *present* id still rejects the observation rather than
    // silently changing its meaning to the default pool.
    let limit_id = metered_limit_id
        .or(legacy_limit_id)
        .or_else(|| normalize_limit_id("codex"))?;
    let mut windows = Vec::new();
    if let Some(rate_limits) = event.rate_limits {
        for (window_id, window) in [
            ("primary", rate_limits.primary),
            ("secondary", rate_limits.secondary),
        ] {
            let Some(window) = window else {
                continue;
            };
            let limit_window_seconds = match window.window_minutes {
                Some(minutes) => {
                    let Some(seconds) = minutes.checked_mul(60) else {
                        continue;
                    };
                    Some(seconds)
                }
                None => None,
            };
            let raw = RawWindow {
                used_percent: window.used_percent,
                limit_window_seconds,
                reset_after_seconds: None,
                reset_at: window.reset_at,
            };
            if let Some(window) = normalize_window(&limit_id, window_id, raw, false) {
                windows.push(window);
            }
        }
    }
    Some(RollingQuotaObservation {
        windows,
        active_limit_id: Some(limit_id),
        binding_provenance: Some(tau_proto::ProviderQuotaBindingProvenance::TurnEvent),
    })
}

fn normalize_window(
    limit_id: &ProviderQuotaLimitId,
    window_id: &str,
    raw: RawWindow,
    require_duration: bool,
) -> Option<QuotaWindowObservation> {
    if !raw.used_percent.is_finite() || !(-0.5..=100.5).contains(&raw.used_percent) {
        return None;
    }
    let window_seconds = match raw.limit_window_seconds {
        Some(seconds) if 0 < seconds => Some(QuotaWindowSeconds::new(u64::try_from(seconds).ok()?)),
        Some(_) => return None,
        None if require_duration => return None,
        None => None,
    };
    let reset_at_unix_seconds = match raw.reset_at {
        Some(value) if 0 < value => Some(UnixSeconds::new(u64::try_from(value).ok()?)),
        Some(_) => return None,
        None => None,
    };
    let used_basis_points = (raw.used_percent.clamp(0.0, 100.0) * 100.0).round() as u16;
    Some(QuotaWindowObservation {
        limit_id: limit_id.clone(),
        window_id: ProviderQuotaWindowId::parse(window_id.to_owned()).ok()?,
        used_basis_points,
        window_seconds,
        reset_at_unix_seconds,
        remaining_seconds: raw.reset_after_seconds.map(SignedSeconds::new),
    })
}

fn normalize_limit_id(raw: &str) -> Option<ProviderQuotaLimitId> {
    let mut value = String::with_capacity(raw.len());
    for byte in raw.trim().bytes() {
        let byte = byte.to_ascii_lowercase();
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.') {
            value.push(if byte == b'-' { '_' } else { char::from(byte) });
        } else {
            return None;
        }
    }
    ProviderQuotaLimitId::parse(value).ok()
}

#[cfg(test)]
#[path = "quota/tests.rs"]
mod tests;
