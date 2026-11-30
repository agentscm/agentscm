/// A repository skill: one Stop-enforced review gate, its procedure in the repository.
pub(crate) fn local_bundle(path: &str) -> LocalBundle {
    let mut m: Value = serde_json::from_slice(include_bytes!(
        "../../src/skill_workflow/supported/pr_gate/v1/skill.json"
    ))
    .unwrap();
    m["name"] = "style-review".into();
    m["summary"] = "Review the diff against STYLE.md.".into();
    m["parameters"] = serde_json::json!([]);
    m["skill"] = serde_json::json!({"entrypoint": "skills/style-review/SKILL.md", "resources": []});
    m["gates"] = serde_json::json!([{"id": "style_review",
            "plain": "A different session reviews the diff against STYLE.md.",
            "evidence": [{"kind": "independent_review"}], "by": "reviewer",
            "min_assurance": "self_reported", "enforce": ["stop"]}]);
    LocalBundle {
        path: path.into(),
        manifest: m.to_string(),
        procedure: "Read STYLE.md and the diff; list every violation.\n".into(),
    }
}
