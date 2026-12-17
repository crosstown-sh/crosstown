//! OpenSSH is a client of the existing authenticated direct transport.
//! Keep stdout exclusively for the SSH stream.
use super::*;
use crate::{
    kind::{Waited, wait_child},
    onboard,
};
use std::{io::Write, os::unix::process::CommandExt, process::Stdio};

const START: &str = "# BEGIN crosstown SSH\n";
const END: &str = "# END crosstown SSH\n";

fn block(exe: &str) -> Result<String> {
    ensure!(
        exe.starts_with('/') && exe.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._- +".contains(&b)),
        "use a simple absolute path to xt for SSH setup"
    );
    Ok(format!(
        "{START}Host *.xt
    ProxyCommand '{exe}' proxy '%h'
    BatchMode yes
    IdentityAgent none
    IdentityFile none
    IdentitiesOnly yes
    ForwardAgent no
    ForwardX11 no
    StrictHostKeyChecking accept-new
    UserKnownHostsFile ~/.ssh/crosstown_known_hosts
    UpdateHostKeys no
Host *
{END}"
    ))
}

fn rewrite(old: &str, managed: &str, uninstall: bool) -> Result<String> {
    let rest = old.strip_prefix(managed).unwrap_or(old);
    ensure!(
        !rest.contains("# BEGIN crosstown SSH") && !rest.contains("# END crosstown SSH"),
        "SSH block changed or moved, review it before running setup"
    );
    Ok(if uninstall { rest.into() } else { format!("{managed}{rest}") })
}

pub(crate) fn setup(print: bool, uninstall: bool, config: Option<PathBuf>) -> Result<i32> {
    let managed = block(std::env::current_exe()?.to_str().context("xt path needs UTF-8")?)?;
    if print {
        print!("{managed}");
        return Ok(0);
    }
    let path = match config {
        Some(p) => std::path::absolute(p)?,
        None => PathBuf::from(std::env::var_os("HOME").context("missing HOME")?).join(".ssh/config"),
    };
    let parent = path.parent().context("missing SSH config directory")?;
    if uninstall && !parent.try_exists()? {
        return Ok(0);
    }
    let dir = onboard::lock_dir(parent)?;
    let old = onboard::read(&path)?;
    let before = old.as_deref().unwrap_or("");
    let text = rewrite(before, &managed, uninstall)?;
    if text != before {
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        tmp.write_all(text.as_bytes())?;
        tmp.as_file().sync_all()?;
        if old.is_some() {
            ensure!(onboard::read(&path)? == old, "SSH config changed while editing");
            tmp.persist(&path)?;
        } else {
            tmp.persist_noclobber(&path)?;
        }
        dir.sync_all()?;
    }
    println!("{} {}", if uninstall { "Removed *.xt from" } else { "Configured *.xt in" }, path.display());
    Ok(0)
}

fn destination(host: &str) -> Result<(&str, Option<&str>)> {
    let alias = host.strip_suffix(".xt").context("expected TARGET.xt or LEASE.TARGET.xt")?;
    ensure!(
        crate::config::valid_name(alias) && alias.split('.').all(|part| !part.is_empty() && !part.starts_with('-')),
        "invalid SSH target"
    );
    Ok(match alias.split_once('.') {
        Some((id, name)) if is_id(id) => (name, Some(id)),
        _ => (alias, None),
    })
}

pub(crate) fn proxy(cfg: &Config, state: &State, host: &str, sig: &Signals) -> Result<i32> {
    let (name, existing) = destination(host)?;
    let target = cfg.target(name)?;
    ensure!(
        target.connector().capabilities(target).has("ssh_endpoint") && target.is_own(),
        "target has no direct SSH endpoint"
    );
    let grant = agent::current(state)?;
    ensure!(grant.as_ref().is_none_or(|g| g.allows(name)), "worker outside agent grant");
    agent::watch(state, grant.as_ref());
    let mut remote = Remote::new(target, state)?;
    let mut owner = None;
    let lease;
    let (mode, id) = if let Some(id) = existing {
        remote.prepare(target, Some("editor"), Some(Instant::now() + Duration::from_secs(15)))?;
        ("ssh", id)
    } else {
        let req = Request {
            target: name.into(),
            workspace: Some("editor".into()),
            no_source: false,
            need: vec![],
            ttl: "8h".into(),
            idle: "8h".into(),
        };
        let Some(l) = acquire(cfg, state, req, sig, Acquisition::Editor(&mut owner))? else {
            return Ok(run::CANCELLED);
        };
        lease = l;
        ("ssh-once", lease.id.as_str())
    };
    let result = (|| {
        if existing.is_none() {
            let pinned = Lease::read(state, id)?.ssh.context("missing editor lease")?;
            remote.pin(&pinned.helper, true)?;
        }
        let mut child = remote
            .helper_command(&[mode, &remote.work_dir, id])
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .process_group(0)
            .spawn()?;
        match wait_child(&mut child, sig, None) {
            Ok(Waited::Exited(s)) => Ok(s.code().unwrap_or(125)),
            other => {
                crate::proc::terminate(&mut child);
                other?;
                Ok(run::CANCELLED)
            }
        }
    })();
    if existing.is_none() {
        release(cfg, state, id)?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn managed_config_round_trip() -> Result<()> {
        let managed = block("/Applications/Crosstown Test/xt")?;
        let old = "# personal\nHost demo\n  User user";
        let new = rewrite(old, &managed, false)?;
        assert_eq!(rewrite(&new, &managed, false)?, new);
        assert_eq!(rewrite(&new, &managed, true)?, old);
        assert!(rewrite(&new.replace("BatchMode yes", "BatchMode no"), &managed, true).is_err());
        assert!(rewrite(&format!("{managed}{new}"), &managed, false).is_err());
        assert!(block("/tmp/a%h").is_err());
        assert!(block("/tmp/a'").is_err());
        Ok(())
    }

    #[test]
    fn only_exact_aliases() -> Result<()> {
        assert_eq!(destination("lab.mac.xt")?, ("lab.mac", None));
        let id = "l-261216-000000-01234567";
        assert_eq!(destination(&format!("{id}.box.xt"))?, ("box", Some(id)));
        for bad in ["box", "box.test", "box..xt", "--box.xt", "bob@box.xt", "box' x.xt", "*.xt"] {
            assert!(destination(bad).is_err());
        }
        Ok(())
    }
}
