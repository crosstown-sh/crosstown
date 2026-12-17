mod common;
use common::{World, git, text};
use ring::digest::{SHA256, digest};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

const FILE: &str = "assets/a b\nx.bin";

fn fixture(repo: &Path, data: &[u8]) -> (PathBuf, String) {
    // Exercise the Git object format with no installed LFS client or server.
    git(repo, &["config", "filter.lfs.process", ""]);
    git(repo, &["config", "filter.lfs.clean", ""]);
    git(repo, &["config", "filter.lfs.smudge", ""]);
    git(repo, &["config", "filter.lfs.required", "false"]);
    let oid: String = digest(&SHA256, data).as_ref().iter().map(|b| format!("{b:02x}")).collect();
    let dir = git(repo, &["rev-parse", "--absolute-git-dir"]);
    let cache = PathBuf::from(dir).join("lfs/objects").join(&oid[..2]).join(&oid[2..4]).join(&oid);
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    fs::write(&cache, data).unwrap();
    let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n", data.len());
    fs::create_dir_all(repo.join("assets")).unwrap();
    fs::write(repo.join("assets/.gitattributes"), "*.bin filter=lfs -text\n").unwrap();
    fs::write(repo.join(FILE), &pointer).unwrap();
    fs::set_permissions(repo.join(FILE), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(repo.join("sample.txt"), &pointer).unwrap();
    fs::write(repo.join("assets/ordinary.bin"), "already materialised\n").unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "lfs"]);
    (cache, pointer)
}

#[test]
fn pinned_attributes_hydrate_verified_binary_without_changing_local_indexes_or_plain_examples() {
    let w = World::new("");
    let data = [0, 255, 0, 254, 10].repeat(100_000);
    let (_, pointer) = fixture(&w.repo, &data);
    let before = fs::read(w.repo.join(".git/index")).unwrap();
    let out = w.run(&["run", "-t", "box", "--", "echo $XT_DIRTY"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "0\n");
    assert_eq!(fs::read(w.src(1).join(FILE)).unwrap(), data);
    assert!(fs::metadata(w.src(1).join(FILE)).unwrap().permissions().mode() & 0o111 != 0);
    assert_eq!(fs::read_to_string(w.src(1).join("sample.txt")).unwrap(), pointer);
    assert_eq!(fs::read_to_string(w.src(1).join("assets/ordinary.bin")).unwrap(), "already materialised\n");
    assert_eq!(fs::read_to_string(w.repo.join(FILE)).unwrap(), pointer);
    fs::write(w.repo.join(FILE), "edited").unwrap();
    fs::write(w.repo.join("assets/.gitattributes"), "").unwrap();
    let out = w.run(&["run", "-t", "box", "--ref", "HEAD", "--", "true"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(fs::read(w.src(1).join(FILE)).unwrap(), data);
    let out = w.run(&["run", "-t", "box", "--", "echo $XT_DIRTY"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "1\n");
    assert_eq!(fs::read(w.src(1).join(FILE)).unwrap(), b"edited");
    assert_eq!(fs::read(w.repo.join(".git/index")).unwrap(), before);
}

#[test]
fn missing_redirected_corrupt_and_wrong_size_objects_stop_transfer() {
    let w = World::new("");
    let (cache, _) = fixture(&w.repo, b"12345");
    let check = |expected: &str| {
        let out = w.run(&["run", "-t", "box", "--ref", "HEAD", "--", "true"]);
        let err = text(&out.stderr);
        assert!(!out.status.success() && err.contains("Git LFS") && err.contains(expected), "{err}");
        assert!(!w.src(1).exists());
    };
    fs::write(&cache, b"wrong").unwrap();
    check("SHA-256");
    fs::write(&cache, b"wrong size").unwrap();
    check("size mismatch");
    fs::remove_file(&cache).unwrap();
    check("unavailable");
    std::os::unix::fs::symlink(w.repo.join("a.txt"), &cache).unwrap();
    check("redirected");
}

#[test]
fn nested_module_uses_its_own_lfs_store() {
    let w = World::new("");
    let child = common::submodule::module(&w.repo, &w.root.join("dep"), "kit");
    fixture(&child, b"child bytes");
    git(&w.repo, &["commit", "-qam", "pin"]);
    let out = w.run(&["run", "-t", "box", "--ref", "HEAD", "--", "true"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(fs::read(w.src(1).join("kit").join(FILE)).unwrap(), b"child bytes");
}

#[test]
fn refuses_malformed_or_extended_pointers_before_checkout() {
    let w = World::new("");
    let (_, pointer) = fixture(&w.repo, b"12345");
    for value in [
        pointer.replace("sha256:", "sha256:../../"),
        pointer.replace("oid ", "ext-0-test abc\noid "),
        pointer.replace("size 5", "size -1"),
    ] {
        fs::write(w.repo.join(FILE), value).unwrap();
        let out = w.run(&["run", "-t", "box", "--", "true"]);
        assert!(
            !out.status.success() && text(&out.stderr).contains("unsupported Git LFS pointer"),
            "{}",
            text(&out.stderr)
        );
        assert!(!w.src(1).exists());
    }
}
