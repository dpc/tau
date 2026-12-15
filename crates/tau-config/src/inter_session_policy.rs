//! Session-level peer review, advisory notices, and directional access policy.

use std::path::Path;

use globset::{GlobBuilder, GlobMatcher};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Rules anchored at either endpoint of the logical send.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Permissions {
    /// Anchor on the sender.
    pub outgoing: Option<Vec<crate::trace_policy::ProjectPairRule>>,
    /// Anchor on the recipient.
    pub incoming: Option<Vec<crate::trace_policy::ProjectPairRule>>,
}

/// Session-wide policy for bare-message receiving and remote-session access.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct InterSessionPolicy {
    /// Obsolete review setting, accepted for configuration compatibility.
    pub review_direct_messages: bool,
    /// Optional advisory text attached to every outgoing cross-session message.
    pub outgoing_notice: Option<tau_proto::InterSessionNotice>,
    /// Optional recipient-local advisory text attached to every incoming
    /// cross-session message.
    pub incoming_notice: Option<tau_proto::InterSessionNotice>,
    /// Directional grants and constraints.
    pub permissions: Permissions,
    /// Symmetric grant and constraint on the remote project.
    pub allow_project_roots: Option<Vec<ProjectRootGlob>>,
    /// Optional denylist whose matches always veto access.
    pub deny_project_roots: Option<Vec<ProjectRootGlob>>,
}

impl Default for InterSessionPolicy {
    fn default() -> Self {
        Self {
            review_direct_messages: true,
            permissions: Default::default(),
            outgoing_notice: None,
            incoming_notice: None,
            allow_project_roots: None,
            deny_project_roots: None,
        }
    }
}

impl InterSessionPolicy {
    /// Evaluate a logical send from this harness.
    pub fn outgoing(&self, local: &Path, remote: &Path) -> bool {
        self.allows(local, remote, remote)
    }
    /// Evaluate a logical send to this harness.
    pub fn incoming(&self, local: &Path, remote: &Path) -> bool {
        self.allows(remote, local, remote)
    }
    fn allows(&self, sender: &Path, recipient: &Path, remote: &Path) -> bool {
        let matches = |patterns: &Vec<ProjectRootGlob>| {
            patterns.iter().any(|pattern| pattern.matches(remote))
        };
        if self.deny_project_roots.as_ref().is_some_and(matches) {
            return false;
        }
        crate::trace_policy::permits_pair(
            sender,
            recipient,
            self.permissions.outgoing.as_deref().unwrap_or_default(),
            self.permissions.incoming.as_deref().unwrap_or_default(),
            self.allow_project_roots.as_ref().map(matches),
        )
    }
}

/// One validated glob matched against a canonical absolute project root.
#[derive(Clone, Debug)]
pub struct ProjectRootGlob {
    /// Authored absolute glob retained for serialization and diagnostics.
    pattern: String,
    /// Compiled path matcher with separators treated literally.
    matcher: GlobMatcher,
}

impl ProjectRootGlob {
    /// Compiles one absolute globset-grammar project-root pattern.
    pub fn new(pattern: String) -> Result<Self, String> {
        if !pattern.starts_with('/') {
            return Err(
                "inter-session project-root globs must be absolute and start with `/`".to_owned(),
            );
        }
        let matcher = GlobBuilder::new(&pattern)
            .literal_separator(true)
            .backslash_escape(true)
            .build()
            .map_err(|error| {
                format!("invalid inter-session project-root glob `{pattern}`: {error}")
            })?
            .compile_matcher();
        Ok(Self { pattern, matcher })
    }

    /// Returns whether this glob matches the supplied canonical project root.
    #[must_use]
    pub fn matches(&self, project_root: &Path) -> bool {
        self.matcher.is_match(project_root)
    }

    /// Returns the authored glob.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.pattern
    }
}

impl PartialEq for ProjectRootGlob {
    fn eq(&self, other: &Self) -> bool {
        self.pattern == other.pattern
    }
}

impl Eq for ProjectRootGlob {}

impl Serialize for ProjectRootGlob {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.pattern)
    }
}

impl<'de> Deserialize<'de> for ProjectRootGlob {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::new(String::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests;
