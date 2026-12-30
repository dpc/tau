//! Token endpoint decoding keeps token material out of Debug and diagnostics.

use serde::Deserialize;

use crate::Error;
use crate::authorization::valid_opaque;

/// One complete token endpoint reply, never a persisted account identity.
#[derive(Deserialize)]
pub(crate) struct TokenResponse {
    /// Bearer token for the public API resource.
    pub(crate) access_token: String,
    /// Rotating renewable-session secret, issued with offline access.
    pub(crate) refresh_token: Option<String>,
    /// Signed identity artifact, required at login and optional on refresh.
    pub(crate) id_token: Option<String>,
    /// Must select bearer authentication.
    token_type: String,
    /// Relative bearer lifetime in seconds.
    pub(crate) expires_in: u64,
    /// Earliest permitted exchange of this generation, in Unix milliseconds.
    #[serde(
        default,
        rename = "earliest_refresh_at",
        deserialize_with = "refresh_time"
    )]
    pub(crate) earliest_refresh_at_ms: Option<u64>,
    /// Granted scope list, not the originally requested permissions.
    pub(crate) scope: String,
}

/// Normalize Unix seconds and offset-qualified timestamps. Round fractions up
/// so millisecond resolution never permits an early exchange.
fn refresh_time<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<u64>, D::Error> {
    use serde::de;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Instant {
        Seconds(u64),
        FractionalSeconds(f64),
        Text(String),
    }

    let Some(value) = Option::<Instant>::deserialize(input)? else {
        return Ok(None);
    };
    let invalid = || de::Error::custom("invalid refresh timestamp");
    let seconds = match value {
        Instant::Seconds(seconds) => seconds,
        Instant::FractionalSeconds(seconds) => {
            let millis = (seconds * 1000.0).ceil();
            if seconds < 0.0 || !millis.is_finite() || millis >= u64::MAX as f64 {
                return Err(invalid());
            }
            return Ok(Some(millis as u64));
        }
        Instant::Text(text) => match text.parse::<u64>() {
            Ok(seconds) => seconds,
            Err(_) => {
                let time = text.parse::<jiff::Timestamp>().map_err(|_| invalid())?;
                let nanos = u128::try_from(time.as_nanosecond()).map_err(|_| invalid())?;
                return Ok(Some(nanos.div_ceil(1_000_000) as u64));
            }
        },
    };
    seconds.checked_mul(1000).map(Some).ok_or_else(invalid)
}

impl TokenResponse {
    /// Require sane token bounds; a valid identity grant need not include
    /// offline access or a renewable session.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let tokens: Self = serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
        if !tokens.token_type.eq_ignore_ascii_case("bearer")
            || !valid_opaque(&tokens.access_token)
            || tokens
                .refresh_token
                .as_deref()
                .is_some_and(|token| !valid_opaque(token))
            || (tokens
                .scope
                .split_ascii_whitespace()
                .any(|scope| scope == "offline_access")
                && tokens.refresh_token.is_none())
            || tokens.expires_in == 0
            || tokens.expires_in > 86400
            || tokens.scope.len() > 8192
        {
            return Err(Error::InvalidResponse);
        }
        Ok(tokens)
    }
}
