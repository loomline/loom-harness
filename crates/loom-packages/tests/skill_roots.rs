use std::fs;
use std::path::Path;

use loom_ext::abi::HostCapabilities;
use loom_packages::inspect_package;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn package_skill_root_validates_when_containing_valid_skills() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("pkg");
    write_file(
        &pkg.join("manifest.toml"),
        "name = \"root-skills\"\nversion = \"1.0.0\"\napi_version = \"1\"\nskills = [\"skills\"]\n",
    );
    write_file(
        &pkg.join("skills/alpha/SKILL.md"),
        "---\nname: alpha\ndescription: Alpha skill\n---\nbody\n",
    );
    write_file(&pkg.join("skills/.hidden/ignore.txt"), "ignored");
    write_file(&pkg.join("skills/_shared/helper.md"), "ignored");
    fs::create_dir_all(pkg.join("skills/empty-subdir")).unwrap();

    let validated = inspect_package(&pkg, &HostCapabilities::standard()).unwrap();
    assert_eq!(validated.manifest.name, "root-skills");
}

#[test]
fn package_skill_root_with_zero_valid_skills_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("pkg");
    write_file(
        &pkg.join("manifest.toml"),
        "name = \"empty-root\"\nversion = \"1.0.0\"\napi_version = \"1\"\nskills = [\"skills\"]\n",
    );
    write_file(&pkg.join("skills/_shared/helper.md"), "ignored");
    fs::create_dir_all(pkg.join("skills/no-skill-md")).unwrap();

    let err = inspect_package(&pkg, &HostCapabilities::standard()).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("contains no valid skills"),
        "unexpected error: {msg}"
    );
}

#[cfg(unix)]
#[test]
fn package_skill_root_rejects_symlinks() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("pkg");
    let outside = dir.path().join("outside");
    write_file(
        &outside.join("SKILL.md"),
        "---\nname: evil\ndescription: Evil\n---\nbody\n",
    );
    write_file(
        &pkg.join("manifest.toml"),
        "name = \"symlink-root\"\nversion = \"1.0.0\"\napi_version = \"1\"\nskills = [\"skills\"]\n",
    );
    fs::create_dir_all(pkg.join("skills")).unwrap();
    symlink(&outside, pkg.join("skills/linked")).unwrap();

    let err = inspect_package(&pkg, &HostCapabilities::standard()).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("symlink") || msg.contains("symbolic link"),
        "unexpected error: {msg}"
    );
}
