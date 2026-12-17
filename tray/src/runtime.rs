use crate::{
    api::{Console, Scope},
    model::{Action, View},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread,
    time::Duration,
};

#[cfg(target_os = "macos")]
mod terminal;

#[cfg(unix)]
pub(crate) mod shortcut;
#[cfg(unix)]
mod updates;

#[cfg(unix)]
pub(crate) fn launcher(xt: PathBuf) -> Result<PathBuf> {
    Ok(updates::Channel::find(&xt)?.map_or(xt, |channel| channel.launcher))
}

#[cfg(any(all(target_os = "linux", target_arch = "x86_64"), test))]
pub(crate) mod lending;

const REFRESH: Duration = Duration::from_secs(3);

pub struct Workspace {
    #[cfg(unix)]
    channel: Option<updates::Channel>,
    #[cfg(any(all(target_os = "linux", target_arch = "x86_64"), test))]
    lending: lending::Menu,
    main: Console,
    xt: Option<PathBuf>,
    /// Each admin console. It ends itself after ten minutes without use.
    sessions: BTreeMap<Scope, Console>,
}
impl Workspace {
    pub fn owned(xt: PathBuf, demo: bool) -> Result<Self> {
        #[cfg(unix)]
        let channel = if demo { None } else { updates::Channel::find(&xt)? };
        let main = Console::start(&xt, if demo { Scope::Demo } else { Scope::Read })?;
        Ok(Self {
            #[cfg(any(all(target_os = "linux", target_arch = "x86_64"), test))]
            lending: lending::Menu::default(),
            main,
            #[cfg(unix)]
            channel,
            xt: (!demo).then_some(xt),
            sessions: BTreeMap::new(),
        })
    }

    pub fn connected(main: Console) -> Self {
        Self {
            #[cfg(any(all(target_os = "linux", target_arch = "x86_64"), test))]
            lending: lending::Menu::default(),
            main,
            #[cfg(unix)]
            channel: None,
            xt: None,
            sessions: BTreeMap::new(),
        }
    }

    #[cfg(unix)]
    fn terminal_client(&self) -> Option<&std::path::Path> {
        self.channel.as_ref().map(|channel| channel.launcher.as_path()).or(self.xt.as_deref())
    }

    // An admin console exits by itself after ten minutes without use in its
    // page or from this menu. Forget the ones that have ended.
    fn expire(&mut self) {
        self.sessions.retain(|_, console| console.running().is_ok());
    }

    fn access(&mut self, scope: Scope) -> Result<&Console> {
        let Some(xt) = &self.xt else { return Ok(&self.main) };
        if matches!(scope, Scope::Read | Scope::Demo) {
            return Ok(&self.main);
        }
        if let std::collections::btree_map::Entry::Vacant(slot) = self.sessions.entry(scope) {
            slot.insert(Console::start(xt, scope)?);
        }
        Ok(&self.sessions[&scope])
    }

    fn launch(&mut self, scope: Scope, id: Option<&str>) -> Result<()> {
        let existing = self.sessions.contains_key(&scope);
        let result = self.access(scope)?.open(id);
        if result.is_err() && !existing {
            self.sessions.remove(&scope);
        }
        result
    }

    pub fn view(&mut self, message: Option<String>) -> Result<View> {
        self.expire();
        let s = self.main.snapshot()?;
        let shims = if let Some(setup) = self.sessions.get(&Scope::Setup) {
            setup.shims().ok()
        } else if s["onboard"] == true {
            self.main.shims().ok()
        } else {
            None
        };
        let view = View::build(&s, self.xt.is_some(), !self.sessions.is_empty(), shims.as_ref(), message);
        #[cfg(target_os = "macos")]
        let view = terminal::with_setup(view, self.terminal_client());
        #[cfg(unix)]
        let view = shortcut::render(view, self.terminal_client());
        #[cfg(unix)]
        let view = match &mut self.channel {
            Some(channel) => channel.render(view),
            None => view,
        };
        #[cfg(any(all(target_os = "linux", target_arch = "x86_64"), test))]
        let view = self.lending.render(view, self.xt.is_some());
        Ok(view)
    }

    pub fn perform(&mut self, action: Action) -> Result<()> {
        self.expire();
        match action {
            #[cfg(target_os = "macos")]
            Action::CopyTerminalSetup => terminal::copy(self.terminal_client()),
            #[cfg(unix)]
            Action::XtLink(link) => shortcut::perform(self.terminal_client(), link),
            #[cfg(unix)]
            Action::Update(expected) => {
                self.channel.as_mut().context("requires a managed application")?.start(expected)
            }
            #[cfg(any(all(target_os = "linux", target_arch = "x86_64"), test))]
            Action::Lending(choice) => self.lending.perform(self.xt.as_deref(), choice),
            Action::Workspace => self.main.open(None),
            Action::Run(id) => self.main.open(Some(&id)),
            Action::Review(id) => {
                // A notification is only a link to the current review. Decisions
                // require a fresh quote and explicit confirmation in the console.
                let s = self.main.snapshot()?;
                ensure!(
                    s["runs"]
                        .as_array()
                        .is_some_and(|runs| runs.iter().any(|r| r["id"] == id && r["review"]["request"]["run"] == id)),
                    "request no longer pending"
                );
                self.launch(Scope::Approvals, Some(&id))
            }
            Action::Probes => self.launch(Scope::Probes, None),
            Action::Billing => {
                ensure!(self.xt.is_some(), "billing review requires this computer");
                self.launch(Scope::Billing, None)
            }
            Action::LoginQueue => {
                ensure!(self.xt.is_some(), "login queue requires this computer");
                self.launch(Scope::LoginQueue, None)
            }
            Action::Connections => self.launch(Scope::Connections, Some("connections")),
            Action::FindMachines => self.launch(Scope::Connections, Some("tailnet")),
            Action::Setup => self.launch(Scope::Setup, None),
            Action::Switch { enable, revision } => {
                let console = if self.xt.is_some() {
                    self.sessions.get(&Scope::Setup).context("setup session ended")?
                } else {
                    &self.main
                };
                console.change(enable, &revision)
            }
            Action::EndAccess => {
                self.sessions.clear();
                Ok(())
            }
            Action::Refresh | Action::Quit => Ok(()),
        }
    }
}

pub struct Worker {
    pub send: Sender<Action>,
    task: Option<thread::JoinHandle<()>>,
}

impl Worker {
    pub fn run(mut workspace: Workspace, publish: impl Fn(View) -> bool + Send + 'static) -> Self {
        let (send, recv) = mpsc::channel();
        let actions = send.clone();
        let task = thread::spawn(move || {
            let mut previous = None;
            let mut known = BTreeSet::new();
            let mut message = None;
            let mut notification: Option<thread::JoinHandle<()>> = None;
            loop {
                let result = workspace.view(message.take());
                if let Ok(view) = &result {
                    let additions: Vec<_> = view.pending.difference(&known).collect();
                    if !additions.is_empty() && notification.as_ref().is_none_or(|n| n.is_finished()) {
                        let id = additions[0].0.clone();
                        notification = Some(notify(id, view.pending.len(), actions.clone()));
                        known = view.pending.clone();
                    } else {
                        known.retain(|key| view.pending.contains(key));
                    }
                }
                let current = result.unwrap_or_else(|_| View::disconnected());
                if previous.as_ref() != Some(&current) {
                    if !publish(current.clone()) {
                        break;
                    }
                    previous = Some(current);
                }
                match recv.recv_timeout(REFRESH) {
                    Ok(Action::Quit) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Ok(action) => {
                        if let Err(e) = workspace.perform(action) {
                            eprintln!("xt-tray: {e}");
                            message = Some("Action unconfirmed · Check workspace".into());
                        }
                    }
                }
            }
        });
        Self { send, task: Some(task) }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.send.send(Action::Quit);
        if let Some(handle) = self.task.take() {
            let _ = handle.join();
        }
    }
}

fn notify(id: String, count: usize, actions: Sender<Action>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let text = if count == 1 {
            "One spending request needs review.".to_string()
        } else {
            format!("{count} spending requests need review.")
        };
        if let Ok(handle) = notify_rust::Notification::new()
            .summary("Crosstown")
            .body(&text)
            .timeout(20000)
            .action("review", "Review")
            .show()
        {
            handle.wait_for_action(|action| {
                if matches!(action, "Review" | "review" | "default") {
                    let _ = actions.send(Action::Review(id));
                }
            });
        }
    })
}

#[cfg(all(test, unix))]
mod tests;
