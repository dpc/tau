//! Model-facing discovery snapshots and canonical delivery receipts.

#[cfg(test)]
mod tests;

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
    /// Updated identities are notices rather than the historical full updates.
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
        use std::fmt::Write as _;

        use crate::{DiscoveryEnvelopeSource, RenderedDiscoveryEnvelope};

        let mut envelopes = Vec::new();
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
            crate::ContextAuthority::System,
            crate::ContextAuthority::User,
            crate::ContextAuthority::ToolData,
        ] {
            let mut skills = String::from("\n");
            let mut notices = String::from("\n");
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
            if skills.len() > 1 {
                envelopes.push(RenderedDiscoveryEnvelope {
                    authority,
                    source: DiscoveryEnvelopeSource::Skills,
                    text: crate::SKILLS_PAYLOAD_ENVELOPE
                        .with_time(crate::SKILLS_PAYLOAD_ENVELOPE.render(&skills), time),
                });
            }
            if notices.len() > 1 {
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
        for item in &self.items {
            if let Some(path) = item.identity.strip_prefix("agents:") {
                let (label, value) = item
                    .applies_to
                    .as_ref()
                    .map_or(("path", path), |dir| ("applies_to", dir.as_str()));
                let mut attributes = vec![(label, crate::visible_escape_metadata(value))];
                if self.updated.contains(&item.identity) {
                    attributes.push(("updated", "true".to_owned()));
                }
                let mut body = format!("\n{}", item.content);
                if !body.ends_with('\n') {
                    body.push('\n');
                }
                if item.applies_to.is_none()
                    && self.notice_only
                    && self.updated.contains(&item.identity)
                {
                    body.clear();
                }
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
                        crate::AGENTS_MD_PAYLOAD_ENVELOPE
                            .render_attributed(&attributes, &body)
                            .expect("discovery attributes follow the shared registry"),
                        time,
                    ),
                });
            }
        }
        envelopes
    }
}
