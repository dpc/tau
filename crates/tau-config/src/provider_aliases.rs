//! Validated provider alias graphs and context-scoped selection.

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use tau_proto::ProviderName;

use crate::provider_usage_hint::ProviderUsageHint;
use crate::settings::SettingsError;

/// Startup configuration retained independently of each context's concrete
/// route.
#[derive(Clone, Debug, Default)]
pub struct ProviderAliases {
    /// Validated configured graph, including identity edges.
    targets: BTreeMap<ProviderName, ProviderAliasTargets>,
    /// Advisory observations loaded at startup, never canonical quota state.
    hints: BTreeMap<ProviderName, crate::provider_usage_hint::ProviderUsageHint>,
    /// Stable representative choices for role previews, not agent routing.
    preview: BTreeMap<ProviderName, ProviderName>,
}

impl ProviderAliases {
    /// Validates the graph and reads advisory hints once, outside the runtime.
    pub(crate) fn load(
        targets: BTreeMap<ProviderName, ProviderAliasTargets>,
        state_dir: Option<&std::path::Path>,
    ) -> Result<Self, SettingsError> {
        let mut hints = BTreeMap::new();
        let preview = select(
            &targets,
            |provider| {
                if let Some(hint) = state_dir.and_then(|dir| ProviderUsageHint::read(dir, provider))
                {
                    hints.insert(provider.clone(), hint);
                }
                hints.get(provider)?.remaining(now_ms())
            },
            random_index,
        )?;
        Ok(Self {
            targets,
            hints,
            preview,
        })
    }

    /// Resolves a fresh context, preserving ranking, deduplication and tie
    /// rules. The caller supplies live quota when available; cached hints
    /// remain advisory.
    pub fn resolve(
        &self,
        provider: &ProviderName,
        mut score: impl FnMut(&ProviderName) -> Option<Option<u16>>,
    ) -> ProviderName {
        resolve(
            &self.targets,
            provider,
            &mut BTreeMap::new(),
            &mut |provider| {
                score(provider).unwrap_or_else(|| self.hints.get(provider)?.remaining(now_ms()))
            },
            &mut random_index,
        )
    }

    /// Returns the stable startup representative for non-agent role previews.
    pub fn preview_model(&self, model: &tau_proto::ModelId) -> tau_proto::ModelId {
        tau_proto::ModelId::new(
            self.preview
                .get(&model.provider)
                .cloned()
                .unwrap_or_else(|| model.provider.clone()),
            model.model.clone(),
        )
    }

    /// Whether a provider component names a configured alias.
    pub fn contains(&self, provider: &ProviderName) -> bool {
        self.targets.contains_key(provider)
    }

    /// Adds alias-qualified choices whose startup representative publishes a
    /// model.
    pub fn model_choices(&self, models: &[tau_proto::ModelId]) -> Vec<tau_proto::ModelId> {
        let mut choices: BTreeSet<_> = models.iter().cloned().collect();
        for (alias, provider) in &self.preview {
            for model in models.iter().filter(|model| &model.provider == provider) {
                choices.insert(tau_proto::ModelId::new(alias.clone(), model.model.clone()));
            }
        }
        choices.into_iter().collect()
    }
}

/// Current wall-clock time for conservative advisory quota expiry.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_millis().try_into().unwrap_or(u64::MAX)
        })
}

/// Uniform choice among equally ranked concrete targets.
fn random_index(count: usize) -> usize {
    use rand::Rng;
    rand::thread_rng().gen_range(0..count)
}

/// A legacy single target or a nonempty set of alternative alias targets.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum ProviderAliasTargets {
    /// One provider or another alias.
    Single(ProviderName),
    /// Alternatives, replaced as a whole by later configuration layers.
    Multiple(Vec<ProviderName>),
}

impl ProviderAliasTargets {
    /// Borrows targets uniformly, preserving scalar identity-edge semantics.
    fn targets(&self) -> &[ProviderName] {
        match self {
            Self::Single(target) => std::slice::from_ref(target),
            Self::Multiple(targets) => targets,
        }
    }
}

/// Validates all branches, then selects each alias once for the complete
/// launch.
pub(crate) fn select(
    aliases: &BTreeMap<ProviderName, ProviderAliasTargets>,
    mut score: impl FnMut(&ProviderName) -> Option<u16>,
    mut draw: impl FnMut(usize) -> usize,
) -> Result<BTreeMap<ProviderName, ProviderName>, SettingsError> {
    let mut validated = BTreeSet::new();
    for name in aliases.keys() {
        validate(aliases, name, &mut Vec::new(), &mut validated)?;
    }
    let mut selected = BTreeMap::new();
    for name in aliases.keys() {
        resolve(aliases, name, &mut selected, &mut score, &mut draw);
    }
    Ok(selected)
}

/// Walks even unused alternatives so random choice cannot conceal bad config.
fn validate(
    aliases: &BTreeMap<ProviderName, ProviderAliasTargets>,
    name: &ProviderName,
    path: &mut Vec<ProviderName>,
    validated: &mut BTreeSet<ProviderName>,
) -> Result<(), SettingsError> {
    if validated.contains(name) {
        return Ok(());
    }
    let Some(targets) = aliases.get(name) else {
        return Ok(());
    };
    if let Some(position) = path.iter().position(|entry| entry == name) {
        let mut cycle = path[position..].to_vec();
        cycle.push(name.clone());
        return Err(SettingsError::ProviderAliasCycle { path: cycle });
    }
    if targets.targets().is_empty() {
        return Err(SettingsError::Config(config::ConfigError::Message(
            format!("provider alias {name} must have at least one target"),
        )));
    }
    path.push(name.clone());
    for target in targets.targets() {
        if target != name {
            validate(aliases, target, path, validated)?;
        }
    }
    path.pop();
    validated.insert(name.clone());
    Ok(())
}

/// Resolves children first and deduplicates concrete choices before ranking.
fn resolve(
    aliases: &BTreeMap<ProviderName, ProviderAliasTargets>,
    name: &ProviderName,
    selected: &mut BTreeMap<ProviderName, ProviderName>,
    score: &mut impl FnMut(&ProviderName) -> Option<u16>,
    draw: &mut impl FnMut(usize) -> usize,
) -> ProviderName {
    if let Some(target) = selected.get(name) {
        return target.clone();
    }
    let Some(targets) = aliases.get(name) else {
        return name.clone();
    };
    let candidates: BTreeSet<_> = targets
        .targets()
        .iter()
        .map(|target| {
            if target == name {
                name.clone()
            } else {
                resolve(aliases, target, selected, score, draw)
            }
        })
        .collect();
    let scores: Vec<_> = candidates
        .into_iter()
        .map(|name| {
            let remaining = score(&name);
            (name, remaining)
        })
        .collect();
    let best = scores.iter().filter_map(|(_, score)| *score).max();
    let choices: Vec<_> = scores
        .into_iter()
        .filter(|(_, score)| *score == best)
        .map(|(name, _)| name)
        .collect();
    let chosen = choices[draw(choices.len())].clone();
    selected.insert(name.clone(), chosen.clone());
    chosen
}

#[cfg(test)]
mod tests;
