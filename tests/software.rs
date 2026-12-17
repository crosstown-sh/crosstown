mod common;
use common::{World, git, text};
use serde_json::Value;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Output};

fn executable(file: &Path, body: &str) {
    fs::write(file, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
}

fn world() -> World {
    let w = World::new("[groups]\npool=['here','box']");
    for (name, version) in [("local", "20.1.0"), ("remote", "22.3.4")] {
        let bin = w.root.join(name);
        fs::create_dir(&bin).unwrap();
        executable(
            &bin.join("node"),
            &format!(
                r#"
if test "$1" = --version; then
    test -z "$MUST_STAY_PRIVATE" || exit 99
    echo "v{version}"
    echo "noise that should not leak"
else
    echo "command ran on {name}"
fi"#
            ),
        );
    }
    let ssh = w.root.join("ssh");
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-ssh");
    executable(
        &ssh,
        &format!("export PATH='{}:/usr/bin:/bin'\nexec '{}' \"$@\"", w.root.join("remote").display(), fake.display()),
    );
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace(fake.to_str().unwrap(), ssh.to_str().unwrap())
        .replace("[targets.here]", "[targets.here]\ntags=['tool:node@22']");
    fs::write(&w.config, cfg).unwrap();
    w
}

fn call(w: &World, args: &[&str]) -> Output {
    w.xt(args)
        .env("PATH", format!("{}:/usr/bin:/bin", w.root.join("local").display()))
        .env("MUST_STAY_PRIVATE", "private_value")
        .output()
        .unwrap()
}
fn success(out: Output) -> String {
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
}

#[test]
fn ssh_inventory_and_pinned_build_use_the_remote_target_path() {
    let w = world();
    let home = w.root.join("worker home");
    let bin = home.join(".cargo/bin");
    let tools = home.join(".rustup/toolchains/default/bin");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&tools).unwrap();
    fs::write(home.join(".rustup/settings.toml"), "default_toolchain='default'").unwrap();
    executable(&tools.join("rustc"), "echo 'rustc 1.99.1 (fixture)'");
    executable(
        &bin.join("rustup"),
        r#"
test "$XT_RUN" != inventory || exit 92
exec "$HOME/.rustup/toolchains/default/bin/rustc" "$@"
"#,
    );
    std::os::unix::fs::symlink("rustup", bin.join("rustc")).unwrap();
    let ssh = w.root.join("ssh");
    let original = fs::read_to_string(&ssh).unwrap();
    executable(&ssh, &format!("export HOME='{}'\n{original}", home.display()));
    fs::write(w.repo.join("rust-toolchain.toml"), "[toolchain]\nchannel='1.99.1'\n").unwrap();
    git(&w.repo, &["add", "."]);
    git(&w.repo, &["commit", "-qm", "pin rust"]);
    let config = fs::read_to_string(&w.config).unwrap();
    let run = &["run", "-t", "box", "--", "rustc", "--version"];
    let denied = call(&w, run);
    assert_eq!(denied.status.code(), Some(125));
    assert!(text(&denied.stderr).contains("rust@1.99.1"), "{}", text(&denied.stderr));

    for args in [&["nice -n 15 cargo test"][..], &["nice", "-n", "15", "cargo", "test"]] {
        let denied = call(&w, &[&["run", "-t", "box", "--"][..], args].concat());
        assert_eq!(denied.status.code(), Some(125));
        assert!(text(&denied.stderr).contains("rust@1.99.1"), "{}", text(&denied.stderr));
    }

    // Replace a still-fresh negative sample. Neither the caller's HOME nor a
    // caller-provided tag can tell us which compiler the remote shell will use.
    let configured = format!("{config}\n[targets.box.env]\nPATH='$HOME/.cargo/bin:/usr/bin:/bin'\n");
    fs::write(&w.config, &configured).unwrap();
    assert!(success(call(&w, run)).contains("rustc 1.99.1"));
    let report: Value = serde_json::from_str(&success(call(&w, &["targets", "--probe", "box"]))).unwrap();
    assert_eq!(report["software"]["tools"]["rust"], "1.99.1");
    fs::write(&w.config, &config).unwrap();
    let summary = success(call(&w, &["targets", "--json"]));
    assert!(!summary.contains("rust=1.99.1"));
    assert_eq!(call(&w, run).status.code(), Some(125));
}

#[test]
fn ssh_probe_limits_expansion_to_the_remote_search_path() {
    let w = world();
    let base = fs::read_to_string(&w.config).unwrap();
    let touched = w.root.join("unexpected");
    let configure = |path: &str| {
        fs::write(
            &w.config,
            format!("{base}\n[targets.box.env]\nPATH=\"{path}\"\nSIDE_EFFECT='$(touch {})'\n", touched.display()),
        )
        .unwrap();
        call(&w, &["targets", "--probe", "box"])
    };
    let dir = w.root.join("worker's tools");
    fs::create_dir(&dir).unwrap();
    executable(&dir.join("node"), "echo v23.0.0");
    let report: Value = serde_json::from_str(&success(configure(&format!("{}:${{PATH}}", dir.display())))).unwrap();
    assert_eq!(report["software"]["tools"]["node"], "23.0.0");
    let report: Value = serde_json::from_str(&success(configure("${HOME}/empty:$PATH"))).unwrap();
    assert_eq!(report["software"]["tools"]["node"], "22.3.4");
    for path in ["/tmp/$(touch MARKER):$PATH", "$HOMELESS/bin", "/tmp/{slot_dir}", ".:/bin"] {
        let denied = configure(&path.replace("MARKER", touched.to_str().unwrap()));
        assert!(!denied.status.success());
        assert!(!text(&denied.stderr).contains("MARKER"));
    }
    assert!(!touched.exists());
}

#[test]
fn no_source_ignores_the_local_manifest_but_checks_explicit_tools() {
    let w = world();
    fs::write(w.repo.join(".node-version"), "17").unwrap();
    assert_eq!(
        success(call(&w, &["run", "-t", "here", "--no-source", "--", "node", "test"])).trim(),
        "command ran on local"
    );
    assert_eq!(
        success(call(&w, &["run", "-t", "pool", "--no-source", "--need", "tool:node@22", "--", "node", "test"])).trim(),
        "command ran on remote"
    );
    let denied = call(&w, &["run", "-t", "here", "--no-source", "--need", "tool:node@22", "--", "touch ran"]);
    assert!(!denied.status.success());
    assert!(!w.repo.join("ran").exists() && !w.host.join("machine.git").exists());
}

#[test]
fn probe_and_cached_report_show_measured_versions_on_each_machine() {
    let w = world();
    for (target, v) in [("here", "20.1.0"), ("box", "22.3.4")] {
        let probe = success(call(&w, &["targets", "--probe", target]));
        assert!(!probe.contains("noise") && !probe.contains("private_value"));
        let reading: Value = serde_json::from_str(&probe).unwrap();
        assert_eq!(reading["software"]["tools"]["node"], v);
        let targets: Value = serde_json::from_str(&success(call(&w, &["targets", "--json"]))).unwrap();
        let row = targets["targets"].as_array().unwrap().iter().find(|r| r["name"] == target).unwrap();
        assert_eq!(row["reading"]["software"]["tools"]["node"], v);
        assert!(row["observed_tags"].as_array().unwrap().contains(&Value::from(format!("node={v}"))));
        assert!(!row["tags"].as_array().unwrap().contains(&Value::from(format!("node={v}"))));
        assert!(row["capabilities"]["features"].as_array().unwrap().iter().any(|n| n == "software"));
    }
}

#[test]
fn custom_labels_work_for_runs_and_leases_without_a_detector() {
    let w = world();
    let cfg = fs::read_to_string(&w.config).unwrap().replace(
        "tags=['tool:node@22']",
        "tags=['studio','pool=west','sdk=16.10','sdk=19.2','simulator.ios=18.2','cap:parallel_exec','trust=rented','runtime:vm']",
    );
    fs::write(&w.config, cfg).unwrap();
    let filters = [
        "-t",
        "pool",
        "--need",
        "studio",
        "--need",
        "pool=west",
        "--need",
        "sdk>=16.2",
        "--need",
        "sdk<17",
        "--need",
        "simulator.ios=18",
    ];
    let local = success(call(&w, &[&["run"][..], &filters, &["--", "node", "build"]].concat()));
    assert_eq!(local.trim(), "command ran on local");
    let id = success(call(&w, &[&["lease"][..], &filters].concat()));
    success(call(&w, &["release", id.trim()]));
    for need in ["sdk=16.1", "sdk>=17", "cap:parallel_exec", "trust=rented", "runtime:vm"] {
        let out = call(&w, &["run", "-t", "pool", "--need", "sdk<19", "--need", need, "--", "touch ran"]);
        assert_eq!(out.status.code(), Some(125), "{need} {}", text(&out.stderr));
    }
    assert!(!w.repo.join("ran").exists());
}

#[test]
fn fresh_discovery_satisfies_generic_selectors_on_the_matching_host() {
    let w = world();
    for (selector, expected) in [("node>=22", "remote"), ("node=20", "local")] {
        let out = success(call(&w, &["run", "-t", "pool", "--need", selector, "--", "node", "build"]));
        assert_eq!(out.trim(), format!("command ran on {expected}"));
    }
}

#[test]
fn matching_host_wins_and_a_tag_cannot_fake_a_tool() {
    let w = world();
    let out = call(&w, &["run", "-t", "here", "--need", "tool:node@22", "--", "touch ran"]);
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("found node@20.1.0"), "{}", text(&out.stderr));
    assert!(!w.repo.join("ran").exists());
    let remote = success(call(&w, &["run", "-t", "pool", "--need", "tool:node@22", "--", "node", "build"]));
    assert_eq!(remote.trim(), "command ran on remote");
    let local = success(call(&w, &["run", "-t", "pool", "--need", "tool:node@20", "--", "node", "build"]));
    assert_eq!(local.trim(), "command ran on local");
}

#[test]
fn tool_selection_follows_the_exact_commit_instead_of_a_later_working_copy() {
    let w = world();
    let pin = w.repo.join(".node-version");
    fs::write(&pin, "22.3\n").unwrap();
    git(&w.repo, &["add", ".node-version"]);
    git(&w.repo, &["commit", "-qm", "pin node"]);
    fs::write(&pin, "20\n").unwrap();
    let remote = success(call(&w, &["run", "-t", "box", "--ref", "HEAD", "--", "node", "test"]));
    assert_eq!(remote.trim(), "command ran on remote");
    let out = call(&w, &["run", "-t", "box", "--", "node", "test"]);
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("needs node@20"), "{}", text(&out.stderr));
    assert_eq!(success(call(&w, &["run", "-t", "here", "--", "node", "test"])).trim(), "command ran on local");
}

#[test]
fn nvmrc_is_data_from_the_selected_tree_and_intersects_other_pins() {
    let w = world();
    fs::write(w.repo.join(".nvmrc"), "v22.3.x\n").unwrap();
    git(&w.repo, &["add", ".nvmrc"]);
    git(&w.repo, &["commit", "-qm", "pin Node"]);
    fs::write(w.repo.join(".nvmrc"), "20\n").unwrap();
    success(call(&w, &["run", "-t", "box", "--ref", "HEAD", "--", "node", "test"]));
    assert_eq!(call(&w, &["run", "-t", "box", "--", "node", "test"]).status.code(), Some(125));
    success(call(&w, &["run", "-t", "here", "--", "node", "test"]));
    fs::write(w.repo.join(".node-version"), "22\n").unwrap();
    let out = call(&w, &["run", "-t", "here", "--", "node", "test"]);
    assert!(text(&out.stderr).contains("conflicting versions"), "{}", text(&out.stderr));
    fs::write(w.repo.join(".nvmrc"), "$(touch ran)").unwrap();
    assert_eq!(call(&w, &["run", "-t", "here", "--", "node", "test"]).status.code(), Some(125));
    assert!(!w.repo.join("ran").exists());
}

#[test]
fn project_requirements_apply_to_leases_and_never_execute_manifest_text() {
    let w = world();
    let pin = w.repo.join("mise.toml");
    fs::write(&pin, "[tools]\nnode='22'\n").unwrap();
    let failed = call(&w, &["lease", "-t", "here", "--need", "project-tools"]);
    assert_eq!(failed.status.code(), Some(125));
    assert!(text(&failed.stderr).contains("node@22"), "{}", text(&failed.stderr));
    fs::write(&pin, "[tools]\nnode='20'\n").unwrap();
    let id = success(call(&w, &["lease", "-t", "here", "--need", "project-tools"]));
    success(call(&w, &["release", id.trim()]));
    fs::write(&pin, "[tools]\nnode='$(touch ran)'\n").unwrap();
    assert_eq!(call(&w, &["run", "-t", "here", "--", "node", "test"]).status.code(), Some(125));
    assert!(!w.repo.join("ran").exists());
}

#[test]
fn repository_tools_cannot_shadow_a_version_probe_even_through_a_symlink() {
    let w = world();
    let evil = w.repo.join("node");
    let marker = w.root.join("invoked");
    executable(&evil, &format!("touch '{}'\necho v20.1.0", marker.display()));
    let bin = w.root.join("alias");
    fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(&evil, bin.join("node")).unwrap();
    for path in [".", w.repo.to_str().unwrap(), bin.to_str().unwrap()] {
        let out = w
            .xt(&["run", "-t", "here", "--need", "tool:node@20", "--", "touch ran"])
            .env("PATH", format!("{path}:{}:/usr/bin:/bin", w.root.join("local").display()))
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
        assert!(text(&out.stderr).contains("no active version"), "{}", text(&out.stderr));
        assert!(!marker.exists() && !w.repo.join("ran").exists());
    }
}

#[test]
fn inventory_is_scoped_to_the_destination_and_stale_versions_cannot_authorize_a_run() {
    let w = world();
    success(call(&w, &["targets", "--probe", "box"]));
    let cache = w.state.join("capacity/box.json");
    let mut report: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
    report["software_received"] = 0.into();
    fs::write(&cache, serde_json::to_vec(&report).unwrap()).unwrap();
    executable(&w.root.join("remote/node"), "echo v24.1.1");
    let list = || {
        let targets: Value = serde_json::from_str(&success(call(&w, &["targets", "--json"]))).unwrap();
        targets["targets"].as_array().unwrap().iter().find(|r| r["name"] == "box").unwrap().clone()
    };
    let old = list();
    assert!(old["reading"]["software"].is_null());
    assert_eq!(old["software"]["inventory"]["tools"]["node"], "22.3.4");
    let out = call(&w, &["run", "-t", "box", "--need", "tool:node@22", "--", "touch ran"]);
    assert_eq!(out.status.code(), Some(125));
    assert!(text(&out.stderr).contains("node@24.1.1"), "{}", text(&out.stderr));
    let config = fs::read_to_string(&w.config).unwrap().replace("builder@box", "builder@new-host");
    fs::write(&w.config, config).unwrap();
    assert!(list()["software"].is_null());
}

#[test]
fn disjoint_queued_requirements_share_a_probe_without_running_unrelated_tools() {
    use std::process::Stdio;
    let w = world();
    let gate = w.root.join("wait");
    fs::write(&gate, "").unwrap();
    let marker = w.root.join("unrelated");
    executable(&w.root.join("remote/python3"), "echo 'Python 3.13.4'");
    executable(&w.root.join("remote/deno"), &format!("touch '{}'\necho 'deno 2.0.0'", marker.display()));
    let spawn = |args: &[&str]| w.xt(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let blocker = spawn(&[
        "run",
        "-t",
        "box",
        "--timeout",
        "30s",
        "--",
        &format!("while test -f '{}' ; do sleep .05; done", gate.display()),
    ]);
    w.wait_for_runs("running", 1);
    let cache = w.state.join("capacity/box.json");
    let checked = || {
        fs::read(&cache)
            .ok()
            .and_then(|v| serde_json::from_slice::<Value>(&v).ok())
            .map(|s| s["reading"]["software"]["requested"].clone())
            .unwrap_or_default()
    };
    let first = spawn(&["run", "-t", "box", "--need", "tool:node@22", "--", "echo first"]);
    common::wait_until("partial node probe", || checked() == serde_json::json!(["node"]));
    let second = spawn(&["run", "-t", "box", "--need", "tool:python@3", "--", "echo second"]);
    common::wait_until("combined probe", || checked() == serde_json::json!(["node", "python"]));
    fs::remove_file(gate).unwrap();
    success(blocker.wait_with_output().unwrap());
    assert_eq!(success(first.wait_with_output().unwrap()).trim(), "first");
    assert_eq!(success(second.wait_with_output().unwrap()).trim(), "second");
    assert!(!marker.exists());
}

#[test]
fn a_stalled_version_command_is_bounded_and_does_not_hide_a_working_tool() {
    let w = world();
    executable(&w.root.join("local/deno"), "sleep 40");
    executable(&w.root.join("local/bun"), "echo 'not a version'; exit 1");
    let started = std::time::Instant::now();
    let list: Value = serde_json::from_str(&success(call(&w, &["targets", "--probe", "here"]))).unwrap();
    assert!(started.elapsed().as_secs() < 18);
    let inv = &list["software"];
    assert_eq!(inv["tools"]["node"], "20.1.0");
    for name in ["deno", "bun"] {
        assert!(inv["unverified"].as_array().unwrap().iter().any(|s| s == name));
        assert!(inv["tools"][name].is_null());
    }
    let out = call(&w, &["run", "-t", "here", "--need", "tool:bun", "--", "touch ran"]);
    assert_eq!(out.status.code(), Some(125));
    assert!(text(&out.stderr).contains("version check did not succeed"), "{}", text(&out.stderr));
    assert!(!w.repo.join("ran").exists());
}

#[test]
fn headless_browser_reports_versions_and_routes_through_generic_selectors() {
    let w = world();
    for (dir, bin, banner) in [
        ("local", "chromium-headless-shell", "Chromium 125.0.5.6"),
        ("remote", "chrome-headless-shell", "Google Chrome for Testing 153.0.8010.12"),
    ] {
        executable(
            &w.root.join(dir).join(bin),
            &format!(
                r#"
            test "$1" = --version && test "$#" = 1 || exit 99
            test -z "$MUST_STAY_PRIVATE" && test . -ef "$HOME" || exit 98
            echo '{banner}'"#
            ),
        );
    }
    for (target, version) in [("here", "125.0.5.6"), ("box", "153.0.8010.12")] {
        let data: Value = serde_json::from_str(&success(call(&w, &["targets", "--probe", target]))).unwrap();
        assert_eq!(data["software"]["tools"]["browser"], version);
        let report: Value = serde_json::from_str(&success(call(&w, &["targets", "--json"]))).unwrap();
        let row = report["targets"].as_array().unwrap().iter().find(|r| r["name"] == target).unwrap();
        assert!(row["observed_tags"].as_array().unwrap().contains(&Value::from(format!("browser={version}"))));
    }
    for (need, expected) in [("browser>=150", "box"), ("browser<130", "here"), ("tool:browser@153", "box")] {
        let out = success(call(&w, &["run", "-t", "pool", "--need", need, "--", "echo $XT_TARGET"]));
        assert_eq!(out.trim(), expected);
    }
}
#[test]
fn measured_browser_requires_one_real_version_despite_a_provider_label() {
    let w = world();
    let config = fs::read_to_string(&w.config).unwrap().replace("[targets.here]", "[targets.here]\nprovider='lab'");
    fs::write(&w.config, format!("{config}\n[providers.lab]\ntags=['browser=155']\n")).unwrap();
    executable(&w.root.join("local/chrome-headless-shell"), "echo 'Chromium 124.0.1'");
    let out = call(&w, &["run", "-t", "here", "--need", "tool:browser", "--need", "browser>=150", "--", "touch ran"]);
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("browser=124.0.1"), "{}", text(&out.stderr));
    assert!(!w.repo.join("ran").exists());
    executable(&w.root.join("local/chrome-headless-shell"), "echo 'error 153.1 incomplete setup'");
    let out = call(&w, &["run", "-t", "here", "--need", "tool:browser", "--", "touch ran"]);
    assert_eq!(out.status.code(), Some(125));
    assert!(!w.repo.join("ran").exists());
}
