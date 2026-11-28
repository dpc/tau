//! Validate owner-sampled discovery without opening foreign pathnames.

use tau_proto::skill_catalog::{CatalogTarget, SkillCatalog};
use tau_skills::owned_catalog::OwnedCatalog;

use super::*;
use crate::discovery::SkillAddress;

impl Harness {
    /// Capture the harness user's ordinary skills and instructions once. Their
    /// provenance comes from this call site, never from a peer's declaration.
    pub(super) fn capture_user_instructions(&mut self, home: &Path) {
        let target = CatalogTarget::Session {
            session_id: self.session_runtime.current_session_id.clone(),
        };
        let mut warnings = Vec::new();
        let files = tau_skills::instructions::user_agents_files(home, |path, message| {
            warnings.push((path.to_owned(), message))
        })
        .map(|(file, directory)| {
            (
                tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::User,
                    file_path: file.file_path,
                    display_path: Some(file.display_path),
                    content: file.content,
                },
                directory,
            )
        });
        let files = self.validate_scoped_instruction_files(harness_connection_id(), files, 0, 0);
        for (path, warning) in warnings {
            self.emit_context_frontmatter_warning(&path, &warning);
        }
        let capture = OwnedCatalog::scan(target, &tau_skills::user_skill_dirs(home), []);
        let skills = match capture {
            Ok(owner) => {
                for diagnostic in owner.diagnostics() {
                    self.emit_info_important(&format!(
                        "{}: {}",
                        diagnostic.path.display(),
                        diagnostic.message
                    ));
                }
                self.catalog_inputs(harness_connection_id(), owner.declaration().clone(), true)
                    .0
            }
            Err(error) => {
                self.emit_info_important(&format!(
                    "user skill discovery failed: {:?}",
                    error.reason
                ));
                Vec::new()
            }
        };
        let discovery = &mut self.prompt_coordination.context_discovery;
        replace_discovery_source(
            &mut discovery.skill_candidates,
            &mut discovery.skills,
            &mut discovery.agents_files,
            harness_connection_id(),
            skills,
            files,
        );
    }

    /// The outer declaration owns lifecycle correlation. Do not consume an
    /// inner declaration with another installation target or ambiguous slots.
    pub(super) fn peer_catalog_inputs(
        &mut self,
        source: &tau_proto::ConnectionId,
        target: CatalogTarget,
        catalog: Option<Box<SkillCatalog>>,
        legacy: Vec<tau_proto::DiscoverySkillCandidate>,
        files: Vec<tau_proto::DiscoveryAgentsFile>,
        diagnostics: Vec<tau_proto::DiscoveryFrontmatterDiagnostic>,
    ) -> Option<ValidatedDiscoverySnapshot> {
        if !legacy.is_empty() {
            self.emit_info_important(&format!(
                "ignored path-only skills from {source}; update its skill producer"
            ));
        }
        if let Some(catalog) = catalog {
            if !tau_proto::skill_catalog::supported_by(self.runtime_io.bus.protocol_version(source))
                || catalog.target != target
                || catalog.check_size().is_err()
            {
                self.emit_info_important(&format!(
                    "rejected unbound discovery catalog from {source}"
                ));
                return None;
            }
            let mut entries = HashSet::new();
            if catalog
                .skills
                .iter()
                .any(|skill| !entries.insert(skill.entry))
            {
                self.emit_info_important(&format!(
                    "rejected duplicate discovery slot from {source}"
                ));
                return None;
            }
            return Some(self.catalog_inputs(source, *catalog, false));
        }
        // Old peers can still supply captured project instructions, not skills.
        for diagnostic in diagnostics.into_iter().take(MAX_DISCOVERY_SNAPSHOT_ITEMS) {
            self.emit_context_frontmatter_warning(&diagnostic.file_path, &diagnostic.message);
        }
        Some((
            Vec::new(),
            self.validate_instruction_files(
                source,
                files
                    .into_iter()
                    .filter(|file| file.scope == tau_proto::DiscoveryScope::Other),
                0,
                0,
            ),
        ))
    }

    fn catalog_inputs(
        &mut self,
        owner: &tau_proto::ConnectionId,
        catalog: SkillCatalog,
        local: bool,
    ) -> ValidatedDiscoverySnapshot {
        let scope = if local {
            tau_proto::DiscoveryScope::User
        } else {
            tau_proto::DiscoveryScope::Other
        };
        let owner_name = self.authenticated_source_name(owner);
        let diagnostics = catalog
            .frontmatter_diagnostics
            .len()
            .min(MAX_DISCOVERY_SNAPSHOT_ITEMS);
        for diagnostic in catalog.frontmatter_diagnostics.iter().take(diagnostics) {
            self.emit_context_frontmatter_warning(&diagnostic.file_path, &diagnostic.message);
        }
        let mut skills = Vec::new();
        if diagnostics + catalog.skills.len() + catalog.instructions.len()
            > MAX_DISCOVERY_SNAPSHOT_ITEMS
        {
            self.emit_info_important(&format!("discovery snapshot from {owner} truncated after {MAX_DISCOVERY_SNAPSHOT_ITEMS} items"));
        }
        let skill_count = catalog
            .skills
            .len()
            .min(MAX_DISCOVERY_SNAPSHOT_ITEMS - diagnostics);
        for skill in catalog.skills.into_iter().take(skill_count) {
            if !skill.reference_path.is_absolute()
                || tau_skills::skill_name_validation_message(skill.name.as_str()).is_some()
                || tau_skills::truncate_description(&skill.description) != skill.description
            {
                self.emit_info_important(&format!(
                    "skipped invalid discovery candidate `{}` from {owner}",
                    skill.name
                ));
                continue;
            }
            let address = (!local).then(|| SkillAddress {
                owner: owner.clone(),
                catalog: catalog.id,
                entry: skill.entry,
            });
            skills.push((
                skill.name,
                DiscoveredSkill {
                    scope,
                    visibility: skill.visibility,
                    source_id: owner.clone(),
                    description: skill.description,
                    source: DiscoveredSkillSource::Catalog {
                        owner_name: owner_name.clone(),
                        path: skill.reference_path,
                        address,
                        sample: skill.sample,
                        precedence: if local { skill.source_precedence } else { None },
                    },
                    add_to_prompt: skill.add_to_prompt,
                    user_invocable: skill.user_invocable,
                    disable_model_invocation: skill.disable_model_invocation,
                    argument_hint: skill.argument_hint,
                    modified: skill.modified,
                },
            ));
        }
        let files = catalog
            .instructions
            .into_iter()
            .map(|file| tau_proto::DiscoveryAgentsFile {
                scope,
                file_path: file.reference_path,
                display_path: Some(file.display_path),
                content: file.content,
            });
        let files = self.validate_instruction_files(owner, files, diagnostics + skill_count, 0);
        (skills, files)
    }
}
