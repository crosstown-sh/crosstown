//! The guest can modify only a new run directory, never the original
//! checkout or the directory containing the run's lifecycle records.
use crate::{
    command::quote,
    kind::Job,
    overflow::safe_parent,
    proc,
    results::{self, paths},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Read, Seek, Write},
    os::unix::fs::DirBuilderExt,
    path::Path,
    process::{Command, Stdio},
};

pub(super) fn prepare(job: &Job, dir: &Path) -> Result<()> {
    ensure!(job.env.secrets.is_empty(), "container jobs cannot receive keychain secrets");
    let source = if job.no_source {
        None
    } else {
        Some((
            job.repo.context("missing source repository")?.object_root(),
            job.snapshot.context("missing container snapshot")?.commit.as_str(),
        ))
    };
    prepare_at(dir, source, job.rel, &job.env.script(), job.target.setup.as_deref(), job.line, job.deadline)
}

pub(super) fn prepare_at(
    dir: &Path,
    source: Option<(&Path, &str)>,
    rel: &str,
    env: &str,
    setup: Option<&str>,
    line: &str,
    deadline: Option<std::time::Instant>,
) -> Result<()> {
    fs::DirBuilder::new().mode(0o700).create(dir)?;
    let src = dir.join("src");
    fs::create_dir(&src)?;
    fs::create_dir(dir.join("cache"))?;
    if let Some((repo, commit)) = source {
        // Use the same parentless commit as remote delivery. No remote,
        // object alternates, credential helper, template or checkout hooks.
        let git = || {
            let mut cmd = Command::new("git");
            cmd.current_dir(&src)
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin")
                .env("HOME", "/var/empty")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["-c", "core.hooksPath=/dev/null"]);
            cmd
        };
        let format = if commit.len() == 64 { "sha256" } else { "sha1" };
        let out = proc::output(
            git().args(["init", "-q", "--template=", &format!("--object-format={format}")]),
            None,
            deadline,
            true,
        )?;
        ensure!(out.status.success(), "cannot initialise container checkout");
        let mut input = tempfile::tempfile()?;
        writeln!(input, "{commit}")?;
        input.rewind()?;
        let mut pack = git();
        pack.current_dir(repo).args([
            "--no-replace-objects",
            "pack-objects",
            "--revs",
            "--stdout",
            "--quiet",
            "--threads=1",
        ]);
        let mut sink = git();
        sink.args(["index-pack", "--stdin"]).stdout(Stdio::null());
        proc::pipeline_from(&mut pack, input.into(), &mut sink, deadline)?;
        let out = proc::output(git().args(["checkout", "-q", "--detach", commit]), None, deadline, true)?;
        ensure!(out.status.success(), "cannot check out container snapshot");
    }
    safe_parent(&src, Path::new(rel), false)?;
    let mut launch = format!("exec 3>/xt/measurement\nset -a\n{}set +a\nexport XT_ROOT=/xt/src\n", env);
    if let Some(setup) = setup {
        launch.push_str(&format!("export XT_ENV=/xt/setup-env\n(umask 077 && : > \"$XT_ENV\") || exit 125\n/bin/sh -c {} 3>&- || exit 125\nset -a\n. \"$XT_ENV\" || exit 125\nset +a\nunset XT_ENV\n",quote(setup)));
    }
    launch.push_str(&format!(
        "cd {} || exit 125\n/bin/sh -c {} 3>&-\n",
        quote(&format!("/xt/src/{}", rel)),
        quote(line)
    ));
    // Read the private cgroup once the foreground command exits. Avoid
    // inventing a peak from the host's client process or a point sample.
    launch.push_str(
        r#"rc=$?
if [ -r /sys/fs/cgroup/memory.peak ] && [ -r /sys/fs/cgroup/cpu.stat ]; then
    IFS= read -r peak < /sys/fs/cgroup/memory.peak
    while read -r key value; do
        if [ "$key" = usage_usec ]; then
            printf '%s %s %s\n' "$rc" "$peak" "$value" >&3
            break
        fi
    done < /sys/fs/cgroup/cpu.stat
fi
exit "$rc"
"#,
    );
    crate::state::write_atomic(&dir.join("launch"), launch.as_bytes())?;
    Ok(())
}

pub(super) fn discard(dir: &Path) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(m) => {
            ensure!(m.is_dir(), "invalid container workspace");
            fs::remove_dir_all(dir)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

pub(super) fn measure(job: &Job, dir: &Path, code: i32, pulled: Option<bool>) -> Result<()> {
    let mut usage = serde_json::json!({
        "containment":"container","image":job.target.image,"workspace":job.workspace,"run":job.id,"exit":code
    });
    if let Some(pulled) = pulled {
        usage["image_manifest"] = serde_json::to_value(&job.target.image_manifest)?;
        usage["image_pulled"] = pulled.into();
        let _ = measure_into(dir, code, &mut usage);
    } else {
        measure_into(dir, code, &mut usage)?;
    }
    crate::state::write_atomic(&job.state.run_dir(job.id).join("usage.json"), &serde_json::to_vec(&usage)?)?;
    Ok(())
}

pub(super) fn measure_into(dir: &Path, code: i32, usage: &mut serde_json::Value) -> Result<()> {
    let file = paths::open(dir, "measurement")?;
    let mut text = String::new();
    file.take(129).read_to_string(&mut text)?;
    ensure!(text.len() <= 128, "invalid job measurement");
    let fields = text.split_whitespace().collect::<Vec<_>>();
    ensure!(fields.len() == 3 && fields[0].parse::<i32>()? == code, "missing or mismatched job measurement");
    let peak = fields[1].parse::<u64>()?;
    let cpu = fields[2].parse::<u64>()?;
    ensure!(peak > 0, "missing guest peak");
    usage["peak_bytes"] = peak.into();
    usage["peak_source"] = "guest memory.peak".into();
    usage["cpu_us"] = cpu.into();
    usage["cpu_source"] = "guest cpu.stat".into();
    Ok(())
}

pub(super) fn collect(job: &Job, dir: &Path, code: i32) -> Result<()> {
    if job.fetch.is_empty() && !job.results.enabled() {
        return Ok(());
    }
    let cwd = safe_parent(&dir.join("src"), Path::new(job.rel), false)?;
    if job.results.enabled() {
        let archive = results::pack(tempfile::tempfile()?, &cwd, &job.results, job.id, code)?;
        results::accept(job, code, archive)?;
    }
    let names = names(&cwd, job.fetch, job.deadline)?;
    let root = job.fetch_dir();
    if !names.is_empty() {
        fs::create_dir_all(&root)?;
    }
    let mut remaining = 256u64 << 20;
    for name in names {
        proc::check(job.deadline)?;
        let mut file = paths::open(&cwd, &name)?;
        let size = file.metadata()?.len();
        remaining = remaining.checked_sub(size).context("container outputs exceed 256 MiB")?;
        let parent = safe_parent(&root, Path::new(&name).parent().context("missing output parent")?, true)?;
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        ensure!(io::copy(&mut file, &mut staged)? == size, "container file size changed");
        staged.persist_noclobber(root.join(name)).context("refusing to overwrite a fetched file")?;
    }
    Ok(())
}

pub(super) fn names(cwd: &Path, patterns: &[String], deadline: Option<std::time::Instant>) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for pat in patterns {
        let p = pat.trim_end_matches('/');
        let mut matches =
            if pat.ends_with('/') { BTreeSet::new() } else { paths::Pattern::new(p)?.collect(cwd, 2048, deadline)? };
        if matches.is_empty() && paths::literal(p) {
            matches = paths::Pattern::new(&format!("{p}/**"))?.collect(cwd, 2048, deadline)?;
        }
        ensure!(!matches.is_empty(), "no files match --fetch {pat:?}");
        names.extend(matches);
        ensure!(names.len() <= 2048, "too many container outputs");
    }
    Ok(names)
}
