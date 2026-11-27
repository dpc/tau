//! Snapshot records for skills and AGENTS.md files announced by extensions
//! during session init.

use std::borrow::Cow;
use std::path::PathBuf;
use std::time::SystemTime;

use tau_proto::skill_catalog::{CatalogId, EntryId, SkillSample};

use crate::harness::user_skill_invocation::read_user_invoked_skill_body;

/// Ephemeral address minted on one connection. Never restore it from history.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SkillAddress {
    /// Actual publishing connection, independent of the display path.
    pub owner: tau_proto::ConnectionId,
    /// Fresh scan identity.
    pub catalog: CatalogId,
    /// Opaque slot in that scan.
    pub entry: EntryId,
}

/// Where a discovered skill's Markdown source lives.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum DiscoveredSkillSource {
    /// Candidate sampled on the owning filesystem. Only the local harness
    /// capture may omit the read address and open its path.
    Catalog {
        owner_name: Option<tau_proto::ExtensionName>,
        path: PathBuf,
        address: Option<SkillAddress>,
        sample: SkillSample,
        precedence: Option<u32>,
    },
    /// A Tau built-in skill embedded into the harness binary.
    BuiltIn { content: Cow<'static, str> },
}

impl DiscoveredSkillSource {
    #[cfg(test)]
    pub(crate) fn local_fixture(path: PathBuf) -> Self {
        let sample = tau_skills::read_skill_file_prefix(&path, tau_skills::MAX_SKILL_CONTENT_BYTES)
            .ok()
            .and_then(|v| v.prepare().ok())
            .map_or(SkillSample::Unavailable, |v| SkillSample::Available {
                fingerprint: *v.discovery_fingerprint().as_bytes(),
                warning: v.frontmatter_warning,
            });
        Self::Catalog {
            owner_name: None,
            path,
            address: None,
            sample,
            precedence: None,
        }
    }
    #[cfg(test)]
    pub(crate) fn file_path(&self) -> Option<&std::path::Path> {
        match self {
            Self::Catalog { path, .. } => Some(path.as_path()),
            Self::BuiltIn { .. } => None,
        }
    }

    pub(crate) fn label(&self) -> String {
        match self {
            Self::Catalog { path, .. } => path.display().to_string(),
            Self::BuiltIn { .. } => "built-in skill".to_owned(),
        }
    }

    pub(crate) fn sample(&self) -> Result<(blake3::Hash, Option<String>), String> {
        if let Self::Catalog { sample, .. } = self {
            return match sample {
                SkillSample::Unavailable => Err("owner could not prepare the skill".into()),
                SkillSample::Available {
                    fingerprint,
                    warning,
                } => Ok(((*fingerprint).into(), warning.clone())),
            };
        }
        read_user_invoked_skill_body(self)
            .map(|body| (body.discovery_fingerprint(), body.frontmatter_warning))
    }

    pub(crate) fn precedence(&self) -> Option<u32> {
        match self {
            Self::Catalog { precedence, .. } => *precedence,
            _ => None,
        }
    }
}

/// A skill discovered by an extension or bundled into Tau.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DiscoveredSkill {
    /// Original file-loader scope; built-in source identity takes precedence.
    pub(crate) scope: tau_proto::DiscoveryScope,
    /// Role policy sampled at discovery, never refreshed by a live body read.
    pub(crate) visibility: tau_proto::ContextVisibility,
    pub(crate) source_id: tau_proto::ConnectionId,
    pub(crate) description: String,
    pub(crate) source: DiscoveredSkillSource,
    pub(crate) add_to_prompt: bool,
    pub(crate) user_invocable: bool,
    pub(crate) disable_model_invocation: bool,
    /// Optional argument synopsis shown by interactive completion.
    pub(crate) argument_hint: Option<String>,
    pub(crate) modified: Option<SystemTime>,
}

/// One AGENTS.md file discovered by an extension.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DiscoveredAgentsFile {
    /// Workdir selector resolved only during harness user-root capture.
    pub(crate) applies_to: Option<PathBuf>,
    /// Original instruction-loader scope.
    pub(crate) scope: tau_proto::DiscoveryScope,
    /// Extension owning the sampled instructions.
    pub(crate) source_id: tau_proto::ConnectionId,
    /// Canonical identity used by validation and model context.
    pub(crate) file_path: PathBuf,
    /// Optional discovery spelling used only by the UI.
    pub(crate) display_path: Option<PathBuf>,
    /// Bounded sampled instruction contents.
    pub(crate) content: String,
}
