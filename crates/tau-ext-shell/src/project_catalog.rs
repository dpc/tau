//! Project-only producer for source-owned discovery. The active Protocol 29.0
//! dispatch path remains separate until the harness can install live bindings.

use std::fs;
use std::path::Path;

use tau_proto::skill_catalog::{CatalogFailure, CatalogFailureReason, CatalogTarget};
use tau_skills::instructions::{ancestor_agents_roots, user_agents_roots};
use tau_skills::owned_catalog::OwnedCatalog;

/// Capture only the shell's project contribution from its remembered workdir.
/// Home is a boundary, not a source of user files. No cwd means no project.
pub fn scan_project_catalog(
    target: CatalogTarget,
    cwd: Option<&Path>,
    home: Option<&Path>,
) -> Result<OwnedCatalog, CatalogFailure> {
    let unavailable = || CatalogFailure {
        target: target.clone(),
        reason: CatalogFailureReason::SourceUnavailable,
    };
    let resolve_workdir = |path: &Path| {
        if !path.is_absolute() {
            return Err(unavailable());
        }
        let path = path.canonicalize().map_err(|_| unavailable())?;
        fs::read_dir(&path).map_err(|_| unavailable())?;
        Ok(path)
    };
    let cwd = cwd.map(resolve_workdir).transpose()?;
    // HOME only excludes roots. Its absence must not prevent project reads.
    let home = home.map(|path| path.canonicalize().unwrap_or_else(|_| path.to_owned()));
    let (cwd, home) = (cwd.as_deref(), home.as_deref());
    let dirs = crate::project_skill_dirs(cwd, home);
    let users = home.map(user_agents_roots).unwrap_or_default();
    let roots = cwd
        .into_iter()
        .flat_map(ancestor_agents_roots)
        .filter(|root| !users.contains(root));
    OwnedCatalog::scan(target, &dirs, roots)
}

#[cfg(test)]
mod tests;
