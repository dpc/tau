//! Producer-local file registry; neither paths nor live bodies are recovered
//! from a wire declaration. Drop it on disconnect, unload or supersession.

use std::io;
use std::path::{Path, PathBuf};

use tau_proto::skill_catalog::{
    CatalogFailure, CatalogFailureReason, CatalogId, CatalogInstruction, CatalogSkill,
    CatalogTarget, EntryId, MAX_CATALOG_BYTES, SkillCatalog, SkillPrefix, SkillRead,
    SkillReadError, SkillReadReply, SkillSample,
};
use tau_proto::{DiscoveryFrontmatterDiagnostic, ObservationId};

use crate::instructions::agents_files_from_roots;
use crate::{
    DiagnosticKind, LoadedSkillContent, MAX_SKILL_CONTENT_BYTES, SkillDiagnostic, SkillDir,
    discover_skill_paths_with_diagnostics, load_skill_from_content, read_file_bytes,
    read_skill_discovery_content, skill_modified_time,
};

/// Metadata to declare and the separate private read authority for this scan.
pub struct OwnedCatalog {
    /// Complete replacement snapshot. Contains no live skill bodies.
    catalog: SkillCatalog,
    /// Stable entry slots holding only producer-resolved paths.
    paths: Vec<PathBuf>,
    /// Ordinary traversal and loading notices for the producer to report.
    diagnostics: Vec<SkillDiagnostic>,
}

impl OwnedCatalog {
    /// Scan skill and instruction roots in order. Do not resolve collisions:
    /// a refresh of another source can expose any of these entries.
    pub fn scan(
        target: CatalogTarget,
        dirs: &[SkillDir],
        instruction_roots: impl IntoIterator<Item = PathBuf>,
    ) -> Result<Self, CatalogFailure> {
        let mut owner = Self::new(target);
        for dir in dirs {
            let (paths, diagnostics) = discover_skill_paths_with_diagnostics(&dir.path);
            owner.diagnostics.extend(diagnostics);
            for path in paths {
                owner.capture(&path, dir.add_to_prompt_by_default, dir.source_precedence);
            }
        }
        let mut instruction_bytes = 0;
        for file in agents_files_from_roots(instruction_roots) {
            instruction_bytes += file.content.len() as u64;
            if MAX_CATALOG_BYTES < instruction_bytes {
                return Err(CatalogFailure {
                    target: owner.catalog.target,
                    reason: CatalogFailureReason::OverBudget,
                });
            }
            owner.catalog.instructions.push(CatalogInstruction {
                reference_path: file.file_path,
                display_path: file.display_path,
                content: file.content,
            });
        }
        owner.finish()
    }

    /// Register only a producer's explicitly packaged guides, without
    /// enumerating nearby files, HOME or the working directory.
    pub fn packaged(
        target: CatalogTarget,
        paths: &[PathBuf],
        advertise_by_default: bool,
    ) -> Result<Self, CatalogFailure> {
        let mut owner = Self::new(target);
        for path in paths {
            owner.capture(path, advertise_by_default, None);
        }
        owner.finish()
    }

    fn finish(self) -> Result<Self, CatalogFailure> {
        if let Err(reason) = self.catalog.check_size() {
            return Err(CatalogFailure {
                target: self.catalog.target,
                reason,
            });
        }
        Ok(self)
    }

    fn new(target: CatalogTarget) -> Self {
        Self {
            catalog: SkillCatalog {
                id: CatalogId(ObservationId::random()),
                target,
                skills: Vec::new(),
                instructions: Vec::new(),
                frontmatter_diagnostics: Vec::new(),
            },
            paths: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    fn capture(&mut self, path: &Path, advertise: bool, source_precedence: Option<u32>) {
        let resolved = match path.canonicalize() {
            Ok(path) => path,
            Err(error) => {
                self.diagnostics.push(SkillDiagnostic {
                    path: path.to_owned(),
                    kind: DiagnosticKind::Skipped,
                    message: format!("failed to resolve skill: {error}"),
                });
                return;
            }
        };
        let content = match read_skill_discovery_content(&resolved) {
            Ok(content) => content,
            Err(diagnostic) => {
                self.diagnostics.push(diagnostic);
                return;
            }
        };
        let (skill, diagnostics) = load_skill_from_content(&content.raw, path);
        for diagnostic in diagnostics {
            if diagnostic.kind == DiagnosticKind::Frontmatter {
                self.catalog
                    .frontmatter_diagnostics
                    .push(DiscoveryFrontmatterDiagnostic {
                        file_path: diagnostic.path,
                        message: diagnostic.message,
                    });
            } else {
                self.diagnostics.push(diagnostic);
            }
        }
        let Some(skill) = skill else { return };
        let sample = content
            .prepare()
            .map_or(SkillSample::Unavailable, |prepared| {
                SkillSample::Available {
                    fingerprint: *prepared.discovery_fingerprint().as_bytes(),
                    warning: prepared.frontmatter_warning,
                }
            });
        self.catalog.skills.push(CatalogSkill {
            entry: EntryId(self.paths.len() as u64),
            modified: skill_modified_time(&resolved),
            reference_path: resolved.clone(),
            name: skill.name,
            description: skill.description,
            visibility: skill.visibility,
            add_to_prompt: skill.add_to_prompt || (advertise && !skill.add_to_prompt_explicit),
            user_invocable: skill.user_invocable,
            disable_model_invocation: skill.disable_model_invocation,
            argument_hint: skill.argument_hint,
            source_precedence,
            sample,
        });
        self.paths.push(resolved);
    }

    /// Return the transmissible snapshot without exposing the read registry.
    pub fn declaration(&self) -> &SkillCatalog {
        &self.catalog
    }

    /// Return non-frontmatter notices for the existing producer notice channel.
    pub fn diagnostics(&self) -> &[SkillDiagnostic] {
        &self.diagnostics
    }

    /// Read the current prefix through an installed slot, echoing the request.
    /// The caller must first select the active owner on the correct connection.
    pub fn read(&self, request: SkillRead) -> SkillReadReply {
        let outcome = if request.catalog != self.catalog.id {
            Err(SkillReadError::UnknownCatalog)
        } else {
            usize::try_from(request.entry.0)
                .ok()
                .and_then(|i| self.paths.get(i))
                .ok_or(SkillReadError::UnknownEntry)
                .and_then(|path| read_prefix(path).map_err(|_| SkillReadError::Unreadable))
        };
        SkillReadReply { request, outcome }
    }
}

fn read_prefix(path: &Path) -> std::io::Result<SkillPrefix> {
    let (bytes, truncated, size) = read_file_bytes(path, MAX_SKILL_CONTENT_BYTES)?;
    // If an edit raced fstat, prefer the bytes actually observed: the extra
    // byte proves truncation, but a short complete read needs no size notice.
    let total = if truncated {
        size.max(bytes.len() as u64 + 1)
    } else {
        bytes.len() as u64
    };
    SkillPrefix::new(bytes, total).map_err(io::Error::other)
}

impl From<&SkillPrefix> for LoadedSkillContent {
    fn from(prefix: &SkillPrefix) -> Self {
        Self {
            raw: String::from_utf8_lossy(prefix.bytes()).into_owned(),
            truncated: prefix.total_bytes() > prefix.bytes().len() as u64,
            total_bytes: prefix.total_bytes(),
        }
    }
}
