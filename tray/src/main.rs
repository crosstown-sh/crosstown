#![cfg_attr(windows, windows_subsystem = "windows")]

mod api;
mod model;
mod native;
mod runtime;
#[cfg(windows)]
mod windows;

use anyhow::{Result, bail, ensure};
use runtime::Workspace;

fn main() -> Result<()> {
    #[cfg(windows)]
    if std::env::args_os().len() == 1 {
        let launch = if std::env::var_os("XT_KEY").is_some() {
            Err(anyhow::anyhow!("agent credentials cannot open the tray"))
        } else {
            windows::launch()
        };
        if launch.is_err() {
            windows::failure();
        }
        return launch;
    }
    run()
}

fn run() -> Result<()> {
    #[cfg(unix)]
    if std::env::args_os().len() == 2
        && let Some(arg) = std::env::args().nth(1)
        && matches!(arg.as_str(), "--link-xt" | "--unlink-xt")
    {
        ensure!(std::env::var_os("XT_KEY").is_none(), "agent credentials cannot manage terminal links");
        let xt = std::env::current_exe()?.canonicalize()?.with_file_name("xt");
        let xt = runtime::launcher(xt)?;
        let link = arg == "--link-xt";
        runtime::shortcut::perform(Some(&xt), link)?;
        if link {
            println!(
                "Linked ~/.local/bin/xt to this installation. Include ~/.local/bin on PATH and check with command -v xt."
            );
        } else {
            println!("This installation no longer has a link at ~/.local/bin/xt.");
        }
        return Ok(());
    }
    let mut demo = false;
    let mut connect = false;
    let mut check = false;
    let mut smoke = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--demo" => demo = true,
            "--connect" => connect = true,
            "--check" => check = true,
            "--smoke" => smoke = true,
            "--version" | "-V" => {
                println!("xt-tray {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--help" | "-h" => {
                #[cfg(windows)]
                println!(
                    "xt-tray [--connect [--check | --smoke]]\n\nOpen the Connect dialog or use --connect to read a private loopback console link from stdin. Use --check to preview the menu or --smoke to test a demo menu."
                );
                #[cfg(not(windows))]
                println!(
                    "xt-tray [--demo | --connect] [--check | --smoke]\n\nStart a private read-only workspace beside xt and xtd.\n  --demo       Use the built-in sample workspace\n  --connect    Read one existing private xt ui link from stdin instead\n  --check      Print a non-interactive menu preview and exit\n  --smoke      Open and close a native demo menu (requires a demo workspace)"
                );
                #[cfg(unix)]
                println!(
                    "  --link-xt    Link this installation at ~/.local/bin/xt without overwriting files\n  --unlink-xt  Remove the link to this installation"
                );
                return Ok(());
            }
            _ => bail!("unknown argument, see xt-tray --help"),
        }
    }
    ensure!(!(demo && connect) && (!smoke || ((demo || connect) && !check)), "invalid options, see xt-tray --help");
    #[cfg(windows)]
    ensure!(connect, "Open Crosstown without arguments or pipe the private console link to --connect.");
    ensure!(demo || std::env::var_os("XT_KEY").is_none(), "agent credentials cannot open the tray");
    let mut workspace = if connect {
        let console = api::Console::from_pipe(std::io::stdin().lock())?;
        if smoke {
            ensure!(console.snapshot()?["demo"] == true, "smoke requires a demo workspace");
        }
        Workspace::connected(console)
    } else {
        let xt = std::env::current_exe()?.canonicalize()?.with_file_name("xt");
        Workspace::owned(xt, demo)?
    };
    if check {
        workspace.view(None)?.describe();
        Ok(())
    } else {
        native::run(workspace, smoke)
    }
}
