use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::{config::Config, ops, run, signals::Signals, state::State};

#[derive(Parser)]
#[command(name = "xt", version, about = "Run a build or test command wherever there's room")]
pub struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args, Default)]
pub struct Ui {
    /// Use a fixed local port instead of choosing a free one
    #[arg(long, default_value_t = 0)]
    pub port: u16,
    /// Allow this console session to hold or resume targets and cancel live runs
    #[arg(long, conflicts_with = "demo")]
    pub controls: bool,
    /// Allow checks of owned machines, including SSH helper setup and signed roster sync
    #[arg(long, conflicts_with = "demo")]
    pub probes: bool,
    /// Allow this console session to approve or deny pending spending requests
    #[arg(long, conflicts_with = "demo")]
    pub approvals: bool,
    /// Grant command execution as this user, including lease and session management
    #[arg(long, conflicts_with = "demo")]
    pub submit: bool,
    /// Allow trusted administrators to discover and add targets and manage PATH shims
    #[arg(long, conflicts_with = "demo")]
    pub onboard: bool,
    /// Open Connections with setup, editing, disconnection and reviewed provider or worker checks
    #[arg(long, conflicts_with_all=["demo","billing","login_queue","controls","submit","approvals","pairing","probes","onboard"])]
    pub connections: bool,
    /// Review and refresh configured billing accounts without managing machines
    #[arg(long, conflicts_with_all=["demo","submit","onboard","pairing","controls","approvals","probes","login_queue"])]
    pub billing: bool,
    /// Review and manage the local queue at login for this account
    #[arg(long, conflicts_with_all=["demo","submit","onboard","pairing","controls","approvals","probes"])]
    pub login_queue: bool,
    /// Show sample data, without opening config or state
    #[arg(long)]
    pub demo: bool,
    /// Allow a trusted admin to create a roster, join one or approve other devices
    #[arg(long, conflicts_with = "demo")]
    pub pairing: bool,
    /// Desktop companion. End this session when the parent closes its pipe.
    #[arg(long,hide=true,conflicts_with_all=["submit","controls","pairing"])]
    pub parent_stdin: bool,
    /// Desktop companion. End this session after this many seconds without an authenticated POST.
    #[arg(long, hide = true, value_name = "SECONDS", conflicts_with = "demo",
        value_parser = clap::value_parser!(u64).range(1..=86400))]
    pub idle_timeout: Option<u64>,
    /// Desktop companion. End this session this many seconds after it starts, even while in use.
    #[arg(long, hide = true, value_name = "SECONDS", conflicts_with = "demo",
        value_parser = clap::value_parser!(u64).range(1..=86400))]
    pub lifetime: Option<u64>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Manage a separate, signed installation of xt and xtd
    Update {
        #[command(subcommand)]
        action: crate::update::Action,
    },
    /// Add one local, paired, SSH or provider target to the config
    Add(crate::onboard::Add),
    /// Browse the connection library and configured targets
    Connections(crate::onboard::connections::List),
    /// Find destinations for a connection using an existing member login
    Discover(crate::onboard::discovery::Discover),
    /// Test a single connection or request a member check
    CheckConnection(crate::onboard::health::Check),
    /// Set up one service from the connection library
    Connect(crate::onboard::connections::Connect),
    /// Add a target using an existing connection's provider and shared allowance
    ReuseConnection(crate::onboard::manage::Reuse),
    /// Review changes to a catalogue connection, or save with --apply
    EditConnection(crate::onboard::manage::Edit),
    /// Review removal of a catalogue connection, or save with --apply
    Disconnect(crate::onboard::manage::OptionsCli),
    /// List or add selected SSH aliases or tailnet peers
    Import(crate::onboard::Import),
    /// Run a command on a target and exit with its exit code
    Run(Box<RunArgs>),
    /// Keep an approved pool of external machines ready in the foreground
    Warm {
        target: String,
        /// Serve one set of rentals, without replacing retired machines
        #[arg(long)]
        once: bool,
    },
    /// Read execution rules and the current agent's grant and budget
    Rules {
        #[arg(long)]
        json: bool,
    },
    /// Serve agent tools over MCP on stdin and stdout
    Mcp {
        /// Refuse to start without a valid XT_KEY
        #[arg(long)]
        require_agent: bool,
    },
    /// Store or remove a named run secret in the system keychain
    Secret {
        #[command(subcommand)]
        action: crate::secrets::Action,
    },
    /// Print the signed JSON record for a completed run
    Record { run: String },
    /// Check a record against this device roster, a local copy or a pinned public key
    Verify {
        file: PathBuf,
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Read the run's JUnit summary and artifact manifest
    Results {
        run: String,
        #[arg(long)]
        json: bool,
    },
    /// Verify artifact contents and optionally export to a new directory
    Artifact {
        run: String,
        name: String,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Reserve a local or owned worker slot for repeated commands
    Lease(crate::lease::Create),
    /// Run now and after Git or Jujutsu working tree changes on the same lease
    Watch(crate::lease::Watch),
    /// Run one command on a reserved slot
    Exec(crate::lease::Exec),
    /// Start a resumable terminal. Press Ctrl-] to detach
    Session(crate::lease::Session),
    /// Resume a terminal by lease ID or name
    Attach {
        session: String,
        /// Attach directly on this paired worker by lease ID
        #[arg(short, long)]
        target: Option<String>,
    },
    /// List terminal sessions
    Sessions {
        /// List live sessions accessible on a paired worker
        #[arg(short, long, conflicts_with = "all")]
        target: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    #[command(name = "__session", hide = true)]
    ServeSession {
        lease: String,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// List slot reservations
    Leases {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Explain how a tool invocation is classified without running it
    Classify {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    #[command(name = "__supervise-container", hide = true)]
    SuperviseContainer { run: String },
    #[command(name = "__supervise-local", hide = true)]
    SuperviseLocal {
        run: String,
        tree: PathBuf,
        #[arg(allow_hyphen_values = true)]
        setup: String,
    },
    #[command(name = "__supervise-shim", hide = true)]
    SuperviseShim {
        run: String,
        input: i32,
        #[arg(last = true, required = true)]
        argv: Vec<OsString>,
    },
    #[command(name = "__start-shim", hide = true)]
    StartShim {
        input: i32,
        #[arg(last = true, required = true)]
        argv: Vec<OsString>,
    },
    /// Review or change which owned workers may receive intercepted commands
    Overflow(crate::shims::policy::Options),
    /// Inspect PATH shims, switch them on or off, or configure piped output capture
    Shims {
        #[command(subcommand)]
        action: Option<ShimAction>,
        /// Show machine-readable settings
        #[arg(long, global = true)]
        json: bool,
    },
    /// Sync a signed roster with a paired device and optionally check capacity
    Peer(crate::identity::peer::Peer),
    /// Pair a new device, or approve it from the admin device
    Pair {
        /// Bind on a specific local address, default 127.0.0.1:0
        #[arg(long, conflicts_with = "approve")]
        listen: Option<std::net::SocketAddr>,
        /// Connect to the new device and enter its one-time code on stdin
        #[arg(long)]
        approve: Option<std::net::SocketAddr>,
    },
    /// Issue, inspect or revoke scoped agent credentials
    Agent {
        #[command(subcommand)]
        action: crate::identity::agent::Action,
    },
    /// Manage this state directory's device identity and signed roster
    Device {
        #[arg(value_parser=["status","init","export","import","revoke"],default_value="status")]
        action: String,
        /// Signed file to import or public device key to revoke
        value: Option<String>,
        /// Show verified public membership for status
        #[arg(long)]
        json: bool,
    },
    /// Manage the local shim admission service
    Daemon {
        #[arg(value_parser = ["start","stop","status"],default_value="status")]
        action: String,
        #[arg(long)]
        json: bool,
    },
    /// Serve the local console and live HTTP API on loopback
    Ui(Ui),
    #[command(name = "__request", hide = true)]
    HttpRequest {
        id: String,
        #[arg(last = true, required = true)]
        args: Vec<String>,
    },
    /// Show runs queued and running
    Ps {
        /// Print a versioned JSON document
        #[arg(long)]
        json: bool,
        /// Include runs that have ended
        #[arg(long)]
        all: bool,
    },
    /// Read, follow or search saved command output
    Logs(crate::logs::Options),
    /// Authorise one queued spending request, or deny it
    Approve {
        run: String,
        #[arg(long)]
        deny: bool,
    },
    /// Stop a run, queued or running
    Cancel { run: String },
    /// Reconcile orphaned leases and pending provider charges, optionally by run or lease ID
    Reconcile { run: Option<String> },
    /// Check a provider's orphaned jobs and list unclaimed branches or machines
    Sweep { target: String },
    /// Start no new runs on a target; running ones finish
    Hold {
        target: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Let a held target take runs again
    Unhold { target: String },
    /// Release a lease or let a held target take runs again
    Release { target: String },
    /// Show the configured targets and their slots
    Targets {
        /// Show capabilities and recent readings without contacting hosts
        #[arg(long, conflicts_with = "probe")]
        json: bool,
        /// Read live capacity and installed software as JSON for one local or SSH target
        #[arg(long, value_name = "TARGET")]
        probe: Option<String>,
    },
    /// Show minutes used this month, and what's queued and running where
    Usage {
        /// Read the local ledger, outstanding reservations and cached allowance estimates as JSON
        #[arg(long)]
        json: bool,
        /// Read one UTC ledger month (YYYY-MM) without contacting a provider
        #[arg(long)]
        month: Option<String>,
        /// Read this target's billing account, even on hold. Never manage instances
        #[arg(long, conflicts_with = "month", value_name = "TARGET")]
        refresh: Option<String>,
    },
    /// Say whether a run on a target would fit in its included minutes now; given several
    /// targets, whether a run on each, one after another, would fit together. Exit 0 if
    /// it would, 1 if not now (a target held or busy, or not until runs in flight end), 2
    /// if not this month
    Left {
        #[arg(required = true)]
        targets: Vec<String>,
        /// The run's timeout, which bounds what it may bill (90s, 10m, 2h); given once
        /// per target, each run's in the targets' order
        #[arg(long, value_name = "DURATION")]
        timeout: Vec<String>,
    },
    /// Check the config, the credentials and that each target answers
    Doctor {
        /// Only check SSH worker platforms and local helpers. Never install a helper
        #[arg(long)]
        ssh: bool,
        /// Use declared SSH OS and architecture without connecting
        #[arg(long, requires = "ssh")]
        offline: bool,
        /// Report helper sources and digests as JSON
        #[arg(long, requires = "ssh")]
        json: bool,
    },
    /// Sign in to a configured provider or CircleCI
    Login(crate::login::Args),
    /// Connect OpenSSH to a direct worker through its signed channel
    Proxy { host: String },
    /// Configure local services and shims or print a provider's workflow
    Setup {
        #[command(subcommand)]
        component: Setup,
    },
}

#[derive(Subcommand)]
enum Setup {
    /// Manage the Host *.xt entry in the current user's SSH config
    Ssh {
        #[arg(long)]
        print: bool,
        #[arg(long, conflicts_with = "print")]
        uninstall: bool,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Create local command links and print shell settings
    Shims,
    /// Manage local admission at login or a dedicated Linux VM worker
    Xtd(crate::identity::peer::service::Options),
    /// Print the workflow or set up the current project with a GitHub App
    Github(crate::kind::github_app::Setup),
    /// Print the CircleCI configuration
    Circleci,
}

#[derive(Args, Clone, Default)]
pub struct RunArgs {
    /// Allow one fresh attempt on another eligible offline VM after a confirmed owner handback.
    /// Only for commands safe to repeat, with the same image and snapshot.
    #[arg(long, conflicts_with = "shard")]
    pub retry_preempted: bool,
    /// Place N parts independently, substituting {shard} (from 1) and {shards} in the command
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(2..=64))]
    pub shard: Option<u32>,
    #[arg(skip)]
    pub part: Option<crate::shard::Part>,
    #[command(flatten)]
    pub results: crate::results::Options,
    #[arg(skip)]
    pub tty: bool,
    /// A target, a group, or auto
    #[arg(short, long, default_value = "auto")]
    pub target: String,
    /// Use the current local directory or a persistent worker directory without sending source
    #[arg(long, conflicts_with_all = ["rev","files","dirty","keep","input"])]
    pub no_source: bool,
    /// Run on a copy of just these files, directories or globs under the current directory. Repeat to add inputs
    #[arg(long, value_name = "PATH", conflicts_with_all = ["rev","input","keep"])]
    pub files: Vec<String>,
    /// Select one Git commit or Jujutsu revision instead of the working tree
    #[arg(long = "ref", value_name = "REV")]
    pub rev: Option<String>,
    /// Send a working tree with changes to a provider's runners: all of it, or
    /// `--dirty=tracked` for changes to tracked files only, refusing a tree with
    /// untracked files
    #[arg(long, value_enum, num_args = 0..=1, require_equals = true, default_missing_value = "all", value_name = "WHAT")]
    pub dirty: Option<Dirty>,
    /// A tag, resource (cpu:4, mem:8G, disk:10G), tool:node@22 or project-tools
    #[arg(long, value_name = "TAG")]
    pub need: Vec<String>,
    /// Only a machine with at least this much memory: an oracle target starts its
    /// instance at a size that has it, and won't take it running smaller (exit 69)
    #[arg(long, value_name = "GB", value_parser = memory_gb)]
    pub min_memory_gb: Option<f64>,
    /// Copy these files back after the command (relative to its directory; globs allowed)
    #[arg(long, value_name = "PATH")]
    pub fetch: Vec<String>,
    /// Leave these files (relative to the command's directory; globs allowed) on the
    /// provider for a later run's --input, for a day, without copying them back. Kept
    /// only when the command succeeds. A github target only
    #[arg(long, value_name = "PATH")]
    pub keep: Vec<String>,
    /// Start with the files an earlier run kept (--keep), in the same places. A github
    /// target on the same runs repository only
    #[arg(long, value_name = "RUN")]
    pub input: Option<String>,
    /// Where fetched files go [default: xt-out/<run>]
    #[arg(long, value_name = "DIR")]
    pub out: Option<PathBuf>,
    /// Pass this environment variable to the command (NAME, or a prefix ending in *)
    #[arg(long = "env", value_name = "NAME")]
    pub env: Vec<String>,
    /// Supply a named secret from the keychain or the target’s provider to this command. Repeat to add more
    #[arg(long = "secret", value_name = "NAME")]
    pub secrets: Vec<String>,
    /// Stop the command after this long (90s, 10m, 2h)
    #[arg(long, value_name = "DURATION")]
    pub timeout: Option<String>,
    /// When the run may use paid minutes: never, ask, always, or "after 10m"
    #[arg(long, value_name = "POLICY")]
    pub paid: Option<String>,
    /// Name the workspace [default: the repository's directory name]
    #[arg(long)]
    pub workspace: Option<String>,
    /// Print fewer lines of xt's own
    #[arg(short, long)]
    pub quiet: bool,
    /// The command: one argument is a shell line, several are run as that argv
    #[arg(last = true, required = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

#[derive(Subcommand)]
enum ShimAction {
    /// Check the switch, PATH and capture policy
    Status,
    /// Enable the installed shims
    On,
    /// Pass future commands straight through
    Off,
    /// Review local recording of future intercepted commands with piped output
    Capture {
        #[arg(value_parser = ["on","off"])]
        mode: String,
        /// Save this setting for all shells using this configuration
        #[arg(long)]
        apply: bool,
    },
}

fn memory_gb(s: &str) -> std::result::Result<f64, String> {
    match s.parse::<f64>() {
        Ok(gb) if gb.is_finite() && gb > 0.0 => Ok(gb),
        _ => Err("a number of GB above 0, as 32".into()),
    }
}

pub(crate) fn submitted(args: &[String]) -> Result<Cli> {
    let cli = Cli::try_parse_from(std::iter::once("xt").chain(args.iter().map(String::as_str)))?;
    anyhow::ensure!(
        matches!(&cli.cmd, Cmd::Run(_) | Cmd::Lease(_) | Cmd::Exec(_) | Cmd::Session(_) | Cmd::Release { .. }),
        "invalid operation"
    );
    Ok(cli)
}

pub fn dispatch(cli: Cli) -> Result<i32> {
    let signals = Signals::install()?;
    let config = || Config::load();
    if crate::identity::agent::present() {
        if let Cmd::Release { target } = &cli.cmd {
            let cfg = config()?;
            anyhow::ensure!(
                crate::lease::is_id(target) && !cfg.targets.contains_key(target),
                "lifting a target hold requires a member credential"
            );
            return crate::lease::release_owned(&cfg, &State::open()?, target);
        }
        anyhow::ensure!(
            matches!(
                &cli.cmd,
                Cmd::Run(_)
                    | Cmd::Rules { .. }
                    | Cmd::Peer(_)
                    | Cmd::Mcp { .. }
                    | Cmd::Connections(_)
                    | Cmd::ReuseConnection(crate::onboard::manage::Reuse {
                        options: crate::onboard::manage::OptionsCli { request: true, .. },
                        ..
                    })
                    | Cmd::EditConnection(crate::onboard::manage::Edit {
                        options: crate::onboard::manage::OptionsCli { request: true, .. },
                        ..
                    })
                    | Cmd::Disconnect(crate::onboard::manage::OptionsCli { request: true, .. })
                    | Cmd::CheckConnection(crate::onboard::health::Check { request: true, .. })
                    | Cmd::Connect(crate::onboard::connections::Connect { request: true, .. })
                    | Cmd::Targets { probe: None, json: true }
                    | Cmd::Record { .. }
                    | Cmd::Verify { .. }
                    | Cmd::Results { .. }
                    | Cmd::Artifact { .. }
                    | Cmd::Lease(_)
                    | Cmd::Watch(_)
                    | Cmd::Exec(_)
                    | Cmd::Leases { .. }
                    | Cmd::Session(_)
                    | Cmd::Proxy { .. }
                    | Cmd::Attach { .. }
                    | Cmd::Sessions { .. }
                    | Cmd::Classify { .. }
                    | Cmd::Ps { .. }
                    | Cmd::Logs(_)
                    | Cmd::Cancel { .. }
            ),
            "this command requires a member credential"
        );
    }
    match cli.cmd {
        Cmd::Update { action } => crate::update::run(action),
        Cmd::Add(args) => crate::onboard::add(args),
        Cmd::Discover(args) => args.run(),
        Cmd::ReuseConnection(args) => crate::onboard::manage::reuse(args),
        Cmd::EditConnection(args) => crate::onboard::manage::edit(args),
        Cmd::Disconnect(args) => crate::onboard::manage::disconnect(args),
        Cmd::CheckConnection(args) => crate::onboard::health::command(args),
        Cmd::Connections(args) => crate::onboard::connections::list(args),
        Cmd::Connect(args) => crate::onboard::connections::connect(args),
        Cmd::Import(args) => crate::onboard::import(args),
        Cmd::Rules { json } => crate::identity::agent::rules(json),
        Cmd::Mcp { require_agent } => crate::mcp::serve(&signals, require_agent),
        Cmd::Secret { action } => crate::secrets::manage(action),
        Cmd::Agent { action } => {
            let state = State::open()?;
            let revoke = matches!(action, crate::identity::agent::Action::Revoke { .. });
            let code = crate::identity::agent::manage(&state, action)?;
            if revoke {
                crate::lease::retire_revoked(&state);
            }
            Ok(code)
        }
        Cmd::Classify { command } => {
            let tools = config().map(|c| c.intercept.tools).unwrap_or_default();
            let result = if command.len() == 1 {
                crate::classify::explicit(&command)
            } else {
                crate::classify::classify_with(&command.iter().map(String::as_str).collect::<Vec<_>>(), &tools)
            };
            println!("{} ({})", result.class.name(), result.reason);
            Ok(0)
        }
        Cmd::Record { run } => crate::identity::record::record(&State::open()?, &run),
        Cmd::Verify { file, key, json } => {
            crate::identity::record::verify_file(&State::open()?, &file, key.as_deref(), json)
        }
        Cmd::Results { run, json } => crate::results::results(&State::open()?, &run, json),
        Cmd::Artifact { run, name, out, json } => {
            crate::results::artifact(&State::open()?, &run, &name, out.as_deref(), json)
        }
        Cmd::Watch(args) => crate::lease::watch(&config()?, &State::open()?, args, &signals),
        Cmd::Lease(args) => crate::lease::create(&config()?, &State::open()?, args, &signals),
        Cmd::Exec(args) => crate::lease::execute(&config()?, &State::open()?, args, &signals),
        Cmd::Session(args) => crate::lease::session(&config()?, &State::open()?, args, &signals),
        Cmd::ServeSession { lease, command } => {
            crate::lease::serve(&config()?, &State::open()?, lease, command, &signals)
        }
        Cmd::Proxy { host } => crate::lease::editor::proxy(&config()?, &State::open()?, &host, &signals),
        Cmd::Attach { session, target: Some(target) } => {
            crate::lease::attach_worker(&config()?, &State::open()?, &target, &session, &signals)
        }
        Cmd::Attach { session, target: None } => crate::lease::attach(&config()?, &State::open()?, &session, &signals),
        Cmd::Sessions { target: Some(target), json, .. } => {
            crate::lease::worker_sessions(&config()?, &State::open()?, &target, json)
        }
        Cmd::Sessions { target: None, all, json } => crate::lease::list(&State::open()?, all, json, true),
        Cmd::Leases { all, json } => crate::lease::list(&State::open()?, all, json, false),
        Cmd::Run(args) => run::run(&config()?, &State::open()?, *args, &signals),
        Cmd::SuperviseContainer { run } => {
            crate::kind::container::supervise(&State::open()?, &config()?, &run, &signals)
        }
        Cmd::SuperviseLocal { run, tree, setup } => {
            crate::kind::local::supervise(&State::open()?, &run, &tree, &setup, &signals)
        }
        Cmd::SuperviseShim { run, input, argv } => {
            crate::kind::local::supervise_shim(&State::open()?, &run, input, &argv, &signals)
        }
        Cmd::StartShim { input, argv } => crate::kind::local::start_shim(input, &argv),
        Cmd::Peer(args) => crate::identity::peer::call(&State::open()?, args),
        Cmd::Pair { listen, approve } => crate::identity::pair::run(&State::open()?, listen, approve),
        Cmd::Device { action, value, json } => {
            let state = State::open()?;
            if json {
                anyhow::ensure!(action == "status" && value.is_none(), "use xt device status --json");
                println!("{}", crate::identity::Authority::open(&state)?.device_status());
                return Ok(0);
            }
            let code = crate::identity::device(&state, &action, value.as_deref())?;
            if matches!(action.as_str(), "import" | "revoke") {
                crate::lease::retire_revoked(&state);
            }
            Ok(code)
        }
        Cmd::Daemon { action, json } => crate::gate::control(&State::open()?, &action, json),
        Cmd::Overflow(args) => crate::shims::policy::cli(args),
        Cmd::Shims { action, json } => match action.unwrap_or(ShimAction::Status) {
            ShimAction::Capture { mode, apply } => crate::shims::policy::capture_cli(mode == "on", apply, json),
            action => crate::shims::switch(
                &State::open()?,
                match action {
                    ShimAction::On => "on",
                    ShimAction::Off => "off",
                    _ => "status",
                },
                json,
            ),
        },
        Cmd::Ui(args) => crate::api::serve(args, &signals),
        Cmd::HttpRequest { id, args } => {
            let state = State::open()?;
            let parsed = submitted(&args)?;
            crate::state::request::execute(&state, &id, &args, || {
                let cfg = config()?;
                match parsed.cmd {
                    Cmd::Run(a) => run::run(&cfg, &state, *a, &signals),
                    Cmd::Lease(a) => crate::lease::create(&cfg, &state, a, &signals),
                    Cmd::Exec(a) => crate::lease::execute(&cfg, &state, a, &signals),
                    Cmd::Session(a) => crate::lease::session(&cfg, &state, a, &signals),
                    Cmd::Release { target } => crate::lease::release_owned(&cfg, &state, &target),
                    _ => anyhow::bail!("unsupported submission"),
                }
            })
        }
        Cmd::Ps { all, json: false } => ops::ps(&State::open()?, all),
        Cmd::Ps { all, json: true } => crate::api::ps(&State::open()?, all),
        Cmd::Logs(options) => crate::logs::run(&State::open()?, &options, &signals),
        Cmd::Warm { target, once } => crate::external::pool::serve(&config()?, &State::open()?, &target, once),
        Cmd::Sweep { target } => ops::sweep(&config()?, &State::open()?, &target),
        Cmd::Reconcile { run } => ops::reconcile(&config()?, &State::open()?, run.as_deref()),
        Cmd::Approve { run, deny } => crate::identity::approval::decide(&State::open()?, &run, deny),
        Cmd::Cancel { run } => ops::cancel(&config()?, &State::open()?, &run),
        Cmd::Hold { target, reason } => ops::hold(&config()?, &State::open()?, &target, reason),
        Cmd::Release { target } if crate::lease::is_id(&target) && !config()?.targets.contains_key(&target) => {
            crate::lease::release_owned(&config()?, &State::open()?, &target)
        }
        Cmd::Unhold { target } | Cmd::Release { target } => ops::release(&config()?, &State::open()?, &target),
        Cmd::Targets { probe: None, json } => ops::targets(&config()?, &State::open()?, json),
        Cmd::Targets { probe: Some(name), .. } => ops::probe(&config()?, &State::open()?, &name),
        Cmd::Usage { json, month, refresh } => {
            ops::usage(&config()?, &State::open()?, json, month.as_deref(), refresh.as_ref())
        }
        Cmd::Left { targets, timeout } => ops::left(&config()?, &State::open()?, &targets, &timeout),
        Cmd::Doctor { ssh: true, offline, json } => crate::kind::ssh::doctor(&config()?, offline, json),
        Cmd::Doctor { .. } => ops::doctor(&State::open()?),
        Cmd::Login(args) => crate::login::run(args, &signals),
        Cmd::Setup { component } => {
            match component {
                Setup::Ssh { print, uninstall, config } => {
                    return crate::lease::editor::setup(print, uninstall, config);
                }
                Setup::Shims => return crate::shims::setup(&config()?, &State::open()?),
                Setup::Xtd(args) => return args.run(),
                Setup::Github(args) => return crate::kind::github_app::setup(args),
                Setup::Circleci => print!("{}", crate::kind::circleci::config()),
            }
            Ok(0)
        }
    }
}

/// What `--dirty` lets a provider's runners have of a working tree with changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Dirty {
    /// Changes to tracked files and untracked files (not ignored ones, nor ones that look like secrets).
    All,
    /// Changes to tracked files only; a tree with untracked files is refused, so the
    /// runner never tests another tree than the one asked about.
    Tracked,
}
