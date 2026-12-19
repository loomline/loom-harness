#![allow(dead_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use flate2::write::GzEncoder;
use loom_layout::WorkspaceLayout;
use loom_packages::PackageConfig;
use ring::digest::{SHA256, digest};

pub fn test_config(root: &Path) -> PackageConfig {
    let layout =
        WorkspaceLayout::new(root.join("workspace"), ".loom").with_config_dir(root.join("config"));
    PackageConfig::from_layout(&layout).unwrap()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    digest(&SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn manifest_toml(
    name: &str,
    version: &str,
    requires: &[&str],
    api_version: Option<&str>,
    sha256: Option<&str>,
    entry: &str,
) -> String {
    let mut text = format!("name = \"{name}\"\nversion = \"{version}\"\n");
    if let Some(api_version) = api_version {
        text.push_str(&format!("api_version = \"{api_version}\"\n"));
    }
    if entry != "main.lua" {
        text.push_str(&format!("entry = \"{entry}\"\n"));
    }
    if let Some(sha256) = sha256 {
        text.push_str(&format!("sha256 = \"{sha256}\"\n"));
    }
    if !requires.is_empty() {
        let items: Vec<String> = requires
            .iter()
            .map(|token| format!("\"{token}\""))
            .collect();
        text.push_str(&format!("requires = [{}]\n", items.join(", ")));
    }
    text
}

/// Writes a valid package tree to `dir`.
pub fn write_package(dir: &Path, name: &str, version: &str, requires: &[&str]) {
    write_package_with(dir, name, version, requires, None, None, "main.lua");
}

pub fn write_package_with(
    dir: &Path,
    name: &str,
    version: &str,
    requires: &[&str],
    api_version: Option<&str>,
    sha256: Option<&str>,
    entry: &str,
) {
    fs::create_dir_all(dir).unwrap();
    let manifest = manifest_toml(name, version, requires, api_version, sha256, entry);
    fs::write(dir.join("manifest.toml"), manifest).unwrap();
    let entry_path = dir.join(entry);
    if let Some(parent) = entry_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let entry_content = format!("-- {name} {version}\n");
    fs::write(&entry_path, entry_content).unwrap();
}

/// Writes a valid package tree with declarative package dependencies.
pub fn write_package_with_dependencies(
    dir: &Path,
    name: &str,
    version: &str,
    requires: &[&str],
    depends_on: &[&str],
) {
    write_package(dir, name, version, requires);
    if !depends_on.is_empty() {
        let manifest_path = dir.join("manifest.toml");
        let mut manifest = fs::read_to_string(&manifest_path).unwrap();
        let items: Vec<String> = depends_on
            .iter()
            .map(|name| format!("\"{name}\""))
            .collect();
        manifest.push_str(&format!("depends_on = [{}]\n", items.join(", ")));
        fs::write(manifest_path, manifest).unwrap();
    }
}

pub fn local_spec(dir: &Path) -> String {
    format!("local:{}", dir.display())
}

pub fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Loom Test")
        .env("GIT_AUTHOR_EMAIL", "loom-test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Loom Test")
        .env("GIT_COMMITTER_EMAIL", "loom-test@example.invalid")
        .output()
        .expect("git executable must be available for git package tests");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

pub fn init_git_repo(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "--quiet", "-b", "main"]);
}

pub fn commit_all(repo: &Path, message: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "--quiet", "-m", message]);
    git(repo, &["rev-parse", "HEAD"])
}

pub enum TarEntry<'a> {
    File(&'a str, &'a [u8]),
    Symlink(&'a str, &'a str),
    Hardlink(&'a str, &'a str),
}

fn set_raw_name(header: &mut tar::Header, path: &str) {
    let old = header.as_old_mut();
    let bytes = path.as_bytes();
    assert!(bytes.len() < old.name.len());
    old.name[..bytes.len()].copy_from_slice(bytes);
    old.name[bytes.len()] = 0;
}

/// Builds a `.tar.gz` archive, bypassing tar-rs path validation so tests can
/// exercise unsafe archive entries.
pub fn tar_gz(entries: &[TarEntry<'_>]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for entry in entries {
        let mut header = tar::Header::new_gnu();
        match entry {
            TarEntry::File(path, data) => {
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_entry_type(tar::EntryType::Regular);
                set_raw_name(&mut header, path);
                header.set_cksum();
                builder.append(&header, *data).unwrap();
            }
            TarEntry::Symlink(path, target) => {
                header.set_size(0);
                header.set_mode(0o777);
                header.set_entry_type(tar::EntryType::Symlink);
                set_raw_name(&mut header, path);
                header.set_link_name(target).unwrap();
                header.set_cksum();
                builder.append(&header, &[][..]).unwrap();
            }
            TarEntry::Hardlink(path, target) => {
                header.set_size(0);
                header.set_mode(0o644);
                header.set_entry_type(tar::EntryType::Link);
                set_raw_name(&mut header, path);
                header.set_link_name(target).unwrap();
                header.set_cksum();
                builder.append(&header, &[][..]).unwrap();
            }
        }
    }
    let tar_bytes = builder.into_inner().unwrap();
    let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&tar_bytes).unwrap();
    encoder.finish().unwrap()
}

pub fn package_tar_gz(
    name: &str,
    version: &str,
    requires: &[&str],
    extra: &[TarEntry<'_>],
) -> Vec<u8> {
    let manifest = manifest_toml(name, version, requires, None, None, "main.lua");
    let entry = format!("-- {name} {version}\n");
    let mut entries = vec![
        TarEntry::File("manifest.toml", manifest.as_bytes()),
        TarEntry::File("main.lua", entry.as_bytes()),
    ];
    entries.extend(extra.iter().map(|entry| match entry {
        TarEntry::File(path, data) => TarEntry::File(path, data),
        TarEntry::Symlink(path, target) => TarEntry::Symlink(path, target),
        TarEntry::Hardlink(path, target) => TarEntry::Hardlink(path, target),
    }));
    tar_gz(&entries)
}

pub fn dir_entries(path: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

pub fn repo_url(repo: &Path) -> String {
    format!("file://{}", PathBuf::from(repo).display())
}
