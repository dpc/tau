//! Conservative exact-match guard for provider streaming loops.
//!
//! Create one [`StreamRepetitionGuard`] for one provider generation and call
//! [`StreamRepetitionGuard::push_delta`] before appending or emitting each
//! assistant-text, reasoning-text, function-argument, or custom-tool-input
//! delta. Each [`StreamRepetitionKey`] has an independent bounded tail; there
//! is no global stream tail and no cross-component matching.
//!
//! The guard intentionally implements only high-confidence exact suffix checks:
//! no entropy, fuzzy matching, semantic similarity, or near-duplicate line
//! detection. The current modes require substantial volume before firing:
//! roughly 1024 repeated characters with at least 8 exact fragment repetitions,
//! 120 whitespace-delimited token-like units with at least 8 exact n-gram
//! repetitions, or 1024 repeated line-block characters with at least 8 exact
//! line-block repetitions. Exact line-block mode is disabled for tool-argument
//! keys, where generated files/fixtures are more likely to contain legitimate
//! repeated line structure; fragment and token checks still cover tight
//! argument loops such as `_clone_clone_clone...`.
//!
//! A tool hit is initially soft. An incomplete input may continue until its
//! total size reaches 65,536 Unicode scalars; after any soft hit, that ceiling
//! rejects further streaming even if the suffix changes. Complete snapshots
//! instead pass to normal validation. This deliberately trades later runaway
//! rejection for useful finite patches; sufficiently large streamed repetitive
//! inputs still need smaller calls. Assistant/reasoning thresholds are
//! unchanged. The harness independently inspects completed semantic tool inputs
//! for one fixed advisory, without transporting snippets or changing tool
//! results.
//!
//! State is bounded by a small key count, a per-key tail, and bounded snippets
//! in [`StreamRepetition`] diagnostics. Tests for parser integrations should
//! follow `docs/testing.md#provider-stream-repetition-guard`.

use std::collections::BTreeMap;

const DEFAULT_MAX_KEYS: usize = 16;
const DEFAULT_TAIL_CHARS: usize = 4096;
const MAX_FRAGMENT_CHARS: usize = 160;
const MIN_FRAGMENT_REPEATED_CHARS: usize = 1024;
const MIN_FRAGMENT_REPETITIONS: usize = 8;
const MAX_TOKEN_PERIOD: usize = 20;
const MIN_TOKEN_REPETITIONS: usize = 8;
const MIN_REPEATED_TOKENS: usize = 120;
const MAX_LINE_PERIOD: usize = 8;
const MIN_LINE_REPETITIONS: usize = 8;
const MIN_LINE_REPEATED_CHARS: usize = 1024;
const MAX_SNIPPET_CHARS: usize = 160;
/// Maximum streamed tool-input characters once exact repetition is observed.
/// A finite prefix cannot prove a runaway: allow useful repetitive payloads
/// room to finish, but never dispatch the partial input on exhaustion.
const MAX_REPETITIVE_TOOL_CHARS: usize = 65_536;
/// Inspect large deltas internally so transport chunking cannot hide a loop.
const TOOL_OBSERVATION_CHARS: usize = 256;
/// Advisory-only prefix budget; late-only repetition in large completed inputs
/// may go unmentioned rather than delaying unrelated harness work.
const TOOL_ADVISORY_CHARS: usize = 16_384;

/// A bounded exact repetition guard for one provider stream.
#[derive(Debug)]
pub struct StreamRepetitionGuard {
    /// Per-component exact tail detectors.
    detectors: BTreeMap<StreamRepetitionKey, ExactTailDetector>,
    /// Maximum number of components tracked for one provider generation.
    max_keys: usize,
    /// Maximum characters retained per component.
    max_tail_chars: usize,
}

/// Identifies one independently-checked stream component.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum StreamRepetitionKey {
    /// Assistant-visible message text for a provider output item.
    AssistantText { output_index: usize },
    /// Reasoning/thinking text for a provider output item.
    ReasoningText { output_index: usize },
    /// Function-call argument JSON text for a provider output item.
    FunctionCallArguments { output_index: usize },
    /// Custom-tool input text for a provider output item.
    CustomToolInput { output_index: usize },
}

/// Description of a conservative exact repetition detected in a stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StreamRepetition {
    /// Component whose bounded tail repeated.
    pub key: StreamRepetitionKey,
    /// Exact detection mode that fired.
    pub mode: RepetitionMode,
    /// Human-readable bounded snippet from the repeated suffix.
    pub snippet: String,
}

impl std::fmt::Display for StreamRepetition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "detected repeated provider stream output ({:?} {:?}: {:?})",
            self.key, self.mode, self.snippet
        )
    }
}

/// Exact repetition mode that fired.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RepetitionMode {
    /// A short exact text fragment repeated many times at the suffix.
    Fragment,
    /// A whitespace-delimited token sequence repeated at the suffix.
    Tokens,
    /// A block of exact lines repeated at the suffix.
    Lines,
}

#[derive(Debug)]
struct ExactTailDetector {
    /// Bounded trailing text for one stream component.
    tail: String,
    /// Total tool-input characters observed since the last authoritative
    /// snapshot.
    tool_chars: usize,
    /// First soft hit; bounded evidence retained until completion or hard stop.
    tool_repetition: Option<(RepetitionMode, String)>,
}

impl Default for StreamRepetitionGuard {
    fn default() -> Self {
        Self {
            detectors: BTreeMap::new(),
            max_keys: DEFAULT_MAX_KEYS,
            max_tail_chars: DEFAULT_TAIL_CHARS,
        }
    }
}

impl StreamRepetitionGuard {
    /// Create a guard with default conservative bounds.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one provider delta to the selected stream component.
    pub fn push_delta(
        &mut self,
        key: StreamRepetitionKey,
        delta: &str,
    ) -> Option<StreamRepetition> {
        if delta.is_empty() {
            return None;
        }
        if !self.detectors.contains_key(&key) && self.detectors.len() >= self.max_keys {
            return None;
        }
        let detector = self
            .detectors
            .entry(key.clone())
            .or_insert_with(|| ExactTailDetector {
                tail: String::new(),
                tool_chars: 0,
                tool_repetition: None,
            });
        if key.is_tool_argument() {
            return detector
                .push_tool_delta(&key, delta, self.max_tail_chars)
                .map(|(mode, snippet)| StreamRepetition { key, mode, snippet });
        }
        detector.push(delta, self.max_tail_chars);
        detector
            .detect(&key)
            .map(|(mode, snippet)| StreamRepetition { key, mode, snippet })
    }

    /// Replace the tracked tail for a component with a final snapshot.
    ///
    /// Providers should use this for non-prefix `*.done` snapshots so prior
    /// deltas are not double-counted. Tool completion must use it even for
    /// prefix snapshots: a complete input is not an incomplete runaway stream.
    pub fn replace_tail(
        &mut self,
        key: StreamRepetitionKey,
        text: &str,
    ) -> Option<StreamRepetition> {
        if !self.detectors.contains_key(&key) && self.detectors.len() >= self.max_keys {
            return None;
        }
        let detector = self
            .detectors
            .entry(key.clone())
            .or_insert_with(|| ExactTailDetector {
                tail: String::new(),
                tool_chars: 0,
                tool_repetition: None,
            });
        detector.tail.clear();
        detector.tool_chars = 0;
        detector.tool_repetition = None;
        detector.push(text, self.max_tail_chars);
        // Complete tool snapshots need ordinary validation, not a streaming
        // runaway verdict. No truncated arguments are made executable here.
        if key.is_tool_argument() {
            return None;
        }
        detector
            .detect(&key)
            .map(|(mode, snippet)| StreamRepetition { key, mode, snippet })
    }
}

impl ExactTailDetector {
    fn push_tool_delta(
        &mut self,
        key: &StreamRepetitionKey,
        delta: &str,
        max_tail_chars: usize,
    ) -> Option<(RepetitionMode, String)> {
        let mut rest = delta;
        while !rest.is_empty() {
            let end = rest
                .char_indices()
                .nth(TOOL_OBSERVATION_CHARS)
                .map_or(rest.len(), |(index, _)| index);
            let (chunk, remaining) = rest.split_at(end);
            self.tool_chars = self.tool_chars.saturating_add(chunk.chars().count());
            self.push(chunk, max_tail_chars);
            if self.tool_repetition.is_none() {
                self.tool_repetition = self.detect(key);
            }
            if self.tool_chars >= MAX_REPETITIVE_TOOL_CHARS
                && let Some(hit) = &self.tool_repetition
            {
                return Some(hit.clone());
            }
            rest = remaining;
        }
        None
    }

    fn push(&mut self, delta: &str, max_tail_chars: usize) {
        if max_tail_chars == 0 {
            self.tail.clear();
            return;
        }

        let delta_chars = delta.chars().take(max_tail_chars.saturating_add(1)).count();
        if max_tail_chars < delta_chars {
            let byte = delta
                .char_indices()
                .rev()
                .nth(max_tail_chars - 1)
                .map_or(delta.len(), |(index, _)| index);
            self.tail.clear();
            self.tail.push_str(&delta[byte..]);
            return;
        }

        let keep_old_chars = max_tail_chars - delta_chars;
        let old_chars = self.tail.chars().count();
        if keep_old_chars < old_chars {
            let drop = old_chars - keep_old_chars;
            let byte = self
                .tail
                .char_indices()
                .nth(drop)
                .map(|(index, _)| index)
                .unwrap_or(self.tail.len());
            self.tail.drain(..byte);
        }
        self.tail.push_str(delta);
    }

    fn detect(&self, key: &StreamRepetitionKey) -> Option<(RepetitionMode, String)> {
        self.detect_fragment()
            .or_else(|| self.detect_tokens())
            .or_else(|| {
                (!key.is_tool_argument())
                    .then(|| self.detect_lines())
                    .flatten()
            })
    }

    fn detect_fragment(&self) -> Option<(RepetitionMode, String)> {
        let chars: Vec<char> = self.tail.chars().collect();
        for period in 1..=MAX_FRAGMENT_CHARS.min(chars.len() / MIN_FRAGMENT_REPETITIONS) {
            let reps = suffix_repetitions(&chars, period);
            if reps < MIN_FRAGMENT_REPETITIONS {
                continue;
            }
            let repeated = reps * period;
            if MIN_FRAGMENT_REPEATED_CHARS <= repeated {
                return Some((
                    RepetitionMode::Fragment,
                    bounded_chars(&chars[chars.len() - period..].iter().collect::<String>()),
                ));
            }
        }
        None
    }

    fn detect_tokens(&self) -> Option<(RepetitionMode, String)> {
        let tokens: Vec<&str> = self.tail.split_whitespace().collect();
        for period in 1..=MAX_TOKEN_PERIOD.min(tokens.len() / MIN_TOKEN_REPETITIONS) {
            let reps = suffix_repetitions(&tokens, period);
            if MIN_TOKEN_REPETITIONS <= reps && reps * period >= MIN_REPEATED_TOKENS {
                return Some((
                    RepetitionMode::Tokens,
                    bounded_chars(&tokens[tokens.len() - period..].join(" ")),
                ));
            }
        }
        None
    }

    fn detect_lines(&self) -> Option<(RepetitionMode, String)> {
        let lines: Vec<&str> = self.tail.lines().collect();
        for period in 1..=MAX_LINE_PERIOD.min(lines.len() / MIN_LINE_REPETITIONS) {
            let reps = suffix_repetitions(&lines, period);
            if reps < MIN_LINE_REPETITIONS {
                continue;
            }
            let repeated = lines[lines.len() - reps * period..]
                .join("\n")
                .chars()
                .count();
            if MIN_LINE_REPEATED_CHARS <= repeated {
                return Some((
                    RepetitionMode::Lines,
                    bounded_chars(&lines[lines.len() - period..].join("\n")),
                ));
            }
        }
        None
    }
}

/// Whether a completed tool input merits a non-blocking repetition advisory.
///
/// This does not validate the input or authorize execution. Inspection stops at
/// the first exact hit or the advisory prefix budget, whichever comes first.
/// Large completed inputs may omit late-only repetition; streaming rejection is
/// independent. Inspection retains only a bounded tail, never diagnostic
/// payload.
#[must_use]
pub fn repetitive_tool_input(text: &str) -> bool {
    let key = StreamRepetitionKey::CustomToolInput { output_index: 0 };
    let mut detector = ExactTailDetector {
        tail: String::new(),
        tool_chars: 0,
        tool_repetition: None,
    };
    let end = text
        .char_indices()
        .nth(TOOL_ADVISORY_CHARS)
        .map_or(text.len(), |(index, _)| index);
    let mut rest = &text[..end];
    while !rest.is_empty() {
        let end = rest
            .char_indices()
            .nth(TOOL_OBSERVATION_CHARS)
            .map_or(rest.len(), |(index, _)| index);
        let (chunk, remaining) = rest.split_at(end);
        detector.push(chunk, DEFAULT_TAIL_CHARS);
        if detector.detect(&key).is_some() {
            return true;
        }
        rest = remaining;
    }
    false
}

impl StreamRepetitionKey {
    fn is_tool_argument(&self) -> bool {
        matches!(
            self,
            Self::FunctionCallArguments { .. } | Self::CustomToolInput { .. }
        )
    }
}

fn suffix_repetitions<T: Eq>(items: &[T], period: usize) -> usize {
    let len = items.len();
    if period == 0 || len < period {
        return 0;
    }
    let pattern = &items[len - period..];
    let mut reps = 1;
    while len >= (reps + 1) * period {
        let start = len - (reps + 1) * period;
        let end = len - reps * period;
        if &items[start..end] != pattern {
            break;
        }
        reps += 1;
    }
    reps
}

fn bounded_chars(text: &str) -> String {
    let mut out = text.chars().take(MAX_SNIPPET_CHARS).collect::<String>();
    if text.chars().nth(MAX_SNIPPET_CHARS).is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests;
