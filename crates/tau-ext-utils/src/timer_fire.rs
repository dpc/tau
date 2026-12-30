//! Correlate timer prompts without relying on prompt delivery order or time.

use super::*;

/// Length-frame variable fields so concatenations cannot alias one another.
fn digest(domain: &str, fields: &[&[u8]]) -> blake3::Hash {
    let mut hash = blake3::Hasher::new_derive_key(domain);
    for field in fields {
        hash.update(&(field.len() as u64).to_le_bytes());
        hash.update(field);
    }
    hash.finalize()
}

pub(super) fn tool_generation(call: &ToolCallId) -> blake3::Hash {
    digest("tau-ext-utils:timer-tool:v1", &[call.as_str().as_bytes()])
}

pub(super) fn preset_generation(
    applied: &tau_proto::timer_preset::AgentTimerPresetsApplied,
    id: &str,
) -> blake3::Hash {
    let previous = applied.previous_end.map(|end| end.get().to_le_bytes());
    digest(
        "tau-ext-utils:timer-preset:v1",
        &[
            &applied.started_at.get().to_le_bytes(),
            previous.as_ref().map_or(&[], |bytes| bytes.as_slice()),
            id.as_bytes(),
        ],
    )
}

/// Correlation, not a secret: configured extensions can observe tool starts.
fn token(timer: &TimerEntry, publisher: &tau_proto::ExtensionName) -> String {
    digest(
        "tau-ext-utils:timer-fire:v1",
        &[timer.generation.as_bytes(), publisher.as_str().as_bytes()],
    )
    .to_hex()[..32]
        .to_owned()
}

impl TimerRuntime {
    pub(super) fn configure_timer_publisher(
        &mut self,
        name: tau_proto::ExtensionName,
        version: Option<tau_proto::ProtocolVersion>,
    ) {
        self.instance_name = Some(name);
        self.timer_fired_supported =
            version.is_some_and(|v| v.major == tau_proto::PROTOCOL_VERSION.major);
    }

    pub(super) fn owns_presets(&self) -> bool {
        self.instance_name
            .as_ref()
            .is_some_and(|name| name.as_str() == "std-utils")
    }

    pub(super) fn fire_ctx_id(&self, timer: &TimerEntry) -> String {
        let mut id = format!("timer:{}:{}", timer.timer_id, timer.fired_count);
        if let Some(name) = self
            .instance_name
            .as_ref()
            .filter(|_| self.timer_fired_supported)
        {
            id.push('.');
            id.push_str(&token(timer, name));
            let progress = match timer.recurrence {
                TimerRecurrence::OneShot { .. } => None,
                TimerRecurrence::Interval { next_fire_at, .. } => Some(next_fire_at),
                TimerRecurrence::WallClock { progress_floor, .. } => Some(progress_floor),
            };
            if let Some(progress) = progress {
                let _ = write!(id, ".{}", progress.get());
            }
        }
        id
    }
}

/// Parsed prompt correlation, pending validation against the active schedule.
pub(super) struct Fire<'a> {
    /// Agent-local timer identity.
    pub key: TimerKey,
    /// Number of emitted reminders, not elapsed intervals.
    pub count: u64,
    /// Post-fire interval deadline or wall-clock collection time, if supplied.
    pub progress: Option<UnixMicros>,
    /// Generation tag and authenticated publisher, absent on numeric wakes.
    tag: Option<(&'a str, &'a tau_proto::ExtensionName, bool)>,
}

impl Fire<'_> {
    pub(super) fn matches(&self, timer: &TimerEntry, timer_fired_supported: bool) -> bool {
        let Some((reported, publisher, timer_fired)) = self.tag else {
            return true;
        };
        // Verify the publisher at firing time, not the restoring instance.
        (!timer_fired_supported || timer_fired)
            && match timer.recurrence {
                TimerRecurrence::OneShot { .. } => self.progress.is_none(),
                TimerRecurrence::Interval { .. } => self.progress.is_some(),
                TimerRecurrence::WallClock { .. } => true,
            }
            && reported == token(timer, publisher)
    }
}

fn decimal(text: &str) -> Option<u64> {
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

pub(super) fn parse(prompt: &AgentPromptSubmitted) -> Option<Fire<'_>> {
    let (id, suffix) = prompt
        .ctx_id
        .as_deref()?
        .strip_prefix("timer:")?
        .split_once(':')?;
    let mut parts = suffix.split('.');
    let count = decimal(parts.next()?)?;
    let tag = match (parts.next(), &prompt.submission_source) {
        // Numeric wakes have no generation proof or required timer flag.
        (
            None,
            PromptSubmissionSource::Extension { .. } | PromptSubmissionSource::HarnessInternal,
        ) => None,
        (Some(tag), PromptSubmissionSource::Extension { name, timer_fired }) => {
            Some((tag, name, *timer_fired))
        }
        _ => return None,
    };
    let progress = match parts.next() {
        Some(value) => Some(UnixMicros::new(decimal(value)?)),
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(Fire {
        key: TimerKey {
            agent_id: prompt.agent_id.clone(),
            timer_id: id.to_owned(),
        },
        count,
        progress,
        tag,
    })
}
