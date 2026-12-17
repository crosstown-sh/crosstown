use super::*;
use std::{
    fs,
    io::{self, IsTerminal, Read, Write},
    os::unix::fs::OpenOptionsExt,
};

#[derive(clap::Args)]
#[group(multiple = false)]
struct Action {
    /// Open GitHub's installation page for this App
    #[arg(long, requires = "target")]
    install: bool,
    /// Write a missing workflow in the matching checkout
    #[arg(long, requires = "target")]
    write: bool,
    /// Import a private PEM from stdin into the member's system keychain
    #[arg(long, requires = "target")]
    store_key: bool,
    /// Delete this App's signing key from the system keychain
    #[arg(long, requires = "target")]
    remove_key: bool,
}

#[derive(clap::Args)]
pub(crate) struct Setup {
    /// Project target. Without a target print the workflow to standard output
    #[arg(short, long)]
    target: Option<String>,
    #[command(flatten)]
    action: Action,
}

pub(crate) fn setup(args: Setup) -> Result<i32> {
    let Some(name) = args.target else {
        print!("{}", super::super::github::workflow());
        return Ok(0);
    };
    let config = crate::config::Config::load()?;
    let t = config.target(&name)?;
    let app = t.github_app.as_ref().context("target needs a provider with github_app")?;
    let action = args.action;
    if action.store_key || action.remove_key {
        ensure!(app.key_command.is_none(), "this GitHub App uses key_command");
        if action.remove_key {
            crate::secrets::store::remove(&app.account())?;
            println!("Removed the shared key for GitHub App {}", app.client_id);
        } else {
            ensure!(!io::stdin().is_terminal(), "redirect a private key file to stdin");
            let mut bytes = Zeroizing::new(Vec::with_capacity(KEY_LIMIT + 1));
            io::stdin().lock().take((KEY_LIMIT + 1) as u64).read_to_end(&mut bytes)?;
            parse_key(&bytes)?;
            crate::secrets::store::save(&app.account(), std::str::from_utf8(&bytes)?)?;
            println!("Stored the signing key for GitHub App {}", app.client_id);
        }
        return Ok(0);
    }
    let cwd = std::env::current_dir()?;
    let deadline = Some(Instant::now() + Duration::from_secs(20));
    let repo = snapshot::find_repo(&cwd, deadline)?.context("run setup in the project checkout")?;
    project(t, &repo, &cwd)?;
    if action.write {
        write(&repo.root, t.workflow.as_deref().unwrap_or("xt.yml"))?;
        return Ok(0);
    }
    let slug = app_slug(app, t.api_url.as_deref().unwrap_or(API), deadline)?;
    let url = format!("https://github.com/apps/{slug}/installations/new");
    println!("Choose only {} when installing {slug}.\n{url}", t.repo.as_deref().unwrap_or_default());
    println!("Then run xt setup github --target {name} --write and review the workflow before committing it.");
    if action.install {
        crate::login::open_browser(None, &url);
    }
    Ok(0)
}

// Resolve the App from its signing key. Never accept an installation URL
// supplied by the caller or a provider response.
fn app_slug(app: &App, base: &str, deadline: Option<Instant>) -> Result<String> {
    let api = app.signed_api(base, deadline, true)?;
    let (status, data) = api.call(Method::Get, "/app", None)?;
    ensure!(status == 200 && data["client_id"] == app.client_id, "GitHub App identity check failed (HTTP {status})");
    let slug = data["slug"]
        .as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
        .context("missing GitHub App slug")?;
    Ok(slug.to_owned())
}

pub(crate) fn installation_slug(t: &Target) -> Result<String> {
    let app = t.github_app.as_ref().context("missing project app")?;
    ensure!(
        app.key_command.is_none() && t.api_url.is_none(),
        "only the system keychain and GitHub.com are supported here"
    );
    app_slug(app, API, Some(Instant::now() + Duration::from_secs(20)))
}

// Installation is interactive. Never commit, replace a user's edited workflow,
// or let a link from the project redirect a write into another checkout.
fn write(root: &Path, name: &str) -> Result<()> {
    let mut dir = root.to_owned();
    for component in [".github", "workflows"] {
        dir.push(component);
        match fs::create_dir(&dir) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                ensure!(dir.symlink_metadata()?.is_dir(), "expected a real directory at {}", dir.display())
            }
            Err(e) => return Err(e.into()),
        }
    }
    let path = dir.join(name);
    let body = super::super::github::workflow();
    if path.symlink_metadata().is_ok() {
        let mut old =
            fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path)?;
        let mut contents = Vec::new();
        ensure!(old.metadata()?.is_file(), "workflow is not a regular file");
        (&mut old).take(body.len() as u64 + 1).read_to_end(&mut contents)?;
        ensure!(
            contents == body.as_bytes(),
            "{} already exists and differs. Compare it with the output of xt setup github",
            path.display()
        );
        println!("{} is current", path.display());
        return Ok(());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    tmp.write_all(body.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(&path)?;
    fs::File::open(&dir)?.sync_all()?;
    println!("Wrote {}. Review and commit it before dispatch.", path.display());
    Ok(())
}
