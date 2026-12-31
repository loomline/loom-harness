use super::*;

#[tokio::test]
async fn reload_picks_up_package_install_file_edits_and_remove() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/reload-pkg");
    write_package_source(
        &source,
        PackageSourceSpec {
            name: "reload-pkg",
            version: "1.0.0",
            requires: &["tool:register"],
            skills: &["skills/reload-skill.md"],
            prompts: &["prompts/reload-prompt.md"],
            main_lua: r#"
loom.register_tool{
  name = "reload_tool",
  description = "Reload tool",
  execute = function(args, ctx) return "loaded" end,
}
"#,
        },
    );
    write_file(
        &source.join("skills/reload-skill.md"),
        "---\nname: reload-skill\ndescription: Reload skill\n---\nSkill v1.\n",
    );
    write_file(
        &source.join("prompts/reload-prompt.md"),
        "---\ndescription: Reload prompt\n---\nPrompt v1 $1.\n",
    );

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    assert!(session.resources().skill("reload-skill").is_none());
    assert!(session.resources().template("reload-prompt").is_none());
    assert!(!session.reload_extensions());

    install_project(&workspace, &source).await;
    assert!(session.reload_extensions());
    assert_eq!(
        session
            .resources()
            .skill("reload-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Skill v1."
    );
    assert_eq!(
        session.run_command("reload-prompt", "now").await.unwrap(),
        "Prompt v1 now."
    );
    #[cfg(feature = "scripting")]
    assert!(
        tool_names(&session).contains(&"reload_tool".to_string()),
        "{:?}",
        tool_names(&session)
    );
    assert!(!session.reload_extensions(), "reload is idempotent");

    write_file(
        &source.join("prompts/reload-prompt.md"),
        "---\ndescription: Reload prompt\n---\nPrompt v2 $1.\n",
    );
    write_file(
        &source.join("skills/reload-skill.md"),
        "---\nname: reload-skill\ndescription: Reload skill\n---\nSkill v2.\n",
    );
    install_project(&workspace, &source).await;
    assert!(session.reload_extensions());
    assert_eq!(
        session.run_command("reload-prompt", "now").await.unwrap(),
        "Prompt v2 now."
    );
    assert_eq!(
        session
            .resources()
            .skill("reload-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Skill v2."
    );
    assert!(!session.reload_extensions());

    let removed = project_manager(&workspace)
        .remove(PackageScope::Project, "reload-pkg")
        .unwrap();
    assert_eq!(removed.name, "reload-pkg");
    assert!(session.reload_extensions());
    assert!(session.resources().skill("reload-skill").is_none());
    assert!(session.resources().template("reload-prompt").is_none());
    #[cfg(feature = "scripting")]
    assert!(!tool_names(&session).contains(&"reload_tool".to_string()));
    assert!(!session.reload_extensions());
}

#[tokio::test]
async fn installed_package_discovery_selects_one_active_version() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/versioned");
    write_package_source(
        &source,
        PackageSourceSpec {
            name: "versioned",
            version: "0.2.0",
            requires: &["tool:register"],
            skills: &["s.md"],
            prompts: &[],
            main_lua: r#"
loom.register_tool{
  name = "versioned_tool",
  execute = function(args, ctx) return "old" end,
}
loom.register_tool{
  name = "stale_only_tool",
  execute = function(args, ctx) return "stale" end,
}
"#,
        },
    );
    write_file(
        &source.join("s.md"),
        "---\nname: versioned-skill\ndescription: Old\n---\nOld body.\n",
    );
    install_project(&workspace, &source).await;

    write_package_source(
        &source,
        PackageSourceSpec {
            name: "versioned",
            version: "0.10.0",
            requires: &["tool:register"],
            skills: &["s.md"],
            prompts: &[],
            main_lua: r#"
loom.register_tool{
  name = "versioned_tool",
  execute = function(args, ctx) return "new" end,
}
"#,
        },
    );
    write_file(
        &source.join("s.md"),
        "---\nname: versioned-skill\ndescription: New\n---\nNew body.\n",
    );
    project_manager(&workspace)
        .update(PackageScope::Project, Some("versioned"), &Consent::new())
        .await
        .unwrap();
    assert!(
        workspace
            .join(".loom/packages/versioned/0.2.0/manifest.toml")
            .is_file(),
        "previous generation is retained on disk"
    );

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    let skill = session
        .resources()
        .skill("versioned-skill")
        .expect("active version skill");
    assert_eq!(skill.read_body_sync().unwrap(), "New body.");
    let errors = session.take_extension_errors();
    assert!(
        errors.is_empty(),
        "retained previous generation must not be reported unlocked: {errors:?}"
    );
    #[cfg(feature = "scripting")]
    {
        let names = tool_names(&session);
        assert!(names.contains(&"versioned_tool".to_string()), "{names:?}");
        assert!(!names.contains(&"stale_only_tool".to_string()), "{names:?}");
    }
}

#[tokio::test]
async fn lockfile_pins_active_installed_package_version() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/locked");
    write_package_source(
        &source,
        PackageSourceSpec {
            name: "locked",
            version: "1.0.0",
            requires: &["tool:register"],
            skills: &["s.md"],
            prompts: &[],
            main_lua: "loom.register_tool{ name = \"locked_tool\", execute = function(args, ctx) return \"1.0.0\" end }\n",
        },
    );
    write_file(
        &source.join("s.md"),
        "---\nname: locked-skill\ndescription: Locked\n---\nLocked body.\n",
    );
    install_project(&workspace, &source).await;

    // A newer version directory that is not in the lockfile is unlocked and
    // cannot win over the pinned installed version.
    let newer = workspace.join(".loom/packages/locked/2.0.0");
    write_package_source(
        &newer,
        PackageSourceSpec {
            name: "locked",
            version: "2.0.0",
            requires: &["tool:register"],
            skills: &["s.md"],
            prompts: &[],
            main_lua: "loom.register_tool{ name = \"latest_only_tool\", execute = function(args, ctx) return \"2.0.0\" end }\n",
        },
    );
    write_file(
        &newer.join("s.md"),
        "---\nname: locked-skill\ndescription: Latest\n---\nLatest body.\n",
    );

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    let skill = session
        .resources()
        .skill("locked-skill")
        .expect("locked version skill");
    assert_eq!(skill.read_body_sync().unwrap(), "Locked body.");
    #[cfg(feature = "scripting")]
    {
        let names = tool_names(&session);
        assert!(names.contains(&"locked_tool".to_string()), "{names:?}");
        assert!(
            !names.contains(&"latest_only_tool".to_string()),
            "{names:?}"
        );
    }
    let errors = session.take_extension_errors();
    let joined = errors.join("\n");
    assert!(joined.contains("unlocked"), "{joined}");
    assert!(joined.contains("2.0.0"), "{joined}");
}

#[tokio::test]
async fn tampered_installed_package_is_skipped_with_visible_diagnostic() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/tamper-pkg");
    write_package_source(
        &source,
        PackageSourceSpec {
            name: "tamper-pkg",
            version: "1.0.0",
            requires: &["tool:register"],
            skills: &["s.md"],
            prompts: &[],
            main_lua: "-- tamper package\n",
        },
    );
    write_file(
        &source.join("s.md"),
        "---\nname: tamper-skill\ndescription: Tamper\n---\nTamper body.\n",
    );
    install_project(&workspace, &source).await;

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    assert_eq!(
        session
            .resources()
            .skill("tamper-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Tamper body."
    );

    let installed = workspace.join(".loom/packages/tamper-pkg/1.0.0");
    write_file(
        &installed.join("s.md"),
        "---\nname: tamper-skill\ndescription: Tamper\n---\nTampered body.\n",
    );
    assert!(session.reload_extensions());
    assert!(session.resources().skill("tamper-skill").is_none());
    let errors = session.take_extension_errors();
    let joined = errors.join("\n");
    assert!(joined.contains("digest mismatch"), "{joined}");
    assert!(joined.contains("tamper-pkg"), "{joined}");

    // Mutating commands fail on the inconsistent installed tree instead of
    // overwriting the lockfile.
    let error = project_manager(&workspace)
        .remove(PackageScope::Project, "tamper-pkg")
        .unwrap_err();
    assert!(error.to_string().contains("digest mismatch"), "{error}");
}

#[cfg(feature = "scripting")]
fn lifecycle_stages(session: &CodingSession) -> Vec<(String, Option<String>)> {
    session
        .load_session()
        .unwrap()
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            loom_session::EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace.starts_with("extension:") && namespace.ends_with(":lifecycle") => {
                let stage = data["stage"].as_str().unwrap_or("").to_string();
                let reason = data["reason"].as_str().map(str::to_string);
                Some((stage, reason))
            }
            _ => None,
        })
        .collect()
}

#[cfg(feature = "scripting")]
fn lifecycle_script(prefix: &str, tool: &str) -> String {
    format!(
        r#"
loom.append_entry{{ namespace = "lifecycle", data = {{ stage = "{prefix}_load" }} }}
loom.on("session_start", function(ev)
  loom.append_entry{{ namespace = "lifecycle", data = {{ stage = "{prefix}_start", reason = ev.reason }} }}
end)
loom.on("session_shutdown", function(ev)
  loom.append_entry{{ namespace = "lifecycle", data = {{ stage = "{prefix}_shutdown", reason = ev.reason }} }}
end)
loom.register_tool{{
  name = "{tool}",
  execute = function(args, ctx) return "{prefix}" end,
}}
"#
    )
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn package_add_and_remove_run_reload_lifecycle_in_order() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    write_file(
        &workspace.join(".loom/extensions/lifecycle.lua"),
        &lifecycle_script("ws", "ws_lifecycle_tool"),
    );
    let source = dir.path().join("source/life-pkg");
    write_file(
        &source.join("manifest.toml"),
        "name = \"life-pkg\"\nversion = \"1.0.0\"\nrequires = [\"session:write\", \"event:subscribe\", \"hook:register\", \"tool:register\"]\n",
    );
    write_file(
        &source.join("main.lua"),
        &lifecycle_script("pkg", "pkg_lifecycle_tool"),
    );

    let (mut session, _provider) = session_with(&workspace, test_config(true));
    assert_eq!(
        lifecycle_stages(&session),
        vec![
            ("ws_load".to_string(), None),
            ("ws_start".to_string(), Some("initial".to_string())),
        ]
    );

    install_project(&workspace, &source).await;
    assert!(session.reload_extensions());
    assert_eq!(
        lifecycle_stages(&session)[2..],
        [
            ("ws_load".to_string(), None),
            ("pkg_load".to_string(), None),
            ("ws_shutdown".to_string(), Some("reload".to_string())),
            ("ws_start".to_string(), Some("reload".to_string())),
            ("pkg_start".to_string(), Some("reload".to_string())),
        ]
    );
    let names = tool_names(&session);
    assert!(
        names.contains(&"ws_lifecycle_tool".to_string()),
        "{names:?}"
    );
    assert!(
        names.contains(&"pkg_lifecycle_tool".to_string()),
        "{names:?}"
    );

    project_manager(&workspace)
        .remove(PackageScope::Project, "life-pkg")
        .unwrap();
    assert!(session.reload_extensions());
    let stages = lifecycle_stages(&session);
    assert_eq!(
        stages[7..],
        [
            ("ws_load".to_string(), None),
            ("ws_shutdown".to_string(), Some("reload".to_string())),
            ("pkg_shutdown".to_string(), Some("reload".to_string())),
            ("ws_start".to_string(), Some("reload".to_string())),
        ]
    );
    let names = tool_names(&session);
    assert!(
        names.contains(&"ws_lifecycle_tool".to_string()),
        "{names:?}"
    );
    assert!(
        !names.contains(&"pkg_lifecycle_tool".to_string()),
        "{names:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn linked_package_is_discovered_in_place_and_reloads_source_edits() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let source = dir.path().join("source/linked-dev");
    write_file(
        &source.join("manifest.toml"),
        "name = \"linked-dev\"\nversion = \"1.0.0\"\nskills = [\"skills/linked.md\"]\nthemes = [\"themes/linked-theme.json\"]\n",
    );
    write_file(&source.join("main.lua"), "-- linked\n");
    write_file(
        &source.join("skills/linked.md"),
        "---\nname: linked-skill\ndescription: Linked\n---\nLinked v1.\n",
    );
    write_file(
        &source.join("themes/linked-theme.json"),
        "{\"name\":\"linked-theme\"}\n",
    );

    project_manager(&workspace)
        .link_local(
            PackageScope::Project,
            "linked-dev",
            &source,
            &LinkOptions::new().with_developer_mode(true),
            &Consent::new(),
        )
        .unwrap();
    assert!(!workspace.join(".loom/packages/linked-dev").exists());

    let mut config = test_config(true);
    config.trust_project = true;
    let (mut session, _provider) = session_with(&workspace, config);
    assert_eq!(
        session
            .resources()
            .skill("linked-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Linked v1."
    );
    assert!(session.resources().theme("linked-theme").is_some());
    assert!(session.take_extension_errors().is_empty());

    write_file(
        &source.join("skills/linked.md"),
        "---\nname: linked-skill\ndescription: Linked\n---\nLinked v2.\n",
    );
    assert!(session.reload_extensions());
    assert_eq!(
        session
            .resources()
            .skill("linked-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Linked v2."
    );

    project_manager(&workspace)
        .unlink_local(PackageScope::Project, "linked-dev")
        .unwrap();
    assert!(session.reload_extensions());
    assert!(session.resources().skill("linked-skill").is_none());
}
