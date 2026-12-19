//! Small synchronous test peer for discovery state-machine oracles. The
//! separate transport test uses a real SDK runner and divergent namespaces.

use std::cell::RefCell;
use std::collections::HashMap;

use tau_proto::skill_catalog::*;

use super::*;

thread_local! {
    static FILES: RefCell<HashMap<CatalogId, Vec<PathBuf>>> = RefCell::default();
    static OWNERS: RefCell<HashMap<CatalogId, tau_proto::ConnectionId>> = RefCell::default();
    static READS: RefCell<Vec<(tau_proto::ConnectionId, SkillRead)>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn observe(frame: &RoutedFrame) {
    if let HarnessOutputMessage::SkillRead(request) = frame.frame
        && let Some(owner) = OWNERS.with_borrow(|owners| owners.get(&request.catalog).cloned())
    {
        READS.with_borrow_mut(|reads| reads.push((owner, request)));
    }
}

pub(super) fn serve(h: &mut Harness) {
    while serve_one(h) {}
}

pub(super) fn serve_one(h: &mut Harness) -> bool {
    let Some((source, request)) = READS.with_borrow_mut(Vec::pop) else {
        return false;
    };
    let path = FILES.with_borrow(|files| files[&request.catalog][request.entry.0 as usize].clone());
    let outcome = std::fs::read(path)
        .map(|mut bytes| {
            let total = bytes.len() as u64;
            bytes.truncate(MAX_SKILL_CONTENT_BYTES);
            SkillPrefix::new(bytes, total).expect("bounded fixture prefix")
        })
        .map_err(|_| SkillReadError::Unreadable);
    h.finish_skill_read(&source, SkillReadReply { request, outcome });
    true
}

fn capture(
    target: CatalogTarget,
    skills: Vec<tau_proto::DiscoverySkillCandidate>,
) -> Box<SkillCatalog> {
    let id = CatalogId(tau_proto::ObservationId::random());
    FILES.with_borrow_mut(|files| {
        files.insert(
            id,
            skills.iter().map(|skill| skill.file_path.clone()).collect(),
        )
    });
    let skills = skills
        .into_iter()
        .enumerate()
        .map(|(i, skill)| {
            let modified = skill.sampled_modified.map(|time| time.get()).map(|micros| {
                let delta = Duration::from_micros(micros.unsigned_abs());
                if 0 <= micros {
                    std::time::UNIX_EPOCH + delta
                } else {
                    std::time::UNIX_EPOCH - delta
                }
            });
            let sample =
                tau_skills::read_skill_file_prefix(&skill.file_path, MAX_SKILL_CONTENT_BYTES)
                    .ok()
                    .and_then(|prefix| prefix.prepare().ok())
                    .map_or(SkillSample::Unavailable, |body| SkillSample::Available {
                        fingerprint: *body.discovery_fingerprint().as_bytes(),
                        warning: body.frontmatter_warning,
                    });
            CatalogSkill {
                entry: EntryId(i as u64),
                reference_path: skill.file_path,
                name: skill.name,
                description: skill.description,
                visibility: skill.visibility,
                add_to_prompt: skill.add_to_prompt,
                user_invocable: skill.user_invocable,
                disable_model_invocation: skill.disable_model_invocation,
                argument_hint: skill.argument_hint,
                modified,
                source_precedence: None,
                sample,
            }
        })
        .collect();
    Box::new(SkillCatalog {
        id,
        target,
        skills,
        instructions: vec![],
        frontmatter_diagnostics: vec![],
    })
}

pub(super) fn session(
    mut declaration: tau_proto::ExtensionSessionDiscoverySnapshotDeclared,
) -> tau_proto::ExtensionSessionDiscoverySnapshotDeclared {
    if !declaration.skills.is_empty() {
        declaration.catalog = Some(capture(
            CatalogTarget::Session {
                session_id: declaration.session_id.clone(),
            },
            std::mem::take(&mut declaration.skills),
        ));
    }
    if let Some(catalog) = declaration.catalog.as_mut() {
        catalog
            .instructions
            .extend(instructions(std::mem::take(&mut declaration.agents_files)));
        catalog
            .frontmatter_diagnostics
            .append(&mut declaration.frontmatter_diagnostics);
    }
    declaration
}

pub(super) fn agent(
    mut declaration: tau_proto::ExtensionAgentDiscoverySnapshotDeclared,
    key: Option<tau_proto::AgentMetadataKey>,
) -> tau_proto::ExtensionAgentDiscoverySnapshotDeclared {
    let target = CatalogTarget::Agent {
        session_id: declaration.session_id.clone(),
        agent_id: declaration.agent_id.clone(),
        agent_initialization_id: declaration.agent_initialization_id.clone(),
        refresh_id: declaration.refresh_id,
        workdir_key: declaration
            .workdir_binding
            .as_ref()
            .map(|b| b.metadata_key.clone())
            .or(key),
    };
    declaration.catalog = Some(capture(target, std::mem::take(&mut declaration.skills)));
    let catalog = declaration.catalog.as_mut().expect("fresh fixture catalog");
    catalog.instructions = instructions(std::mem::take(&mut declaration.agents_files)).collect();
    catalog.frontmatter_diagnostics = std::mem::take(&mut declaration.frontmatter_diagnostics);
    declaration
}

fn instructions(
    files: Vec<tau_proto::DiscoveryAgentsFile>,
) -> impl Iterator<Item = CatalogInstruction> {
    files
        .into_iter()
        .filter(|file| file.scope == tau_proto::DiscoveryScope::Other)
        .map(|file| CatalogInstruction {
            display_path: file.display_path.unwrap_or_else(|| file.file_path.clone()),
            reference_path: file.file_path,
            content: file.content,
        })
}

impl Harness {
    /// Seed one known harness-local slot in manually constructed load states.
    pub(super) fn capture_fixture_user(
        &mut self,
        agent: &tau_proto::AgentId,
        skill: &tau_proto::DiscoverySkillCandidate,
    ) {
        let pending = self
            .prompt_coordination
            .context_discovery
            .pending_agents
            .get_mut(agent)
            .expect("initializing fixture agent");
        let slots = pending
            .skill_candidates
            .entry(skill.name.clone())
            .or_default();
        if slots.iter().any(|s| {
            s.scope == tau_proto::DiscoveryScope::User
                && s.source.file_path() == Some(&skill.file_path)
        }) {
            return;
        }
        let candidate = crate::discovery::DiscoveredSkill {
            scope: tau_proto::DiscoveryScope::User,
            visibility: skill.visibility.clone(),
            source_id: crate::harness::harness_connection_id().clone(),
            description: skill.description.clone(),
            source: DiscoveredSkillSource::local_fixture(skill.file_path.clone()),
            add_to_prompt: skill.add_to_prompt,
            user_invocable: skill.user_invocable,
            disable_model_invocation: skill.disable_model_invocation,
            argument_hint: skill.argument_hint.clone(),
            modified: None,
        };
        slots.push(candidate.clone());
        pending.skills.insert(skill.name.clone(), candidate);
    }

    fn fixture_version(&mut self, source: &tau_proto::ConnectionId) {
        if self.runtime_io.bus.connection(source).is_none() {
            connect_test_tool(self, source.as_str());
        }
        self.runtime_io
            .bus
            .set_protocol_version(source, tau_proto::PROTOCOL_VERSION);
    }

    pub(super) fn apply_fixture_session(
        &mut self,
        source: &tau_proto::ConnectionId,
        snapshot: tau_proto::ExtensionSessionDiscoverySnapshotDeclared,
    ) {
        self.fixture_version(source);
        let snapshot = session(snapshot);
        if let Some(catalog) = &snapshot.catalog {
            OWNERS.with_borrow_mut(|owners| owners.insert(catalog.id, source.clone()));
        }
        self.apply_session_discovery_snapshot(source, snapshot);
    }

    pub(super) fn apply_fixture_agent(
        &mut self,
        source: &tau_proto::ConnectionId,
        snapshot: tau_proto::ExtensionAgentDiscoverySnapshotDeclared,
    ) {
        self.fixture_version(source);
        let key = self
            .prompt_coordination
            .context_discovery
            .pending_agents
            .get(&snapshot.agent_id)
            .and_then(|p| p.workdir_sources.get(source))
            .map(|s| s.metadata_key.clone());
        let mut snapshot = snapshot;
        if let Some(pending) = self
            .prompt_coordination
            .context_discovery
            .pending_agents
            .get(&snapshot.agent_id)
        {
            snapshot.skills.retain(|skill| {
                !pending
                    .skill_candidates
                    .get(&skill.name)
                    .is_some_and(|slots| {
                        slots.iter().any(|local| {
                            local.scope == tau_proto::DiscoveryScope::User
                                && local.source.file_path() == Some(&skill.file_path)
                        })
                    })
            });
        }
        let snapshot = agent(snapshot, key);
        OWNERS.with_borrow_mut(|owners| {
            owners.insert(
                snapshot.catalog.as_ref().expect("fixture agent catalog").id,
                source.clone(),
            )
        });
        self.apply_agent_discovery_snapshot(source, snapshot);
        serve(self);
    }
}
