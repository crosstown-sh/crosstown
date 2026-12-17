//! A push to a paired device installs one validated commit and an
//! ephemeral ref. The client never chooses the Git command or ref prefix.
use super::*;

fn git(repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir")
        .arg(repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1");
    cmd
}

// Only a successful checkout updates this ref. A cold worker, an interrupted
// first checkout or a missing ref all request a self-contained snapshot.
pub(super) fn base(work: &Path, workspace: &str) -> Result<()> {
    ensure!(work.is_absolute() && safe(workspace), "invalid snapshot source");
    let repo = work.join(format!("{workspace}.git"));
    if !repo.try_exists()? {
        return Ok(());
    }
    ensure!(fs::symlink_metadata(&repo)?.is_dir(), "invalid worker repository");
    let tip = git(&repo).args(["rev-parse", "--verify", "--quiet", "refs/heads/xt/base^{commit}"]).output()?;
    if tip.status.success() {
        io::stdout().write_all(&tip.stdout)?;
    }
    Ok(())
}

pub(super) fn transfer(mode: &str, work: &Path, workspace: &str, run: &str, commit: &str) -> Result<()> {
    ensure!(
        work.is_absolute()
            && safe(workspace)
            && safe(run)
            && matches!(commit.len(), 40 | 64)
            && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid snapshot destination"
    );
    let repo = work.join(format!("{workspace}.git"));
    let reference = format!("refs/heads/xt/{run}");
    if mode == "unpin" {
        ensure!(
            git(&repo).args(["update-ref", "-d", &reference, commit]).status()?.success(),
            "cannot remove snapshot ref"
        );
        return Ok(());
    }
    if !repo.try_exists()? {
        let temp = tempfile::Builder::new().prefix(".new-worker-").tempdir_in(work)?;
        let format = if commit.len() == 64 { "sha256" } else { "sha1" };
        ensure!(
            Command::new("git")
                .args(["init", "--quiet", "--bare", "--template="])
                .arg(format!("--object-format={format}"))
                .arg(temp.path())
                .stdin(Stdio::null())
                .status()?
                .success(),
            "cannot initialise worker repository"
        );
        if let Err(e) = fs::rename(temp.path(), &repo)
            && !repo.join("HEAD").is_file()
        {
            return Err(e.into());
        }
    }
    ensure!(fs::symlink_metadata(&repo)?.is_dir() && repo.join("HEAD").is_file(), "invalid worker repository");
    ensure!(
        git(&repo).args(["index-pack", "--stdin", "--strict"]).stdout(Stdio::null()).status()?.success(),
        "invalid snapshot pack"
    );
    ensure!(git(&repo).args(["cat-file", "-t", commit]).output()?.stdout == b"commit\n", "snapshot commit missing");
    ensure!(git(&repo).args(["update-ref", &reference, commit, ""]).status()?.success(), "cannot pin snapshot");
    Ok(())
}
