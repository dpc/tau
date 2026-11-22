use super::*;

#[test]
fn wire_rejects_skill_prefix_inconsistent_with_source_size() {
    for (len, total) in [
        (2, 1),
        (1, 2),
        (MAX_SKILL_CONTENT_BYTES + 1, MAX_SKILL_CONTENT_BYTES + 1),
    ] {
        let wire = serde_json::json!({"bytes": vec![0; len], "total_bytes": total});
        assert!(serde_json::from_value::<SkillPrefix>(wire).is_err());
    }
}
