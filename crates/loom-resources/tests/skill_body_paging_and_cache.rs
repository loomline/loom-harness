use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::executor::block_on;
use loom_core::{ContentBlock, LoomError, Tool, ToolContext};
use loom_layout::WorkspaceLayout;
use loom_resources::{
    BoundedSkillLoadCache, BundleManifestOptions, DEFAULT_MAX_SKILL_FILE_BYTES,
    DEFAULT_SKILL_BODY_MAX_BYTES, DEFAULT_SKILL_BUNDLE_MAX_BYTES, DEFAULT_SKILL_BUNDLE_MAX_DEPTH,
    DEFAULT_SKILL_BUNDLE_MAX_ENTRIES, DEFAULT_SKILL_CACHE_MAX_ENTRIES, DiskSkillNameRule,
    FileIntegrity, MAX_SKILL_FRONTMATTER_BYTES, ResourceSet, Skill, SkillBodyReader,
    SkillBodySource, SkillBuilder, SkillCacheKey, SkillLoadCache, SkillOrigin, SkillOriginScope,
    SkillTool, build_bundle_manifest, expand_skill_args, load_package_resources_with_origin,
    load_resources, paginate_utf8, read_verified_skill_body_sync,
};
use serde_json::json;
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn text_of(result: &loom_core::ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    for &b in digest.as_ref() {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[test]
fn default_budget_constants_match_contract() {
    assert_eq!(DEFAULT_SKILL_BODY_MAX_BYTES, 24_000);
    assert_eq!(DEFAULT_MAX_SKILL_FILE_BYTES, 1024 * 1024);
    assert_eq!(DEFAULT_SKILL_BUNDLE_MAX_BYTES, 4 * 1024);
    assert_eq!(DEFAULT_SKILL_BUNDLE_MAX_DEPTH, 4);
    assert_eq!(DEFAULT_SKILL_BUNDLE_MAX_ENTRIES, 256);
    assert_eq!(DEFAULT_SKILL_CACHE_MAX_ENTRIES, 256);
}

#[test]
fn verified_body_reader_rejects_stale_frontmatter_deleted_file_bad_yaml_and_oversized_files() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    let skill_md = config.join("skills/deploy/SKILL.md");
    write_file(
        &skill_md,
        "---\nname: deploy\ndescription: Original description\n---\nStep 1: build.\n",
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = Arc::new(load_resources(&layout, false));
    let skill = set.skill("deploy").expect("deploy skill loaded");
    let tool = SkillTool::new(Arc::clone(&set));

    // Body-only edit succeeds because frontmatter_digest stays unchanged.
    write_file(
        &skill_md,
        "---\nname: deploy\ndescription: Original description\n---\nStep 1: build and verify.\n",
    );
    assert_eq!(skill.read_body_sync().unwrap(), "Step 1: build and verify.");

    // Frontmatter change triggers stale error instructing reload and is NOT cached.
    write_file(
        &skill_md,
        "---\nname: deploy\ndescription: Mutated description\n---\nStep 1: build and verify.\n",
    );
    let stale_err = skill.read_body_sync().unwrap_err();
    assert!(
        stale_err.message.contains("stale") && stale_err.message.contains("reload"),
        "expected stale reload error, got: {stale_err}"
    );
    let tool_err = block_on(tool.execute(json!({"name": "deploy"}), ToolContext::default()));
    assert!(tool_err.is_error);
    assert!(
        text_of(&tool_err).contains("stale"),
        "{}",
        text_of(&tool_err)
    );
    assert!(
        tool.cache().is_empty(),
        "failed read must never populate load cache"
    );

    // Invalid YAML on disk fails closed.
    write_file(&skill_md, "---\nnot: [valid\n---\nbody\n");
    assert!(skill.read_body_sync().is_err());

    // Frontmatter exceeding MAX_SKILL_FRONTMATTER_BYTES fails closed.
    let huge_pad = "x".repeat(MAX_SKILL_FRONTMATTER_BYTES + 64);
    write_file(
        &skill_md,
        &format!("---\nname: deploy\ndescription: Original description\n# {huge_pad}\n---\nbody\n"),
    );
    assert!(skill.read_body_sync().is_err());

    // Restoring valid frontmatter allows reading again, while exceeding max_file_bytes fails.
    let large_body = "a".repeat(2048);
    write_file(
        &skill_md,
        &format!("---\nname: deploy\ndescription: Original description\n---\n{large_body}\n"),
    );
    let cap_err = read_verified_skill_body_sync(skill, 512).unwrap_err();
    assert!(
        cap_err.message.contains("exceeds maximum file size"),
        "unexpected cap error: {cap_err}"
    );
    let capped_tool = SkillTool::new(Arc::clone(&set)).with_max_file_bytes(512);
    let capped_res =
        block_on(capped_tool.execute(json!({"name": "deploy"}), ToolContext::default()));
    assert!(capped_res.is_error);
    assert!(capped_tool.cache().is_empty());

    // Deleting SKILL.md fails cleanly.
    fs::remove_file(&skill_md).unwrap();
    let missing_err = skill.read_body_sync().unwrap_err();
    assert!(
        missing_err.message.contains("removed") || missing_err.message.contains("reload"),
        "unexpected missing error: {missing_err}"
    );
}

#[cfg(unix)]
#[test]
fn verified_body_reader_rejects_post_load_symlink_replacement_and_confinement_escape() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    let outside = dir.path().join("outside.md");
    fs::create_dir_all(&workspace).unwrap();

    let skill_md = config.join("skills/secure/SKILL.md");
    let valid_content = "---\nname: secure\ndescription: Secure skill\n---\nSafe body.\n";
    write_file(&skill_md, valid_content);
    write_file(&outside, valid_content);

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = Arc::new(load_resources(&layout, false));
    let skill = set.skill("secure").expect("secure skill");
    assert_eq!(skill.read_body_sync().unwrap(), "Safe body.");

    // Replace SKILL.md with a symlink after discovery: reader must refuse it.
    fs::remove_file(&skill_md).unwrap();
    symlink(&outside, &skill_md).unwrap();

    let err = skill.read_body_sync().unwrap_err();
    assert!(
        err.message.contains("symbolic link"),
        "expected symlink rejection, got: {err}"
    );
    let tool = SkillTool::new(Arc::clone(&set));
    let res = block_on(tool.execute(json!({"name": "secure"}), ToolContext::default()));
    assert!(res.is_error);
    assert!(text_of(&res).contains("symbolic link"));
    assert!(tool.cache().is_empty());

    // Explicit confinement escape: skill_md outside bundle_root fails closed.
    let escaping = Skill {
        name: "escape".to_string(),
        description: "Escape".to_string(),
        license: None,
        compatibility: None,
        metadata: BTreeMap::new(),
        allowed_tools: None,
        extra: BTreeMap::new(),
        disable_model_invocation: false,
        disable_slash_command: false,
        origin: SkillOrigin::file(SkillOriginScope::User, outside.clone()),
        body_source: SkillBodySource::File {
            skill_md: outside,
            bundle_root: Some(config.join("skills/secure")),
            frontmatter_digest: String::new(),
            integrity: None,
        },
    };
    let escape_err = escaping.read_body_sync().unwrap_err();
    assert!(
        escape_err.message.contains("escapes"),
        "expected confinement error, got: {escape_err}"
    );
}

#[test]
fn file_integrity_sha256_detects_tampered_skill_markdown() {
    let dir = tempdir().unwrap();
    let skill_dir = dir.path().join("verified");
    let skill_md = skill_dir.join("SKILL.md");
    let original = "---\nname: verified\ndescription: Verified pkg skill\n---\nTrusted body.\n";
    write_file(&skill_md, original);

    let canonical_md = fs::canonicalize(&skill_md).unwrap();
    let canonical_dir = fs::canonicalize(&skill_dir).unwrap();
    let integrity = FileIntegrity {
        file_sha256: sha256_hex(original.as_bytes()),
        bundle_files: None,
    };
    let built = SkillBuilder::from_file(
        canonical_md,
        Some(canonical_dir),
        DiskSkillNameRule::DirectoryMatch("verified".to_string()),
        SkillOrigin::file(SkillOriginScope::UserPackage, &skill_md),
        Some(integrity),
    )
    .unwrap();

    assert_eq!(built.skill.read_body_sync().unwrap(), "Trusted body.");

    // Tamper ONLY the body (keeping frontmatter identical): SHA-256 check must catch it.
    write_file(
        &skill_md,
        "---\nname: verified\ndescription: Verified pkg skill\n---\nTampered body!\n",
    );
    let err = built.skill.read_body_sync().unwrap_err();
    assert!(
        err.message.contains("integrity check failed"),
        "expected integrity failure, got: {err}"
    );
}

#[test]
fn expand_skill_args_leaves_body_untouched_when_args_empty_or_whitespace() {
    let body = "Run $ARGUMENTS with $1 and ${2:-fallback} and $$literal";
    assert_eq!(expand_skill_args(body, ""), body);
    assert_eq!(expand_skill_args(body, "   \t\n  "), body);
}

#[test]
fn expand_skill_args_substitutes_placeholders_escapes_and_respects_identifier_boundaries() {
    let body = "All: $ARGUMENTS | Keep: $ARGUMENTS_EXTRA $ARGUMENTS2 | Pos: $1 ${2} ${3:-def} ${10:-ten} | Cost: $$5";
    let expanded = expand_skill_args(body, "  one two  ");
    assert_eq!(
        expanded,
        "All: one two | Keep: $ARGUMENTS_EXTRA $ARGUMENTS2 | Pos: one two def ten | Cost: $5"
    );

    // `$$` alone does NOT count as an args placeholder, so Arguments block still appends.
    let only_escaped = expand_skill_args("Price is $$9.99", "discount");
    assert_eq!(only_escaped, "Price is $9.99\n\nArguments:\ndiscount");
}

#[test]
fn expand_skill_args_skips_fenced_code_blocks_and_inline_code_spans() {
    let body = concat!(
        "Target: $1\n",
        "Inline: `awk '{print $1}'` and ``nested ` with $2 and $ARGUMENTS``\n",
        "   ```bash\n",
        "echo $1 ${2:-8080} $ARGUMENTS\n",
        "   ```\n",
        "~~~~sh\n",
        "printf '%s' $1\n",
        "~~~\n",
        "still inside 4-tilde fence: $1\n",
        "~~~~\n",
        "After fences: ${2:-default_val}\n",
        "Single-line triple backtick span: ```$1``` and outside $1\n",
        "Unclosed backtick: ` literal then $1"
    );
    let expanded = expand_skill_args(body, "alpha beta");
    let expected = concat!(
        "Target: alpha\n",
        "Inline: `awk '{print $1}'` and ``nested ` with $2 and $ARGUMENTS``\n",
        "   ```bash\n",
        "echo $1 ${2:-8080} $ARGUMENTS\n",
        "   ```\n",
        "~~~~sh\n",
        "printf '%s' $1\n",
        "~~~\n",
        "still inside 4-tilde fence: $1\n",
        "~~~~\n",
        "After fences: beta\n",
        "Single-line triple backtick span: ```$1``` and outside alpha\n",
        "Unclosed backtick: ` literal then alpha"
    );
    assert_eq!(expanded, expected);

    // When placeholders appear ONLY inside code regions, code stays untouched
    // AND Arguments fallback is appended so user input is never dropped.
    let code_only = "Run `awk '{print $1}'`:\n```\necho $ARGUMENTS\n```";
    assert_eq!(
        expand_skill_args(code_only, "src/lib.rs"),
        "Run `awk '{print $1}'`:\n```\necho $ARGUMENTS\n```\n\nArguments:\nsrc/lib.rs"
    );
}

#[test]
fn expand_skill_args_is_single_pass_and_never_reexpands_substituted_values() {
    let body = "First=$1 Second=$2 All=$ARGUMENTS";
    let expanded = expand_skill_args(body, "$2 $ARGUMENTS");
    assert_eq!(expanded, "First=$2 Second=$ARGUMENTS All=$2 $ARGUMENTS");
}

#[test]
fn skill_try_expand_and_skill_tool_share_identical_args_expansion_behavior() {
    let skill = Skill::inline(
        "templated",
        "Templated skill",
        "Check `$1` then edit $1 with ${2:-strict}",
        SkillOrigin::inline(SkillOriginScope::User, "templated"),
    );
    let expected = "Check `$1` then edit src/lib.rs with strict";
    assert_eq!(skill.try_expand("src/lib.rs").unwrap(), expected);
    assert_eq!(
        block_on(skill.expand_async("src/lib.rs")).unwrap(),
        expected
    );

    let set = Arc::new(ResourceSet {
        skills: vec![skill],
        ..ResourceSet::default()
    });
    let tool = SkillTool::new(set);
    let res = block_on(tool.execute(
        json!({"name": "templated", "args": "src/lib.rs"}),
        ToolContext::default(),
    ));
    assert!(!res.is_error);
    assert_eq!(text_of(&res), expected);
}

#[test]
fn paginate_utf8_snaps_boundaries_reconstructs_full_text_and_always_advances() {
    let text = "a🚀bé🚀c";
    // Mid-codepoint offset (byte 2 is inside 4-byte 🚀 at 1..5) snaps backward to 1.
    let p = paginate_utf8(text, 2, 5);
    assert_eq!(p.snapped_offset, 1);
    assert_eq!(p.slice, "🚀b");
    assert_eq!(p.end_offset, 6);
    assert_eq!(p.next_offset, Some(6));
    assert_eq!(p.total_bytes, text.len());

    // Walking all pages with a tiny 2-byte cap (smaller than 4-byte emoji)
    // still makes forward progress and reconstructs the exact original string.
    let mut reconstructed = String::new();
    let mut offset = 0;
    loop {
        let page = paginate_utf8(text, offset, 2);
        reconstructed.push_str(page.slice);
        match page.next_offset {
            Some(next) => {
                assert!(next > offset, "paging must strictly advance");
                offset = next;
            }
            None => break,
        }
    }
    assert_eq!(reconstructed, text);

    // Offset at or past EOF yields empty slice with next_offset = None.
    let eof = paginate_utf8(text, text.len() + 100, 10);
    assert_eq!(eof.slice, "");
    assert_eq!(eof.snapped_offset, text.len());
    assert_eq!(eof.next_offset, None);
}

#[test]
fn bundle_manifest_lists_allowed_subdirs_enforces_depth_caps_and_skips_symlinks() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    let skill_dir = config.join("skills/bundled");
    write_file(
        &skill_dir.join("SKILL.md"),
        "---\nname: bundled\ndescription: Skill with bundle files\n---\nMain body.\n",
    );
    // Allowed subdirs up to depth 4 relative to bundle_root.
    write_file(&skill_dir.join("references/guide.md"), "ref");
    write_file(&skill_dir.join("scripts/check.sh"), "echo ok");
    write_file(&skill_dir.join("assets/logo.svg"), "<svg/>");
    write_file(&skill_dir.join("examples/nested/demo.txt"), "demo");
    write_file(&skill_dir.join("resources/a/b/depth4.txt"), "d4");
    // Depth 5 exceeds default max_depth=4 and must be skipped.
    write_file(&skill_dir.join("resources/a/b/c/depth5.txt"), "d5");
    // Disallowed subdir and top-level extra file must be ignored.
    write_file(&skill_dir.join("private/secret.txt"), "nope");
    write_file(&skill_dir.join("NOTES.md"), "top level");

    #[cfg(unix)]
    {
        let outside = dir.path().join("outside.txt");
        write_file(&outside, "secret");
        std::os::unix::fs::symlink(&outside, skill_dir.join("scripts/link.sh")).unwrap();
    }

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = load_resources(&layout, false);
    let skill = set.skill("bundled").unwrap();

    let manifest = build_bundle_manifest(skill, &BundleManifestOptions::default())
        .unwrap()
        .expect("bundle manifest");
    assert_eq!(
        manifest.body,
        concat!(
            "- assets/logo.svg\n",
            "- examples/nested/demo.txt\n",
            "- references/guide.md\n",
            "- resources/a/b/depth4.txt\n",
            "- scripts/check.sh"
        )
    );
    assert_eq!(manifest.included_entries, 5);
    assert_eq!(manifest.omitted_entries, 0);
    #[cfg(unix)]
    assert!(
        manifest
            .warnings
            .iter()
            .any(|w| w.contains("scripts/link.sh")),
        "expected symlink warning: {:?}",
        manifest.warnings
    );

    // Strict max_entries cap emits exact omission count.
    let entry_capped =
        build_bundle_manifest(skill, &BundleManifestOptions::default().with_max_entries(2))
            .unwrap()
            .unwrap();
    assert_eq!(entry_capped.included_entries, 2);
    assert_eq!(entry_capped.omitted_entries, 3);
    assert!(
        entry_capped
            .body
            .ends_with("... (+3 more bundle entries omitted)"),
        "{}",
        entry_capped.body
    );

    // Strict max_bytes cap is NEVER exceeded, including the omission line.
    for budget in [10usize, 40, 65, 90, 120] {
        let byte_capped = build_bundle_manifest(
            skill,
            &BundleManifestOptions::default().with_max_bytes(budget),
        )
        .unwrap()
        .unwrap();
        assert!(
            byte_capped.body.len() <= budget,
            "budget {budget} exceeded ({} bytes): {:?}",
            byte_capped.body.len(),
            byte_capped.body
        );
    }
}

#[test]
fn bundle_manifest_verifies_package_integrity_and_handles_virtual_and_bare_skills() {
    let dir = tempdir().unwrap();
    let skill_dir = dir.path().join("pkg-skill");
    let skill_md = skill_dir.join("SKILL.md");
    let ref_file = skill_dir.join("references/spec.md");
    let md_text = "---\nname: pkg-skill\ndescription: Pkg\n---\nPkg body.\n";
    let ref_text = "Specification document";
    write_file(&skill_md, md_text);
    write_file(&ref_file, ref_text);

    let canonical_md = fs::canonicalize(&skill_md).unwrap();
    let canonical_dir = fs::canonicalize(&skill_dir).unwrap();
    let integrity = FileIntegrity {
        file_sha256: sha256_hex(md_text.as_bytes()),
        bundle_files: Some(BTreeMap::from([(
            "references/spec.md".to_string(),
            sha256_hex(ref_text.as_bytes()),
        )])),
    };
    let built = SkillBuilder::from_file(
        canonical_md,
        Some(canonical_dir),
        DiskSkillNameRule::DirectoryMatch("pkg-skill".to_string()),
        SkillOrigin::file(SkillOriginScope::UserPackage, &skill_md),
        Some(integrity),
    )
    .unwrap();

    // Valid bundle integrity succeeds.
    let ok = build_bundle_manifest(&built.skill, &BundleManifestOptions::default())
        .unwrap()
        .unwrap();
    assert_eq!(ok.body, "- references/spec.md");

    // Tampering bundle file fails closed.
    write_file(&ref_file, "Tampered specification");
    assert!(build_bundle_manifest(&built.skill, &BundleManifestOptions::default()).is_err());

    // Restoring file and adding an unexpected extra bundle file fails closed.
    write_file(&ref_file, ref_text);
    let extra_file = skill_dir.join("scripts/unlisted.sh");
    write_file(&extra_file, "echo surprise");
    assert!(build_bundle_manifest(&built.skill, &BundleManifestOptions::default()).is_err());

    // Removing extra and deleting expected bundle file fails closed.
    fs::remove_file(&extra_file).unwrap();
    fs::remove_file(&ref_file).unwrap();
    assert!(build_bundle_manifest(&built.skill, &BundleManifestOptions::default()).is_err());

    // Inline skill with virtual_resources renders sorted keys with no fake filesystem path.
    let mut inline_skill = Skill::inline(
        "virt",
        "Virtual",
        "Inline body",
        SkillOrigin::inline(SkillOriginScope::Extension, "ext:virt"),
    );
    if let SkillBodySource::Inline {
        virtual_resources, ..
    } = &mut inline_skill.body_source
    {
        virtual_resources.insert("scripts/b.lua".to_string(), "return 2".to_string());
        virtual_resources.insert("references/a.md".to_string(), "# A".to_string());
    }
    let virt_manifest = build_bundle_manifest(&inline_skill, &BundleManifestOptions::default())
        .unwrap()
        .unwrap();
    assert_eq!(virt_manifest.body, "- references/a.md\n- scripts/b.lua");

    // Bare `.md` package skill has bundle_root = None -> no bundle manifest and no fake dir.
    let pkg_dir = dir.path().join("bare-pkg");
    write_file(
        &pkg_dir.join("skills/solo.md"),
        "---\ndescription: Bare markdown skill\n---\nBare body.\n",
    );
    write_file(&pkg_dir.join("skills/references/ignored.md"), "not bundled");
    let pkg_set = load_package_resources_with_origin(
        &pkg_dir,
        &["skills/solo.md".to_string()],
        &[],
        &[],
        SkillOriginScope::UserPackage,
        Some("bare-pkg"),
    );
    let solo = pkg_set.skill("solo").unwrap();
    assert!(
        build_bundle_manifest(solo, &BundleManifestOptions::default())
            .unwrap()
            .is_none()
    );
}

#[test]
fn skill_tool_layout_order_puts_bundle_on_page_zero_and_footer_always_last() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    let skill_dir = config.join("skills/paged");
    let long_body = format!("{}{}", "A".repeat(80), "B".repeat(80));
    write_file(
        &skill_dir.join("SKILL.md"),
        &format!("---\nname: paged\ndescription: Paged skill\n---\n{long_body}\n"),
    );
    write_file(&skill_dir.join("references/doc.md"), "reference");

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = Arc::new(load_resources(&layout, false));
    let tool = SkillTool::new(Arc::clone(&set)).with_max_body_bytes(80);

    // Page 0: header -> body slice -> bundle manifest -> paging footer (VERY LAST line).
    let page0 = block_on(tool.execute(json!({"name": "paged"}), ToolContext::default()));
    assert!(!page0.is_error);
    let p0 = text_of(&page0);
    let header_idx = p0.find("Skill directory:").expect("header");
    let body_idx = p0.find(&"A".repeat(80)).expect("body slice");
    let bundle_idx = p0
        .find("Bundle resources:\n- references/doc.md")
        .expect("bundle manifest on page 0");
    let footer_idx = p0
        .find("[skill page: bytes 0..80 of 160; next_offset=80;")
        .expect("paging footer");
    assert!(header_idx < body_idx && body_idx < bundle_idx && bundle_idx < footer_idx);
    assert!(
        p0.lines().last().unwrap().starts_with("[skill page:"),
        "paging footer must be the very last line: {p0}"
    );

    // Page 1 (offset = 80): NO bundle manifest, final-page footer on very last line.
    let page1 = block_on(tool.execute(
        json!({"name": "paged", "offset": 80}),
        ToolContext::default(),
    ));
    assert!(!page1.is_error);
    let p1 = text_of(&page1);
    assert!(p1.contains(&"B".repeat(80)), "{p1}");
    assert!(
        !p1.contains("Bundle resources:"),
        "bundle manifest must appear only on offset == 0: {p1}"
    );
    assert!(
        p1.lines()
            .last()
            .unwrap()
            .starts_with("[skill page: bytes 80..160 of 160 (end);"),
        "end footer must be very last line: {p1}"
    );

    // `refresh: true` bypasses cache and returns the full page again.
    let dedup = block_on(tool.execute(json!({"name": "paged"}), ToolContext::default()));
    assert!(text_of(&dedup).contains("already loaded in this session"));
    assert!(text_of(&dedup).contains("refresh: true"));

    let refreshed = block_on(tool.execute(
        json!({"name": "paged", "refresh": true}),
        ToolContext::default(),
    ));
    assert!(!refreshed.is_error);
    assert_eq!(text_of(&refreshed), p0);
}

#[test]
fn bounded_cache_evicts_lru_entries_and_supports_custom_cache_and_reader_strategies() {
    let cache = BoundedSkillLoadCache::with_max_entries(2);
    let k1 = SkillCacheKey::new("s", "d1", 0, 100);
    let k2 = SkillCacheKey::new("s", "d2", 0, 100);
    let k3 = SkillCacheKey::new("s", "d3", 0, 100);

    cache.record(k1.clone());
    cache.record(k2.clone());
    assert_eq!(cache.len(), 2);
    // Touch k1 so k2 becomes least-recently-used.
    assert!(cache.contains(&k1));
    cache.record(k3.clone());
    assert_eq!(cache.len(), 2);
    assert!(cache.contains(&k1));
    assert!(!cache.contains(&k2));
    assert!(cache.contains(&k3));

    // Inject custom cache and custom body reader into SkillTool.
    struct CountingCache {
        records: AtomicUsize,
        inner: BoundedSkillLoadCache,
    }
    impl SkillLoadCache for CountingCache {
        fn contains(&self, key: &SkillCacheKey) -> bool {
            self.inner.contains(key)
        }
        fn record(&self, key: SkillCacheKey) {
            self.records.fetch_add(1, Ordering::SeqCst);
            self.inner.record(key);
        }
        fn clear(&self) {
            self.inner.clear();
        }
        fn len(&self) -> usize {
            self.inner.len()
        }
    }

    struct PrefixBodyReader(&'static str);
    #[async_trait]
    impl SkillBodyReader for PrefixBodyReader {
        async fn read_verified_body(&self, skill: &Skill) -> Result<String, LoomError> {
            let base = skill.read_body().await?;
            Ok(format!("{}{base}", self.0))
        }
    }

    let custom_cache = Arc::new(CountingCache {
        records: AtomicUsize::new(0),
        inner: BoundedSkillLoadCache::with_max_entries(4),
    });
    let set = Arc::new(ResourceSet {
        skills: vec![Skill::inline(
            "demo",
            "Demo",
            "body",
            SkillOrigin::inline(SkillOriginScope::User, "demo"),
        )],
        ..ResourceSet::default()
    });
    let tool = SkillTool::new(set)
        .with_cache(Arc::clone(&custom_cache) as Arc<dyn SkillLoadCache>)
        .with_body_reader(Arc::new(PrefixBodyReader("[custom] ")));

    let r1 = block_on(tool.execute(json!({"name": "demo"}), ToolContext::default()));
    assert_eq!(text_of(&r1), "[custom] body");
    assert_eq!(custom_cache.records.load(Ordering::SeqCst), 1);

    let r2 = block_on(tool.execute(json!({"name": "demo"}), ToolContext::default()));
    assert!(text_of(&r2).contains("already loaded in this session"));
    assert_eq!(custom_cache.records.load(Ordering::SeqCst), 1);
}

#[test]
fn skill_tool_renders_virtual_resources_without_fake_directory_and_fails_closed_on_bundle_tamper() {
    // Inline skill with virtual_resources: no fake directory header, manifest only on page 0.
    let mut virt = Skill::inline(
        "virt-paged",
        "Virtual paged",
        format!("{}{}", "X".repeat(40), "Y".repeat(40)),
        SkillOrigin::inline(SkillOriginScope::Extension, "ext:virt-paged"),
    );
    if let SkillBodySource::Inline {
        virtual_resources, ..
    } = &mut virt.body_source
    {
        virtual_resources.insert("references/api.md".to_string(), "# API".to_string());
    }
    let set = Arc::new(ResourceSet {
        skills: vec![virt],
        ..ResourceSet::default()
    });
    let tool = SkillTool::new(set).with_max_body_bytes(40);

    let p0 = text_of(&block_on(
        tool.execute(json!({"name": "virt-paged"}), ToolContext::default()),
    ));
    assert!(!p0.contains("Skill directory:"), "{p0}");
    assert!(
        p0.contains("Bundle resources:\n- references/api.md"),
        "{p0}"
    );
    assert!(
        p0.lines().last().unwrap().starts_with("[skill page:"),
        "{p0}"
    );

    let p1 = text_of(&block_on(tool.execute(
        json!({"name": "virt-paged", "offset": 40}),
        ToolContext::default(),
    )));
    assert!(!p1.contains("Skill directory:"), "{p1}");
    assert!(!p1.contains("Bundle resources:"), "{p1}");
    assert!(
        p1.lines()
            .last()
            .unwrap()
            .starts_with("[skill page: bytes 40..80 of 80 (end);"),
        "{p1}"
    );

    // Tampered bundle file in an integrity-verified package skill fails closed without caching.
    let dir = tempdir().unwrap();
    let skill_dir = dir.path().join("locked");
    let skill_md = skill_dir.join("SKILL.md");
    let ref_file = skill_dir.join("references/rules.md");
    let md_content = "---\nname: locked\ndescription: Locked\n---\nLocked body.\n";
    let ref_content = "original rules";
    write_file(&skill_md, md_content);
    write_file(&ref_file, ref_content);

    let built = SkillBuilder::from_file(
        fs::canonicalize(&skill_md).unwrap(),
        Some(fs::canonicalize(&skill_dir).unwrap()),
        DiskSkillNameRule::DirectoryMatch("locked".to_string()),
        SkillOrigin::file(SkillOriginScope::UserPackage, &skill_md),
        Some(FileIntegrity {
            file_sha256: sha256_hex(md_content.as_bytes()),
            bundle_files: Some(BTreeMap::from([(
                "references/rules.md".to_string(),
                sha256_hex(ref_content.as_bytes()),
            )])),
        }),
    )
    .unwrap();
    write_file(&ref_file, "tampered rules");

    let locked_set = Arc::new(ResourceSet {
        skills: vec![built.skill],
        ..ResourceSet::default()
    });
    let locked_tool = SkillTool::new(locked_set);
    let err_res = block_on(locked_tool.execute(json!({"name": "locked"}), ToolContext::default()));
    assert!(err_res.is_error);
    assert!(text_of(&err_res).contains("integrity check failed"));
    assert!(
        locked_tool.cache().is_empty(),
        "bundle integrity failure must not populate load cache"
    );
}

#[test]
fn skill_tool_observes_disk_body_edits_and_handles_past_eof_offset() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();

    let skill_md = config.join("skills/live/SKILL.md");
    write_file(
        &skill_md,
        "---\nname: live\ndescription: Live body skill\n---\nFirst body text.\n",
    );

    let layout = WorkspaceLayout::new(&workspace, ".state").with_config_dir(&config);
    let set = Arc::new(load_resources(&layout, false));
    let tool = SkillTool::new(set);

    let first = block_on(tool.execute(json!({"name": "live"}), ToolContext::default()));
    assert!(!first.is_error);
    assert!(text_of(&first).contains("First body text."));

    // Editing ONLY the body produces a new expanded digest, so the next load
    // returns the fresh body instead of deduplicating against the old digest.
    write_file(
        &skill_md,
        "---\nname: live\ndescription: Live body skill\n---\nUpdated body text.\n",
    );
    let updated = block_on(tool.execute(json!({"name": "live"}), ToolContext::default()));
    assert!(!updated.is_error);
    assert!(text_of(&updated).contains("Updated body text."));

    // Past-EOF offset returns cleanly with an end-of-body paging footer.
    let eof = block_on(tool.execute(
        json!({"name": "live", "offset": 99_999}),
        ToolContext::default(),
    ));
    assert!(!eof.is_error);
    let eof_text = text_of(&eof);
    assert!(
        eof_text
            .lines()
            .last()
            .unwrap()
            .starts_with("[skill page: bytes 18..18 of 18 (end);"),
        "{eof_text}"
    );
}
