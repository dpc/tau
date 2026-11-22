//! Shell-host discovery with independently captured user and project scopes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use tau_proto::{DiscoveryAgentsFile, DiscoverySkillCandidate};
use tau_skills::instructions::{
    discover_agents_files_from_roots, project_agents_roots, user_agents_roots,
};
use tau_skills::{SkillDir, SkillDiscovery};

use crate::{
    DiscoveryScan, discovery_skill_candidate, project_skill_dirs, push_skill_diagnostic_requests,
};

#[cfg(test)]
mod tests;

/// One shell source's stable user contribution and explicit project scan
/// inputs.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct DiscoverySource {
    /// User instructions and candidates captured once for this source
    /// lifecycle.
    user: CapturedScope,
    /// Home boundary used to exclude user roots from project skill discovery.
    home: Option<PathBuf>,
}

/// Parsed candidates plus wire metadata sampled on the shell's execution host.
#[derive(serde::Serialize, serde::Deserialize)]
struct CapturedScope {
    /// Complete ordered candidates needed for cross-scope name resolution.
    skills: SkillDiscovery,
    /// Canonical source paths and timestamps captured even for hidden
    /// candidates.
    wire_skills: BTreeMap<PathBuf, DiscoverySkillCandidate>,
    /// Ordered instruction contents sampled from this scope's roots.
    agents_files: Vec<DiscoveryAgentsFile>,
}

impl CapturedScope {
    /// Scan one scope without prematurely discarding skill collision
    /// candidates.
    fn scan(
        skill_dirs: &[SkillDir],
        agents_roots: Vec<PathBuf>,
        scope: tau_proto::DiscoveryScope,
    ) -> Self {
        let skills = SkillDiscovery::scan(skill_dirs);
        let wire_skills = skills
            .candidates()
            .map(|(skill, modified)| {
                (
                    skill.file_path.clone(),
                    discovery_skill_candidate(skill.clone(), modified, scope),
                )
            })
            .collect();
        let agents_files = discover_agents_files_from_roots(agents_roots)
            .into_iter()
            .map(|file| DiscoveryAgentsFile {
                scope,
                file_path: file.file_path,
                display_path: Some(file.display_path),
                content: file.content,
            })
            .collect();
        Self {
            skills,
            wire_skills,
            agents_files,
        }
    }
}

impl DiscoverySource {
    /// Serialize original user observations, without sampling any live files.
    pub(crate) fn retained_user_state(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        ciborium::into_writer(self, &mut bytes).expect("captured user discovery is serializable");
        bytes
    }

    /// Restore source-owned user observations without filesystem access.
    pub(crate) fn from_retained_user_state(bytes: &[u8]) -> Result<Self, String> {
        let source: Self = ciborium::from_reader(bytes)
            .map_err(|error| format!("invalid retained user discovery: {error}"))?;
        if source
            .user
            .skills
            .candidates()
            .any(|(skill, _)| !source.user.wire_skills.contains_key(&skill.file_path))
        {
            return Err(
                "invalid retained user discovery: missing candidate wire metadata".to_owned(),
            );
        }
        Ok(source)
    }

    /// All sampled user candidates, including those hidden by collisions.
    pub(crate) fn user_candidates(&self) -> Vec<DiscoverySkillCandidate> {
        self.user
            .skills
            .candidates()
            .map(|(skill, _)| self.user.wire_skills[&skill.file_path].clone())
            .collect()
    }

    /// Capture no ambient inputs for an isolated harness fixture.
    pub(crate) fn empty() -> Self {
        Self {
            user: CapturedScope::scan(&[], Vec::new(), tau_proto::DiscoveryScope::User),
            home: None,
        }
    }
    /// Capture user roots once, preserving their existing discovery lifecycle.
    pub(crate) fn new(home: Option<PathBuf>) -> Self {
        let user = CapturedScope::scan(
            &home
                .as_deref()
                .map(tau_skills::user_skill_dirs)
                .unwrap_or_default(),
            home.as_deref().map(user_agents_roots).unwrap_or_default(),
            tau_proto::DiscoveryScope::User,
        );
        Self { user, home }
    }

    /// Replace project inputs from an explicit workdir, without rereading
    /// users.
    ///
    /// An absent project scope produces user-only discovery. Callers own
    /// workdir availability validation and reporting; this scanner
    /// preserves existing optional-file skip rules.
    pub(crate) fn scan_project(
        &self,
        session_id: tau_proto::SessionId,
        cwd: Option<&Path>,
    ) -> DiscoveryScan {
        let project_dirs = project_skill_dirs(cwd, self.home.as_deref());
        let project = CapturedScope::scan(
            &project_dirs,
            project_agents_roots(cwd, self.home.as_deref()),
            tau_proto::DiscoveryScope::Other,
        );
        let resolved = SkillDiscovery::resolve([&project.skills, &self.user.skills]);
        let skills = resolved
            .skills
            .into_iter()
            .map(|skill| {
                project
                    .wire_skills
                    .get(&skill.file_path)
                    .or_else(|| self.user.wire_skills.get(&skill.file_path))
                    .expect("resolved skill belongs to a captured scope")
                    .clone()
            })
            .collect();
        // A legacy harness selects the first (user) row. An owner-aware
        // harness discards it and still needs the independent project row.
        let agents_files = self
            .user
            .agents_files
            .iter()
            .chain(&project.agents_files)
            .cloned()
            .collect();
        let (malformed, ordinary): (Vec<_>, Vec<_>) = resolved
            .diagnostics
            .into_iter()
            .partition(|diagnostic| diagnostic.kind == tau_skills::DiagnosticKind::Frontmatter);
        let frontmatter_diagnostics = malformed
            .into_iter()
            .map(|diagnostic| tau_proto::DiscoveryFrontmatterDiagnostic {
                file_path: diagnostic.path,
                message: diagnostic.message,
            })
            .collect();
        let mut diagnostics = Vec::new();
        push_skill_diagnostic_requests(&mut diagnostics, ordinary);
        DiscoveryScan {
            snapshot: tau_proto::ExtensionSessionDiscoverySnapshotDeclared {
                frontmatter_diagnostics,
                session_id,
                skills,
                agents_files,
            },
            diagnostics,
        }
    }
}
