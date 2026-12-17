use crate::{
    model::{Action, Item, View},
    runtime::{Worker, Workspace},
};
use anyhow::Result;
use std::{collections::HashMap, sync::Arc};
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu},
};

enum Event {
    Update(View),
    Click(MenuId),
    Finish,
}

// A small traffic-light silhouette for menu bars. Cut the three lamps
// out of the macOS template so the OS can supply the current tint.
fn icon() -> Result<Icon> {
    let template = cfg!(target_os = "macos");
    let width = if template { 36 } else { 64 };
    let mut data = Vec::with_capacity((width * width * 4) as usize);
    for y in 0..width {
        for x in 0..width {
            let x = (x as f32 + 0.5) * 18. / width as f32 - 9.;
            let y = (y as f32 + 0.5) * 18. / width as f32 - 9.;
            let dx = x.abs() - 2.15;
            let dy = y.abs() - 6.15;
            let body = dx.max(0.).hypot(dy.max(0.)) + dx.max(dy).min(0.) - 1.85;
            let (center, color) = if y < -2.5 {
                (-5., [255, 107, 107])
            } else if y > 2.5 {
                (5., [81, 184, 130])
            } else {
                (0., [255, 204, 92])
            };
            let lamp = x.hypot(y - center) - 1.68;
            let (ink, distance) = if template {
                ([0, 0, 0], body.max(-lamp))
            } else {
                (if lamp <= 0. { color } else { [36, 34, 47] }, body)
            };
            data.extend(ink);
            data.push((255. * (0.5 - distance * width as f32 / 18.).clamp(0., 1.)) as u8);
        }
    }
    Ok(Icon::from_rgba(data, width, width)?)
}

type Actions = HashMap<MenuId, Action>;

fn build(items: &[Item], into: &Menu) -> Result<Actions> {
    let mut actions = HashMap::new();
    for item in items {
        match item {
            Item::Rule => into.append(&PredefinedMenuItem::separator())?,
            Item::Group(text, rows) => {
                let sub = Submenu::new(text, true);
                for row in rows {
                    sub.append(&entry(row, &mut actions))?;
                }
                into.append(&sub)?;
            }
            other => into.append(&entry(other, &mut actions))?,
        }
    }
    Ok(actions)
}

fn entry(item: &Item, actions: &mut Actions) -> MenuItem {
    match item {
        Item::Info(text) => MenuItem::new(text, false, None),
        Item::Link(text, action) => {
            let link = MenuItem::new(text, true, None);
            actions.insert(link.id().clone(), action.clone());
            link
        }
        Item::Rule | Item::Group(..) => unreachable!("groups are only at the top level"),
    }
}

struct Panel {
    tray: Option<TrayIcon>,
    actions: Actions,
    worker: Worker,
    smoke: bool,
}
impl Panel {
    fn new(workspace: Workspace, smoke: bool, post: impl Fn(Event) -> bool + Send + Sync + 'static) -> Self {
        let post = Arc::new(post);
        let click = post.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |e| {
            click(Event::Click(e.id));
        })));
        let worker = Worker::run(workspace, move |view| {
            if !post(Event::Update(view)) {
                return false;
            }
            if smoke {
                std::thread::sleep(std::time::Duration::from_millis(750));
                post(Event::Finish);
            }
            true
        });
        Self { tray: None, actions: HashMap::new(), worker, smoke }
    }
    fn update(&mut self, view: View) -> Result<()> {
        let menu = Menu::new();
        let actions = build(&view.items, &menu)?;
        if let Some(tray) = &self.tray {
            tray.set_menu(Some(Box::new(menu)));
            tray.set_tooltip(Some(&view.title))?;
        } else {
            let builder = TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_tooltip(&view.title)
                .with_menu_on_left_click(true);
            #[cfg(target_os = "macos")]
            let builder = builder.with_icon_templated(icon()?);
            #[cfg(not(target_os = "macos"))]
            let builder = builder.with_icon(icon()?);
            self.tray = Some(builder.build()?);
        }
        // Never reinterpret an event from a previous quote or shim review.
        self.actions = actions;
        if self.smoke {
            anyhow::ensure!(
                view.title.contains("Demo")
                    && self.actions.values().any(|a| *a == Action::Quit)
                    && self.actions.values().any(|a| matches!(a, Action::Run(_))),
                "demo menu incomplete"
            );
            println!("Native demo menu created with {} actions", self.actions.len());
        }
        Ok(())
    }
    fn event(&mut self, event: Event) -> Result<bool> {
        match event {
            Event::Update(view) => self.update(view)?,
            Event::Click(id) => {
                if let Some(action) = self.actions.get(&id) {
                    if *action == Action::Quit {
                        return Ok(false);
                    }
                    self.worker.send.send(action.clone())?;
                }
            }
            Event::Finish => return Ok(false),
        }
        Ok(true)
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        MenuEvent::set_event_handler(None);
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn run(workspace: Workspace, smoke: bool) -> Result<()> {
    use winit::{
        application::ApplicationHandler,
        event::WindowEvent,
        event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy},
        window::WindowId,
    };
    struct Desktop {
        proxy: EventLoopProxy<Event>,
        session: Option<Workspace>,
        panel: Option<Panel>,
        error: Option<anyhow::Error>,
        smoke: bool,
    }
    impl ApplicationHandler<Event> for Desktop {
        fn resumed(&mut self, _: &ActiveEventLoop) {
            if let Some(session) = self.session.take() {
                let proxy = self.proxy.clone();
                self.panel = Some(Panel::new(session, self.smoke, move |event| proxy.send_event(event).is_ok()));
            }
        }
        fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
        fn user_event(&mut self, el: &ActiveEventLoop, event: Event) {
            if let Some(panel) = &mut self.panel {
                match panel.event(event) {
                    Ok(true) => (),
                    Ok(false) => el.exit(),
                    Err(e) => {
                        self.error = Some(e);
                        el.exit();
                    }
                }
            }
        }
        fn exiting(&mut self, _: &ActiveEventLoop) {
            self.panel = None;
        }
    }
    let mut builder = EventLoop::<Event>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        builder
            .with_activation_policy(ActivationPolicy::Accessory)
            .with_default_menu(false)
            .with_activate_ignoring_other_apps(false);
    }
    let event_loop = builder.build()?;
    let mut desktop =
        Desktop { proxy: event_loop.create_proxy(), session: Some(workspace), panel: None, error: None, smoke };
    event_loop.run_app(&mut desktop)?;
    match desktop.error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(target_os = "linux")]
pub fn run(workspace: Workspace, smoke: bool) -> Result<()> {
    use std::sync::mpsc;
    let (send, recv) = mpsc::channel();
    let finish = send.clone();
    let mut panel = Panel::new(workspace, smoke, move |e| send.send(e).is_ok());
    let mut fallback = false;
    while let Ok(event) = recv.recv() {
        if fallback && matches!(event, Event::Update(_)) {
            continue;
        }
        let hidden = !fallback && panel.tray.is_none() && !smoke && !host_available();
        match if hidden { Err(anyhow::anyhow!("no status notifier host")) } else { panel.event(event) } {
            Ok(true) => (),
            Ok(false) => break,
            Err(e) if !smoke && !fallback => {
                eprintln!("xt-tray: {e}. Using notifications and the web workspace. Press Ctrl-C to quit.");
                fallback = true;
                panel.worker.send.send(Action::Workspace)?;
                let quit = finish.clone();
                std::thread::spawn(move || {
                    if let Ok(handle) = notify_rust::Notification::new()
                        .summary("Crosstown")
                        .body("Tray unavailable. Using notifications and the web workspace.")
                        .action("quit", "Quit")
                        .show()
                    {
                        handle.wait_for_action(|action| {
                            if action == "quit" {
                                let _ = quit.send(Event::Finish);
                            }
                        });
                    }
                });
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn host_available() -> bool {
    let result = std::process::Command::new("/usr/bin/gdbus")
        .args([
            "call",
            "--session",
            "--timeout",
            "2",
            "--dest",
            "org.kde.StatusNotifierWatcher",
            "--object-path",
            "/StatusNotifierWatcher",
            "--method",
            "org.freedesktop.DBus.Properties.Get",
            "org.kde.StatusNotifierWatcher",
            "IsStatusNotifierHostRegistered",
        ])
        .output();
    match result {
        Ok(out) => out.status.success() && String::from_utf8_lossy(&out.stdout).contains("true"),
        Err(_) => !std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase().contains("gnome"),
    }
}
