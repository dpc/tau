//! Bounded discovery of instructions on the filesystem that owns the roots.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::{collections as path_std_collections, io as path_std_io};

const MAX_AGENTS_FILE_BYTES: u64 = 1024 * 1024;

/// Sampled instructions with separate canonical identity and discovery
/// spelling.
pub struct DiscoveredAgentsFile {
    /// Resolved identity used for deduplication and model context.
    pub file_path: PathBuf,
    /// Original discovered path, retained only for user-facing display.
    pub display_path: PathBuf,
    /// Bounded contents read through the discovered path.
    pub content: String,
}

/// Capture eligible instruction files in root order, deduplicated by local
/// identity.
pub fn discover_agents_files_from_roots(
    roots: impl IntoIterator<Item = PathBuf>,
) -> Vec<DiscoveredAgentsFile> {
    agents_files_from_roots(roots).collect()
}

/// Stream sampled instructions so callers can budget retained bytes across
/// roots.
pub fn agents_files_from_roots(
    roots: impl IntoIterator<Item = PathBuf>,
) -> impl Iterator<Item = DiscoveredAgentsFile> {
    let mut seen = path_std_collections::HashSet::new();
    roots
        .into_iter()
        .flat_map(|dir| agents_file_candidates(&dir))
        .filter_map(move |candidate| {
            let metadata = fs::metadata(&candidate).ok()?;
            if !metadata.is_file() || MAX_AGENTS_FILE_BYTES < metadata.len() {
                return None;
            }
            let content = read_agents_file(&candidate).ok()?;
            if content.trim().is_empty() {
                return None;
            }

            let file_path = candidate
                .canonicalize()
                .unwrap_or_else(|_| candidate.clone());
            if !seen.insert(file_path.clone()) {
                return None;
            }
            Some(DiscoveredAgentsFile {
                file_path,
                display_path: candidate,
                content,
            })
        })
}

fn read_agents_file(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut limited = file.by_ref().take(MAX_AGENTS_FILE_BYTES + 1);
    let mut content = String::new();
    limited.read_to_string(&mut content)?;
    if MAX_AGENTS_FILE_BYTES < content.len() as u64 {
        return Err(path_std_io::Error::other("AGENTS file exceeds safety cap"));
    }
    Ok(content)
}

fn agents_file_candidates(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut candidates = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_agents_file_name)
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|path| agents_file_sort_key(path));
    candidates
}

fn is_agents_file_name(name: &str) -> bool {
    name == "AGENTS.md" || (name.starts_with("AGENTS.") && name.ends_with(".md"))
}

fn agents_file_sort_key(path: &Path) -> (u8, String) {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let rank = if name == "AGENTS.md" { 0 } else { 1 };
    (rank, name.to_owned())
}

/// Return instruction roots in project-ancestor order.
pub fn ancestor_agents_roots(cwd: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for dir in ancestor_dirs(cwd) {
        dirs.push(dir.clone());
        dirs.push(dir.join(".agents.local"));
    }
    dirs
}

/// Return explicit user instruction roots in precedence order.
pub fn user_agents_roots(home: &Path) -> Vec<PathBuf> {
    vec![
        home.join(".config").join("agents"),
        home.join(".config").join("agents.local"),
        home.join(".agents"),
        home.join(".agents.local"),
    ]
}

/// Return project ancestor roots, excluding the owner's explicit user roots.
/// Compare roots rather than files: a link inside a project remains a project
/// observation even when a user root also links to that file.
pub fn project_agents_roots(cwd: Option<&Path>, home: Option<&Path>) -> Vec<PathBuf> {
    let users = home
        .map(|path| path.canonicalize().unwrap_or_else(|_| path.to_owned()))
        .as_deref()
        .map(user_agents_roots)
        .unwrap_or_default();
    cwd.into_iter()
        .flat_map(ancestor_agents_roots)
        .filter(|root| !users.contains(root))
        .collect()
}

/// Return ancestors from the outermost directory through `cwd`.
pub fn ancestor_dirs(cwd: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut current = cwd.to_path_buf();
    loop {
        dirs.push(current.clone());
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent.to_path_buf();
    }
    dirs.reverse();
    dirs
}
