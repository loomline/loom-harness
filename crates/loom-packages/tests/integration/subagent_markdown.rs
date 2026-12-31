use loom_packages::parse_subagent_definition;

#[test]
fn parses_markdown_json_and_toml_subagent_definitions() {
    let dir = tempfile::tempdir().unwrap();

    let md_path = dir.path().join("md-worker.md");
    std::fs::write(
        &md_path,
        "---\ndescription: markdown worker\nthoughtLevel: low\ntimeoutMs: 0\n---\nHandle docs.\n",
    )
    .unwrap();
    let md_def = parse_subagent_definition(&md_path).unwrap();
    assert_eq!(md_def.name, "md-worker");
    assert_eq!(md_def.description, "markdown worker");
    assert_eq!(md_def.thought_level.as_deref(), Some("low"));
    assert_eq!(md_def.timeout_ms, Some(0));
    assert_eq!(md_def.prompt.as_deref(), Some("Handle docs."));

    let nested_dir = dir.path().join("nested-agent");
    std::fs::create_dir_all(&nested_dir).unwrap();
    let nested_md = nested_dir.join("agent.md");
    std::fs::write(&nested_md, "---\ndescription: nested\n---\nNested body.").unwrap();
    let nested_def = parse_subagent_definition(&nested_md).unwrap();
    assert_eq!(nested_def.name, "nested-agent");

    let json_path = dir.path().join("json-worker.json");
    std::fs::write(
        &json_path,
        r#"{"name":"json-worker","description":"json","maxTurns":3}"#,
    )
    .unwrap();
    let json_def = parse_subagent_definition(&json_path).unwrap();
    assert_eq!(json_def.name, "json-worker");
    assert_eq!(json_def.max_turns, Some(3));

    let toml_path = dir.path().join("toml-worker.toml");
    std::fs::write(
        &toml_path,
        "name = \"toml-worker\"\ndescription = \"toml\"\nread_only = true\n",
    )
    .unwrap();
    let toml_def = parse_subagent_definition(&toml_path).unwrap();
    assert_eq!(toml_def.name, "toml-worker");
    assert!(toml_def.read_only);

    let bad_md = dir.path().join("bad-worker.md");
    std::fs::write(&bad_md, "---\nmaxTurns: 0\n---\nInvalid.").unwrap();
    assert!(parse_subagent_definition(&bad_md).is_err());
}
