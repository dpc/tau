//! Fold configured and model-scheduled timers into the same active map.

use tau_proto::timer_preset::{AgentTimerPresetsApplied, TimerPreset};

use super::*;

impl TimerRuntime {
    /// Resolve the replay handoff before running waiting tool calls. Their
    /// successful terminal records then follow installation, just as on replay.
    pub(super) fn finish_timer_install(
        &mut self,
        agent: &AgentId,
        handle: ClientHandle,
    ) -> ClientResult<()> {
        self.awaiting_presets = None;
        self.replay_complete_agents.insert(agent.clone());
        for (invoke, started_at) in std::mem::take(&mut self.held_timer_calls) {
            report_timer_tool(self, handle.clone(), &invoke, started_at)?;
        }
        self.sync_timer_indicators_for(HashSet::from([agent.clone()]))?;
        self.fire_due_now()
    }

    /// Fold a preset installation in journal order. Later cancellations,
    /// schedules, and prompt progress retain their ordinary replay semantics.
    pub(super) fn apply_presets(&mut self, applied: &AgentTimerPresetsApplied) {
        for (id, preset) in &applied.timers {
            let key = TimerKey {
                agent_id: applied.agent_id.clone(),
                timer_id: id.clone(),
            };
            if !preset.replace && self.timers.contains_key(&key) {
                continue;
            }
            let result = self.install_preset(applied, id, preset);
            if let Err(error) = result {
                tracing::warn!(timer_id = %id, %error, "could not install configured timer");
            }
        }
    }

    fn install_preset(
        &mut self,
        applied: &AgentTimerPresetsApplied,
        id: &str,
        preset: &TimerPreset,
    ) -> Result<(), String> {
        let (timing, anchor) = if let Some(schedule) = preset_clock_schedule(preset)? {
            // Choosing the first occurrence strictly after end includes an
            // occurrence exactly at resume and excludes one exactly at end.
            let anchor = applied
                .previous_end
                .filter(|end| *end < applied.started_at && preset.fire_if_missed.unwrap_or(true))
                .unwrap_or(applied.started_at);
            (ScheduleTiming::WallClock(schedule), anchor)
        } else {
            (
                ScheduleTiming::Relative {
                    delay_seconds: preset
                        .delay_seconds
                        .ok_or("relative preset lacks delay_seconds")?,
                    interval_seconds: preset.interval_seconds,
                },
                applied.started_at,
            )
        };
        self.schedule_timer(
            &applied.agent_id,
            ScheduleArgs {
                timer_id: id.to_owned(),
                message: preset.message.clone(),
                timing,
            },
            anchor,
            ScheduleMutationSource::Preset {
                replace: preset.replace,
            },
            timer_fire::preset_generation(applied, id),
        )?;
        Ok(())
    }
}

fn preset_clock_schedule(preset: &TimerPreset) -> Result<Option<WallClockSchedule>, String> {
    let zone = if preset.utc == Some(true) {
        WallClockZone::Utc
    } else {
        WallClockZone::Local
    };
    if let Some(cron) = &preset.cron {
        return Ok(Some(WallClockSchedule::Cron(CronSchedule::parse(
            cron, zone,
        )?)));
    }
    let Some(time) = &preset.daily_time else {
        return Ok(None);
    };
    let mut schedule = DailySchedule::parse(time, zone)?;
    if let Some(day) = preset.weekday {
        schedule = schedule.on_weekday(day.as_str())?;
    }
    Ok(Some(WallClockSchedule::Daily(schedule)))
}
