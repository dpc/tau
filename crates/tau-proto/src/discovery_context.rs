//! Model-facing discovery snapshots and canonical delivery receipts.

mod instruction_diff;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

pub use instruction_diff::DiscoveryInstructionDiff;
use serde::{Deserialize, Serialize};

/// A separately deduplicated piece of discovered guidance.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiscoveryContextItem {
    /// Target directory shown instead of a scoped user instruction’s source
    /// path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies_to: Option<String>,
    /// Authority resolved from actual loader scope and built-in identity.
    pub authority: crate::ContextAuthority,
    /// Skill name or canonical AGENTS.md path, qualified by kind.
    pub identity: String,
    /// Digest of the exact model-facing content.
    pub version: String,
    /// Advertisement or instruction text; never a loaded skill body.
    pub content: String,
}

/// Identity of one version currently applicable to an agent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiscoveryContextVersion {
    /// Same qualified identity as the corresponding delivered item.
    pub identity: String,
    /// Exact content digest, not a file timestamp.
    pub version: String,
}

impl DiscoveryContextItem {
    /// Return the content-free identity used in a current-scope listing.
    #[must_use]
    pub fn reference(&self) -> DiscoveryContextVersion {
        DiscoveryContextVersion {
            identity: self.identity.clone(),
            version: self.version.clone(),
        }
    }
}

/// One passive discovery update, delivered within an existing agent turn.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiscoveryContextDelivery {
    /// Render skill updates as names only; older instruction updates also used
    /// this flag for bodyless notices.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub notice_only: bool,
    /// Shell state newly visible at this inference, independent of file
    /// discovery.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workdirs: Vec<ShellWorkdirContext>,
    /// Complete current applicability, including references to earlier text.
    pub scope: Vec<DiscoveryContextVersion>,
    /// New or changed items relative to their latest surviving delivery.
    pub items: Vec<DiscoveryContextItem>,
    /// Item identities that replace previously delivered content.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub updated: Vec<String>,
    /// Shorter instruction projections, indexed by qualified identity. An
    /// empty map marks full replacements rather than legacy bodyless updates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_diffs: Option<BTreeMap<String, DiscoveryInstructionDiff>>,
}

/// Remembered cwd of one configured shell instance, never a call-local
/// override.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShellWorkdirContext {
    /// Authenticated configured extension identity, stable across reconnects.
    pub publisher: String,
    /// Effective tool name identifying this shell instance to the model.
    pub tool: String,
    /// Path as reported by the correlated context declaration.
    pub path: String,
    /// Shell-reported availability, including invalid remembered metadata.
    pub status: String,
}

impl DiscoveryContextDelivery {
    /// Whether a prior delivery carried only the legacy instruction marker.
    #[must_use]
    pub fn is_legacy_instruction_marker(&self, item: &DiscoveryContextItem) -> bool {
        self.instruction_diffs.is_none()
            && self.notice_only
            && item.applies_to.is_none()
            && item.content.is_empty()
            && self.updated.contains(&item.identity)
    }

    /// Render initial and post-workdir user guidance identically.
    #[must_use]
    pub fn render(&self) -> String {
        self.render_envelopes().join("\n")
    }

    /// Render each top-level family separately for generic user text carriers.
    #[must_use]
    pub fn render_envelopes(&self) -> Vec<String> {
        self.classified_envelopes()
            .into_iter()
            .map(|(_, text)| text)
            .collect()
    }

    /// Render separate envelopes for each authority without merging origins.
    #[must_use]
    pub fn classified_envelopes(&self) -> Vec<(crate::ContextAuthority, String)> {
        self.described_envelopes()
            .into_iter()
            .map(|envelope| (envelope.authority, envelope.text))
            .collect()
    }

    /// Render canonical envelopes while retaining their typed kind and path.
    /// The metadata is for inspection; it does not change payload authority.
    #[must_use]
    pub fn described_envelopes(&self) -> Vec<crate::RenderedDiscoveryEnvelope> {
        self.described_envelopes_at(crate::UnixMicros::default())
    }

    /// Render one admitted discovery receipt using its immutable journal clock.
    #[must_use]
    pub fn described_envelopes_at(
        &self,
        time: crate::UnixMicros,
    ) -> Vec<crate::RenderedDiscoveryEnvelope> {
        use crate::{DiscoveryEnvelopeSource, RenderedDiscoveryEnvelope};

        let mut envelopes = Vec::new();
        self.append_skill_envelopes(&mut envelopes, crate::ContextAuthority::System, time);
        for workdir in &self.workdirs {
            let text = crate::WORKDIR_PAYLOAD_ENVELOPE
                .render_attributed(
                    &[
                        ("tool", workdir.tool.clone()),
                        ("status", workdir.status.clone()),
                    ],
                    &crate::visible_escape_metadata(&workdir.path),
                )
                .expect("workdir fields follow the shared registry");
            envelopes.push(RenderedDiscoveryEnvelope {
                authority: crate::ContextAuthority::ToolData,
                source: DiscoveryEnvelopeSource::ShellWorkdir,
                // The configured identity keys receipts, but only the visible
                // tool alias belongs in model context.
                text: crate::WORKDIR_PAYLOAD_ENVELOPE.with_time(text, time),
            });
        }
        for authority in [
            crate::ContextAuthority::User,
            crate::ContextAuthority::ToolData,
        ] {
            self.append_skill_envelopes(&mut envelopes, authority, time);
        }
        for item in &self.items {
            if let Some(path) = item.identity.strip_prefix("agents:") {
                let diff = self
                    .instruction_diffs
                    .as_ref()
                    .and_then(|diffs| diffs.get(&item.identity));
                let body = diff.map(|diff| diff.body.as_str()).or_else(|| {
                    (!self.is_legacy_instruction_marker(item)).then_some(item.content.as_str())
                });
                envelopes.push(RenderedDiscoveryEnvelope {
                    authority: item.authority,
                    source: if let Some(dir) = &item.applies_to {
                        DiscoveryEnvelopeSource::ScopedAgentsMd {
                            directory: dir.clone(),
                        }
                    } else {
                        DiscoveryEnvelopeSource::AgentsMd {
                            path: path.to_owned(),
                        }
                    },
                    text: crate::AGENTS_MD_PAYLOAD_ENVELOPE.with_time(
                        render_instruction(
                            item,
                            path,
                            body,
                            self.updated.contains(&item.identity),
                            diff.is_some(),
                        ),
                        time,
                    ),
                });
            }
        }
        envelopes
    }

    fn append_skill_envelopes(
        &self,
        envelopes: &mut Vec<crate::RenderedDiscoveryEnvelope>,
        authority: crate::ContextAuthority,
        time: crate::UnixMicros,
    ) {
        use std::fmt::Write as _;

        use crate::{DiscoveryEnvelopeSource, RenderedDiscoveryEnvelope};

        let mut skills = String::new();
        let mut notices = String::new();
        for item in self.items.iter().filter(|item| item.authority == authority) {
            let updated = self.updated.contains(&item.identity);
            if let Some(name) = item.identity.strip_prefix("skill:") {
                if self.notice_only && updated {
                    let _ = writeln!(notices, "* `{name}`");
                    continue;
                }
                let marker = if updated { " (updated)" } else { "" };
                let _ = writeln!(skills, "* `{name}`{marker} - {}", item.content);
            }
        }
        if !skills.is_empty() {
            envelopes.push(RenderedDiscoveryEnvelope {
                authority,
                source: DiscoveryEnvelopeSource::Skills,
                text: crate::SKILLS_PAYLOAD_ENVELOPE
                    .with_time(crate::SKILLS_PAYLOAD_ENVELOPE.render(&skills), time),
            });
        }
        if !notices.is_empty() {
            let family = crate::SKILLS_PAYLOAD_ENVELOPE;
            let text = family
                .render_attributed(&[("updated", "true".into())], &notices)
                .expect("registered skills update");
            envelopes.push(RenderedDiscoveryEnvelope {
                authority,
                source: DiscoveryEnvelopeSource::Skills,
                text: family.with_time(text, time),
            });
        }
    }
}

fn render_instruction(
    item: &DiscoveryContextItem,
    path: &str,
    body: Option<&str>,
    updated: bool,
    diff: bool,
) -> String {
    let (label, value) = item
        .applies_to
        .as_deref()
        .map_or(("path", path), |dir| ("applies_to", dir));
    let mut attributes = vec![(label, crate::visible_escape_metadata(value))];
    if updated {
        attributes.push(("updated", "true".to_owned()));
    }
    if diff {
        attributes.push(("format", "diff".to_owned()));
    }
    crate::AGENTS_MD_PAYLOAD_ENVELOPE
        .render_optional_payload(&attributes, &Default::default(), body)
        .expect("discovery attributes follow the shared registry")
}
