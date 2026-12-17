//! Login-queue administration is a separate console permission. The client
//! supplies only install/remove and a session-bound revision, never paths.
use super::*;
use ring::hmac;
use serde_json::{Value, json};

impl Plan {
    fn review(&self, state: &State, cfg: &Config, raw: &str, key: &hmac::Key) -> Result<Value> {
        let installed = self.installed()?;
        let target = crate::shims::local(cfg).ok();
        let (mut pid, mut clients, mut waiting) = (None, 0, 0);
        let mut reason = None;
        if let Some(mut session) = available(&endpoint(state)?, state)? {
            ensure!(session.config == hash(&self.config), "different queue configuration");
            session.request(Request::Status)?;
            let Reply::Status { pid: owner, clients: active, waiting: queued, idle_seconds } =
                receive(&mut session.stream)?
            else {
                bail!("unknown queue status")
            };
            pid = Some(owner);
            clients = active;
            waiting = queued;
            if idle_seconds != 0 {
                reason = Some("on_demand");
            } else if !installed {
                reason = Some("foreground");
            } else if clients > 0 || waiting > 0 {
                reason = Some("busy");
            }
        }
        let mut actions = vec![];
        if reason.is_none() {
            if installed {
                actions.push("remove");
            }
            if target.is_none() {
                reason = Some("local_target");
            } else if !self.program.is_file() {
                reason = Some("missing_worker");
            } else if self.program.components().any(|c| c.as_os_str() == "AppTranslocation") {
                reason = Some("translocated");
            } else if pid.is_none() {
                actions.push("install");
            }
        }
        let mut review = json!({
            "version":1,"file":self.file,"definition":self.body,"config":self.config,"state":state.root.canonicalize()?,
            "program":self.program,"target":target,"installed":installed,"pid":pid,"clients":clients,
            "waiting":waiting,"reason":reason,"actions":actions
        });
        let mut mac = hmac::Context::with_key(key);
        mac.update(b"crosstown/login-queue/v1\0");
        mac.update(&serde_json::to_vec(&review)?);
        mac.update(raw.as_bytes());
        for path in [&self.program, &self.file] {
            if let Ok(meta) = path.metadata() {
                mac.update(&serde_json::to_vec(&(
                    meta.dev(),
                    meta.ino(),
                    meta.len(),
                    meta.ctime(),
                    meta.ctime_nsec(),
                ))?);
            }
        }
        review["revision"] = crate::identity::hex(mac.sign().as_ref()).into();
        Ok(review)
    }

    fn reviewed(
        &self,
        state: &State,
        review: Value,
        change: Option<(bool, &str)>,
        manage: impl FnOnce(bool) -> Result<()>,
    ) -> Result<Option<Value>> {
        let Some((remove, revision)) = change else { return Ok(Some(review)) };
        let action = if remove { "remove" } else { "install" };
        if review["revision"] != revision
            || !review["actions"].as_array().is_some_and(|a| a.iter().any(|s| s == action))
        {
            return Ok(None);
        }
        self.apply_locked(state, remove, manage)?;
        Ok(Some(json!({"version":1,"installed":!remove})))
    }
}

pub(crate) fn login_queue(state: &State, key: &hmac::Key, change: Option<(bool, &str)>) -> Result<Option<Value>> {
    ensure!(uid() != 0, "use your own account");
    let root = state.root.canonicalize()?;
    ensure!(root == absolute(&State::path())?, "state directory changed");
    crate::onboard::with_config(change.is_some(), |cfg, raw| {
        let _startup = state.try_lock("daemon-start.lock")?.context("queue is changing")?;
        // A missing helper must not prevent removing a matching registration.
        let plan = local_plan(&root, true)?;
        let review = plan.review(state, cfg, raw, key)?;
        plan.reviewed(state, review, change, |remove| plan.manage(remove))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approved_changes_bind_the_worker_and_preserve_a_partial_registration() -> Result<()> {
        let home = tempfile::tempdir()?;
        let dir = home.path().canonicalize()?;
        let program = dir.join("xtd");
        fs::write(&program, "first worker")?;
        let state = State::at(dir.join("state"))?;
        let raw = "[targets.here]\nkind='local'\n";
        let cfg = Config::parse(raw)?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"session");
        for manager in [Manager::Systemd, Manager::Launchd] {
            let plan = Plan::new(manager, &dir, &program, &state.root, &dir.join("targets.toml"))?;
            let _lock = state.try_lock("daemon-start.lock")?.unwrap();
            let read = || plan.review(&state, &cfg, raw, &key);
            let first = read()?;
            let stale = first["revision"].as_str().unwrap();
            let new = tempfile::NamedTempFile::new_in(&dir)?;
            new.persist(&program)?;
            assert!(plan.reviewed(&state, read()?, Some((false, stale)), |_| panic!())?.is_none());
            let now = read()?;
            let tag = now["revision"].as_str().unwrap();
            assert!(plan.reviewed(&state, read()?, Some((true, tag)), |_| panic!())?.is_none());
            let outcome = plan.reviewed(&state, read()?, Some((false, tag)), |remove| {
                assert!(!remove && plan.installed()?);
                bail!("test manager unavailable")
            });
            assert_eq!(outcome.unwrap_err().to_string(), "test manager unavailable");
            let next = read()?;
            assert_eq!(next["installed"], true);
            assert_ne!(next["revision"], tag);
            assert!(plan.reviewed(&state, read()?, Some((false, tag)), |_| panic!())?.is_none());
            let tag = next["revision"].as_str().unwrap();
            let receipt = plan.reviewed(&state, read()?, Some((true, tag)), |remove| {
                assert!(remove && plan.installed()?);
                Ok(())
            })?;
            assert_eq!(receipt.unwrap()["installed"], false);
            assert!(!plan.file.exists());
        }
        Ok(())
    }
}
