#![allow(dead_code)]

pub mod conformance;
pub mod fake_aws;
pub mod fake_boat;
pub mod fake_circleci;
pub mod fake_github;
pub mod fake_oracle;
pub mod jujutsu;
pub mod lending;
pub mod mcp;
pub mod submodule;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

pub fn closed_hours() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let hour = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() / 3600;
    format!("hours='{:02}:00-{:02}:00'", (hour + 10) % 24, (hour + 11) % 24)
}

pub struct World {
    _dir: tempfile::TempDir,
    pub root: PathBuf,
    pub repo: PathBuf,
    pub host: PathBuf,
    pub state: PathBuf,
    pub config: PathBuf,
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

impl World {
    /// A repository with two committed files, an empty host dir, and a config
    /// with an ssh target `box` (through the fake ssh) and a local target `here`.
    pub fn new(extra_config: &str) -> World {
        let dir = tempfile::tempdir().unwrap();
        // Short, real paths: macOS's temp dir is a symlink.
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("app");
        let host = root.join("host");
        let state = root.join("state");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&host).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a.txt"), "a1\n").unwrap();
        fs::write(repo.join("c.txt"), "c1\n").unwrap();
        fs::create_dir_all(repo.join("sub")).unwrap();
        fs::write(repo.join("sub/s.txt"), "s1\n").unwrap();
        fs::write(repo.join(".gitignore"), "ignored.txt\nxt-out/\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-ssh");
        let config = root.join("targets.toml");
        let text = format!(
            "[targets.box]\nkind = \"ssh\"\nhost = \"builder@box\"\nwork_dir = \"{}\"\nssh = [\"{}\"]\nslots = 1\narch = \"arm64\"\n\n\
             [targets.here]\nkind = \"local\"\nslots = 1\nauto = false\n\n{extra_config}",
            host.display(),
            fake.display()
        );
        fs::write(&config, text).unwrap();
        World { _dir: dir, root, repo, host, state, config }
    }

    pub fn xt(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_xt"));
        cmd.args(args)
            .current_dir(&self.repo)
            .env("XT_CONFIG", &self.config)
            .env("XT_STATE_DIR", &self.state)
            // Never fall back to a Tailscale installation on the test machine.
            .env("XT_TAILSCALE_FALLBACKS", "")
            .stdin(Stdio::null());
        cmd
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.xt(args).output().unwrap()
    }

    /// The slot's checkout on the fake host.
    pub fn src(&self, slot: u32) -> PathBuf {
        self.host.join("app").join(format!("s{slot}")).join("src")
    }
}

pub fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

pub fn alive_group(pgid: i32) -> bool {
    Command::new("bash").arg("-c").arg(format!("kill -0 -- -{pgid}")).stderr(Stdio::null()).status().unwrap().success()
}

/// Poll until `f` holds, for up to fifteen seconds.
pub fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !f() {
        assert!(std::time::Instant::now() < end, "gave up waiting: {what}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

impl World {
    /// Wait until `xt ps` shows `n` runs in `state`.
    pub fn wait_for_runs(&self, state: &str, n: usize) {
        wait_until(&format!("{n} {state}"), || {
            text(&self.run(&["ps"]).stdout).lines().filter(|l| l.contains(state)).count() >= n
        });
    }
}

/// Disposable signed roster. No operating system keychain is accessed.
pub fn agent(w: &World, targets: &[&str], budget: u64) -> String {
    agent_period(w, targets, budget, false)
}
pub fn agent_period(w: &World, targets: &[&str], budget: u64, monthly: bool) -> String {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::json;
    use std::os::unix::fs::DirBuilderExt;
    let hex = |b: &[u8]| b.iter().map(|v| format!("{v:02x}")).collect::<String>();
    let pair = |n| Ed25519KeyPair::from_seed_unchecked(&[n; 32]).unwrap();
    let public = |k: &Ed25519KeyPair| hex(k.public_key().as_ref());
    let admin = pair(21);
    let issuer = public(&pair(22));
    let key = public(&pair(23));
    let dir = w.state.join("identity");
    fs::create_dir_all(&w.state).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    fs::write(dir.join("pin.json"), json!({"admin":public(&admin),"device":issuer}).to_string()).unwrap();
    let mut agents = json!([{"key":key,"issuer":issuer,"targets":targets,"secrets":["ALLOWED_TOKEN"],"expires":4102444800u64,"name":"builder","budget_usd_micros":budget}]);
    if monthly {
        agents[0]["period"] = "monthly".into();
    }
    let msg = json!(["crosstown/roster/v2", public(&admin), 1, [issuer], agents]);
    let signature = hex(admin.sign(msg.to_string().as_bytes()).as_ref());
    let roster = json!({"revision":1,"devices":[issuer],"agents":agents,"signature":signature});
    fs::write(dir.join("roster-00000000000000000001.json"), roster.to_string()).unwrap();
    let msg = json!(["crosstown/roster/v1", public(&admin), 2, [issuer]]);
    let signature = hex(admin.sign(msg.to_string().as_bytes()).as_ref());
    fs::write(w.root.join("revoke.json"), json!({"revision":2,"devices":[issuer],"signature":signature}).to_string())
        .unwrap();
    format!("xt1_{}", hex(&[23; 32]))
}
