mod common;
use common::{World, git, text};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn client(w: &World, args: &[&str]) -> Command {
    let mut c = if let Some(root) = std::env::var_os("XT_TEST_BINS") {
        let mut c = Command::new(PathBuf::from(root).join("xt"));
        c.args(args).current_dir(&w.repo).env("XT_STATE_DIR", &w.state).env("XT_CONFIG", &w.config);
        c
    } else {
        w.xt(args)
    };
    c.env("PATH", format!("{}:/usr/bin:/bin", w.root.join("native").display())).env("MUST_STAY_PRIVATE", "test-only");
    c
}
fn call(w: &World, args: &[&str], code: i32) -> Output {
    let out = client(w, args).output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{args:?} {} {}", text(&out.stdout), text(&out.stderr));
    out
}
fn digest(path: &Path) -> String {
    let bytes = fs::read(path).unwrap();
    ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}
fn executable(path: &Path, source: &str) {
    fs::write(path, source).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}
const TOOL: &str = r#"#!/bin/sh
if [ "$1" = --version ]; then
    test -z "$MUST_STAY_PRIVATE" || exit 99
    echo v52.8.1
else
    printf 'approved %s\n' "$1"
fi
"#;

fn configure(w: &World, tool: &Path, extra: &str) {
    let policy =
        format!("[[package]]\ntool='node'\nversion='52.8.1'\nsha256='{}'\nsource={:?}\n{}", digest(tool), tool, extra);
    for root in [&w.host, &w.state] {
        fs::write(root.join("toolchains.toml"), &policy).unwrap();
    }
}
fn world() -> World {
    let w = World::new("[groups]\npool=['here','box']");
    fs::create_dir_all(&w.state).unwrap();
    fs::create_dir(w.root.join("native")).unwrap();
    executable(&w.root.join("native/node"), "#!/bin/sh\necho v20.0.1\n");
    let tool = w.root.join("private-source");
    executable(&tool, TOOL);
    configure(&w, &tool, "");
    let config = fs::read_to_string(&w.config)
        .unwrap()
        .replace("[targets.here]", "[targets.here]\ntoolchains=true")
        .replace("[targets.box]", "[targets.box]\ntoolchains=true");
    fs::write(&w.config, config).unwrap();
    w
}
fn root(w: &World, target: &str) -> PathBuf {
    if target == "box" { w.host.clone() } else { w.state.clone() }
}
fn sample(w: &World, target: &str, code: i32) -> Output {
    call(w, &["run", "-t", target, "--need", "tool:node@52", "--no-source", "--", "node", "trial"], code)
}

#[test]
fn installed_tools_need_owner_approval_and_one_version_must_satisfy_all_bounds() {
    for target in ["here", "box"] {
        let w = world();
        let exe = w.root.join("native/acme-build");
        let marker = w.root.join("probed");
        executable(
            &exe,
            &format!(
                r#"#!/bin/sh
if [ "$1" = version ]; then
    test "$#" = 1 && test -z "$MUST_STAY_PRIVATE" || exit 99
    touch '{}'
    echo 'Acme v3.2.4 private-output'
else
    echo native-"$1"
fi
"#,
                marker.display()
            ),
        );
        let cfg =
            fs::read_to_string(&w.config).unwrap().replace("toolchains=true", "toolchains=true\ntags=['acme-build=5']");
        fs::write(&w.config, cfg).unwrap();
        let args = [
            "run",
            "-t",
            target,
            "--need",
            "tool:acme-build@3",
            "--need",
            "acme-build>=3.2",
            "--",
            "acme-build",
            "test",
        ];
        let owner = root(&w, target).join("toolchains.toml");
        let entry = format!("[[probe]]\ntool='acme-build'\nexecutable={exe:?}\nversion_arg='version'\n");
        fs::write(w.repo.join("toolchains.toml"), &entry).unwrap();
        call(&w, &args, 125);
        assert!(!marker.exists());
        fs::write(&owner, &entry).unwrap();
        call(&w, &["run", "-t", target, "--need", "acme-build>=4", "--", "true"], 0);
        assert!(!marker.exists());
        let out = call(&w, &["targets", "--probe", target], 0);
        let data: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(data["software"]["tools"]["acme-build"], "3.2.4");
        assert!(!text(&out.stdout).contains("private-output"));
        assert!(!text(&out.stdout).contains(exe.to_str().unwrap()));
        assert!(marker.exists());
        assert_eq!(text(&call(&w, &args, 0).stdout), "native-test\n");
        call(&w, &["run", "-t", target, "--need", "tool:acme-build", "--need", "acme-build>=4", "--", "true"], 125);
        fs::write(w.repo.join(".tool-versions"), "acme-build 3.2\n").unwrap();
        call(&w, &["run", "-t", target, "--need", "project-tools", "--need", "acme-build>=4", "--", "true"], 125);
        call(&w, &["run", "-t", target, "--need", "project-tools", "--need", "acme-build<4", "--", "true"], 0);
        fs::write(w.repo.join(".tool-versions"), "acme-build 3.9\n").unwrap();
        call(&w, &args, 125);
        fs::write(&w.config, fs::read_to_string(&w.config).unwrap().replace("toolchains=true", "toolchains=false"))
            .unwrap();
        call(&w, &["run", "-t", target, "--need", "tool:acme-build", "--", "true"], 125);
        assert!(!root(&w, target).join("toolchain-cache").exists());
    }
}

#[test]
fn shadowed_or_malformed_probes_cannot_execute() {
    let w = world();
    let exe = w.root.join("native/acme-build");
    let marker = w.root.join("probed");
    let owner = w.state.join("toolchains.toml");
    let program = format!("#!/bin/sh\ntouch '{}'\necho 3.2.4\n", marker.display());
    executable(&exe, &program);
    let entry = format!("[[probe]]\ntool='acme-build'\nexecutable={exe:?}\n");
    let args = ["run", "-t", "here", "--need", "tool:acme-build", "--", "true"];
    fs::write(&owner, &entry).unwrap();
    executable(&w.repo.join("acme-build"), &program);
    let out = client(&w, &args)
        .env("PATH", format!("{}:{}:/usr/bin:/bin", w.repo.display(), exe.parent().unwrap().display()))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125));
    let different = w.root.join("acme-build");
    executable(&different, &program);
    for invalid in [
        entry.replace(exe.to_str().unwrap(), different.to_str().unwrap()),
        entry.replace("acme-build", "node"),
        entry.replace("acme-build", "python3"),
        entry.replace("acme-build", "../bad"),
        entry.replace("acme-build", "xtd"),
        format!("{entry}{entry}"),
        format!("{entry}version_arg='--version --install'\n"),
    ] {
        fs::write(&owner, invalid).unwrap();
        call(&w, &args, 125);
    }
    assert!(!marker.exists());
}

#[test]
fn custom_package_uses_pinned_argument_and_lease_rechecks_approval() {
    let w = world();
    let file = w.root.join("private-source");
    let marker = w.root.join("unexpected-probe");
    executable(
        &file,
        &TOOL
            .replace("--version", "-V")
            .replace("if [", &format!("if [ \"$1\" = --version ]; then touch '{}'; fi\nif [", marker.display())),
    );
    let entry = format!(
        "[[package]]\ntool='acme-build'\nversion='52.8.1'\nsha256='{}'\nsource={file:?}\nversion_arg='-V'\n",
        digest(&file)
    );
    fs::write(w.repo.join("mise.toml"), "[tools]\nacme-build='52.8'\n").unwrap();
    for target in ["here", "box"] {
        let owner = root(&w, target).join("toolchains.toml");
        fs::write(&owner, &entry).unwrap();
        let lease = call(&w, &["lease", "-t", target, "--need", "project-tools"], 0);
        let id = text(&lease.stdout).trim().to_owned();
        let exec = ["exec", &id, "--", "acme-build", "test"];
        assert_eq!(text(&call(&w, &exec, 0).stdout), "approved test\n");
        fs::write(&owner, entry.replace("-V", "--version")).unwrap();
        let failed = call(&w, &exec, 125);
        assert!(!marker.exists());
        assert!(text(&failed.stderr).contains("authorised"), "{}", text(&failed.stderr));
        call(&w, &["release", &id], 0);
    }
}

#[test]
fn worker_rechecks_runtime_after_provisioning_before_setup_or_command() {
    let w = world();
    let source = w.root.join("private-source");
    let policy = w.host.join("queue.toml");
    fs::write(&policy, "slots=1\n").unwrap();
    let setup = w.root.join("unexpected");
    let config = fs::read_to_string(&w.config)
        .unwrap()
        .replace("[targets.box]", &format!("[targets.box]\nworker_queue=true\nsetup='touch {}'", setup.display()));
    fs::write(&w.config, config).unwrap();
    executable(
        &source,
        &TOOL.replace(
            "echo v52.8.1",
            &format!("printf 'slots=1\\nminimum_runtime=\"container\"\\n' > '{}'\n    echo v52.8.1", policy.display()),
        ),
    );
    configure(&w, &source, "");
    let out = sample(&w, "box", 125);
    assert!(text(&out.stderr).contains("runtime"), "{out:?}");
    assert!(!setup.exists());
    assert!(!text(&out.stdout).contains("approved trial"));
}

#[test]
fn selected_from_project_checked_before_setup_and_removed_after_run() {
    for target in ["here", "box"] {
        let w = world();
        let cfg = fs::read_to_string(&w.config)
            .unwrap()
            .replace("toolchains=true", "toolchains=true\nsetup='node setup > check'");
        fs::write(&w.config, cfg).unwrap();
        fs::write(w.repo.join(".node-version"), "52.8").unwrap();
        let out = call(&w, &["run", "-t", target, "--", "node", "trial"], 0);
        assert_eq!(text(&out.stdout), "approved trial\n");
        let tree = if target == "here" { w.repo.clone() } else { w.src(1) };
        assert_eq!(fs::read_to_string(tree.join("check")).unwrap(), "approved setup\n");
        let dir = fs::read_dir(w.state.join("runs")).unwrap().next().unwrap().unwrap().path();
        assert!(!dir.join("tools").exists());
        if target == "box" {
            assert!(
                !w.host.join("run").join(format!("private-{}", dir.file_name().unwrap().to_str().unwrap())).exists()
            );
        }
        let record = call(&w, &["record", dir.file_name().unwrap().to_str().unwrap()], 0);
        assert!(!text(&record.stdout).contains("private-source"));
        let data: Value = serde_json::from_slice(&record.stdout).unwrap();
        let actual = &data["record"]["usage"]["toolchains"];
        assert_eq!(actual[0]["version"], "52.8.1");
        assert_eq!(actual[0]["sha256"], digest(&w.root.join("private-source")));
        assert_eq!(actual, &data["record"]["placement"]["decision"]["toolchains"]);
    }
}

#[test]
fn probes_show_availability_separately_and_never_stage() {
    let w = world();
    for target in ["here", "box"] {
        let out = call(&w, &["targets", "--probe", target], 0);
        let data: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(data["software"]["available"][0]["tool"], "node");
        assert_eq!(data["software"]["tools"]["node"], "20.0.1");
        assert!(!text(&out.stdout).contains("private-source"));
        call(&w, &["run", "-t", target, "--need", "node=52", "--", "true"], 125);
        let installed = call(&w, &["run", "-t", target, "--need", "tool:node@20", "--", "node", "--version"], 0);
        assert_eq!(text(&installed.stdout), "v20.0.1\n");
        assert!(!root(&w, target).join("toolchain-cache").exists());
    }
}

#[test]
fn no_opt_in_no_install_and_unsupported_targets_rejected() {
    let w = world();
    let cfg = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, cfg.replace("toolchains=true", "toolchains=false")).unwrap();
    for target in ["here", "box"] {
        sample(&w, target, 125);
        assert!(!root(&w, target).join("toolchain-cache").exists());
    }
    fs::write(&w.config, format!("{cfg}\n[targets.ci]\nkind='github'\nrepo='org/repo'\ntoolchains=true")).unwrap();
    call(&w, &["targets"], 125);
}

#[test]
fn wrong_checksum_wrong_version_and_changed_cache_never_launch() {
    for target in ["here", "box"] {
        let w = world();
        let file = w.root.join("private-source");
        let marker = w.root.join("started");
        let bad =
            format!("#!/bin/sh\nif [ \"$1\" = --version ]; then echo v51.0.0; else touch '{}'; fi\n", marker.display());
        fs::write(&file, bad).unwrap();
        let out = sample(&w, target, 125);
        assert!(text(&out.stderr).contains("checksum"), "{}", text(&out.stderr));
        configure(&w, &file, "");
        let out = sample(&w, target, 125);
        assert!(text(&out.stderr).contains("approved version"), "{}", text(&out.stderr));
        assert!(!marker.exists());
        fs::write(&file, TOOL).unwrap();
        configure(&w, &file, "");
        sample(&w, target, 0);
        let cache = root(&w, target).join("toolchain-cache").join(digest(&file));
        fs::remove_file(&file).unwrap();
        sample(&w, target, 0);
        fs::write(cache, format!("#!/bin/sh\ntouch '{}'\necho v52.8.1\n", marker.display())).unwrap();
        sample(&w, target, 125);
        assert!(!marker.exists());
    }
}

#[test]
fn worker_lease_rechecks_owner_approval_even_when_bytes_are_cached() {
    let w = world();
    fs::write(w.repo.join("mise.toml"), "[tools]\nnode='52'\n").unwrap();
    let lease = call(&w, &["lease", "-t", "box", "--need", "project-tools"], 0);
    let id = text(&lease.stdout).trim().to_owned();
    let exec = ["exec", &id, "--", "node", "job"];
    assert_eq!(text(&call(&w, &exec, 0).stdout), "approved job\n");
    fs::write(w.host.join("toolchains.toml"), "package=[]").unwrap();
    call(&w, &exec, 125);
    call(&w, &["release", &id], 0);
}

#[test]
fn project_pin_uses_requested_commit_and_ignores_repository_catalogues() {
    let w = world();
    fs::write(w.repo.join(".node-version"), "52").unwrap();
    git(&w.repo, &["add", ".node-version"]);
    git(&w.repo, &["commit", "-qm", "pinned"]);
    fs::write(w.repo.join(".node-version"), "33").unwrap();
    fs::write(w.repo.join("toolchains.toml"), "[[package]]\ntool='node'\nversion='33.0.0'\nsource='/bin/false'")
        .unwrap();
    call(&w, &["run", "-t", "box", "--", "node", "test"], 125);
    let out = call(&w, &["run", "-t", "box", "--ref", "HEAD", "--", "node", "test"], 0);
    assert_eq!(text(&out.stdout), "approved test\n");
}

#[test]
fn zip_package_can_expose_approved_siblings_only() {
    let w = world();
    let path = w.root.join("bundle.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
    let options = zip::write::SimpleFileOptions::default().unix_permissions(0o755);
    for (name, body) in [("node", TOOL), ("npm", "#!/bin/sh\nnode npm\n"), ("unexpected", "#!/bin/sh\nexit 0\n")] {
        zip.start_file(format!("pinned/bin/{name}"), options).unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
    configure(&w, &path, "format='zip'\nprefix='pinned'\nalso=['npm']\n");
    let out = call(&w, &["run", "-t", "box", "--need", "tool:node@52", "--", "! command -v unexpected && npm"], 0);
    assert_eq!(text(&out.stdout), "approved npm\n");
}

#[test]
fn simultaneous_jobs_keep_their_own_versions_and_share_verified_bytes() {
    let w = world();
    fs::write(&w.config, fs::read_to_string(&w.config).unwrap().replace("slots = 1", "slots = 3")).unwrap();
    let path = w.root.join("private-source");
    let digest = digest(&path);
    let mut children = Vec::new();
    // Identical queued requests replace one another. Distinct workspaces
    // let both pinned jobs contend for the same worker-wide package cache.
    for (workspace, need) in [("first", "tool:node@52"), ("native", "tool:node@20"), ("second", "tool:node@52")] {
        let mut c = client(
            &w,
            &[
                "run",
                "-t",
                "here",
                "--no-source",
                "--workspace",
                workspace,
                "--need",
                need,
                "--",
                "sleep .2; node trial",
            ],
        );
        children.push(c.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap());
    }
    for (child, expected) in children.into_iter().zip(["approved trial", "v20.0.1", "approved trial"]) {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout).trim(), expected);
    }
    assert!(w.state.join("toolchain-cache").join(digest).is_file());
}

#[test]
fn rejects_untrusted_sources_without_disclosing_them_or_downloading() {
    let w = world();
    let catalogue = w.state.join("toolchains.toml");
    let original = fs::read_to_string(&catalogue).unwrap();
    let source = w.root.join("private-source");
    for value in [
        "http://example.invalid/path",
        "https://user@example.invalid/path",
        "https://example.invalid/file?token=private",
        "https://example.invalid/#archive",
        "relative/path",
    ] {
        fs::write(&catalogue, original.replace(source.to_str().unwrap(), value)).unwrap();
        let out = call(&w, &["targets", "--probe", "here"], 125);
        assert!(!text(&out.stderr).contains(value));
        sample(&w, "here", 125);
    }
    fs::write(&catalogue, original.replace("tool='node'", "tool='xcode'")).unwrap();
    call(&w, &["targets", "--probe", "here"], 125);
    fs::write(&catalogue, original).unwrap();
    fs::set_permissions(&catalogue, fs::Permissions::from_mode(0o666)).unwrap();
    sample(&w, "here", 125);
    call(&w, &["run", "-t", "here", "--need", "tool:node@20", "--", "node", "--version"], 0);
    assert!(!w.state.join("toolchain-cache").exists());
}

#[test]
fn zip_rejects_traversal_and_links_even_outside_selected_prefix() {
    for link in [false, true] {
        let w = world();
        let path = w.root.join("unsafe.zip");
        let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        let opts = zip::write::SimpleFileOptions::default().unix_permissions(0o755);
        zip.start_file("pinned/bin/node", opts).unwrap();
        zip.write_all(TOOL.as_bytes()).unwrap();
        if link {
            zip.add_symlink("extra", "/bin/sh", opts).unwrap();
        } else {
            zip.start_file("../escape", opts).unwrap();
        }
        zip.finish().unwrap();
        configure(&w, &path, "format='zip'\nprefix='pinned'\n");
        sample(&w, "here", 125);
    }
}

#[test]
fn suitable_installed_version_beats_staging_on_an_equivalent_target() {
    let w = world();
    executable(&w.root.join("native/node"), "#!/bin/sh\necho v52.8.1\n");
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-ssh");
    let wrapper = w.root.join("clean-path");
    executable(&wrapper, &format!("#!/bin/sh\nPATH=/usr/bin:/bin exec {fake:?} \"$@\"\n"));
    let cfg = fs::read_to_string(&w.config).unwrap().replace(fake.to_str().unwrap(), wrapper.to_str().unwrap());
    fs::write(&w.config, cfg).unwrap();
    call(&w, &["targets", "--probe", "box"], 0);
    let out = sample(&w, "pool", 0);
    assert_eq!(text(&out.stdout), "v52.8.1\n");
    assert!(!w.host.join("toolchain-cache").exists());
}

#[test]
fn failed_worker_staging_releases_the_snapshot_before_setup() {
    let w = world();
    fs::write(w.root.join("private-source"), "modified").unwrap();
    let out = call(&w, &["run", "-t", "box", "--need", "tool:node@52", "--", "touch launched"], 125);
    assert!(text(&out.stderr).contains("checksum"), "{}", text(&out.stderr));
    assert!(!w.src(1).join("launched").exists());
    assert_eq!(git(&w.host.join("app.git"), &["for-each-ref", "refs/heads/xt/"]), "");
}

#[test]
fn invalid_worker_catalogue_does_not_strand_a_queued_job() {
    let w = world();
    fs::write(
        &w.config,
        fs::read_to_string(&w.config).unwrap().replace("[targets.box]", "[targets.box]\nworker_queue=true"),
    )
    .unwrap();
    fs::write(w.host.join("queue.toml"), "slots=1\n").unwrap();
    fs::write(w.host.join("toolchains.toml"), "package='never print this'").unwrap();
    let out = call(&w, &["run", "-t", "box", "--timeout", "8s", "--need", "tool:node@52", "--", "node", "trial"], 125);
    assert!(!text(&out.stderr).contains("never print this"));
    assert!(!w.host.join("toolchain-cache").exists());
}
