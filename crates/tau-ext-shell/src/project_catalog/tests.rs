use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use tau_proto::skill_catalog::{
    CatalogFailureReason, CatalogReport, CatalogTarget, EntryId, SkillRead, SkillReadError,
    SkillReadReply, SkillSample,
};
use tau_skills::owned_catalog::OwnedCatalog;
use tau_skills::{LoadedSkillContent, MAX_SKILL_CONTENT_BYTES};

use super::scan_project_catalog;

fn target() -> CatalogTarget {
    CatalogTarget::Agent {
        session_id: "session".parse().expect("session"),
        agent_id: "agent".parse().expect("agent"),
        agent_initialization_id: "attempt".parse().expect("attempt"),
        workdir_key: Some(tau_proto::AgentMetadataKey::new("ext_shell_cwd")),
        refresh_id: Some(4),
    }
}

#[test]
fn project_catalog_excludes_user_roots_and_preserves_hidden_candidates() {
    let temp = tempfile::tempdir().expect("tempdir");
    let home = temp.path();
    let cwd = home.join("project");
    for root in [
        home.join(".agents"),
        cwd.join(".agents"),
        cwd.join(".agents.local"),
    ] {
        fs::create_dir_all(root.join("skills")).expect("skill root");
        fs::write(
            root.join("skills/shared.md"),
            "---\ndescription: shared\n---\nbody",
        )
        .expect("skill file");
    }
    fs::create_dir(home.join(".agents.local")).expect("user root");
    fs::write(
        home.join(".agents.local/AGENTS.md"),
        "private user instructions",
    )
    .expect("user instructions");
    fs::write(cwd.join("AGENTS.md"), "project instructions").expect("project instructions");
    let home_alias = home.join("alias");
    symlink(home, &home_alias).expect("symlink HOME");
    let owner =
        scan_project_catalog(target(), Some(&cwd), Some(&home_alias)).expect("project scan");
    let canonical_cwd = cwd.canonicalize().expect("canonical project cwd");
    let catalog = owner.declaration();
    assert_eq!(catalog.skills.len(), 2);
    assert_ne!(catalog.skills[0].entry, catalog.skills[1].entry);
    assert!(
        catalog
            .skills
            .iter()
            .all(|skill| skill.reference_path.starts_with(&canonical_cwd) && skill.add_to_prompt)
    );
    assert!(
        catalog
            .instructions
            .iter()
            .any(|file| file.content == "project instructions")
    );
    assert!(
        !catalog
            .instructions
            .iter()
            .any(|file| file.content == "private user instructions")
    );
    let mut bytes = Vec::new();
    ciborium::into_writer(
        &Ok::<_, &tau_proto::skill_catalog::CatalogFailure>(catalog),
        &mut bytes,
    )
    .expect("encode catalog");
    assert_eq!(
        catalog,
        &ciborium::from_reader::<CatalogReport, _>(bytes.as_slice())
            .expect("decode report")
            .expect("successful report")
    );
}

#[test]
fn packaged_catalog_reads_live_bounded_bytes_only_from_its_scan() {
    let temp = tempfile::tempdir().expect("tempdir");
    let guide = temp.path().join("guide.md");
    fs::write(
        &guide,
        "---\ndescription: guide\n---\nbody\n<!-- hidden -->\n",
    )
    .expect("write guide");
    let paths = std::slice::from_ref(&guide);
    let owner = OwnedCatalog::packaged(target(), paths, false).expect("package scan");
    let catalog = owner.declaration();
    let skill = &catalog.skills[0];
    let request = SkillRead {
        request_id: 3,
        catalog: catalog.id,
        entry: skill.entry,
    };
    let reply = owner.read(request);
    assert_eq!(reply.request, request);
    let content = LoadedSkillContent::from(&reply.outcome.expect("live read"))
        .prepare()
        .expect("prepare guide");
    assert!(content.body.contains("hidden"));
    assert!(!content.model_body.contains("hidden"));
    assert_eq!(
        skill.sample,
        SkillSample::Available {
            fingerprint: *content.discovery_fingerprint().as_bytes(),
            warning: None
        }
    );

    fs::write(&guide, vec![0xff; MAX_SKILL_CONTENT_BYTES + 1]).expect("replace guide");
    let reply = owner.read(request);
    let mut wire = Vec::new();
    ciborium::into_writer(&reply, &mut wire).expect("encode reply");
    assert!(wire.len() < MAX_SKILL_CONTENT_BYTES + 256);
    let reply: SkillReadReply = ciborium::from_reader(wire.as_slice()).expect("decode reply");
    assert_eq!(reply.request, request);
    let prefix = reply.outcome.expect("live prefix");
    assert_eq!(prefix.bytes().len(), MAX_SKILL_CONTENT_BYTES);
    assert_eq!(prefix.total_bytes(), MAX_SKILL_CONTENT_BYTES as u64 + 1);
    assert!(LoadedSkillContent::from(&prefix).truncated);
    assert_eq!(
        owner
            .read(SkillRead {
                entry: EntryId(42),
                ..request
            })
            .outcome,
        Err(SkillReadError::UnknownEntry)
    );
    let replacement = OwnedCatalog::packaged(target(), paths, false).expect("rescan package");
    assert_eq!(
        replacement.read(request).outcome,
        Err(SkillReadError::UnknownCatalog)
    );
    fs::remove_file(&guide).expect("delete guide");
    assert_eq!(owner.read(request).outcome, Err(SkillReadError::Unreadable));
}

#[test]
fn missing_or_oversized_workdir_scan_returns_correlated_failure_not_empty_catalog() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path().join("work");
    let scan = || scan_project_catalog(target(), Some(&cwd), Some(temp.path()));
    let failure = scan().err().expect("missing cwd");
    assert_eq!(failure.target, target());
    assert_eq!(failure.reason, CatalogFailureReason::SourceUnavailable);
    fs::create_dir(&cwd).expect("workdir");
    assert!(scan().expect("empty cwd").declaration().skills.is_empty());
    scan_project_catalog(
        target(),
        Some(&cwd),
        Some(&temp.path().join("missing-home")),
    )
    .expect("absent HOME does not prevent project scans");
    let permissions = fs::metadata(&cwd).expect("workdir metadata").permissions();
    fs::set_permissions(&cwd, fs::Permissions::from_mode(0o111)).expect("execute-only cwd");
    if fs::read_dir(&cwd).is_err() {
        assert_eq!(
            scan().err().expect("cannot list cwd").reason,
            CatalogFailureReason::SourceUnavailable
        );
    }
    fs::set_permissions(&cwd, permissions).expect("restore permissions");
    // The four individually valid instructions fit exactly in 4 MiB; the
    // encoded declaration also includes their paths and framing.
    for n in 0..4 {
        fs::write(cwd.join(format!("AGENTS.{n}.md")), "x".repeat(1024 * 1024))
            .expect("instruction");
    }
    let failure = scan().err().expect("over budget");
    assert_eq!(failure.target, target());
    assert_eq!(failure.reason, CatalogFailureReason::OverBudget);
}
