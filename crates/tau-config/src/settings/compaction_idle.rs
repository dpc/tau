//! Positive monotonic delay for an idle compaction policy.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::RetentionDuration;

/// A positive, schedulable whole-second delay after an outer turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct CompactionIdle(Duration);

impl CompactionIdle {
    /// Return the delay to add to the finish instant.
    #[must_use]
    pub fn duration(self) -> Duration {
        self.0
    }
}

impl TryFrom<String> for CompactionIdle {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let invalid = || {
            format!(
                "invalid compaction idle delay `{value}`: expected a positive duration such as `5 minutes` or `5m`"
            )
        };
        let short = match value.split_whitespace().collect::<Vec<_>>().as_slice() {
            [short] => (*short).to_owned(),
            [amount, unit] => {
                let suffix = match *unit {
                    "second" | "seconds" => 's',
                    "minute" | "minutes" => 'm',
                    "hour" | "hours" => 'h',
                    "day" | "days" => 'd',
                    "week" | "weeks" => 'w',
                    _ => return Err(invalid()),
                };
                format!("{amount}{suffix}")
            }
            _ => return Err(invalid()),
        };
        let delay = short
            .parse::<RetentionDuration>()
            .map_err(|_| invalid())?
            .duration();
        Instant::now().checked_add(delay).ok_or_else(invalid)?;
        Ok(Self(delay))
    }
}

impl From<CompactionIdle> for String {
    fn from(value: CompactionIdle) -> Self {
        format!("{}s", value.duration().as_secs())
    }
}
