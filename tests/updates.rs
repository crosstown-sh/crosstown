use serde_json::Value;
use std::{
    fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

fn success(out: Output) -> String {
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}
fn failed(out: Output, reason: &str) {
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains(reason), "{out:?}");
}
fn signed_input(cmd: &mut Command, byte: u8) -> Output {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(&[byte; 32]).unwrap();
    child.wait_with_output().unwrap()
}

struct Trial {
    _dir: tempfile::TempDir,
    root: PathBuf,
    feed: PathBuf,
    bin: PathBuf,
    install: PathBuf,
    key: String,
}
impl Trial {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut trial = Self {
            feed: root.join("feed"),
            bin: root.join("bin"),
            install: root.join("managed tools"),
            _dir: dir,
            root,
            key: String::new(),
        };
        fs::create_dir(&trial.feed).unwrap();
        fs::create_dir(&trial.bin).unwrap();
        fs::write(trial.root.join("config"), "[targets.here]\nkind='local'\nslots=1\n").unwrap();
        fs::write(trial.bin.join("xt"), "#!/bin/sh\necho xt 1\n").unwrap();
        fs::write(
            trial.bin.join("xtd"),
            r#"#!/bin/sh
if [ "$1" = --version ]; then echo xtd 1; exit; fi
if [ -x /usr/bin/sha256sum ]; then set -- $(/usr/bin/sha256sum "$0"); else set -- $(/usr/bin/shasum -a 256 "$0"); fi
echo "$1"
"#,
        )
        .unwrap();
        trial.key = success(signed_input(&mut trial.update("public-key"), 7));
        trial
    }

    fn cmd(&self, path: impl AsRef<Path>) -> Command {
        let mut c = Command::new(path.as_ref());
        c.env_clear()
            .current_dir(&self.root)
            .env("HOME", &self.root)
            .env("PATH", "/usr/bin:/bin")
            .env("XT_STATE_DIR", self.root.join("state"))
            .env("XT_CONFIG", self.root.join("config"))
            .stdin(Stdio::null());
        c
    }
    fn update(&self, op: &str) -> Command {
        let mut c = self.cmd(env!("CARGO_BIN_EXE_xt"));
        c.args(["update", op]);
        if !matches!(op, "publish" | "public-key") {
            c.arg("--root").arg(&self.install);
        }
        c
    }
    fn publish(&self, seq: u64, rollout: u8, from: &Path, version: &str) -> Output {
        self.publish_workers(seq, rollout, from, version, &[])
    }
    fn publish_workers(&self, seq: u64, rollout: u8, from: &Path, version: &str, workers: &[&Path]) -> Output {
        let mut cmd = self.update("publish");
        cmd.arg("--from").arg(from).arg("--into").arg(&self.feed).args([
            "--sequence",
            &seq.to_string(),
            "--rollout",
            &rollout.to_string(),
            "--release",
            version,
        ]);
        for path in workers {
            cmd.arg("--worker").arg(path);
        }
        signed_input(&mut cmd, 7)
    }
    fn offer(&self, seq: u64, rollout: u8) -> PathBuf {
        success(self.publish(seq, rollout, &self.bin, "1")).into()
    }
    fn install(&self) -> Command {
        let mut c = self.update("install");
        c.arg("--source").arg(&self.feed).arg("--key").arg(&self.key);
        c
    }
    fn report(&self, op: &str) -> Value {
        let mut cmd = if op == "install" { self.install() } else { self.update(op) };
        serde_json::from_str(&success(cmd.output().unwrap())).unwrap()
    }
    fn current(&self) -> PathBuf {
        self.install.join("current").canonicalize().unwrap()
    }
}

#[test]
fn signed_channel_only_owner_and_private_fresh_directory() {
    let mut t = Trial::new();
    let path = t.offer(1, 100);
    let good = t.key.clone();
    t.key = success(signed_input(&mut t.update("public-key"), 9));
    failed(t.install().output().unwrap(), "signature");
    t.key = good;
    failed(t.install().env("XT_KEY", "untrusted").output().unwrap(), "member credential");
    let data = fs::read(&path).unwrap();
    let mut bad: Value = serde_json::from_slice(&data).unwrap();
    bad["release"]["rollout"] = 0.into();
    fs::write(&path, bad.to_string()).unwrap();
    failed(t.install().output().unwrap(), "signature");
    fs::write(&path, vec![0u8; 17000]).unwrap();
    failed(t.install().output().unwrap(), "oversize");
    assert!(!t.install.exists());
    fs::write(path, data).unwrap();
    fs::create_dir(&t.install).unwrap();
    failed(t.install().output().unwrap(), "new directory");
    assert_eq!(fs::read_dir(&t.install).unwrap().count(), 0);
    fs::set_permissions(&t.install, fs::Permissions::from_mode(0o755)).unwrap();
    failed(t.update("apply").output().unwrap(), "private installation");
}

#[test]
fn deferred_and_checked_offers_ratchet_even_without_objects() {
    let t = Trial::new();
    let path = t.offer(1, 100);
    let old = fs::read(&path).unwrap();
    let first = t.report("install");
    let dir = t.current();
    assert_eq!(first["active"]["sequence"], 1);
    failed(t.publish(1, 100, &t.bin, "1"), "increase");
    t.offer(2, 0);
    let report = t.report("apply");
    assert_eq!(report["outcome"], "deferred");
    assert_eq!(report["bucket"], first["bucket"]);
    fs::write(&path, &old).unwrap();
    failed(t.update("check").output().unwrap(), "rollback");
    t.offer(2, 100);
    failed(t.update("apply").output().unwrap(), "conflicting");
    t.offer(3, 100);
    let report = t.report("check");
    assert_eq!(report["outcome"], "available");
    let blob = t.feed.join(report["seen"]["xtd"]["sha256"].as_str().unwrap());
    let original = fs::read(&blob).unwrap();
    fs::write(&blob, &original[1..]).unwrap();
    failed(t.update("apply").output().unwrap(), "short release");
    fs::write(&blob, vec![0; original.len() + 1]).unwrap();
    failed(t.update("apply").output().unwrap(), "oversize");
    fs::write(&blob, vec![0; original.len()]).unwrap();
    failed(t.update("apply").output().unwrap(), "digest");
    assert_eq!(dir, t.current());
    fs::write(&blob, original).unwrap();
    assert_eq!(t.report("apply")["outcome"], "activated");
    let new = t.current();
    assert_ne!(dir, new);
    assert!(dir.join("xtd").is_file());
    assert_eq!(t.report("apply")["outcome"], "current");
    // Simulate a crash after staging and before the link swap.
    let link = t.install.join("current");
    fs::remove_file(&link).unwrap();
    symlink(dir.strip_prefix(&t.install).unwrap(), link).unwrap();
    fs::remove_file(blob).unwrap();
    assert_eq!(t.report("apply")["outcome"], "activated");
    assert_eq!(t.current(), new);
    fs::rename(&t.feed, t.root.join("offline")).unwrap();
    assert_eq!(t.report("status")["active"]["sequence"], 3);
}

#[test]
fn both_digests_checked_before_execution_and_failed_worker_preserves_old_install() {
    let t = Trial::new();
    t.offer(1, 100);
    t.report("install");
    let dir = t.current();
    let marker = t.root.join("client-ran");
    fs::write(t.bin.join("xt"), format!("#!/bin/sh\necho yes > '{}'\necho xt 1\n", marker.display())).unwrap();
    fs::write(t.bin.join("xtd"), "#!/bin/sh\necho xtd 2\n").unwrap();
    let manifest = t.offer(2, 100);
    let signed: Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
    let blob = t.feed.join(signed["release"]["xtd"]["sha256"].as_str().unwrap());
    let original = fs::read(&blob).unwrap();
    fs::write(&blob, vec![0; original.len()]).unwrap();
    failed(t.update("apply").output().unwrap(), "digest");
    assert!(!marker.exists());
    fs::write(&blob, original).unwrap();
    failed(t.update("apply").output().unwrap(), "xtd failed release self-check");
    assert!(marker.exists());
    assert_eq!(dir, t.current());
    assert_eq!(t.report("status")["seen"]["sequence"], 2);
    let lock = fs::File::open(&t.install).unwrap();
    lock.try_lock().unwrap();
    failed(t.update("apply").output().unwrap(), "busy");
    drop(lock);
    fs::remove_file(t.install.join("current")).unwrap();
    symlink(&t.root, t.install.join("current")).unwrap();
    failed(t.update("apply").output().unwrap(), "unexpected current");
}

#[test]
fn persistent_queue_activates_real_pair_without_replacing_running_worker() {
    queued_update(1);
}

#[test]
#[ignore = "installs three private generations and starts 36 concurrent commands"]
fn signed_update_with_36_callers() {
    queued_update(36);
}

fn queued_update(callers: usize) {
    let t = Trial::new();
    let debug = Path::new(env!("CARGO_BIN_EXE_xt")).parent().unwrap();
    let bin = std::env::var_os("XT_TEST_BINS").map(PathBuf::from).unwrap_or_else(|| debug.to_owned());
    let publish = |seq, source: &Path| success(t.publish(seq, 100, source, env!("CARGO_PKG_VERSION")));
    publish(1, &bin);
    let first = t.report("install");
    assert_eq!(first["auto"], false);
    let old = t.current();
    let xt = t.install.join("current/xt");
    let xtd = t.install.join("current/xtd");
    let client = |args: &[&str]| success(t.cmd(&xt).args(args).output().unwrap());
    failed(t.cmd(&xtd).args(["2", "version", "."]).output().unwrap(), "client protocol 2, xtd requires 1");
    client(&["setup", "shims"]);
    let service = client(&["setup", "xtd", "--print"]);
    assert!(service.contains(xtd.to_str().unwrap()), "{service}");
    assert_eq!(fs::read_link(t.root.join("state/shims/.xt-exec")).unwrap(), xt);
    // Exercise both transitions when a packaged release is available.
    publish(2, debug);
    success(t.update("auto").arg("true").output().unwrap());
    let mut queue =
        t.cmd(&xtd).args(["serve", "--persistent"]).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(45);
    while t.current() == old && std::time::Instant::now() < end && queue.try_wait().unwrap().is_none() {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // Hold a shim inside the real queue while another generation is installed.
    let tools = t.root.join("tools");
    fs::create_dir(&tools).unwrap();
    let tool = tools.join("cargo");
    fs::write(
        &tool,
        r#"#!/bin/sh
echo started >> "$HOME/trace-$CALLER"
i=0
while [ ! -e "$HOME/resume" ]; do
    i=$((i+1))
    if [ "$i" -gt 600 ]; then exit 72; fi
    sleep .05
done
echo finished >> "$HOME/trace-$CALLER"
exit 13
"#,
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
    let shim = t.root.join("state/shims");
    let jobs: Vec<_> = (0..callers)
        .map(|i| {
            t.cmd(shim.join("cargo"))
                .env("CALLER", i.to_string())
                .env("CLAUDECODE", "1")
                .arg("test")
                .env("PATH", format!("{}:{}:/bin:/usr/bin", shim.display(), tools.display()))
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let trace = |i| t.root.join(format!("trace-{i}"));
    let end = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let now: Value = serde_json::from_str(&client(&["daemon", "status", "--json"])).unwrap();
        if (now["clients"] == callers && (0..callers).any(|i| trace(i).exists())) || std::time::Instant::now() >= end {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let before = t.current();
    publish(3, &bin);
    let apply = t.cmd(&xt).args(["update", "apply", "--root"]).arg(&t.install).output().unwrap();
    let status = t.cmd(&xt).args(["daemon", "status", "--json"]).output().unwrap();
    fs::write(t.root.join("resume"), "go").unwrap();
    let runs: Vec<_> = jobs.into_iter().map(|job| job.wait_with_output().unwrap()).collect();
    let stop = t.cmd(&xt).args(["daemon", "stop"]).output().unwrap();
    if !stop.status.success() {
        let _ = queue.kill();
    }
    let pid = queue.id();
    success(queue.wait_with_output().unwrap());
    success(stop);
    let status: Value = serde_json::from_str(&success(status)).unwrap();
    assert_eq!(status["pid"], pid);
    assert_eq!(status["clients"], callers, "{status}");
    assert_eq!(status["waiting"], callers - 1, "{status}");
    for (i, run) in runs.iter().enumerate() {
        assert_eq!(run.status.code(), Some(13), "{run:?}");
        assert_eq!(fs::read_to_string(trace(i)).unwrap(), "started\nfinished\n");
    }
    success(apply);
    assert_ne!(before, old);
    assert_ne!(before, t.current());
    if bin.canonicalize().unwrap() != debug.canonicalize().unwrap() {
        for name in ["xt", "xtd"] {
            assert_ne!(
                crosstown::helper_version(&before.join(name)).unwrap(),
                crosstown::helper_version(&t.current().join(name)).unwrap(),
                "{name} did not change builds"
            );
        }
    }
    assert_ne!(t.current(), old);
    assert_eq!(t.report("status")["active"]["sequence"], 3);
    assert!(old.join("xtd").is_file());
    assert_eq!(client(&["setup", "xtd", "--print"]), service);
    client(&["shims", "status", "--json"]);
    success(t.update("auto").arg("false").output().unwrap());
    assert_eq!(t.report("status")["auto"], false);
}

// The SSH fixture simulates another platform locally. No emulator or remote
// host is required. The real client must select and send these exact bytes.
fn other_platform() -> (&'static str, &'static str, &'static str) {
    if cfg!(target_os = "linux") {
        ("Darwin arm64", "macos aarch64", "macos-arm64")
    } else {
        ("Linux aarch64", "linux aarch64", "linux-arm64")
    }
}

#[test]
fn worker_objects_are_signed_checked_and_preserved_on_upgrade() {
    let t = Trial::new();
    let (_, platform, name) = other_platform();
    let extra = t.root.join("misleading name");
    let invalid = t.root.join("invalid");
    let marker = t.root.join("executed");
    let publish = |seq, workers: &[&Path]| t.publish_workers(seq, 100, &t.bin, "1", workers);
    fs::write(
        &extra,
        format!("#!/bin/sh\n# crosstown/xtd-build/v1 {platform} 1 1\ntouch '{}'\nexit 1\n", marker.display()),
    )
    .unwrap();
    fs::write(&invalid, "missing identity").unwrap();
    failed(publish(1, &[&invalid]), "missing xtd build identity");
    failed(publish(1, &[&extra, &extra]), "duplicate worker");
    let manifest = PathBuf::from(success(publish(1, &[&extra])));
    let original = fs::read(&manifest).unwrap();
    let mut tamper: Value = serde_json::from_slice(&original).unwrap();
    tamper["release"]["workers"][name]["length"] = 1.into();
    fs::write(&manifest, tamper.to_string()).unwrap();
    failed(t.install().output().unwrap(), "signature");
    fs::write(&manifest, original).unwrap();
    let active = t.report("install");
    let first = t.current();
    let helper = first.join(format!("xtd-{name}"));
    assert_eq!(fs::read(&extra).unwrap(), fs::read(&helper).unwrap());
    assert_eq!(active["active"]["workers"][name]["sha256"], crosstown::helper_version(&extra).unwrap());
    // An otherwise valid signed update must not strand a previous platform.
    t.offer(2, 100);
    failed(t.update("check").output().unwrap(), "would remove");
    failed(t.update("apply").output().unwrap(), "would remove");
    assert_eq!(t.current(), first);
    fs::write(&extra, format!("crosstown/xtd-build/v1 {platform} 1 1\nnew worker")).unwrap();
    success(publish(3, &[&extra]));
    let offered = t.report("check");
    let blob = t.feed.join(offered["seen"]["workers"][name]["sha256"].as_str().unwrap());
    let good = fs::read(&blob).unwrap();
    fs::remove_file(&blob).unwrap();
    failed(t.update("apply").output().unwrap(), "download");
    fs::write(&blob, vec![0; good.len()]).unwrap();
    failed(t.update("apply").output().unwrap(), "digest");
    assert_eq!(t.current(), first);
    fs::write(&blob, &good).unwrap();
    assert_eq!(t.report("apply")["outcome"], "activated");
    assert_ne!(t.current(), first);
    assert_eq!(fs::read(t.current().join(format!("xtd-{name}"))).unwrap(), good);
    assert!(helper.exists() && !marker.exists());
}

#[test]
fn ssh_uses_the_signed_worker_for_the_observed_platform_before_sending_a_job() {
    let t = Trial::new();
    let (uname, platform, name) = other_platform();
    let local = Path::new(env!("CARGO_BIN_EXE_xt")).parent().unwrap();
    let ssh = t.root.join("ssh");
    let work = t.root.join("test-worker");
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-ssh");
    fs::write(
        &ssh,
        format!(
            r#"#!/bin/sh
case "$*" in
*uname*-sm*) echo '{uname}'; exit 0 ;;
esac
exec '{}' "$@"
"#,
            fake.display()
        ),
    )
    .unwrap();
    let config = format!(
        "[targets.lab]\nkind='ssh'\nhost='builder@lab'\nwork_dir='{}'\nssh=['bash','{}']\nslots=1\n",
        work.display(),
        ssh.display()
    );
    fs::write(t.root.join("config"), &config).unwrap();
    let worker = t.root.join("cross worker");
    let version = env!("CARGO_PKG_VERSION");
    let header = format!("#!/bin/sh\n# crosstown/xtd-build/v1 {platform} 1 {version}\n");
    let publish = |seq| success(t.publish_workers(seq, 100, local, version, &[&worker]));
    fs::write(&worker, format!("{header}echo wrong\n")).unwrap();
    publish(1);
    t.report("install");
    let first = t.current();
    let client = |dir: &Path, args: &[&str]| t.cmd(dir.join("xt")).args(args).output().unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(t.root.join(".ssh")).unwrap();
    fs::write(t.root.join(".ssh/config"), "Host lab\n").unwrap();
    let inspect = |dir: &Path| {
        let lookup = t
            .cmd(dir.join("xt"))
            .env("PATH", &t.root)
            .args(["discover", "ssh", "--inspect", "lab", "--json"])
            .output()
            .unwrap();
        let data: Value = serde_json::from_str(&success(lookup)).unwrap();
        assert_eq!(data["items"][0]["fields"]["platform"], name);
        data["items"][0]["worker"].clone()
    };
    // The advisory check reads only local bytes. The subsequent real probe
    // still has to verify the helper protocol before a job can be accepted.
    assert_eq!(inspect(&first), "available");
    assert!(!work.exists());
    let probe = ["targets", "--probe", "lab"];
    let bad = client(&first, &probe);
    failed(bad, "native worker failed protocol");
    assert!(!work.join("app.git").exists());
    fs::write(
        &worker,
        format!(
            r#"{header}if [ "$2" = version ]; then
 if [ -x /usr/bin/sha256sum ]; then set -- $(/usr/bin/sha256sum "$0"); else set -- $(/usr/bin/shasum -a 256 "$0"); fi
 echo "$1"; exit
fi
exec '{}' "$@"
"#,
            local.join("xtd").display()
        ),
    )
    .unwrap();
    publish(2);
    t.report("apply");
    let dir = t.current();
    fs::rename(&t.feed, t.root.join("offline")).unwrap();
    let checks: Value = serde_json::from_str(&success(client(&dir, &["doctor", "--ssh", "--json"]))).unwrap();
    assert_eq!(checks["workers"][0]["helper"]["sha256"], crosstown::helper_version(&worker).unwrap());
    let report = success(client(&dir, &["doctor"]));
    assert!(report.contains("signed release"), "{report}");
    let reading: Value = serde_json::from_str(&success(client(&dir, &probe))).unwrap();
    assert_eq!(reading["slots"][0]["slot"], 1);
    let hash = crosstown::helper_version(&worker).unwrap();
    assert_eq!(fs::read(work.join(format!("helpers/{hash}.xtd"))).unwrap(), fs::read(&worker).unwrap());
    assert_eq!(success(client(&dir, &["run", "-t", "lab", "--no-source", "--", "printf worked"])), "worked");
    failed(client(&first, &probe), "native worker failed protocol");

    // A later release has a different worker digest. Keep the original
    // lease across the switch and check which helper actually handles exec.
    fs::rename(t.root.join("offline"), &t.feed).unwrap();
    let lease = success(client(&dir, &["lease", "--no-source", "-t", "lab", "--ttl", "90s"]));
    let changed = fs::read_to_string(&worker).unwrap().replace(
        "exec '",
        r#"if [ "$2" = run ]; then echo newer >> "$3/launches"; fi
exec '"#,
    );
    fs::write(&worker, changed).unwrap();
    publish(3);
    t.report("apply");
    let next = t.current();
    assert_ne!(next, dir);
    let held = client(&next, &["exec", &lease, "--", "printf held"]);
    let release = client(&next, &["release", &lease]);
    assert_eq!(success(held), "held");
    success(release);
    assert!(!work.join("launches").exists());
    assert_eq!(success(client(&next, &["run", "-t", "lab", "--no-source", "--", "printf newer"])), "newer");
    assert_eq!(fs::read_to_string(work.join("launches")).unwrap(), "newer\n");
    assert!(work.join(format!("helpers/{hash}.xtd")).is_file());

    // An explicit override wins, even when its path cannot be read.
    fs::write(t.root.join("config"), format!("{config}xtd_path='/missing/xtd'\n")).unwrap();
    failed(client(&dir, &probe), "can't read xtd_path");
    fs::write(t.root.join("config"), config).unwrap();
    let staged = dir.join(format!("xtd-{name}"));
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&staged, vec![0; fs::metadata(&staged).unwrap().len() as usize]).unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o500)).unwrap();
    assert_eq!(inspect(&dir), "invalid");
    failed(client(&dir, &probe), "digest mismatch");
}

#[test]
fn approval_binds_the_last_checked_offer_and_desktop_choice() {
    let t = Trial::new();
    t.offer(1, 100);
    failed(t.install().arg("--desktop").output().unwrap(), "release type");
    assert!(!t.install.exists());
    t.report("install");
    let old = t.current();
    t.offer(2, 100);
    let plan = t.report("check");
    let apply =
        |offer: &Value| t.update("apply").arg("--expected").arg(offer["offer_id"].as_str().unwrap()).output().unwrap();
    t.offer(3, 100);
    failed(apply(&plan), "offer changed");
    assert_eq!(t.current(), old);
    let fresh = t.report("check");
    failed(apply(&plan), "offer changed");
    success(apply(&fresh));
    assert_ne!(t.current(), old);
}

#[test]
#[ignore = "requires a matching extracted application in XT_TEST_DESKTOP_APP and a local loopback port"]
fn desktop_release_preserves_the_link_and_the_running_generation() {
    let t = Trial::new();
    let app = PathBuf::from(std::env::var_os("XT_TEST_DESKTOP_APP").expect("choose an extracted desktop application"))
        .canonicalize()
        .unwrap();
    let dir = if cfg!(target_os = "macos") { "Crosstown.app/Contents/MacOS" } else { "Crosstown/bin" };
    let publish = |seq: u32| {
        let mut cmd = t.update("publish");
        cmd.args(["--desktop", "--from"]).arg(&app).arg("--into").arg(&t.feed).args([
            "--sequence",
            &seq.to_string(),
            "--release",
            env!("CARGO_PKG_VERSION"),
        ]);
        PathBuf::from(success(signed_input(&mut cmd, 7)))
    };
    let manifest = publish(1);
    let original = fs::read(&manifest).unwrap();
    let mut tampered: Value = serde_json::from_slice(&original).unwrap();
    tampered["release"]["desktop"]["files"]["unexpected"] = tampered["release"]["xt"].clone();
    fs::write(&manifest, tampered.to_string()).unwrap();
    failed(t.install().arg("--desktop").output().unwrap(), "signature");
    fs::write(&manifest, original).unwrap();
    failed(t.install().output().unwrap(), "release type");
    let first: Value = serde_json::from_str(&success(t.install().arg("--desktop").output().unwrap())).unwrap();
    let current = t.install.join("current").join(dir);
    assert_eq!(first["bin"], current.to_str().unwrap());
    let tray = current.join("xt-tray");
    let link = t.root.join(".local/bin/xt");
    let old = t.current();
    let old_xt = old.join(dir).join("xt");
    let menu = |label: &str| {
        let output = success(t.cmd(&tray).arg("--check").output().unwrap());
        assert!(output.contains("Check for updates") && output.contains(label), "{output}");
    };
    menu("Running build 1");
    success(t.cmd(&tray).arg("--link-xt").output().unwrap());
    assert_eq!(fs::read_link(&link).unwrap(), current.join("xt"));
    let os = if cfg!(target_os = "macos") || cfg!(target_arch = "x86_64") { "arm64" } else { "x64" };
    fs::write(
        t.root.join("config"),
        format!("[targets.lab]\nkind='ssh'\nhost='unused.invalid'\nwork_dir='/tmp/work'\nos='linux'\narch='{os}'\n"),
    )
    .unwrap();
    let inspect = |client: &Path| {
        let report: Value = serde_json::from_str(&success(
            t.cmd(client).args(["doctor", "--ssh", "--offline", "--json"]).output().unwrap(),
        ))
        .unwrap();
        assert_eq!(report["workers"][0]["helper"]["source"], "signed release");
    };
    inspect(&link);
    publish(2);
    let reviewed = t.report("check");
    let file = reviewed["seen"]["desktop"]["files"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(name, _)| name.ends_with("/xt-tray"))
        .unwrap()
        .1;
    let blob = t.feed.join(file["sha256"].as_str().unwrap());
    let mut bytes = fs::read(&blob).unwrap();
    bytes[0] ^= 1;
    fs::write(&blob, &bytes).unwrap();
    let activate = || {
        t.cmd(&link)
            .args(["update", "apply", "--root"])
            .arg(&t.install)
            .arg("--expected")
            .arg(reviewed["offer_id"].as_str().unwrap())
            .output()
            .unwrap()
    };
    failed(activate(), "digest");
    assert_eq!(t.current(), old);
    bytes[0] ^= 1;
    fs::write(&blob, bytes).unwrap();
    let mut running = t
        .cmd(&old_xt)
        .args(["ui", "--demo", "--parent-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(running.stdout.as_mut().unwrap()), &mut ready).unwrap();
    assert!(ready.starts_with("http://127.0.0.1:"));
    success(activate());
    assert_ne!(t.current(), old);
    assert!(running.try_wait().unwrap().is_none());
    drop(running.stdin.take());
    assert!(running.wait().unwrap().success());
    assert_eq!(link.canonicalize().unwrap(), t.current().join(dir).join("xt"));
    inspect(&old_xt);
    inspect(&link);
    menu("Running build 2");
    success(t.cmd(&tray).arg("--unlink-xt").output().unwrap());
    assert!(link.symlink_metadata().is_err());
    assert!(old_xt.exists());
}
