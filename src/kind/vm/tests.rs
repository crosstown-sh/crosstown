use super::*;
use crate::{config::Config, kind::EnvSet, snapshot, state::State};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::symlink,
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

fn config(disk: &Path, bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let id = format!("sha256:{}", crate::identity::hex(digest.as_ref()));
    format!(
        r#"
[providers.lab.vm]
engine = "qemu-kvm"
client = "/missing/qemu-system-x86_64"
[[providers.lab.vm.images]]
id = "{id}"
disk = '{}'
disk_bytes = {}
cpus = 2
memory_mib = 512
[targets.guest]
kind = "vm"
provider = "lab"
image = "{id}"
egress = []
runtime = "vm"
setup = """echo FROM_SETUP=ok >> "$XT_ENV" """
"#,
        disk.display(),
        bytes.len()
    )
}

#[test]
fn vm_only_uses_an_approved_offline_shape() -> Result<()> {
    let toml = config(Path::new("/base.raw"), &[1; 512]);
    let cfg = Config::parse(&toml)?;
    let t = cfg.target("guest")?;
    assert_eq!(resources(t), Some(Resources { cpu: 2, mem: 512 << 20, disk: 512 }));
    assert_eq!(t.connector().capabilities(t).runtime, "vm");
    for altered in [
        toml.replace("egress = []", "egress = ['host.example']"),
        toml.replace("egress = []", ""),
        toml.replace("qemu-kvm", "other"),
        toml.replace("image = \"sha256:", "image = \"sha256:0"),
        toml.replace("disk_bytes = 512", "disk_bytes = 511"),
        toml.replace("/base.raw", "relative.raw"),
        format!("{toml}\nos = 'macos'"),
        format!("{toml}\narch = 'arm64'"),
        format!("{toml}\nxtd_path = '/helper'"),
        format!("{toml}\ncache_key_files = ['key']"),
        format!("{toml}\nsecrets = ['TOKEN']"),
    ] {
        assert!(Config::parse(&altered).is_err(), "{altered}");
    }
    Ok(())
}

#[test]
fn disk_is_checked_while_copying_and_only_a_descriptor_reaches_qemu() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().join("original.raw");
    let bytes = [7; 1024];
    fs::write(&base, bytes)?;
    let cfg = Config::parse(&config(&base, &bytes))?;
    let t = cfg.target("guest")?;
    let e = engine(t)?;
    let image = e.image(t)?;
    let mut clone = tempfile::tempfile()?;
    image.copy_verified(Some(&mut clone), None)?;
    let mut first = [0; 4];
    clone.read_exact(&mut first)?;
    assert_eq!(first, [7; 4]);
    clone.write_all(b"test")?;
    assert_eq!(fs::read(&base)?, bytes);
    let cmd = e.command(image, 8);
    let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
    for pair in [
        ["-nic", "none"],
        ["-monitor", "none"],
        ["-accel", "kvm"],
        ["-smp", "2"],
        ["-m", "512"],
        ["-add-fd", "fd=8,set=1"],
        ["-drive", "file=/dev/fdset/1,format=raw,if=virtio"],
    ] {
        assert!(args.windows(2).any(|p| p == pair));
    }
    assert!(!args.iter().any(|a| a.contains("original") || a.contains("fsdev") || a.contains("virtfs")));
    fs::write(&base, [8; 1024])?;
    assert!(image.copy_verified(None, None).unwrap_err().to_string().contains("digest"));
    fs::write(&base, [8; 512])?;
    assert!(image.copy_verified(None, None).is_err());
    fs::rename(&base, tmp.path().join("other"))?;
    symlink("other", &base)?;
    assert!(image.copy_verified(None, None).is_err());
    Ok(())
}

fn with_job(source: bool, test: impl FnOnce(&mut Job) -> Result<()>) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let cfg = Config::parse(&config(&root.join("base.raw"), &[0; 512]))?;
    let state = State::at(root.join("state"))?;
    let id = "261216-120000-0000f00d";
    fs::create_dir(state.run_dir(id))?;
    let checkout = root.join("repo");
    fs::create_dir_all(checkout.join("sub"))?;
    let git = |args: &[&str]| -> Result<()> {
        let out = Command::new("git")
            .current_dir(&checkout)
            .env_clear()
            .env("HOME", root)
            .env("PATH", "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin")
            .args(["-c", "user.name=Fixture", "-c", "user.email=test@example.org"])
            .args(args)
            .output()?;
        ensure!(out.status.success(), "git failed: {}", String::from_utf8_lossy(&out.stderr));
        Ok(())
    };
    let (repo, snapshot) = if source {
        git(&["init", "-q", "--template="])?;
        fs::write(checkout.join("sub/tracked"), "clean")?;
        git(&["add", "."])?;
        git(&["commit", "-q", "-m", "initial"])?;
        fs::write(checkout.join("sub/tracked"), "dirty")?;
        fs::write(checkout.join("sub/new"), "added")?;
        let repo = snapshot::find_repo(&checkout, None)?.context("missing test repo")?;
        let snap = repo.snapshot(snapshot::Source::WorkingTree { untracked: true }, &Default::default())?;
        (Some(repo), Some(snap))
    } else {
        (None, None)
    };
    let env = EnvSet { literal: vec![("INPUT".into(), "don't expand $HOME".into())], ..Default::default() };
    let fetch = vec!["bytes.bin".to_owned()];
    let mut job = Job {
        id,
        state: &state,
        target_name: "guest",
        target: cfg.target("guest")?,
        slot: 1,
        workspace: "demo",
        repo: repo.as_ref(),
        snapshot: snapshot.as_ref(),
        no_source: !source,
        cwd: &checkout,
        rel: if source { "sub" } else { "" },
        line: "true",
        env: &env,
        fetch: if source { &fetch } else { &[] },
        keep: &[],
        input: None,
        out: &root.join("out"),
        deadline: Some(Instant::now() + Duration::from_secs(15)),
        timeout_secs: Some(15),
        min_memory_gbs: None,
        log: Arc::new(Mutex::new(File::create(state.run_dir(id).join("log"))?)),
        quiet: true,
        cache_key: None,
        lease: None,
        tty: false,
        session: false,
        toolchains: &[],
        results: Default::default(),
        startup: crate::placement::startup::Clock::new(),
    };
    test(&mut job)
}

fn child(cmd: &mut Command, base: &Path) -> Result<engine::Guest> {
    Ok(engine::Guest(
        cmd.current_dir(base)
            .env_clear()
            .env("HOME", base)
            .env("PATH", "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    ))
}

#[test]
fn channel_rejects_wrong_receipts_large_frames_truncation_and_stalls() -> Result<()> {
    with_job(false, |job| {
        for (reply, reason) in [
            (r#"printf '\003\000\000\000\052{"run":"x","code":0,"results":0,"fetch":0}'"#, "wrong VM exit receipt"),
            (r"printf '\003\377\377\377\377'", "invalid VM frame size"),
            (r"printf '\003\000\000\000\010hi'", "channel ended"),
            (r"printf '\004\000\000\000\001x'; exec sleep 20", "VM guest failed"),
        ] {
            let mut vm = child(
                Command::new("/bin/sh")
                    .args(["-c", &format!(r"printf 'XTVM1\n\r\n'; dd bs=1 count=6 >/dev/null 2>/dev/null; {reply}")]),
                job.cwd,
            )?;
            let err = wire::exchange(&mut vm, job, b"{}", None, || Ok(())).err().context("reply accepted")?;
            assert!(err.to_string().contains(reason), "{err:#}");
            vm.stop()?;
        }
        let mut vm = child(Command::new("/bin/sleep").arg("10"), job.cwd)?;
        job.deadline = Some(Instant::now() + Duration::from_millis(100));
        let err = wire::exchange(&mut vm, job, b"{}", None, || Ok(())).err().context("stall accepted")?;
        assert_eq!(proc::halt_of(&err), Some(proc::Halt::TimedOut));
        vm.stop()?;
        assert!(vm.0.try_wait()?.is_some());
        Ok(())
    })
}

#[test]
#[ignore = "supply XT_TEST_BINS with the packaged xtd"]
fn standalone_vm_guest() -> Result<()> {
    let exe = std::path::PathBuf::from(std::env::var("XT_TEST_BINS")?).join("xtd").canonicalize()?;
    for source in [true, false] {
        with_job(source, |job| {
            let base = tempfile::tempdir()?;
            job.line = if source {
                r#"set -eu
test "$(cat tracked)" = dirty
test "$(cat new)" = added
test "$(git rev-list --count HEAD)" = 1
test "$PWD" = "$XT_ROOT/sub"
test "$INPUT" = "don't expand \$HOME"
test "$FROM_SETUP" = ok
printf '\001\000\377' > bytes.bin
printf '<testsuite><testcase name="a"/></testsuite>' > tests.xml
echo hello
echo error-line >&2
sleep 30 &
exit 17"#
            } else {
                r#"test -z "$(ls -A)" && test "$FROM_SETUP" = ok && echo empty"#
            };
            if source {
                job.results = serde_json::from_value(
                    json!({"junit":["tests.xml"],"defaults":[],"artifacts":[{"name":"binary","pattern":"bytes.bin"}],"fail_on_test_failures":false}),
                )?;
            }
            let mut vm = child(Command::new(&exe).args(["vm-guest", "--stdio"]), base.path())?;
            let (header, pack) = wire::prepare(job)?;
            let reply = wire::exchange(&mut vm, job, &header, pack, || Ok(()))?;
            vm.stop()?;
            let log = fs::read_to_string(job.state.run_dir(job.id).join("log"))?;
            if source {
                assert_eq!(reply.code, 17, "{log}");
                assert!(log.contains("hello") && log.contains("error-line"));
                results::accept(job, reply.code, reply.results.context("missing results")?)?;
                crate::worker_container::accept(reply.fetch.context("missing fetch")?, &job.fetch_dir(), job.fetch)?;
                assert_eq!(fs::read(job.out.join("artifacts/binary/bytes.bin"))?, [1, 0, 255]);
                assert_eq!(fs::read(job.fetch_dir().join("bytes.bin"))?, [1, 0, 255]);
                let data: Value = serde_json::from_slice(&fs::read(job.state.run_dir(job.id).join("results.json"))?)?;
                assert!(data["report"]["summary"].is_object(), "{data}");
                assert!(!job.cwd.join("sub/bytes.bin").exists());
            } else {
                assert_eq!(reply.code, 0, "{log}");
                assert_eq!(log, "empty\n");
                assert!(reply.results.is_none() && reply.fetch.is_none());
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
#[ignore = "supply XT_TEST_BINS with the packaged xtd"]
fn worker_packs_only_the_pinned_snapshot_and_stages_an_offline_receipt() -> Result<()> {
    let exe = std::path::PathBuf::from(std::env::var("XT_TEST_BINS")?).join("xtd").canonicalize()?;
    with_job(true, |job| {
        let tmp = tempfile::tempdir()?;
        let work = tmp.path();
        fs::create_dir(work.join("run"))?;
        let bare = work.join("app.git");
        let commit = &job.snapshot.unwrap().commit;
        let root = job.repo.unwrap().object_root();
        let git = |at: &Path, args: &[&str]| -> Result<()> {
            let out = Command::new("git").current_dir(at).env("GIT_CONFIG_GLOBAL", "/dev/null").args(args).output()?;
            ensure!(out.status.success(), "git failed: {}", String::from_utf8_lossy(&out.stderr));
            Ok(())
        };
        git(root, &["clone", "--quiet", "--bare", ".", bare.to_str().unwrap()])?;
        let e = engine(job.target)?;
        let vm_offer = worker::Offer::from_image(e, e.image(job.target)?);
        let results: results::Spec = serde_json::from_value(
            json!({"junit":["tests.xml"],"defaults":[],"artifacts":[],"fail_on_test_failures":false}),
        )?;
        let task = worker::Task {
            work,
            offer: &vm_offer,
            run: job.id,
            workspace: "app",
            source: Some((&bare, commit)),
            rel: job.rel,
            env: &job.env.script(),
            setup: job.target.setup.as_deref().unwrap(),
            line: r#"set -eu
test "$(cat tracked)" = dirty
test "$(cat new)" = added
test "$(git rev-list --count HEAD)" = 1
test "$FROM_SETUP" = ok
printf '\001\000\377' > bytes.bin
printf '<testsuite><testcase name="a"/></testsuite>' > tests.xml
exit 17"#,
            deadline: job.deadline,
            fetch: job.fetch,
            results: &results,
        };
        assert!(task.prepare().is_err());
        let pin = format!("refs/heads/xt/{}", job.id);
        git(&bare, &["update-ref", &pin, "HEAD"])?;
        assert!(task.prepare().is_err());
        git(&bare, &["update-ref", &pin, commit])?;
        let (header, pack) = task.prepare()?;
        let guest = tempfile::tempdir()?;
        let mut vm = child(Command::new(&exe).args(["vm-guest", "--stdio"]), guest.path())?;
        let channel = wire::Channel { id: job.id, deadline: job.deadline, results: true, fetch: true, log: None };
        let reply = wire::exchange_to(&mut vm, &channel, &header, pack, || Ok(()))?;
        vm.stop()?;
        let (code, usage) = task.stage(reply)?;
        assert_eq!(code, 17);
        assert_eq!(usage["vm_image"], serde_json::to_value(&vm_offer)?);
        assert_eq!(usage["removed"], true);
        for name in ["results", "guest-files"] {
            assert_eq!(usage[name], true);
            assert!(work.join(format!("run/{name}-{}.zip", job.id)).is_file());
        }
        let archive = File::open(work.join(format!("run/guest-files-{}.zip", job.id)))?;
        crate::worker_container::accept(archive, &job.fetch_dir(), job.fetch)?;
        assert_eq!(fs::read(job.fetch_dir().join("bytes.bin"))?, [1, 0, 255]);
        assert!(!work.join("app/s1/src").exists());
        Ok(())
    })
}

#[test]
fn lending_stops_a_stalled_guest_but_preserves_a_completed_exit_125() -> Result<()> {
    use lending::Completion;
    with_job(false, |job| {
        let channel =
            wire::Channel { id: job.id, deadline: job.deadline, results: false, fetch: false, log: Some(&job.log) };
        // Use real pipes and the same unreaped foreground child as the VMM.
        let hello = r"printf 'XTVM1\n\r\n'; dd bs=1 count=6 >/dev/null 2>/dev/null";
        let mut vm = child(Command::new("/bin/sh").args(["-c", &format!("{hello}; exec sleep 30")]), job.cwd)?;
        let start = Instant::now();
        let started = std::cell::Cell::new(false);
        let outcome = lending::exchange(
            &mut vm,
            &channel,
            b"{}",
            None,
            || {
                started.set(true);
                Ok(())
            },
            Duration::from_millis(500),
            || true,
        )?;
        vm.stop()?;
        assert!(started.get() && matches!(outcome, Completion::Preempted));
        assert!(start.elapsed() >= Duration::from_millis(500) && start.elapsed() < Duration::from_secs(8));
        assert!(vm.0.try_wait()?.is_some());
        let reply = json!({"run":job.id,"code":125,"results":0,"fetch":0}).to_string();
        let finished = format!(r"{hello}; printf '\003\000\000\000\{:03o}{}'", reply.len(), reply);
        let mut vm = child(Command::new("/bin/sh").args(["-c", &finished]), job.cwd)?;
        let outcome = lending::exchange(&mut vm, &channel, b"{}", None, || Ok(()), Duration::from_secs(10), || true)?;
        vm.stop()?;
        assert!(matches!(outcome,Completion::Finished(r) if r.code==125));
        let mut vm = child(Command::new("/bin/sh").args(["-c", "exit 42"]), job.cwd)?;
        assert!(
            lending::exchange(&mut vm, &channel, b"{}", None, || Ok(()), Duration::from_secs(1), || false).is_err()
        );
        vm.stop()?;
        Ok(())
    })
}

#[test]
fn lending_requires_proof_of_removal_and_does_not_guess_from_an_exit_code() -> Result<()> {
    with_job(false, |job| {
        let e = engine(job.target)?;
        let offer = worker::Offer::from_image(e, e.image(job.target)?);
        let remote = Config::parse(&format!(
            r#"
[targets.box]
kind="ssh"
host="worker@box"
work_dir="/work"
runtime="vm"
worker_queue=true
image="{}"
egress=[]
"#,
            offer.id
        ))?;
        let job = Job {
            target: remote.target("box")?,
            target_name: "box",
            log: job.log.clone(),
            results: Default::default(),
            startup: crate::placement::startup::Clock::new(),
            ..*job
        };
        let task = worker::Task {
            work: job.cwd,
            offer: &offer,
            run: job.id,
            workspace: job.workspace,
            source: None,
            rel: "",
            env: "",
            setup: "",
            line: "true",
            deadline: job.deadline,
            results: &job.results,
            fetch: &[],
        };
        let read = |usage: &Value| crate::kind::ssh::receipt(&job, &format!("exit 125\n{usage}"), true, Some(&offer));
        assert_eq!(read(&task.usage(125, false))?, (125, false));
        let receipt = task.usage(125, true);
        for (field, value) in [
            ("removed", json!(false)),
            ("run", json!("wrong")),
            ("image", json!("wrong")),
            ("results", json!(true)),
            ("preempted", json!(1)),
            ("guest-files", json!(true)),
        ] {
            let mut bad = receipt.clone();
            bad[field] = value;
            assert!(read(&bad).is_err(), "{field}");
        }
        assert_eq!(read(&receipt)?, (125, true));
        let saved: Value = serde_json::from_slice(&fs::read(job.state.run_dir(job.id).join("usage.json"))?)?;
        assert_eq!(saved, receipt);
        Ok(())
    })
}
