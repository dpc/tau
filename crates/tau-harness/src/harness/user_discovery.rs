//! Activity-driven discovery on the harness host. One physical scan serves
//! all agents; only loads and agents at an ordinary checkpoint wait for it.

use std::thread;

use tau_proto::skill_catalog::{CatalogFailure, CatalogTarget};
use tau_skills::SkillDir;
use tau_skills::instructions::user_agents_roots;
use tau_skills::owned_catalog::OwnedCatalog;

use super::discovery_refresh::{DISCOVERY_FRESHNESS, DISCOVERY_REFRESH_TIMEOUT};
use super::extension_activation::InstructionBudget;
use super::*;

#[derive(Default)]
pub(super) struct UserDiscovery {
    /// Startup-selected roots; absent when no roots were selected.
    roots: Option<UserDiscoveryRoots>,
    /// Checked only on activity, never scheduled as a wakeup.
    pub(super) next_scan: Option<Instant>,
    /// Occupied until the physical worker returns, even after a timeout.
    running: bool,
    /// Only an outstanding scan contributes a runtime deadline.
    pub(super) deadline: Option<Instant>,
    /// Role-neutral, validated inputs for adoption at individual checkpoints.
    inputs: ValidatedDiscoverySnapshot,
    /// Advances only when the shared source actually changes.
    pub(super) generation: u64,
}

/// Host user roots selected once for startup and later refreshes.
#[derive(Clone)]
struct UserDiscoveryRoots {
    /// Home directory for expanding `~/` instruction selectors.
    home: Option<PathBuf>,
    /// Ordered instruction roots, including built-in home locations.
    instructions: Vec<PathBuf>,
    /// Ordered skill roots, one `skills/` directory per instruction root.
    skills: Vec<SkillDir>,
}

impl UserDiscoveryRoots {
    fn new(home: Option<PathBuf>, ambient: bool, extra: impl IntoIterator<Item = PathBuf>) -> Self {
        let defaults = home.as_deref().filter(|_| ambient);
        let mut instructions = defaults.map(user_agents_roots).unwrap_or_default();
        let mut skills = defaults
            .map(tau_skills::user_skill_dirs)
            .unwrap_or_default();
        for path in extra {
            if instructions.contains(&path) {
                continue;
            }
            skills.push(SkillDir {
                path: path.join("skills"),
                add_to_prompt_by_default: false,
                source_precedence: Some(0),
            });
            instructions.push(path);
        }
        Self {
            home,
            instructions,
            skills,
        }
    }
}

/// Independent instruction and skill budgets match configured startup.
pub(crate) struct UserScan {
    files: Vec<DiscoveredAgentsFile>,
    notices: Vec<(Option<PathBuf>, String)>,
    catalog: Result<OwnedCatalog, CatalogFailure>,
}

impl UserScan {
    fn read(roots: &UserDiscoveryRoots, target: CatalogTarget) -> Self {
        let mut notices = Vec::new();
        let mut selector_warnings = Vec::new();
        let files = tau_skills::instructions::user_agents_files(
            roots.home.as_deref(),
            &roots.instructions,
            |path, text| selector_warnings.push((Some(path.to_owned()), text)),
        )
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
        let files = super::extension_activation::validated_instruction_files(
            harness_connection_id(),
            files,
            InstructionBudget::Stream,
            |path, text| notices.push((path.map(Path::to_owned), text)),
        );
        notices.extend(selector_warnings);
        Self {
            files,
            notices,
            catalog: OwnedCatalog::scan(target, &roots.skills, []),
        }
    }
}

impl Harness {
    fn user_scan_target(&self) -> CatalogTarget {
        CatalogTarget::Session {
            session_id: self.session_runtime.current_session_id.clone(),
        }
    }

    /// Seed the baseline before startup role preflight and retain its exact
    /// roots.
    pub(super) fn capture_user_roots(
        &mut self,
        home: Option<PathBuf>,
        ambient: bool,
        extra: impl IntoIterator<Item = PathBuf>,
    ) {
        let roots = UserDiscoveryRoots::new(home, ambient, extra);
        if roots.instructions.is_empty() {
            return;
        }
        let scan = UserScan::read(&roots, self.user_scan_target());
        self.prompt_coordination.context_discovery.user.roots = Some(roots);
        self.install_user_scan(scan, true);
    }

    #[cfg(test)]
    pub(super) fn capture_user_instructions(&mut self, home: &Path) {
        self.capture_user_roots(Some(home.to_owned()), true, []);
    }

    fn install_user_scan(&mut self, scan: UserScan, startup: bool) {
        for (path, text) in scan.notices {
            if let Some(path) = path {
                self.emit_context_frontmatter_warning(&path, &text);
            } else {
                self.emit_info_important(&text);
            }
        }
        let successful = scan.catalog.is_ok();
        let skills = match scan.catalog {
            Ok(owner) => {
                for d in owner.diagnostics() {
                    self.emit_info_important(&format!("{}: {}", d.path.display(), d.message));
                }
                self.catalog_inputs(harness_connection_id(), owner.declaration().clone(), true)
                    .0
            }
            Err(error) => {
                self.emit_info_important(&format!(
                    "user skill discovery failed: {:?}",
                    error.reason
                ));
                self.prompt_coordination
                    .context_discovery
                    .user
                    .inputs
                    .0
                    .clone()
            }
        };
        let state = &mut self.prompt_coordination.context_discovery;
        state.user.next_scan = Some(
            Instant::now()
                + if successful {
                    DISCOVERY_FRESHNESS
                } else {
                    DISCOVERY_REFRESH_TIMEOUT
                },
        );
        let inputs = (skills, scan.files);
        if state.user.inputs == inputs {
            return;
        }
        replace_discovery_source(
            &mut state.skill_candidates,
            &mut state.skills,
            &mut state.agents_files,
            harness_connection_id(),
            inputs.0.clone(),
            inputs.1.clone(),
        );
        state.user.inputs = inputs;
        state.user.generation = state
            .user
            .generation
            .checked_add(1)
            .expect("user discovery generation exhausted");
        if !startup && effective_skills(&state.skills) != state.session_skills.skills {
            self.publish_session_skills_projection();
        }
    }

    /// Start or join one scan. A timed-out worker stays charged until it exits.
    pub(super) fn join_user_scan_if_due(&mut self) -> bool {
        let target = self.user_scan_target();
        let user = &mut self.prompt_coordination.context_discovery.user;
        if user.running {
            return user.deadline.is_some();
        }
        let now = Instant::now();
        if !user.next_scan.is_some_and(|next| next <= now) {
            return false;
        }
        let Some(roots) = user.roots.clone() else {
            return false;
        };
        let tx = self.runtime_io.tx.clone();
        match thread::Builder::new()
            .name("tau-user-discovery".into())
            .spawn(move || {
                let scan = UserScan::read(&roots, target);
                let _ = tx.send(HarnessEvent::Command(HarnessCommand::UserDiscoveryScanned(
                    Box::new(scan),
                )));
            }) {
            Ok(_) => {
                user.running = true;
                user.deadline = Some(now + DISCOVERY_REFRESH_TIMEOUT);
                true
            }
            Err(e) => {
                user.next_scan = Some(now + DISCOVERY_REFRESH_TIMEOUT);
                self.emit_info_important(&format!("user discovery worker unavailable: {e}"));
                false
            }
        }
    }

    /// Fork only this active agent's inputs, retaining all other source slots.
    pub(super) fn prepare_user_checkpoint(&mut self, id: &tau_proto::AgentId, wait_for_user: bool) {
        let state = &mut self.prompt_coordination.context_discovery;
        let mut pending = state.frozen_agents[id].clone();
        pending.publishing_revision = None;
        pending.retained_install = None;
        pending.superseded_refreshes.clear();
        for source in pending.workdir_sources.values_mut() {
            source.refresh = None;
        }
        pending.revision = pending
            .revision
            .checked_add(1)
            .expect("discovery revision exhausted");
        pending.user_refresh_revision = Some(pending.revision);
        if wait_for_user {
            pending.waiting_on.insert(harness_connection_id().clone());
        }
        state.pending_agents.insert(id.clone(), pending);
        self.adopt_user_inputs(id);
    }

    fn adopt_user_inputs(&mut self, id: &tau_proto::AgentId) {
        let state = &mut self.prompt_coordination.context_discovery;
        let pending = state
            .pending_agents
            .get_mut(id)
            .expect("user checkpoint exists");
        if pending.user_generation != state.user.generation {
            replace_discovery_source(
                &mut pending.skill_candidates,
                &mut pending.skills,
                &mut pending.agents_files,
                harness_connection_id(),
                state.user.inputs.0.clone(),
                state.user.inputs.1.clone(),
            );
            pending.user_generation = state.user.generation;
        }
    }

    fn finish_user_checkpoint(&mut self, id: &tau_proto::AgentId) {
        if let Err(error) = self.finalize_agent_discovery(id) {
            self.fail_agent_initialization(id, &error.to_string());
        }
    }

    /// Settle cached-baseline adoptions unless a newer scan now owns them.
    pub(super) fn adopt_ready_user_checkpoints(&mut self) {
        if self
            .prompt_coordination
            .context_discovery
            .user
            .deadline
            .is_none()
        {
            self.release_user_waiters();
        }
    }

    fn release_user_waiters(&mut self) {
        let ids: Vec<_> = self
            .prompt_coordination
            .context_discovery
            .pending_agents
            .iter()
            .filter(|(_, p)| p.waiting_on.contains(harness_connection_id()))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(pending) = self
                .prompt_coordination
                .context_discovery
                .pending_agents
                .get_mut(&id)
                && pending.waiting_on.remove(harness_connection_id())
            {
                self.adopt_user_inputs(&id);
                self.finish_user_checkpoint(&id);
            }
        }
    }

    /// Release discovery barriers with their last good baseline on timeout.
    pub(super) fn expire_user_scan(&mut self, now: Instant) {
        let user = &mut self.prompt_coordination.context_discovery.user;
        if user.deadline.is_some_and(|deadline| deadline <= now) {
            user.deadline = None;
            user.next_scan = Some(now + DISCOVERY_REFRESH_TIMEOUT);
            self.emit_info_important("user discovery scan timed out; retaining previous inputs");
            self.release_user_waiters();
        }
    }

    /// Complete the physical worker; late results cannot replace a timed-out
    /// scan.
    pub(super) fn complete_user_scan(&mut self, scan: UserScan) {
        let user = &mut self.prompt_coordination.context_discovery.user;
        user.running = false;
        if user.deadline.take().is_some() && !self.ui_runtime.shutdown_requested {
            self.install_user_scan(scan, false);
            self.release_user_waiters();
        }
    }
}
