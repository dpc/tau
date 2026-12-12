//! One critical section per export. No lock crosses a worker or I/O boundary.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::rates::{Budget, Limits};
use crate::ChatCompletionsModel;

const TTL: Duration = Duration::from_secs(3600);
type Counters = BTreeMap<&'static str, u64>;
#[derive(Clone, Default)]
struct Sample {
    /// Events observed so far, including unattributed rejections.
    totals: Counters,
    /// Only allowlisted wire IDs.
    models: BTreeMap<String, Counters>,
    /// Active requests, never differenced.
    active: u32,
}
impl Sample {
    fn record(&mut self, model: Option<&str>, values: &Counters) {
        for counters in std::iter::once(&mut self.totals)
            .chain(model.map(|id| self.models.entry(id.into()).or_default()))
        {
            for (&key, &n) in values {
                let value = counters.entry(key).or_default();
                *value = value.saturating_add(n);
            }
        }
    }
    fn delta(&mut self, base: &Self) {
        for (key, n) in &base.totals {
            *self.totals.entry(key).or_default() -= n;
        }
        for (model, values) in &base.models {
            let current = self.models.entry(model.clone()).or_default();
            for (key, n) in values {
                *current.entry(key).or_default() -= n;
            }
        }
    }
}
struct Snapshot {
    /// Aggregate or exact workload.
    scope: Option<String>,
    /// Immutable baseline.
    sample: Sample,
    /// Monotonic expiry.
    until: Instant,
}
struct Scope {
    /// Lifetime measurements.
    sample: Sample,
    /// Idle expiry.
    until: Instant,
}
pub(super) struct Meter {
    /// Unique across exports and restarts.
    generation: String,
    /// Never reused within the generation.
    sequence: u64,
    /// Rolling enforcement, independent of attribution.
    budget: Budget,
    /// Export totals.
    all: Sample,
    /// Optional cooperative labels.
    scopes: BTreeMap<String, Scope>,
    /// Independent observer baselines.
    snapshots: BTreeMap<String, Snapshot>,
}
fn epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
impl Meter {
    pub(super) fn new(limits: Limits) -> Self {
        Self {
            generation: format!("{:032x}", rand::random::<u128>()),
            sequence: 0,
            budget: Budget::new(limits),
            all: Sample::default(),
            scopes: BTreeMap::new(),
            snapshots: BTreeMap::new(),
        }
    }
    fn id(&mut self) -> String {
        self.sequence += 1;
        format!("{}-{}", self.generation, self.sequence)
    }
    fn expire(&mut self, now: Instant) {
        self.scopes
            .retain(|_, s| s.sample.active > 0 || s.until > now);
        self.snapshots.retain(|_, s| {
            s.until > now
                && s.scope
                    .as_ref()
                    .is_none_or(|id| self.scopes.contains_key(id))
        });
    }
    pub(super) fn check(&mut self, scope: Option<&str>, now: Instant) -> Result<(), u16> {
        self.expire(now);
        if let Some(id) = scope {
            self.scopes.get_mut(id).ok_or(404u16)?.until = now + TTL;
        }
        Ok(())
    }
    pub(super) fn control(&mut self, method: &str, path: &str, now: Instant) -> Result<Value, u16> {
        self.expire(now);
        let (path, query) = path
            .split_once('?')
            .map_or((path, None), |(p, q)| (p, Some(q)));
        let parts: Vec<_> = path.split('/').collect();
        match (method, parts.as_slice(), query) {
            ("GET", ["limits"], None) => {
                Ok(self.budget.report(now, self.all.active, &self.generation))
            }
            ("POST", ["scopes"], None) => {
                if self.scopes.len() >= 128 {
                    return Err(409);
                }
                let id = self.id();
                self.scopes.insert(
                    id.clone(),
                    Scope {
                        sample: Sample::default(),
                        until: now + TTL,
                    },
                );
                Ok(json!({"id":id,"base_url":format!("http://localhost/scopes/{id}/v1")}))
            }
            ("DELETE", ["scopes", id], None) => {
                if self.scopes.get(*id).ok_or(404u16)?.sample.active > 0 {
                    return Err(409);
                }
                self.scopes.remove(*id);
                Ok(json!({}))
            }
            (_, ["scopes", id, "usage", tail @ ..], _) => {
                self.usage(Some(id), method, tail, query, now)
            }
            (_, ["usage", tail @ ..], _) => self.usage(None, method, tail, query, now),
            _ => Err(404),
        }
    }
    fn usage(
        &mut self,
        scope: Option<&str>,
        method: &str,
        tail: &[&str],
        query: Option<&str>,
        now: Instant,
    ) -> Result<Value, u16> {
        self.check(scope, now)?;
        let mut sample = scope
            .map_or(&self.all, |id| &self.scopes[id].sample)
            .clone();
        match (method, tail, query) {
            ("POST", ["snapshot"], None) => {
                if self.snapshots.len() >= 256 {
                    return Err(409);
                }
                let id = self.id();
                self.snapshots.insert(
                    id.clone(),
                    Snapshot {
                        sample,
                        scope: scope.map(String::from),
                        until: now + TTL,
                    },
                );
                Ok(json!({"snapshot":id,"expires_at":epoch()+TTL.as_secs()}))
            }
            ("GET", [], query) => {
                let mut start = None;
                if let Some(query) = query {
                    let id = query.strip_prefix("since=").ok_or(400u16)?;
                    let base = self
                        .snapshots
                        .get(id)
                        .filter(|s| s.scope.as_deref() == scope)
                        .ok_or(410u16)?;
                    start = Some(base.sample.active);
                    sample.delta(&base.sample);
                }
                Ok(
                    json!({"generation":self.generation,"sampled_at":epoch(),"in_flight":sample.active,"baseline_in_flight":start,"totals":sample.totals,"models":sample.models}),
                )
            }
            _ => Err(404),
        }
    }
    fn record(&mut self, scope: Option<&str>, model: Option<&str>, values: Counters) {
        for sample in std::iter::once(&mut self.all).chain(
            scope
                .and_then(|id| self.scopes.get_mut(id))
                .map(|s| &mut s.sample),
        ) {
            sample.record(model, &values);
            if values.contains_key("admitted") {
                sample.active += 1;
            }
            if values.contains_key("latency_ms") {
                sample.active -= 1;
            }
        }
    }
    pub(super) fn reject(&mut self, scope: Option<&str>, model: Option<&str>) {
        self.record(
            scope,
            model,
            Counters::from([("requests", 1), ("rejected", 1)]),
        );
    }
    fn reserve(
        &mut self,
        scope: Option<&str>,
        model: &str,
        max: u64,
        now: Instant,
    ) -> Result<(), u64> {
        if let Err(delay) = self.budget.reserve(now, self.all.active, max) {
            self.reject(scope, Some(model));
            return Err(delay);
        }
        self.record(
            scope,
            Some(model),
            Counters::from([("requests", 1), ("admitted", 1)]),
        );
        Ok(())
    }
}

/// Single settlement owner, including dropped futures and blocked consumers.
pub(super) struct Ticket {
    /// Shared export state.
    meter: Arc<Mutex<Meter>>,
    /// Matched workload if any.
    scope: Option<String>,
    /// Approved model.
    model: String,
    /// Admission timestamp.
    started: Instant,
    /// Held output tokens.
    max: u64,
    /// Eventual outcome.
    pub outcome: Outcome,
    /// Latest cumulative usage, never summed across chunks.
    pub usage: Option<Usage>,
    /// Independently observed native counters; unknown fields remain absent.
    native: Counters,
    /// First semantic output time.
    pub first: Option<Instant>,
}
#[derive(Clone, Copy)]
pub(super) enum Outcome {
    Canceled,
    Failed,
    Completed,
}
#[derive(serde::Deserialize)]
pub(super) struct Usage {
    /// Inclusive input count.
    prompt_tokens: u32,
    /// Inclusive output count.
    completion_tokens: u32,
    /// Optional cache evidence.
    prompt_tokens_details: Option<Input>,
    /// Optional reasoning evidence.
    completion_tokens_details: Option<Output>,
    /// Estimate derived only from configured prices.
    #[serde(skip)]
    cost: Option<u64>,
}
#[derive(serde::Deserialize)]
struct Input {
    cached_tokens: Option<u32>,
}
#[derive(serde::Deserialize)]
struct Output {
    reasoning_tokens: Option<u32>,
}
impl Usage {
    fn cached(&self) -> Option<u32> {
        self.prompt_tokens_details.as_ref()?.cached_tokens
    }
    fn reasoning(&self) -> Option<u32> {
        self.completion_tokens_details.as_ref()?.reasoning_tokens
    }
    fn estimate(&self, m: &ChatCompletionsModel) -> Option<u64> {
        if m.est_cache_write_input_cost_1m_usd.is_some()
            || m.est_cache_storage_cost_1m_token_hour_usd.is_some()
        {
            return None;
        }
        let cached = self.cached()?;
        let price = |tokens: u32, p: Option<tau_proto::EstimatedUsdPerMillion>| {
            if tokens == 0 {
                Some(0)
            } else {
                Some(u128::from(tokens) * u128::from(p?.as_micro_usd()))
            }
        };
        let amount = price(
            self.prompt_tokens.checked_sub(cached)?,
            m.est_uncached_input_cost_1m_usd,
        )? + price(cached, m.est_cached_input_cost_1m_usd)?
            + price(self.completion_tokens, m.est_output_cost_1m_usd)?;
        u64::try_from((amount + 500_000) / 1_000_000).ok()
    }
    pub(super) fn parse(value: &Value, model: &ChatCompletionsModel) -> Option<Self> {
        let mut usage: Self = serde_json::from_value(value.clone()).ok()?;
        if usage.cached().is_some_and(|n| n > usage.prompt_tokens)
            || usage
                .reasoning()
                .is_some_and(|n| n > usage.completion_tokens)
        {
            return None;
        }
        usage.cost = usage.estimate(model);
        Some(usage)
    }
    fn add(&self, counts: &mut Counters) {
        counts.extend([
            ("usage_samples", 1),
            ("input_tokens", u64::from(self.prompt_tokens)),
            ("output_tokens", u64::from(self.completion_tokens)),
        ]);
        for (key, samples, n) in [
            (
                "cached_input_tokens",
                "cached_samples",
                self.cached().map(u64::from),
            ),
            (
                "reasoning_tokens",
                "reasoning_samples",
                self.reasoning().map(u64::from),
            ),
            ("estimated_micro_usd", "cost_samples", self.cost),
        ] {
            if let Some(n) = n {
                counts.extend([(key, n), (samples, 1)]);
            }
        }
    }
}
impl Ticket {
    pub(super) fn admit(
        meter: Arc<Mutex<Meter>>,
        scope: Option<&str>,
        model: &str,
        max: u64,
    ) -> Result<Self, (u16, Option<u64>)> {
        let mut state = meter.lock().expect("meter");
        let started = Instant::now();
        // A scope can disappear between the upgrade and any later create.
        state.check(scope, started).map_err(|code| (code, None))?;
        state
            .reserve(scope, model, max, started)
            .map_err(|delay| (429, Some(delay)))?;
        drop(state);
        Ok(Self {
            meter,
            scope: scope.map(String::from),
            model: model.into(),
            started,
            max,
            outcome: Outcome::Canceled,
            usage: None,
            native: Counters::new(),
            first: None,
        })
    }
    /// Record each known total independently on prewarm or incomplete turns.
    /// Repeated cumulative observations replace rather than sum earlier counts.
    #[cfg_attr(
        not(all(test, unix)),
        expect(dead_code, reason = "native relay follows separately")
    )]
    pub(super) fn responses(&mut self, usage: &Value) {
        let input = usage["input_tokens"].as_u64();
        let output = usage["output_tokens"].as_u64();
        let subset =
            |n: &Value, total: Option<u64>| n.as_u64().filter(|n| total.is_none_or(|t| *n <= t));
        for (key, samples, count) in [
            ("input_tokens", "input_samples", input),
            ("output_tokens", "output_samples", output),
            (
                "cached_input_tokens",
                "cached_samples",
                subset(&usage["input_tokens_details"]["cached_tokens"], input),
            ),
            (
                "reasoning_tokens",
                "reasoning_samples",
                subset(&usage["output_tokens_details"]["reasoning_tokens"], output),
            ),
        ] {
            if let Some(n) = count {
                self.native.extend([(key, n), (samples, 1)]);
            }
        }
        if self.native.contains_key("input_tokens") && self.native.contains_key("output_tokens") {
            self.native.insert("usage_samples", 1);
        }
    }
    pub(super) fn dispatch(&self) {
        self.meter.lock().expect("meter").record(
            self.scope.as_deref(),
            Some(&self.model),
            Counters::from([("upstream_attempts", 1)]),
        );
    }
    fn settle(&mut self, now: Instant, state: &mut Meter) {
        let outcome = match self.outcome {
            Outcome::Failed => "failed",
            Outcome::Completed => "completed",
            Outcome::Canceled => "canceled",
        };
        let ms = |t: Instant| u64::try_from((t - self.started).as_millis()).unwrap_or(u64::MAX);
        let mut counts = Counters::from([
            (outcome, 1),
            ("latency_ms", ms(now)),
            ("latency_samples", 1),
        ]);
        if let Some(first) = self.first {
            counts.extend([("first_token_ms", ms(first)), ("first_token_samples", 1)]);
        }
        counts.append(&mut self.native);
        let mut charge = self.max;
        if let Some(usage) = &self.usage {
            usage.add(&mut counts);
            let used = u64::from(usage.completion_tokens);
            if matches!(self.outcome, Outcome::Completed) {
                charge = used;
            } else {
                charge = charge.max(used);
            }
        }
        state.budget.settle(now, self.max, charge);
        if let Some(scope) = self.scope.as_ref().and_then(|id| state.scopes.get_mut(id)) {
            scope.until = now + TTL;
        }
        state.record(self.scope.as_deref(), Some(&self.model), counts);
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        let meter = self.meter.clone();
        let mut state = meter.lock().expect("meter");
        self.settle(Instant::now(), &mut state);
    }
}
