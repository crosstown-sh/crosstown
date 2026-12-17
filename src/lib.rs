mod admission;
mod affinity;
mod api;
mod availability;
mod billing;
pub mod capacity;
mod cgroup;
mod classify;
mod cli;
mod command;
mod config;
mod connector;
mod credential;
mod duration;
mod external;
mod gate;
mod http;
mod identity;
mod kind;
mod lease;
mod login;
mod logs;
mod mcp;
mod merge;
mod onboard;
mod ops;
mod output;
mod overflow;
#[cfg(test)]
mod parser_trials;
mod placement;
mod proc;
mod process_group;
mod reap;
mod relief;
pub mod results;
mod route;
mod run;
mod secrets;
mod shard;
mod shims;
mod signals;
mod sigv4;
mod snapshot;
pub mod software;
mod state;
mod tags;
mod terminal;
mod time;
mod update;
pub const WORKER_PROTOCOL: &str = env!("XT_WORKER_PROTOCOL");
mod wake;
pub mod worker_queue;

use clap::Parser;

pub fn client() {
    if let Some(code) = shims::intercept() {
        std::process::exit(code);
    }
    if std::env::args_os().nth(1).is_some_and(|s| s == "__peer-io") {
        std::process::exit(identity::peer::direct::client());
    }
    // git runs xt as its askpass when xt pushes to a provider: answer from the environment.
    if let Ok(var) = std::env::var("XT_ASKPASS") {
        let prompt = std::env::args().nth(1).unwrap_or_default();
        if prompt.starts_with("Username") {
            println!("x-access-token");
        } else {
            println!("{}", std::env::var(var).unwrap_or_default());
        }
        return;
    }
    let cli = cli::Cli::parse();
    let code = match cli::dispatch(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("xt: {err:#}");
            run::CANNOT_RUN
        }
    };
    std::process::exit(code);
}

/// The local daemon has a separate entry point from the SSH protocol.
/// A shim's one-run supervisor shares the command parser with the client.
pub fn local_endpoint() -> Option<anyhow::Result<i32>> {
    let cmd = std::env::args_os().nth(1)?;
    if cmd == "__peer-io" {
        // SAFETY: this branch runs only at single-threaded helper startup.
        unsafe { take_agent_key() };
        return Some(Ok(identity::peer::direct::client()));
    }
    if cmd == "1" {
        let mut args = std::env::args().skip(2);
        if let (Some(mode), Some(path), None) = (args.next(), args.next(), args.next()) {
            match mode.as_str() {
                "watchdog" => return Some(external::watchdog::serve(&path)),
                "heartbeat" => return Some(external::watchdog::forward(&path)),
                _ => (),
            }
        }
    }
    if cmd == "relay" {
        return Some(identity::peer::relay::serve());
    }
    if cmd == "worker-service" {
        return Some(identity::peer::service::run());
    }
    if cmd == "peer" {
        return Some(identity::peer::serve());
    }
    if cmd == "serve" {
        return Some(gate::serve());
    }
    if cmd == "__supervise-shim" || cmd == "__start-shim" || cmd == "__session" || cmd == "__supervise-local" {
        return Some(cli::dispatch(cli::Cli::parse()));
    }
    None
}
pub use kind::container::worker as worker_container;
pub use kind::vm::{guest as vm_guest, worker as worker_vm};
pub use lease::is_id as is_lease_id;
pub use overflow::send_outputs;
pub use terminal::{
    Terminal, forward_input, host_input, host_keyboard, host_pty, pty_pair, resize as resize_pty, restore_screen,
};

pub use identity::agent::take_agent_key;

pub fn helper_version(path: &std::path::Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut bytes = [0u8; 65536];
    loop {
        let n = f.read(&mut bytes)?;
        if n == 0 {
            break;
        }
        digest.update(&bytes[..n]);
    }
    Ok(identity::hex(digest.finish().as_ref()))
}
